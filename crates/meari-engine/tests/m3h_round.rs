//! Contract tests for the round memory work (docs/plans/M3.md M3-h): planning must keep every
//! Local and Base entry until the commit retries end, because a retry may plan against a remote
//! whose exclusions differ.

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2 and M3 round scenarios"
)]
mod round_support;

use std::io::Cursor;
use std::sync::Arc;

use meari_core::model::{ManifestEntry, VaultManifest, manifest_object_key};
use meari_core::storage::{ObjectStore, WriteCondition};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    Device, Fault, FaultStore, TestResult, VAULT, encode, put_blob, remote_manifest,
};

/// Stores `manifest` as the vault's manifest, as if another device had committed it.
async fn overwrite_manifest(store: &dyn ObjectStore, manifest: &VaultManifest) -> TestResult {
    let bytes = encode(manifest)?;
    let len = u64::try_from(bytes.len())?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes)),
            len,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

fn names(manifest: &VaultManifest) -> Vec<String> {
    manifest
        .entries
        .iter()
        .map(|entry| {
            if entry.parent_dir.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", entry.parent_dir, entry.name)
            }
        })
        .collect()
}

#[tokio::test]
async fn a_retry_against_a_remote_without_the_marker_keeps_the_formerly_excluded_files()
-> TestResult {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let faults = Arc::new(FaultStore::new(Arc::clone(&inner)));
    let a = Device::new("win-desktop", Arc::clone(&faults) as Arc<dyn ObjectStore>)?;
    a.write("lib/a.txt", b"library file")?;
    a.sync().await?;
    let (_, synced) = remote_manifest(inner.as_ref()).await?.ok_or("manifest")?;

    // Another device adds a cache marker: `lib/` is now left out on every side.
    let mut marked = synced.clone();
    let tag_bytes = b"Signature: 8a477f597d28d172789f06886806bc55";
    marked.entries.push(ManifestEntry {
        parent_dir: "lib".to_owned(),
        name: "CACHEDIR.TAG".to_owned(),
        is_dir: false,
        blob_hash: Some(put_blob(inner.as_ref(), tag_bytes).await?),
        size: u64::try_from(tag_bytes.len())?,
        mtime_ns: 1_700_000_000_000_000_000,
    });
    marked.sort_entries();
    marked.updated_at_ms += 1;
    marked.writer_device = "elsewhere".to_owned();
    overwrite_manifest(inner.as_ref(), &marked).await?;

    // While this device commits an upload planned with `lib/` left out, the marker goes away
    // again: the retry plans against a remote where `lib/` is no longer excluded.
    let mut unmarked = synced;
    unmarked.updated_at_ms = marked.updated_at_ms + 1;
    unmarked.writer_device = "elsewhere".to_owned();
    faults.set(Fault::CompetingCommit(encode(&unmarked)?))?;
    a.write("new.txt", b"new")?;

    let writes_before = faults.conditional_manifest_writes();
    let report = a.sync().await?;
    assert_eq!(
        faults.conditional_manifest_writes() - writes_before,
        2,
        "the first commit lost the race and the retry committed"
    );
    assert_eq!(
        (report.uploaded, report.downloaded, report.remote_trashed),
        (1, 0, 0),
        "only new.txt is uploaded; lib/a.txt is neither trashed nor downloaded: {report:?}"
    );
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(a.read("lib/a.txt")?, b"library file");
    let (_, remote) = remote_manifest(inner.as_ref()).await?.ok_or("manifest")?;
    // Manifest order: (parent_dir, name).
    assert_eq!(names(&remote), ["lib", "new.txt", "lib/a.txt"]);
    assert!(remote.trash.is_empty(), "{:?}", remote.trash);
    Ok(())
}
