//! Self-describing 7-byte envelope [`ManifestCodec`] implementation.

use std::io::Read;

use meari_core::model::{ManifestEntry, VaultManifest};
use meari_core::storage::{
    CodecError, CompressorId, MANIFEST_HEADER_LEN, MANIFEST_MAGIC, MANIFEST_SCHEMA_V1,
    MAX_MANIFEST_BYTES, ManifestCodec, SerializerId,
};

/// Default [`ManifestCodec`] configured with a target serializer and compressor.
///
/// Decoding always inspects the 7-byte envelope header (`"MARI" + ver + codec + comp`)
/// so historical format combinations remain readable after switching defaults.
#[derive(Clone, Copy, Debug)]
pub struct EnvelopeManifestCodec {
    /// Target serializer used when encoding manifests.
    pub serializer: SerializerId,
    /// Target compressor used when encoding manifests.
    pub compressor: CompressorId,
}

impl Default for EnvelopeManifestCodec {
    fn default() -> Self {
        Self {
            serializer: SerializerId::Postcard,
            compressor: CompressorId::Zstd,
        }
    }
}

impl ManifestCodec for EnvelopeManifestCodec {
    fn encode(&self, manifest: &VaultManifest) -> Result<Vec<u8>, CodecError> {
        let serializer_id = supported_serializer_id(self.serializer)?;
        let compressor_id = supported_compressor_id(self.compressor)?;
        let serialized = serialize_manifest(manifest, self.serializer)?;
        let payload = compress_payload(serialized, self.compressor)?;
        write_envelope(&payload, serializer_id, compressor_id)
    }

    fn decode(&self, raw_bytes: &[u8]) -> Result<VaultManifest, CodecError> {
        let (serializer, compressor, payload) = read_envelope(raw_bytes)?;
        let decompressed = decompress_payload(payload, compressor)?;
        let mut manifest = deserialize_manifest(&decompressed, serializer)?;
        manifest.sort_entries();
        validate_unique_entries(&manifest.entries)?;
        Ok(manifest)
    }
}

/// Returns the header byte for an implemented serializer. The `#[repr(u8)]` discriminant is
/// the header byte, so IDs stay defined only in `meari_core::storage`.
fn supported_serializer_id(serializer: SerializerId) -> Result<u8, CodecError> {
    let id = serializer as u8;
    match serializer {
        SerializerId::Postcard | SerializerId::Json => Ok(id),
        SerializerId::MsgPack => Err(CodecError::UnsupportedSerializer(id)),
    }
}

/// Returns the header byte for an implemented compressor (see [`supported_serializer_id`]).
fn supported_compressor_id(compressor: CompressorId) -> Result<u8, CodecError> {
    let id = compressor as u8;
    match compressor {
        CompressorId::None | CompressorId::Zstd => Ok(id),
        CompressorId::Lz4 => Err(CodecError::UnsupportedCompressor(id)),
    }
}

fn serialize_manifest(
    manifest: &VaultManifest,
    serializer: SerializerId,
) -> Result<Vec<u8>, CodecError> {
    let mut sorted = manifest.clone();
    sorted.sort_entries();
    validate_unique_entries(&sorted.entries)?;
    match serializer {
        SerializerId::Postcard => postcard::to_allocvec(&sorted)
            .map_err(|error| CodecError::Serialization(error.to_string())),
        SerializerId::Json => serde_json::to_vec(&sorted)
            .map_err(|error| CodecError::Serialization(error.to_string())),
        SerializerId::MsgPack => Err(CodecError::UnsupportedSerializer(
            SerializerId::MsgPack as u8,
        )),
    }
}

fn validate_unique_entries(entries: &[ManifestEntry]) -> Result<(), CodecError> {
    for (previous, current) in entries.iter().zip(entries.iter().skip(1)) {
        if previous.key_tuple() == current.key_tuple() {
            return Err(CodecError::DuplicateEntry {
                parent_dir: current.parent_dir.clone(),
                name: current.name.clone(),
            });
        }
    }
    Ok(())
}

