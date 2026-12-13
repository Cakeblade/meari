//! Contract tests for `meari gc` and the GC arguments of `meari daemon` (docs/plans/M5.md
//! "M5-e 설계" 7·8, docs/modules/daemon/interface.md §8). Commands run in-process through
//! `meari::run` with the fake host of `cli_support`, over a memory bucket whose clock the test
//! sets (real time by default), so blobs can be written "days ago".
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use meari::{EXIT_ERROR, EXIT_OK, EXIT_USAGE};
use meari_core::index::{IssueInbox as _, IssueKind};
use meari_core::model::{
    ManifestEntry, TaggedHash, TrashEntry, VaultManifest, blob_object_key, hash_algo,
    manifest_object_key,
};
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ManifestCodec as _, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use cli_support::{
    Device, Output, TestResult, VAULT, eventually, run_meari, run_meari_serving, state_args,
    sync_vars,
};

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;

fn now_ms() -> TestResult<i64> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn expect(output: &Output, code: u8, mentions: &[&str]) -> TestResult {
    if output.code != code {
        return Err(format!("expected exit code {code}: {output:?}").into());
    }
    let text = output.all_text();
    for mention in mentions {
        if !text.contains(mention) {
            return Err(format!("output does not mention {mention:?}: {output:?}").into());
        }
    }
    Ok(())
}

/// A memory bucket dated by `clock` (Unix ms), which starts at the real time.
struct Bucket {
    clock: Arc<AtomicI64>,
    store: Arc<InMemoryObjectStore>,
}

impl Bucket {
    fn new() -> TestResult<Self> {
        let clock = Arc::new(AtomicI64::new(now_ms()?));
        let reading = Arc::clone(&clock);
        let store = Arc::new(InMemoryObjectStore::with_clock(Arc::new(move || {
            reading.load(Ordering::SeqCst)
        })));
        Ok(Self { clock, store })
    }

    /// Writes `bytes` at `key`, dated `age_ms` before the current bucket time.
    async fn put_aged(&self, key: &str, bytes: &[u8], age_ms: i64) -> TestResult {
        let now = self.clock.load(Ordering::SeqCst);
        self.clock.store(now - age_ms, Ordering::SeqCst);
        let result = self
            .store
            .put_stream(
                key,
                Box::pin(Cursor::new(bytes.to_vec())),
                u64::try_from(bytes.len())?,
                WriteCondition::Unconditional,
            )
            .await;
        self.clock.store(now, Ordering::SeqCst);
        result?;
        Ok(())
    }

    /// A blob of `size` bytes for hash byte `byte`, written `age_ms` ago; its hash.
    async fn blob(&self, byte: u8, size: usize, age_ms: i64) -> TestResult<TaggedHash> {
        let hash = TaggedHash::new(hash_algo::BLAKE3, vec![byte; 32]);
        self.put_aged(&blob_object_key(&hash), &vec![byte; size], age_ms)
            .await?;
        Ok(hash)
    }

    async fn put_manifest(&self, vault_id: &str, manifest: &VaultManifest) -> TestResult {
        let bytes = EnvelopeManifestCodec::default().encode(manifest)?;
        self.put_aged(&manifest_object_key(vault_id), &bytes, 0)
            .await
    }

    async fn raw(&self, key: &str) -> TestResult<Option<Vec<u8>>> {
        let (_, mut stream) = match self.store.get_stream(key).await {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok(Some(bytes))
    }

    async fn manifest(&self, vault_id: &str) -> TestResult<VaultManifest> {
        let bytes = self
            .raw(&manifest_object_key(vault_id))
            .await?
            .ok_or("no manifest")?;
        Ok(EnvelopeManifestCodec::default().decode(&bytes)?)
    }

    async fn lease(&self) -> TestResult<Option<serde_json::Value>> {
        Ok(match self.raw("gc/lease").await? {
            Some(bytes) => Some(serde_json::from_slice(&bytes)?),
            None => None,
        })
    }

    async fn blob_count(&self) -> TestResult<usize> {
        Ok(self.store.list("blobs/").await?.len())
    }
}

fn file_entry(name: &str, hash: &TaggedHash, size: u64) -> ManifestEntry {
    ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash.clone()),
        size,
        mtime_ns: 0,
    }
}

fn trash_entry(name: &str, hash: &TaggedHash, size: u64, deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: String::new(),
        original_name: name.to_owned(),
        blob_hash: hash.clone(),
        size,
        deleted_at_ms,
    }
}

