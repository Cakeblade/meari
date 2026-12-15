use std::fs::File;
use std::io::{self, Read as _, Write};
use std::path::{Path, PathBuf};

use meari_core::index::RemoteIdentity;
use meari_core::model::manifest_object_key;
use meari_core::storage::{
    CodecError, CompressorId, ETag, MANIFEST_HEADER_LEN, MANIFEST_MAGIC, MAX_MANIFEST_BYTES,
    ManifestCodec as _, SerializerId, StorageError,
};
use meari_storage::codec::EnvelopeManifestCodec;
use tokio::io::AsyncReadExt as _;

use crate::args::Inspect;
use crate::rules::vault::validate_cli_id;
use crate::settings::RemoteSettings;
use crate::{CommandResult, Host, output_error, state, timestamp};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    source: Inspect,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let (summary, remote) = match (source.file, source.vault) {
        (Some(path), None) => (inspect_file(path).await?, None),
        (None, Some(id)) => {
            let (summary, key, etag) = inspect_vault(host, state_dir, &id).await?;
            (summary, Some((key, etag)))
        }
        (None, None) | (Some(_), Some(_)) => {
            return Err("provide exactly one manifest file or --vault".to_owned());
        }
    };
    // An odd timestamp is worth seeing next to the rest of the manifest, not a reason to fail.
    let updated = timestamp::format_utc(summary.updated_ms)
        .unwrap_or_else(|_| "outside the RFC 3339 range".to_owned());
    write_summary(stdout, &summary, &updated, remote.as_ref()).map_err(|error| output_error(&error))
}

async fn inspect_file(path: PathBuf) -> CommandResult<Summary> {
    tokio::task::spawn_blocking(move || {
        let bytes = read_file(&path)?;
        summarize(&bytes).map_err(|error| format!("manifest {}: {error}", path.display()))
    })
    .await
    .map_err(|error| format!("could not inspect manifest file: {error}"))?
}

fn read_file(path: &Path) -> CommandResult<Vec<u8>> {
    let read_error = |error| format!("could not read manifest {}: {error}", path.display());
    let file = File::open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    check_size(metadata.len()).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    Ok(bytes)
}

async fn inspect_vault(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
) -> CommandResult<(Summary, String, ETag)> {
    let state_dir = state::resolve_dir(host, state_dir)?;
    let settings = RemoteSettings::load(host, state_dir.as_deref()).await?;
    validate_cli_id(vault_id)?;
    let settings = settings.remote_settings()?;
    if let Some(state_dir) = state_dir {
        let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
        let vault_id = vault_id.to_owned();
        tokio::task::spawn_blocking(move || check_registration(&state_dir, &vault_id, &remote))
            .await
            .map_err(|error| format!("could not look up vault: {error}"))??;
    }
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let key = manifest_object_key(vault_id);
    let (meta, body) = store.get_stream(&key).await.map_err(|error| match error {
        StorageError::NotFound => format!("manifest not found: {key}"),
        error @ (StorageError::PreconditionFailed
        | StorageError::TransientNetwork(_)
        | StorageError::Unauthorized(_)
        | StorageError::Other(_)) => format!("could not fetch manifest {key}: {error}"),
    })?;
    let read_error = |error| format!("could not read manifest {key}: {error}");
    check_size(meta.size).map_err(|error| format!("manifest {key}: {error}"))?;
    let mut bytes = Vec::new();
    body.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(read_error)?;
    let summary = tokio::task::spawn_blocking(move || summarize(&bytes))
        .await
        .map_err(|error| format!("could not inspect manifest {key}: {error}"))?
        .map_err(|error| format!("manifest {key}: {error}"))?;
    Ok((summary, key, meta.etag))
}

fn check_registration(state_dir: &Path, id: &str, remote: &RemoteIdentity) -> CommandResult<()> {
    if let Some(index) = state::open_existing(state_dir)?
        && let Some(vault) = state::registered_vault(&index, id)?
    {
        state::check_remote(&vault.remote, remote)?;
    }
    Ok(())
}

struct Summary {
    schema: u8,
    serializer: &'static str,
    compressor: &'static str,
    envelope_bytes: usize,
    writer: String,
    updated_ms: i64,
    files: usize,
    folders: usize,
    file_bytes: u64,
    trash: usize,
    trash_bytes: u64,
}

fn summarize(bytes: &[u8]) -> Result<Summary, CodecError> {
    check_size(u64::try_from(bytes.len()).unwrap_or(u64::MAX))?;
    let Some([magic @ .., schema, serializer, compressor]) = bytes.get(..MANIFEST_HEADER_LEN)
    else {
        return Err(CodecError::TruncatedHeader);
    };
    if magic != MANIFEST_MAGIC {
        return Err(CodecError::InvalidMagic);
    }
    let serializer = match SerializerId::try_from(*serializer)? {
        SerializerId::Postcard => "postcard",
        SerializerId::Json => "json",
        SerializerId::MsgPack => "msgpack",
    };
    let compressor = match CompressorId::try_from(*compressor)? {
        CompressorId::None => "none",
        CompressorId::Zstd => "zstd",
        CompressorId::Lz4 => "lz4",
    };
    let manifest = EnvelopeManifestCodec::default().decode(bytes)?;
    let mut files = 0;
    let mut file_bytes = 0u64;
    for entry in &manifest.entries {
        if !entry.is_dir {
            files += 1;
            file_bytes = file_bytes.saturating_add(entry.size);
        }
    }
    let trash_bytes = manifest
        .trash
        .iter()
        .fold(0u64, |total, entry| total.saturating_add(entry.size));
    Ok(Summary {
        schema: *schema,
        serializer,
        compressor,
        envelope_bytes: bytes.len(),
        writer: manifest.writer_device,
        updated_ms: manifest.updated_at_ms,
        files,
        folders: manifest.entries.len() - files,
        file_bytes,
        trash: manifest.trash.len(),
        trash_bytes,
    })
}

fn check_size(size: u64) -> Result<(), CodecError> {
    if size > MAX_MANIFEST_BYTES {
        return Err(CodecError::ManifestTooLarge {
            limit: MAX_MANIFEST_BYTES,
        });
    }
    Ok(())
}

fn write_summary(
    stdout: &mut dyn Write,
    summary: &Summary,
    updated: &str,
    remote: Option<&(String, ETag)>,
) -> io::Result<()> {
    if let Some((key, ETag(etag))) = remote {
        writeln!(stdout, "key: {key}")?;
        writeln!(stdout, "etag: {etag}")?;
    }
    writeln!(
        stdout,
        "format: MARI schema {}, serializer {}, compressor {}, {} bytes",
        summary.schema, summary.serializer, summary.compressor, summary.envelope_bytes
    )?;
    writeln!(stdout, "writer: {}", summary.writer)?;
    writeln!(stdout, "updated: {updated} ({} ms)", summary.updated_ms)?;
    writeln!(
        stdout,
        "entries: {} files ({} bytes), {} folders",
        summary.files, summary.file_bytes, summary.folders
    )?;
    writeln!(
        stdout,
        "trash: {} entries ({} bytes)",
        summary.trash, summary.trash_bytes
    )
}
