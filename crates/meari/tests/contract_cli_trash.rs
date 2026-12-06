//! Contract tests for `meari trash list` and `meari trash restore`
//! (docs/plans/M4.md "M4-a 이후를 위한 리드 결정", docs/modules/daemon/interface.md §7).
//! Commands run in-process through `meari::run` with the fake host of `cli_support`.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_OK, EXIT_USAGE};
use meari_core::model::{
    ManifestEntry, TaggedHash, TrashEntry, VaultManifest, blob_object_key, manifest_object_key,
};
use meari_core::storage::{ManifestCodec as _, ObjectStore as _, StorageError, WriteCondition};
use meari_engine::lock::lock_vault;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::AsyncReadExt as _;

use cli_support::{Device, Output, TestResult, VAULT, expect_refusal};

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 32])
}

fn file(parent: &str, name: &str, byte: u8) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash(byte)),
        size: u64::from(byte),
        mtime_ns: 0,
    }
}

fn trashed(parent: &str, name: &str, byte: u8, deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        blob_hash: hash(byte),
        size: u64::from(byte),
        deleted_at_ms,
    }
}

fn manifest(entries: Vec<ManifestEntry>, trash: Vec<TrashEntry>) -> VaultManifest {
    let mut manifest = VaultManifest {
        updated_at_ms: 10_000,
        writer_device: "mac-laptop".to_owned(),
        entries,
        trash,
    };
    manifest.sort_entries();
    manifest
}