/// Vault "papers": `keep.txt` (10 bytes) in the manifest and `old.txt` (20 bytes) deleted
/// `trash_age_ms` ago; plus an orphan blob (30 bytes) written `orphan_age_ms` ago. Every blob is
/// older than its age except the kept one, which is recent.
async fn seeded(trash_age_ms: i64, orphan_age_ms: i64) -> TestResult<Bucket> {
    let bucket = Bucket::new()?;
    let now = bucket.clock.load(Ordering::SeqCst);
    let keep = bucket.blob(1, 10, HOUR_MS).await?;
    let old = bucket.blob(2, 20, trash_age_ms + DAY_MS).await?;
    bucket.blob(3, 30, orphan_age_ms).await?;
    bucket
        .put_manifest(
            VAULT,
            &VaultManifest {
                updated_at_ms: now - HOUR_MS,
                writer_device: "pc-b".to_owned(),
                entries: vec![file_entry("keep.txt", &keep, 10)],
                trash: vec![trash_entry("old.txt", &old, 20, now - trash_age_ms)],
            },
        )
        .await?;
    Ok(bucket)
}

/// `meari --state-dir <state> gc <args>` as device "pc-a"; the state folder does not exist.
async fn gc(bucket: &Bucket, state: &Path, args: &[&str]) -> TestResult<Output> {
    let mut command = vec!["gc"];
    command.extend_from_slice(args);
    run_meari(
        &bucket.store,
        sync_vars("pc-a"),
        state_args(state, &command),
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// meari gc

#[tokio::test]
async fn a_forced_run_prunes_old_trash_and_deletes_old_orphans() -> TestResult {
    let bucket = seeded(40 * DAY_MS, 8 * DAY_MS).await?;
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("no-state-here");

    let output = gc(&bucket, &state, &[]).await?;
    expect(
        &output,
        EXIT_OK,
        &[
            "completed",
            "manifests: 1",
            "trash entries removed: 1",
            "deleted: 2 blobs, 50 bytes",
        ],
    )?;
    assert!(
        bucket.manifest(VAULT).await?.trash.is_empty(),
        "old.txt left the trash"
    );
    assert_eq!(
        bucket.blob_count().await?,
        1,
        "only keep.txt's blob is left"
    );
    let lease = bucket.lease().await?.ok_or("lease")?;
    assert_eq!(lease.get("state").and_then(|v| v.as_str()), Some("idle"));
    assert_eq!(
        lease.get("last_completed_by").and_then(|v| v.as_str()),
        Some("pc-a")
    );
    assert!(
        !state.exists(),
        "meari gc keeps no local state and creates no state folder"
    );
    Ok(())
}

#[tokio::test]
async fn a_dry_run_reports_what_it_would_do_and_changes_nothing() -> TestResult {
    let bucket = seeded(40 * DAY_MS, 8 * DAY_MS).await?;
    let dir = tempfile::tempdir()?;
    let before = bucket.raw(&manifest_object_key(VAULT)).await?;

    let output = gc(&bucket, &dir.path().join("state"), &["--dry-run"]).await?;
    expect(
        &output,
        EXIT_OK,
        &[
            "dry run",
            "trash entries to remove: 1",
            "would delete: 1 blobs, 30 bytes",
        ],
    )?;
    assert_eq!(bucket.raw(&manifest_object_key(VAULT)).await?, before);
    assert_eq!(bucket.blob_count().await?, 3);
    assert_eq!(bucket.lease().await?, None, "a dry run takes no lease");
    Ok(())
}

#[tokio::test]
async fn retention_and_grace_come_from_the_arguments() -> TestResult {
    let dir = tempfile::tempdir()?;
    // Two days old: kept by the defaults (30 days, 7 days).
    let defaults = seeded(2 * DAY_MS, 2 * HOUR_MS).await?;
    let output = gc(&defaults, &dir.path().join("a"), &[]).await?;
    expect(&output, EXIT_OK, &["completed", "deleted: 0 blobs"])?;
    assert_eq!(defaults.manifest(VAULT).await?.trash.len(), 1);
    assert_eq!(defaults.blob_count().await?, 3);

    let short = seeded(2 * DAY_MS, 2 * HOUR_MS).await?;
    let output = gc(
        &short,
        &dir.path().join("b"),
        &["--trash-retention", "1d", "--gc-grace", "1h"],
    )
    .await?;
    expect(&output, EXIT_OK, &["completed", "trash entries removed: 1"])?;
    assert!(
        short.manifest(VAULT).await?.trash.is_empty(),
        "a one-day retention"
    );
    assert_eq!(short.blob_count().await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_blocked_run_names_what_blocked_it_and_fails() -> TestResult {
    let bucket = seeded(40 * DAY_MS, 8 * DAY_MS).await?;
    bucket.put_aged("vaults/stray.txt", b"?", 0).await?;
    let dir = tempfile::tempdir()?;

    let output = gc(&bucket, &dir.path().join("state"), &[]).await?;
    expect(
        &output,
        EXIT_ERROR,
        &["deletion blocked", "vaults/stray.txt"],
    )?;
    assert_eq!(bucket.blob_count().await?, 3, "nothing was deleted");
    Ok(())
}

#[tokio::test]
async fn a_lease_held_elsewhere_is_a_skip_not_a_failure() -> TestResult {
    let bucket = seeded(40 * DAY_MS, 8 * DAY_MS).await?;
    let now = bucket.clock.load(Ordering::SeqCst);
    let lease = serde_json::json!({
        "format": 1,
        "state": "running",
        "holder": "pc-b",
        "acquired_at_ms": now,
        "duration_ms": HOUR_MS,
        "last_completed_at_ms": null,
        "last_completed_by": null,
    });
    bucket
        .put_aged("gc/lease", &serde_json::to_vec(&lease)?, 0)
        .await?;
    let dir = tempfile::tempdir()?;

    let output = gc(&bucket, &dir.path().join("state"), &[]).await?;
    expect(&output, EXIT_OK, &["skipped", "pc-b"])?;
    assert_eq!(bucket.blob_count().await?, 3);
    Ok(())
}

/// Passes everything to the bucket, but fires the stop signal at the first listing of the
/// manifests (the lease is taken by then) and holds that listing back a moment, so the command
/// sees the signal while the run is under way.
struct StopDuringRun {
    inner: Arc<InMemoryObjectStore>,
    stop: CancellationToken,
    fired: AtomicBool,
}

#[async_trait]
impl ObjectStore for StopDuringRun {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        self.inner
            .put_stream(key, body, content_len, condition)
            .await
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        if prefix == "vaults/" && !self.fired.swap(true, Ordering::SeqCst) {
            self.stop.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        self.inner.list(prefix).await
    }
}

#[tokio::test]
async fn a_stop_signal_stops_the_run_and_lets_go_of_the_lease() -> TestResult {
    let bucket = seeded(40 * DAY_MS, 8 * DAY_MS).await?;
    let stop = CancellationToken::new();
    let serving: Arc<dyn ObjectStore> = Arc::new(StopDuringRun {
        inner: Arc::clone(&bucket.store),
        stop: stop.clone(),
        fired: AtomicBool::new(false),
    });
    let dir = tempfile::tempdir()?;

    let output = run_meari_serving(
        &bucket.store,
        serving,
        sync_vars("pc-a"),
        state_args(&dir.path().join("state"), &["gc"]),
        Some(stop),
    )
    .await?;
    expect(&output, EXIT_ERROR, &["stopped", "cancelled"])?;
    let lease = bucket.lease().await?.ok_or("the run had taken the lease")?;
    assert_eq!(
        lease.get("state").and_then(|v| v.as_str()),
        Some("idle"),
        "the command waited for the run to let go of the lease"
    );
    assert_eq!(bucket.blob_count().await?, 3, "nothing was deleted");
    Ok(())
}

#[tokio::test]
async fn gc_needs_the_remote_settings() -> TestResult {
    let bucket = Bucket::new()?;
    let dir = tempfile::tempdir()?;
    let mut vars = sync_vars("pc-a");
    vars.remove("MEARI_DEVICE_NAME");
    let output = run_meari(
        &bucket.store,
        vars,
        state_args(&dir.path().join("state"), &["gc"]),
    )
    .await?;
    expect(&output, EXIT_ERROR, &["MEARI_DEVICE_NAME"])?;
    assert_eq!(bucket.lease().await?, None);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Argument values (X5)

#[tokio::test]
async fn duration_and_size_arguments_need_a_positive_value_and_a_unit() -> TestResult {
    let bucket = Bucket::new()?;
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("state");
    let refused: [&[&str]; 9] = [
        &["gc", "--gc-grace", "59s"],
        &["gc", "--gc-grace", "0s"],
        &["gc", "--trash-retention", "0d"],
        &["gc", "--trash-retention", "30"],
        &["gc", "--trash-retention", "30x"],
        &["gc", "--trash-retention", "1.5d"],
        &["gc", "--trash-retention", "-1d"],
        // Past i64 milliseconds.
        &["gc", "--trash-retention", "999999999999d"],
        &["gc", "--gc-grace", "18446744073709551616s"],
    ];
    for args in refused {
        let output = run_meari(&bucket.store, sync_vars("pc-a"), state_args(&state, args)).await?;
        expect(&output, EXIT_USAGE, &[]).map_err(|error| format!("{args:?}: {error}"))?;
    }
    let daemon_refused: [&[&str]; 8] = [
        &["daemon", "--gc-interval", "59s"],
        &["daemon", "--gc-interval", "1"],
        &["daemon", "--trash-limit-entries", "0"],
        &["daemon", "--trash-limit-entries", "-1"],
        &["daemon", "--trash-limit-size", "0B"],
        &["daemon", "--trash-limit-size", "1GB"],
        &["daemon", "--trash-limit-size", "1.5GiB"],
        &["daemon", "--trash-limit-size", "99999999999GiB"],
    ];
    for args in daemon_refused {
        let output = run_meari(&bucket.store, sync_vars("pc-a"), state_args(&state, args)).await?;
        expect(&output, EXIT_USAGE, &[]).map_err(|error| format!("{args:?}: {error}"))?;
    }
    assert!(!state.exists(), "refused arguments touch nothing");
    assert_eq!(bucket.lease().await?, None);

    // Every unit is accepted (here by a dry run, which changes nothing).
    for value in ["90s", "2m", "3h", "4d"] {
        let output = run_meari(
            &bucket.store,
            sync_vars("pc-a"),
            state_args(&state, &["gc", "--dry-run", "--gc-grace", value]),
        )
        .await?;
        expect(&output, EXIT_OK, &["dry run"]).map_err(|error| format!("{value}: {error}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// meari daemon turns GC on and passes its arguments

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_empties_an_approved_trash_with_its_gc_arguments() -> TestResult {
    // The test vault's trash holds two entries, past a limit of one; another vault's trash entry
    // is two days old and an orphan blob two hours old, past `--trash-retention 1d` and
    // `--gc-grace 1h` (the defaults would keep both).
    let bucket = Bucket::new()?;
    let now = bucket.clock.load(Ordering::SeqCst);
    let keep = bucket.blob(1, 10, HOUR_MS).await?;
    let t1 = bucket.blob(2, 20, 3 * DAY_MS).await?;
    let t2 = bucket.blob(3, 30, 3 * DAY_MS).await?;
    let gone = bucket.blob(4, 40, 3 * DAY_MS).await?;
    bucket.blob(5, 50, 2 * HOUR_MS).await?;
    bucket
        .put_manifest(
            VAULT,
            &VaultManifest {
                updated_at_ms: now - HOUR_MS,
                writer_device: "pc-b".to_owned(),
                entries: vec![file_entry("keep.txt", &keep, 10)],
                trash: vec![
                    trash_entry("t1.txt", &t1, 20, now - HOUR_MS),
                    trash_entry("t2.txt", &t2, 30, now - HOUR_MS),
                ],
            },
        )
        .await?;
    bucket
        .put_manifest(
            "notes",
            &VaultManifest {
                updated_at_ms: now - HOUR_MS,
                writer_device: "pc-b".to_owned(),
                entries: Vec::new(),
                trash: vec![trash_entry("gone.txt", &gone, 40, now - 2 * DAY_MS)],
            },
        )
        .await?;
    let device = Device::new("pc-a", &bucket.store)?;
    device.add().await?;

    let stop = CancellationToken::new();
    let daemon = device.run_until(
        &[
            "daemon",
            "--http-port",
            "0",
            "--trash-limit-entries",
            "1",
            "--trash-retention",
            "1d",
            "--gc-grace",
            "1h",
        ],
        stop.clone(),
    );
    let driver = async {
        let result: TestResult = async {
            let limit = Duration::from_secs(30);
            eventually(
                "a trash issue past --trash-limit-entries",
                limit,
                async || {
                    Ok(device
                        .index()?
                        .list_issues(false)?
                        .iter()
                        .any(|issue| issue.kind == IssueKind::TrashThreshold))
                },
            )
            .await?;
            let issue = device
                .index()?
                .list_issues(false)?
                .into_iter()
                .find(|issue| issue.kind == IssueKind::TrashThreshold)
                .ok_or("trash issue")?;
            let approve = device
                .run(&["inbox", "approve", &issue.issue_id.to_string()])
                .await?;
            expect(&approve, EXIT_OK, &["recorded"])?;
            eventually("the daemon empties the trash", limit, async || {
                Ok(bucket.manifest(VAULT).await?.trash.is_empty())
            })
            .await?;
            eventually(
                "a forced run with the daemon's retention and grace",
                limit,
                async || {
                    let notes = bucket.manifest("notes").await?;
                    Ok(notes.trash.is_empty() && bucket.blob_count().await? == 1)
                },
            )
            .await
        }
        .await;
        stop.cancel();
        result
    };
    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    checked.map_err(|error| format!("{error}; the daemon said {output:?}"))?;
    expect(&output, EXIT_OK, &[])?;
    Ok(())
}