fn compress_payload(payload: Vec<u8>, compressor: CompressorId) -> Result<Vec<u8>, CodecError> {
    validate_manifest_size(payload.len())?;
    match compressor {
        CompressorId::None => Ok(payload),
        CompressorId::Zstd => zstd::stream::encode_all(payload.as_slice(), 0)
            .map_err(|error| CodecError::Compression(error.to_string())),
        CompressorId::Lz4 => Err(CodecError::UnsupportedCompressor(CompressorId::Lz4 as u8)),
    }
}

fn validate_manifest_size(length: usize) -> Result<(), CodecError> {
    let length = u64::try_from(length).map_err(|_| CodecError::ManifestTooLarge {
        limit: MAX_MANIFEST_BYTES,
    })?;
    if length > MAX_MANIFEST_BYTES {
        return Err(CodecError::ManifestTooLarge {
            limit: MAX_MANIFEST_BYTES,
        });
    }
    Ok(())
}

fn write_envelope(
    payload: &[u8],
    serializer_id: u8,
    compressor_id: u8,
) -> Result<Vec<u8>, CodecError> {
    let length = MANIFEST_HEADER_LEN.saturating_add(payload.len());
    validate_manifest_size(length)?;
    let mut bytes = Vec::with_capacity(length);
    bytes.extend_from_slice(&MANIFEST_MAGIC);
    bytes.extend_from_slice(&[MANIFEST_SCHEMA_V1, serializer_id, compressor_id]);
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

fn read_envelope(raw_bytes: &[u8]) -> Result<(SerializerId, CompressorId, &[u8]), CodecError> {
    if raw_bytes.len() < MANIFEST_HEADER_LEN {
        return Err(CodecError::TruncatedHeader);
    }
    let (header, payload) = raw_bytes.split_at(MANIFEST_HEADER_LEN);
    let (magic, format) = header.split_at(MANIFEST_MAGIC.len());
    if magic != MANIFEST_MAGIC {
        return Err(CodecError::InvalidMagic);
    }
    let [version, serializer_id, compressor_id] = format else {
        return Err(CodecError::TruncatedHeader);
    };
    if *version != MANIFEST_SCHEMA_V1 {
        return Err(CodecError::UnsupportedSchemaVersion(*version));
    }
    let serializer = SerializerId::try_from(*serializer_id)?;
    supported_serializer_id(serializer)?;
    let compressor = CompressorId::try_from(*compressor_id)?;
    supported_compressor_id(compressor)?;
    Ok((serializer, compressor, payload))
}

fn decompress_payload(payload: &[u8], compressor: CompressorId) -> Result<Vec<u8>, CodecError> {
    match compressor {
        CompressorId::None => {
            validate_manifest_size(payload.len())?;
            Ok(payload.to_vec())
        }
        CompressorId::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(payload)
                .map_err(|error| CodecError::Compression(error.to_string()))?;
            let mut decompressed = Vec::new();
            decoder
                .take(MAX_MANIFEST_BYTES.saturating_add(1))
                .read_to_end(&mut decompressed)
                .map_err(|error| CodecError::Compression(error.to_string()))?;
            validate_manifest_size(decompressed.len())?;
            Ok(decompressed)
        }
        CompressorId::Lz4 => Err(CodecError::UnsupportedCompressor(CompressorId::Lz4 as u8)),
    }
}

fn deserialize_manifest(
    payload: &[u8],
    serializer: SerializerId,
) -> Result<VaultManifest, CodecError> {
    match serializer {
        SerializerId::Postcard => postcard::from_bytes(payload)
            .map_err(|error| CodecError::Serialization(error.to_string())),
        SerializerId::Json => serde_json::from_slice(payload)
            .map_err(|error| CodecError::Serialization(error.to_string())),
        SerializerId::MsgPack => Err(CodecError::UnsupportedSerializer(
            SerializerId::MsgPack as u8,
        )),
    }
}