async fn put(store: &InMemoryObjectStore, key: &str, bytes: Vec<u8>) -> TestResult {
    let len = u64::try_from(bytes.len())?;
    store
        .put_stream(
            key,
            Box::pin(Cursor::new(bytes)),
            len,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

/// Stores `manifest` as the vault's remote manifest and a blob for each listed content byte.
async fn publish(
    store: &InMemoryObjectStore,
    manifest: &VaultManifest,
    blobs: &[u8],
) -> TestResult {
    put(
        store,
        &manifest_object_key(VAULT),
        EnvelopeManifestCodec::default().encode(manifest)?,
    )
    .await?;
    for byte in blobs {
        put(store, &blob_object_key(&hash(*byte)), vec![*byte]).await?;
    }
    Ok(())
}

async fn remote(store: &InMemoryObjectStore) -> TestResult<Option<VaultManifest>> {
    let (_, mut stream) = match store.get_stream(&manifest_object_key(VAULT)).await {
        Ok(object) => object,
        Err(StorageError::NotFound) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok(Some(EnvelopeManifestCodec::default().decode(&bytes)?))
}

fn entry_hash(manifest: &VaultManifest, parent: &str, name: &str) -> Option<TaggedHash> {
    manifest
        .entries
        .iter()
        .find(|entry| entry.parent_dir == parent && entry.name == name)
        .and_then(|entry| entry.blob_hash.clone())
}

fn lines(output: &Output) -> Vec<&str> {
    output.stdout.lines().collect()
}

/// A registered device whose remote manifest is `manifest`, with blobs for `blobs`.
async fn device_with(manifest: &VaultManifest, blobs: &[u8]) -> TestResult<Device> {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("win-desktop", &store)?;
    device.add().await?;
    publish(&store, manifest, blobs).await?;
    Ok(device)
}

// ---------------------------------------------------------------------------------------------
// meari trash list

#[tokio::test]
async fn trash_list_shows_the_newest_first_and_filters_by_folder() -> TestResult {
    let device = device_with(
        &manifest(
            vec![file("", "keep.txt", 1)],
            vec![
                trashed("", "root.txt", 40, 1_000),
                trashed("20261", "c.txt", 30, 2_000),
                trashed("2026", "a.txt", 10, 3_000),
                trashed("2026/papers", "b.txt", 20, 2_000),
            ],
        ),
        &[],
    )
    .await?;
    let row = |at: &str, ms: i64, byte: u8, path: &str| {
        format!("{at} {ms} {byte} {} {path}", hash(byte).short_hex())
    };

    let all = device.run(&["trash", "list", VAULT]).await?;
    assert_eq!(all.code, EXIT_OK, "{all:?}");
    assert_eq!(
        lines(&all),
        [
            "trash: 4 items, 100 bytes; showing 4 of 4".to_owned(),
            row("1970-01-01T00:00:03.000Z", 3_000, 10, "2026/a.txt"),
            row("1970-01-01T00:00:02.000Z", 2_000, 20, "2026/papers/b.txt"),
            row("1970-01-01T00:00:02.000Z", 2_000, 30, "20261/c.txt"),
            row("1970-01-01T00:00:01.000Z", 1_000, 40, "root.txt"),
        ]
    );

    let folder = device
        .run(&["trash", "list", VAULT, "--dir", "2026"])
        .await?;
    assert_eq!(folder.code, EXIT_OK, "{folder:?}");
    assert_eq!(
        lines(&folder),
        [
            "trash: 4 items, 100 bytes; showing 2 of 2 under 2026".to_owned(),
            row("1970-01-01T00:00:03.000Z", 3_000, 10, "2026/a.txt"),
            row("1970-01-01T00:00:02.000Z", 2_000, 20, "2026/papers/b.txt"),
        ]
    );

    let limited = device
        .run(&["trash", "list", VAULT, "--dir", "2026", "--limit", "1"])
        .await?;
    assert_eq!(limited.code, EXIT_OK, "{limited:?}");
    assert_eq!(
        lines(&limited),
        [
            "trash: 4 items, 100 bytes; showing 1 of 2 under 2026".to_owned(),
            row("1970-01-01T00:00:03.000Z", 3_000, 10, "2026/a.txt"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn trash_list_needs_no_device_name_and_handles_a_missing_manifest() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("win-desktop", &store)?;
    device.add().await?;

    let output = device
        .run_with(&[("MEARI_DEVICE_NAME", None)], &["trash", "list", VAULT])
        .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert_eq!(lines(&output), ["trash: 0 items, 0 bytes; showing 0 of 0"]);
    Ok(())
}

#[tokio::test]
async fn trash_list_refuses_bad_arguments_as_usage_errors() -> TestResult {
    let device = device_with(&manifest(Vec::new(), Vec::new()), &[]).await?;
    for args in [
        ["--dir", "/2026"],
        ["--dir", "2026/"],
        ["--dir", "2026//papers"],
        ["--dir", "./2026"],
        ["--dir", "2026/.."],
        ["--dir", "2026\\papers"],
        ["--limit", "0"],
        ["--limit", "1001"],
        ["--limit", "many"],
    ] {
        let mut command = vec!["trash", "list", VAULT];
        command.extend(args);
        let output = device.run(&command).await?;
        assert_eq!(output.code, EXIT_USAGE, "{args:?}: {output:?}");
        assert!(output.opened.is_empty(), "{args:?}: the store was opened");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// meari trash restore

#[tokio::test]
async fn trash_restore_reports_every_path_in_order() -> TestResult {
    let device = device_with(
        &manifest(
            vec![
                file("", "taken.txt", 2),
                file("", "same.txt", 3),
                file("", "blocker", 4),
            ],
            vec![
                trashed("", "new.txt", 1, 1_000),
                trashed("", "taken.txt", 5, 1_000),
                trashed("", "same.txt", 3, 1_000),
                trashed("blocker", "x.txt", 6, 1_000),
                trashed("", "gone.txt", 7, 1_000),
            ],
        ),
        &[1, 2, 3, 4, 5, 6],
    )
    .await?;

    let output = device
        .run(&[
            "trash",
            "restore",
            VAULT,
            "new.txt",
            "taken.txt",
            "same.txt",
            "blocker/x.txt",
            "gone.txt",
            "missing.txt",
        ])
        .await?;

    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert_eq!(
        lines(&output),
        [
            "restored new.txt -> new.txt",
            "restored taken.txt -> taken (restored).txt",
            "already present same.txt at same.txt",
            "blocked blocker/x.txt by blocker",
            "blob missing gone.txt",
            "not found missing.txt",
        ]
    );
    let after = remote(&device.store).await?.ok_or("manifest")?;
    assert_eq!(entry_hash(&after, "", "new.txt"), Some(hash(1)));
    assert_eq!(
        entry_hash(&after, "", "taken (restored).txt"),
        Some(hash(5))
    );
    assert_eq!(entry_hash(&after, "", "taken.txt"), Some(hash(2)));
    assert_eq!(after.writer_device, "win-desktop");
    Ok(())
}

#[tokio::test]
async fn trash_restore_takes_the_newest_unless_deleted_at_is_given() -> TestResult {
    let device = device_with(
        &manifest(
            Vec::new(),
            vec![
                trashed("2026", "old.pdf", 1, 1_000),
                trashed("2026", "old.pdf", 2, 2_000),
            ],
        ),
        &[1, 2],
    )
    .await?;

    let newest = device
        .run(&["trash", "restore", VAULT, "2026/old.pdf"])
        .await?;
    assert_eq!(newest.code, EXIT_OK, "{newest:?}");
    assert_eq!(lines(&newest), ["restored 2026/old.pdf -> 2026/old.pdf"]);
    let after = remote(&device.store).await?.ok_or("manifest")?;
    assert_eq!(entry_hash(&after, "2026", "old.pdf"), Some(hash(2)));

    let missing = device
        .run(&[
            "trash",
            "restore",
            VAULT,
            "2026/old.pdf",
            "--deleted-at",
            "999",
        ])
        .await?;
    assert_eq!(missing.code, EXIT_ERROR, "{missing:?}");
    assert_eq!(lines(&missing), ["not found 2026/old.pdf"]);

    let older = device
        .run(&[
            "trash",
            "restore",
            VAULT,
            "2026/old.pdf",
            "--deleted-at",
            "1000",
        ])
        .await?;
    assert_eq!(older.code, EXIT_OK, "{older:?}");
    assert_eq!(
        lines(&older),
        ["restored 2026/old.pdf -> 2026/old (restored).pdf"]
    );
    let after = remote(&device.store).await?.ok_or("manifest")?;
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    Ok(())
}

#[tokio::test]
async fn trash_restore_refuses_bad_paths_as_usage_errors() -> TestResult {
    let before = manifest(Vec::new(), vec![trashed("", "a.txt", 1, 1_000)]);
    let device = device_with(&before, &[1]).await?;
    for path in [
        "",
        "/a.txt",
        "a.txt/",
        "dir//a.txt",
        "./a.txt",
        "dir/../a.txt",
        "..",
        "dir\\a.txt",
    ] {
        // A bad path among good ones refuses the whole command.
        let output = device
            .run(&["trash", "restore", VAULT, "a.txt", path])
            .await?;
        assert_eq!(output.code, EXIT_USAGE, "{path:?}: {output:?}");
        assert!(output.opened.is_empty(), "{path:?}: the store was opened");
    }
    let two_with_time = device
        .run(&[
            "trash",
            "restore",
            VAULT,
            "a.txt",
            "b.txt",
            "--deleted-at",
            "1000",
        ])
        .await?;
    assert_eq!(two_with_time.code, EXIT_USAGE, "{two_with_time:?}");
    let none = device.run(&["trash", "restore", VAULT]).await?;
    assert_eq!(none.code, EXIT_USAGE, "{none:?}");
    assert_eq!(
        remote(&device.store).await?,
        Some(before),
        "nothing restored"
    );
    Ok(())
}

#[tokio::test]
async fn trash_commands_refuse_before_opening_the_store() -> TestResult {
    let device = device_with(&manifest(Vec::new(), Vec::new()), &[]).await?;

    let unknown = device.run(&["trash", "list", "not-registered"]).await?;
    expect_refusal(&unknown, &["not registered"])?;
    let unknown = device
        .run(&["trash", "restore", "not-registered", "a.txt"])
        .await?;
    expect_refusal(&unknown, &["not registered"])?;

    let other_bucket = [("MEARI_S3_BUCKET", Some("other-bucket"))];
    let mismatch = device
        .run_with(&other_bucket, &["trash", "list", VAULT])
        .await?;
    expect_refusal(&mismatch, &["other-bucket"])?;
    let mismatch = device
        .run_with(&other_bucket, &["trash", "restore", VAULT, "a.txt"])
        .await?;
    expect_refusal(&mismatch, &["other-bucket"])?;

    let nameless = device
        .run_with(
            &[("MEARI_DEVICE_NAME", None)],
            &["trash", "restore", VAULT, "a.txt"],
        )
        .await?;
    expect_refusal(&nameless, &["MEARI_DEVICE_NAME"])?;
    Ok(())
}

#[tokio::test]
async fn trash_restore_does_not_wait_for_the_vault_lock() -> TestResult {
    let device = device_with(
        &manifest(Vec::new(), vec![trashed("", "a.txt", 1, 1_000)]),
        &[1],
    )
    .await?;
    // A round (the daemon's or `meari sync`) holds the vault lock meanwhile.
    let _round = lock_vault(device.state_dir(), VAULT, Duration::ZERO)?;

    let output = device.run(&["trash", "restore", VAULT, "a.txt"]).await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert_eq!(lines(&output), ["restored a.txt -> a.txt"]);
    Ok(())
}
