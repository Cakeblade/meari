//! Contract tests for M7-b-01 per-vault exclusion rules, default filter toggle,
//! three-way protection, conflict copy exclusion, hash cache invalidation/restoration,
//! and disconnect cleanup (`docs/modules/daemon/interface.md` §2·§4·§5·§6, `docs/plans/M7.md`).

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2/M3 scenarios"
)]
mod round_support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::{ContentHasher, HashOutput};
use meari_core::index::{RoundRecord, StateIndex as _};
use meari_core::model::{EntryKey, VaultManifest};
use meari_core::names::NameRules;
use meari_core::policy::SafetyThresholds;
use meari_core::storage::ObjectStore;
use meari_engine::daemon::outcome::{RoundOutcome, round_outcome, round_record};
use meari_engine::daemon::runtime::disconnect_vault;
use meari_engine::hasher::Blake3Hasher;
use meari_engine::round::{self, ExclusionInput, SkipReason};
use meari_engine::sync::{RoundControl, SyncOptions, SyncOutcome};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    CountingStore, Device, Fault, FaultStore, TestResult, VAULT, options, remote_manifest,
};
use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;

fn memory() -> Arc<dyn ObjectStore> {
    Arc::new(InMemoryObjectStore::new())
}

struct CountingHasher {
    inner: Blake3Hasher,
    calls: Arc<AtomicUsize>,
}

impl CountingHasher {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                inner: Blake3Hasher::default(),
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

#[async_trait]
impl ContentHasher for CountingHasher {
    fn algo_id(&self) -> u8 {
        self.inner.algo_id()
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.hash_stream(reader).await
    }
}

fn manifest_has_key(manifest: &VaultManifest, parent: &str, name: &str) -> bool {
    manifest
        .entries
        .iter()
        .any(|entry| entry.parent_dir == parent && entry.name == name)
}

#[cfg(windows)]
async fn put_manifest(store: &dyn ObjectStore, manifest: &VaultManifest) -> TestResult {
    use meari_core::model::manifest_object_key;
    use meari_core::storage::WriteCondition;
    use std::io::Cursor;

    let bytes = round_support::encode(manifest)?;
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

fn overwrite_preserving_mtime(
    path: &std::path::Path,
    bytes: &[u8],
    mtime: std::time::SystemTime,
) -> bool {
    if std::fs::write(path, bytes).is_err() {
        return false;
    }
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(mtime))
        .is_ok()
}

fn has_local_hash(dev: &Device, parent: &str, name: &str) -> TestResult<bool> {
    Ok(dev
        .index
        .get_entry(VAULT, parent, name)?
        .ok_or("missing index entry")?
        .local_hash
        .is_some())
}

// ---------------------------------------------------------------------------------------------
// 1. Three-way non-deletion, clean rejoin with hash cache restoration, and concurrent conflict

#[tokio::test]
async fn exclusions_protect_all_sides_and_restore_hash_cache_on_rejoin() -> TestResult {
    let store = memory();
    let mut a = Device::new("win-desktop", Arc::clone(&store))?;
    let (hasher, hash_calls) = CountingHasher::new();
    a.engine.hasher = Arc::new(hasher);
    let b = Device::new("linux-laptop", Arc::clone(&store))?;

    a.write("keep.txt", b"keep")?;
    a.write("debug.log", b"log-v1")?;
    a.write("project/build_out/out.bin", b"bin-v1")?;
    a.write("project/other.txt", b"other")?;
    a.sync().await?;
    b.sync().await?;

    // Case-differing rules match existing files and directories across all three sides.
    a.index.add_exclusion(VAULT, "*.LOG")?;
    a.index.add_exclusion(VAULT, "/Project/Build_Out")?;
    let (vault, rules) = a
        .index
        .vault_filter(VAULT)?
        .ok_or("vault missing in vault_filter")?;
    assert!(vault.filter_preset);
    assert_eq!(
        rules,
        vec!["*.LOG".to_owned(), "Project/Build_Out".to_owned()]
    );

    let during_exclusion = a.sync().await?;
    assert_eq!(during_exclusion.outcome, SyncOutcome::Completed);
    assert_eq!(
        (
            during_exclusion.local_deleted,
            during_exclusion.remote_trashed
        ),
        (0, 0)
    );
    assert_eq!(a.read("debug.log")?, b"log-v1");
    assert_eq!(a.read("project/build_out/out.bin")?, b"bin-v1");
    let (_, remote) = remote_manifest(store.as_ref())
        .await?
        .ok_or("remote manifest missing")?;
    assert!(manifest_has_key(&remote, "", "debug.log"));
    assert!(manifest_has_key(&remote, "project/build_out", "out.bin"));
    assert!(a.index.get_entry(VAULT, "", "debug.log")?.is_some());
    assert!(
        a.index
            .get_entry(VAULT, "project/build_out", "out.bin")?
            .is_some()
    );

    // Removing the rules invalidates matching Base local_hash values only.
    a.index.remove_exclusion(VAULT, "*.LOG")?;
    a.index.remove_exclusion(VAULT, "/Project/Build_Out")?;
    assert!(!has_local_hash(&a, "", "debug.log")?);
    assert!(!has_local_hash(&a, "project/build_out", "out.bin")?);
    assert!(has_local_hash(&a, "", "keep.txt")?);

    // First round after removal re-hashes the rejoined files once and restores local_hash.
    hash_calls.store(0, Ordering::SeqCst);
    let rejoin = a.sync().await?;
    assert_eq!(rejoin.outcome, SyncOutcome::Completed);
    assert_eq!(
        (rejoin.uploaded, rejoin.downloaded, rejoin.conflicts),
        (0, 0, 0)
    );
    assert_eq!(
        hash_calls.load(Ordering::SeqCst),
        2,
        "only the two invalidated files should be re-hashed on rejoin"
    );
    assert!(has_local_hash(&a, "", "debug.log")?);
    assert!(has_local_hash(&a, "project/build_out", "out.bin")?);

    // Second round reuses the restored local_hash cache with zero hasher invocations.
    hash_calls.store(0, Ordering::SeqCst);
    let cached = a.sync().await?;
    assert_eq!(cached.outcome, SyncOutcome::Completed);
    assert_eq!(
        hash_calls.load(Ordering::SeqCst),
        0,
        "restored local_hash must avoid repeated re-hashing"
    );
    Ok(())
}

#[tokio::test]
async fn both_sides_modified_while_excluded_rejoin_as_conflict_copy() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;

    a.write("debug.log", b"log-v1")?;
    a.sync().await?;
    b.sync().await?;

    a.index.add_exclusion(VAULT, "*.log")?;
    a.write("debug.log", b"edit-from-A")?;
    b.write("debug.log", b"edit-from-B")?;
    b.sync().await?;
    let still_excluded = a.sync().await?;
    assert_eq!(still_excluded.conflicts, 0);
    assert_eq!(a.read("debug.log")?, b"edit-from-A");

    a.index.remove_exclusion(VAULT, "*.log")?;
    let conflicted = a.sync().await?;
    assert_eq!(conflicted.conflicts, 1);
    let copy = conflicted
        .conflict_copies
        .first()
        .ok_or("expected conflict copy")?;
    assert_eq!(a.read(&copy.to_rel_path())?, b"edit-from-A");
    assert_eq!(a.read("debug.log")?, b"edit-from-B");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. In-flight round must not clobber local_hash invalidated by mid-round filter changes

#[tokio::test]
async fn mid_round_filter_change_prevents_stale_local_hash_clobber() -> TestResult {
    // Part A: filter_preset toggled off while a round is in flight.
    {
        let faults = Arc::new(FaultStore::new(memory()));
        let store: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&faults);
        let a = Device::new("win-desktop", Arc::clone(&store))?;

        a.write("notes.txt", b"a")?;
        a.sync().await?;

        a.write("notes.txt", b"bbbb")?;
        let mtime = std::fs::metadata(a.path("notes.txt"))?.modified()?;
        let path = a.path("notes.txt");
        let index = Arc::clone(&a.index);
        let hook_ok = Arc::new(AtomicUsize::new(0));
        let hook_flag = Arc::clone(&hook_ok);
        faults.set(Fault::BeforeCommit(Box::new(move || {
            if index.set_filter_preset(VAULT, false).is_ok()
                && overwrite_preserving_mtime(&path, b"cccc", mtime)
            {
                hook_flag.store(1, Ordering::SeqCst);
            }
        })))?;

        let first = a.sync().await?;
        assert_eq!(first.outcome, SyncOutcome::Completed);
        assert_eq!(hook_ok.load(Ordering::SeqCst), 1, "hook must succeed");
        let entry = a
            .index
            .get_entry(VAULT, "", "notes.txt")?
            .ok_or("missing notes.txt after first round")?;
        assert!(
            entry.local_hash.is_none(),
            "in-flight round must clear Upsert local_hash when vault filter changed mid-round"
        );

        let second = a.sync().await?;
        assert_eq!(second.uploaded, 1);
        let b = Device::new("linux-laptop", Arc::clone(&store))?;
        b.sync().await?;
        assert_eq!(b.read("notes.txt")?, b"cccc");
    }

    // Part B: exclusion rule added while a round is in flight, same-size/mtime edit, then removed.
    {
        let faults = Arc::new(FaultStore::new(memory()));
        let store: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&faults);
        let a = Device::new("win-desktop", Arc::clone(&store))?;

        a.write("notes.txt", b"a")?;
        a.sync().await?;

        a.write("notes.txt", b"bbbb")?;
        let mtime = std::fs::metadata(a.path("notes.txt"))?.modified()?;
        let path = a.path("notes.txt");
        let index = Arc::clone(&a.index);
        let hook_ok = Arc::new(AtomicUsize::new(0));
        let hook_flag = Arc::clone(&hook_ok);
        faults.set(Fault::BeforeCommit(Box::new(move || {
            if index.add_exclusion(VAULT, "/notes.txt").is_ok()
                && overwrite_preserving_mtime(&path, b"cccc", mtime)
            {
                hook_flag.store(1, Ordering::SeqCst);
            }
        })))?;

        let first = a.sync().await?;
        assert_eq!(first.outcome, SyncOutcome::Completed);
        assert_eq!(hook_ok.load(Ordering::SeqCst), 1, "hook must succeed");
        let entry = a
            .index
            .get_entry(VAULT, "", "notes.txt")?
            .ok_or("missing notes.txt after rule add")?;
        assert!(
            entry.local_hash.is_none(),
            "in-flight round must not stamp stale local_hash after rule change"
        );

        a.index.remove_exclusion(VAULT, "/notes.txt")?;
        let second = a.sync().await?;
        assert_eq!(second.uploaded, 1);
        let b = Device::new("linux-laptop", Arc::clone(&store))?;
        b.sync().await?;
        assert_eq!(b.read("notes.txt")?, b"cccc");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. R5 excluded sibling reservation, ConflictCopyExcluded, safety brake consistency, R11 child

#[tokio::test]
async fn excluded_sibling_reserves_conflict_name_and_excluded_copy_holds_cleanly() -> TestResult {
    // 3a. Excluded remote sibling reserves the first conflict copy name (R5).
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.write("a.txt", b"v1")?;
    a.sync().await?;
    b.sync().await?;

    a.write("a.txt", b"from A")?;
    a.write("a (linux-laptop).txt", b"remote sibling")?;
    a.sync().await?;

    b.write("a.txt", b"from B")?;
    b.index.add_exclusion(VAULT, "/a (linux-laptop).txt")?;
    let report = b.sync().await?;
    assert_eq!(report.conflicts, 1);
    assert_eq!(
        report.conflict_copies,
        vec![EntryKey::new("", "a (linux-laptop 2).txt")]
    );
    assert_eq!(b.read("a (linux-laptop 2).txt")?, b"from B");
    assert_eq!(b.read("a.txt")?, b"from A");
    let (_, remote) = remote_manifest(store.as_ref())
        .await?
        .ok_or("manifest missing")?;
    assert!(manifest_has_key(&remote, "", "a (linux-laptop).txt"));
    Ok(())
}

#[tokio::test]
async fn excluded_conflict_copy_re_plans_safety_brake_and_holds_r11_descendants() -> TestResult {
    // 3b. Conflict copy matching an exclusion rule is held with ConflictCopyExcluded,
    //     re-planned so safety brake does not fire falsely, and advances last_etag.
    {
        let store = memory();
        let a = Device::new("win-desktop", Arc::clone(&store))?;
        let b = Device::new("linux-laptop", Arc::clone(&store))?;
        a.write("a.txt", b"v1")?;
        a.write("anchor.txt", b"keep")?;
        a.sync().await?;
        b.sync().await?;

        a.write("a.txt", b"from A")?;
        a.sync().await?;
        let (remote_etag, _) = remote_manifest(store.as_ref())
            .await?
            .ok_or("manifest missing")?;

        b.write("a.txt", b"from B")?;
        b.index.add_exclusion(VAULT, "* (linux-laptop)*")?;
        let tight = SyncOptions {
            safety_limits: SafetyThresholds {
                max_batch_create_count: 1,
                max_batch_upload_bytes: 1,
                max_batch_delete_count: 1,
            },
            ..options(&b.name)
        };
        let report = b.sync_with(&tight).await?;
        assert_eq!(
            report.outcome,
            SyncOutcome::Completed,
            "excluded conflict must be removed before safety brake evaluation"
        );
        assert_eq!(report.conflicts, 0);
        assert!(
            report
                .skipped
                .iter()
                .any(|entry| entry.key == EntryKey::new("", "a.txt")
                    && entry.reason == SkipReason::ConflictCopyExcluded),
            "expected ConflictCopyExcluded in {:?}",
            report.skipped
        );
        assert_eq!(
            round_outcome(&Ok(report.clone())),
            RoundOutcome::Completed {
                etag: Some(remote_etag.clone()),
                retry_soon: false,
            }
        );
        assert!(
            matches!(
                round_record(&Ok(report), 10, None),
                Some(RoundRecord::Completed {
                    blocked: Some(ref list),
                    ..
                }) if list.is_empty()
            ),
            "ConflictCopyExcluded must not open a Blocked issue"
        );
        assert_eq!(b.last_etag()?, Some(remote_etag.0));
        assert_eq!(b.read("a.txt")?, b"from B");
    }

    // 3c. R11 local file vs remote directory (+ child file): excluding the conflict copy also
    //     holds the remote descendant and downloads zero blobs.
    {
        let counting = Arc::new(CountingStore::new(memory(), Duration::ZERO));
        let store: Arc<dyn ObjectStore> = Arc::<CountingStore>::clone(&counting);
        let a = Device::new("win-desktop", Arc::clone(&store))?;
        let b = Device::new("linux-laptop", Arc::clone(&store))?;
        a.write("anchor.txt", b"keep")?;
        a.sync().await?;
        b.sync().await?;

        a.write("item/child.txt", b"remote child")?;
        a.sync().await?;

        b.write("item", b"local file")?;
        b.index.add_exclusion(VAULT, "* (linux-laptop)*")?;
        counting.reset()?;
        let report = b.sync().await?;
        assert_eq!(report.outcome, SyncOutcome::Completed);
        assert_eq!((report.conflicts, report.downloaded), (0, 0));
        assert_eq!(
            counting.counts()?.max_gets,
            0,
            "child blob under an excluded R11 conflict must not be downloaded"
        );
        let excluded_keys: Vec<_> = report
            .skipped
            .iter()
            .filter(|entry| entry.reason == SkipReason::ConflictCopyExcluded)
            .map(|entry| entry.key.to_rel_path())
            .collect();
        assert_eq!(excluded_keys, vec!["item", "item/child.txt"]);
        assert_eq!(b.read("item")?, b"local file");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 4. R6/R11 ancestor protection for excluded & deferred descendants without Undecidable livelock

#[tokio::test]
async fn excluded_descendants_protect_ancestors_both_ways_without_livelock() -> TestResult {
    // 4a. Remote deletes `docs/` while B excludes `docs/keep.txt`.
    {
        let store = memory();
        let a = Device::new("win-desktop", Arc::clone(&store))?;
        let b = Device::new("linux-laptop", Arc::clone(&store))?;
        a.write("anchor.txt", b"stay")?;
        a.write("docs/keep.txt", b"secret")?;
        a.write("docs/public.txt", b"pub")?;
        a.sync().await?;
        b.sync().await?;

        b.index.add_exclusion(VAULT, "docs/keep.txt")?;
        std::fs::remove_dir_all(a.path("docs"))?;
        a.sync().await?;
        let (remote_etag, _) = remote_manifest(store.as_ref())
            .await?
            .ok_or("manifest missing")?;

        let report = b.sync().await?;
        assert_eq!(report.outcome, SyncOutcome::Completed);
        assert!(
            !report
                .skipped
                .iter()
                .any(|entry| entry.reason == SkipReason::Undecidable),
            "ancestor hold must not report Undecidable: {:?}",
            report.skipped
        );
        assert_eq!(
            round_outcome(&Ok(report)),
            RoundOutcome::Completed {
                etag: Some(remote_etag.clone()),
                retry_soon: false,
            }
        );
        assert_eq!(b.last_etag()?, Some(remote_etag.0));
        assert!(!b.path("docs/public.txt").exists());
        assert!(b.path("docs").is_dir());
        assert_eq!(b.read("docs/keep.txt")?, b"secret");
    }

    // 4b. Local deletes `docs/` on A while A excludes `docs/keep.txt` (remote keeps `docs/`).
    {
        let store = memory();
        let a = Device::new("win-desktop", Arc::clone(&store))?;
        a.write("anchor.txt", b"stay")?;
        a.write("docs/keep.txt", b"secret")?;
        a.write("docs/public.txt", b"pub")?;
        a.sync().await?;

        a.index.add_exclusion(VAULT, "docs/keep.txt")?;
        std::fs::remove_dir_all(a.path("docs"))?;
        let report = a.sync().await?;
        assert_eq!(report.outcome, SyncOutcome::Completed);
        assert!(
            !report
                .skipped
                .iter()
                .any(|entry| entry.reason == SkipReason::Undecidable),
            "remote ancestor hold must not report Undecidable: {:?}",
            report.skipped
        );
        assert_eq!(
            round_outcome(&Ok(report.clone())),
            RoundOutcome::Completed {
                etag: report.final_etag.clone(),
                retry_soon: false,
            }
        );
        let (remote_etag, remote) = remote_manifest(store.as_ref())
            .await?
            .ok_or("manifest missing")?;
        assert_eq!(a.last_etag()?, Some(remote_etag.0));
        assert!(!manifest_has_key(&remote, "docs", "public.txt"));
        assert!(manifest_has_key(&remote, "", "docs"));
        assert!(manifest_has_key(&remote, "docs", "keep.txt"));
    }
    Ok(())
}

#[tokio::test]
async fn deferred_descendant_protects_ancestor_from_delete_and_file_replacement() -> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.write("anchor.txt", b"stay")?;
    a.write("docs/busy.txt", b"busy")?;
    a.write("docs/public.txt", b"pub")?;
    a.sync().await?;
    b.sync().await?;

    std::fs::remove_dir_all(a.path("docs"))?;
    a.sync().await?;

    let control = RoundControl {
        deferred: BTreeSet::from([EntryKey::new("docs", "busy.txt")]),
        ..RoundControl::default()
    };
    let del_report = b.sync_controlled(&control).await?;
    assert_eq!(del_report.outcome, SyncOutcome::Completed);
    assert!(
        !del_report
            .skipped
            .iter()
            .any(|entry| entry.reason == SkipReason::Undecidable),
        "deferred child ancestor delete hold must not report Undecidable"
    );
    assert!(!b.path("docs/public.txt").exists());
    assert!(b.path("docs").is_dir());
    assert_eq!(b.read("docs/busy.txt")?, b"busy");

    // Remote now replaces `docs` with a file while `docs/busy.txt` is still deferred on B.
    a.write("docs", b"file-replacing-dir")?;
    a.sync().await?;
    let replace_report = b.sync_controlled(&control).await?;
    assert_eq!(replace_report.outcome, SyncOutcome::Completed);
    assert!(b.path("docs").is_dir());
    assert_eq!(b.read("docs/busy.txt")?, b"busy");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 5. Remote Blocked unblocking, virtual ancestor filter, non-ASCII case safety, Unix 0o000 dir

#[test]
fn exclusions_clear_virtual_ancestor_and_windows_case_collisions() -> TestResult {
    let remote = vec![
        meari_core::model::NodeSnapshot {
            parent_dir: "node_modules".to_owned(),
            name: "bad:name.txt".to_owned(),
            is_dir: false,
            content_hash: None,
            size: 1,
            mtime_ns: 1,
        },
        meari_core::model::NodeSnapshot {
            parent_dir: "dup".to_owned(),
            name: "A.txt".to_owned(),
            is_dir: false,
            content_hash: None,
            size: 1,
            mtime_ns: 1,
        },
        meari_core::model::NodeSnapshot {
            parent_dir: "dup".to_owned(),
            name: "a.txt".to_owned(),
            is_dir: false,
            content_hash: None,
            size: 1,
            mtime_ns: 1,
        },
    ];
    let default_only = round::exclusions(ExclusionInput {
        vault_id: VAULT,
        local_excluded: &[],
        local: &[],
        base: &[],
        remote: &remote,
        filter: &DefaultPathFilter,
        rules: NameRules::Windows,
    });
    assert!(
        !default_only
            .skipped
            .iter()
            .any(|entry| entry.key == EntryKey::new("node_modules", "bad:name.txt")),
        "virtual ancestor node_modules must exclude bad:name.txt before InvalidName check"
    );
    assert_eq!(
        default_only
            .skipped
            .iter()
            .filter(|entry| entry.reason == SkipReason::CaseCollision)
            .count(),
        2
    );

    let rule = meari_core::builtin::ExclusionRule::parse("dup/a.txt")?;
    let filter = meari_core::builtin::VaultPathFilter::new(true, vec![rule]);
    let with_user_rule = round::exclusions(ExclusionInput {
        vault_id: VAULT,
        local_excluded: &[],
        local: &[],
        base: &[],
        remote: &remote,
        filter: &filter,
        rules: NameRules::Windows,
    });
    assert!(
        with_user_rule.skipped.is_empty(),
        "ASCII case-insensitive user rule clears both dup/A.txt and dup/a.txt: {:?}",
        with_user_rule.skipped
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_exclusions_clear_blocked_names_and_keep_non_ascii_sibling_safe() -> TestResult {
    use meari_core::model::ManifestEntry;
    use round_support::put_blob;

    let store = memory();
    let anchor_hash = put_blob(store.as_ref(), b"anchor").await?;
    let bad_hash = put_blob(store.as_ref(), b"bad").await?;
    let dup_a = put_blob(store.as_ref(), b"upper").await?;
    let dup_b = put_blob(store.as_ref(), b"lower").await?;
    let manifest = VaultManifest {
        updated_at_ms: 100,
        writer_device: "linux-box".to_owned(),
        entries: vec![
            ManifestEntry {
                parent_dir: String::new(),
                name: "anchor.txt".to_owned(),
                is_dir: false,
                blob_hash: Some(anchor_hash.clone()),
                size: 6,
                mtime_ns: 100,
            },
            ManifestEntry {
                parent_dir: String::new(),
                name: "bad:name.txt".to_owned(),
                is_dir: false,
                blob_hash: Some(bad_hash),
                size: 3,
                mtime_ns: 100,
            },
            ManifestEntry {
                parent_dir: String::new(),
                name: "dup".to_owned(),
                is_dir: true,
                blob_hash: None,
                size: 0,
                mtime_ns: 100,
            },
            ManifestEntry {
                parent_dir: "dup".to_owned(),
                name: "A.txt".to_owned(),
                is_dir: false,
                blob_hash: Some(dup_a),
                size: 5,
                mtime_ns: 100,
            },
            ManifestEntry {
                parent_dir: "dup".to_owned(),
                name: "a.txt".to_owned(),
                is_dir: false,
                blob_hash: Some(dup_b),
                size: 5,
                mtime_ns: 100,
            },
        ],
        trash: Vec::new(),
    };
    put_manifest(store.as_ref(), &manifest).await?;

    let win = Device::new("win-desktop", Arc::clone(&store))?;
    let blocked = win.sync().await?;
    assert!(
        blocked
            .skipped
            .iter()
            .any(|e| matches!(e.reason, SkipReason::InvalidName(_)))
    );
    assert!(
        blocked
            .skipped
            .iter()
            .any(|e| e.reason == SkipReason::CaseCollision)
    );

    win.index.add_exclusion(VAULT, "bad:name.txt")?;
    win.index.add_exclusion(VAULT, "dup/a.txt")?;
    let cleared = win.sync().await?;
    assert!(
        cleared.skipped.is_empty(),
        "expected blocked skips to clear after exclusions: {:?}",
        cleared.skipped
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_excluding_non_ascii_entry_never_overwrites_local_case_sibling() -> TestResult {
    use meari_core::model::ManifestEntry;
    use round_support::put_blob;

    // Non-ASCII case pair safety: local `É.txt` is excluded by `/É.txt`, remote has both
    // `É.txt` and `é.txt`; downloading `é.txt` must never clobber local `É.txt`.
    let store2 = memory();
    let anchor_hash2 = put_blob(store2.as_ref(), b"anchor").await?;
    let upper_hash = put_blob(store2.as_ref(), b"remote-upper").await?;
    let lower_hash = put_blob(store2.as_ref(), b"remote-lower").await?;
    put_manifest(
        store2.as_ref(),
        &VaultManifest {
            updated_at_ms: 200,
            writer_device: "linux-box".to_owned(),
            entries: vec![
                ManifestEntry {
                    parent_dir: String::new(),
                    name: "anchor.txt".to_owned(),
                    is_dir: false,
                    blob_hash: Some(anchor_hash2),
                    size: 6,
                    mtime_ns: 200,
                },
                ManifestEntry {
                    parent_dir: String::new(),
                    name: "\u{00C9}.txt".to_owned(),
                    is_dir: false,
                    blob_hash: Some(upper_hash),
                    size: 12,
                    mtime_ns: 200,
                },
                ManifestEntry {
                    parent_dir: String::new(),
                    name: "\u{00E9}.txt".to_owned(),
                    is_dir: false,
                    blob_hash: Some(lower_hash),
                    size: 12,
                    mtime_ns: 200,
                },
            ],
            trash: Vec::new(),
        },
    )
    .await?;

    let win2 = Device::new("win-desktop", Arc::clone(&store2))?;
    win2.write("\u{00C9}.txt", b"local-upper-must-survive")?;
    win2.index.add_exclusion(VAULT, "/\u{00C9}.txt")?;
    let _report = win2.sync().await?;
    assert_eq!(
        win2.read("\u{00C9}.txt")?,
        b"local-upper-must-survive",
        "downloading non-ASCII case sibling must never overwrite excluded local file"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unix_unreadable_directory_excluded_before_read_dir() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _restored =
                std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let store = memory();
    let dev = Device::new("linux-laptop", Arc::clone(&store))?;
    dev.write("keep.txt", b"ok")?;
    dev.write("locked_dir/secret.txt", b"hidden")?;
    let locked_path = dev.path("locked_dir");
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o000))?;
    let _restore = RestoreMode(locked_path.clone());

    // Skip cleanly when running as root (CAP_DAC_OVERRIDE ignores 0o000).
    if std::fs::read_dir(&locked_path).is_ok() {
        return Ok(());
    }

    let before = dev.sync().await?;
    assert!(
        before
            .skipped
            .iter()
            .any(|entry| entry.key == EntryKey::new("", "locked_dir")
                && entry.reason == SkipReason::Unreadable),
        "expected Unreadable before exclusion: {:?}",
        before.skipped
    );
    assert!(
        matches!(
            round_record(&Ok(before), 1, None),
            Some(RoundRecord::Completed { blocked: None, .. })
        ),
        "Unreadable skip must leave blocked_paths unmeasured"
    );

    dev.index.add_exclusion(VAULT, "/locked_dir")?;
    let after = dev.sync().await?;
    assert!(
        after.skipped.is_empty(),
        "excluded unreadable directory must not be opened or reported as Unreadable: {:?}",
        after.skipped
    );
    assert!(
        matches!(
            round_record(&Ok(after), 2, None),
            Some(RoundRecord::Completed {
                blocked: Some(ref list),
                ..
            }) if list.is_empty()
        ),
        "blocked_paths measurement must resume once unreadable dir is excluded"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 6. Default filter disabled (filter_preset = false) & disconnect_vault temporary cleanup

#[tokio::test]
async fn disabled_default_filter_syncs_builtin_paths_and_cleans_temporaries_on_disconnect()
-> TestResult {
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    a.index.set_filter_preset(VAULT, false)?;
    b.index.set_filter_preset(VAULT, false)?;

    a.write(".git/config", b"[core]")?;
    a.write("node_modules/pkg/index.js", b"module.exports = 1;")?;
    a.write("venv/pyvenv.cfg", b"home = /usr/bin")?;
    a.write("venv/bin.txt", b"tool")?;
    a.write(".meari-abc123.tmp", b"leftover generated temp")?;
    a.write(".meari-custom-file.tmp", b"non-generated engine temp")?;

    let uploaded = a.sync().await?;
    assert_eq!(uploaded.outcome, SyncOutcome::Completed);
    assert!(
        !a.path(".meari-abc123.tmp").exists(),
        "generated engine temporary file must still be cleaned up"
    );
    assert!(
        a.path(".meari-custom-file.tmp").exists(),
        "non-generated engine temporary file is ignored without deletion"
    );

    let (_, remote) = remote_manifest(store.as_ref())
        .await?
        .ok_or("remote manifest missing")?;
    assert!(manifest_has_key(&remote, ".git", "config"));
    assert!(manifest_has_key(&remote, "node_modules/pkg", "index.js"));
    assert!(manifest_has_key(&remote, "venv", "pyvenv.cfg"));
    assert!(manifest_has_key(&remote, "venv", "bin.txt"));
    assert!(!manifest_has_key(&remote, "", ".meari-abc123.tmp"));
    assert!(!manifest_has_key(&remote, "", ".meari-custom-file.tmp"));

    let downloaded = b.sync().await?;
    assert_eq!(downloaded.outcome, SyncOutcome::Completed);
    assert_eq!(b.read(".git/config")?, b"[core]");
    assert_eq!(b.read("node_modules/pkg/index.js")?, b"module.exports = 1;");
    assert_eq!(b.read("venv/pyvenv.cfg")?, b"home = /usr/bin");
    assert_eq!(b.read("venv/bin.txt")?, b"tool");

    // disconnect_vault must use the vault's filter_preset=false so temporaries under
    // `node_modules/` are cleaned up before removing the vault row.
    a.write(
        "node_modules/.meari-xyz789.tmp",
        b"temp inside node_modules",
    )?;
    let state_dir = tempfile::tempdir()?;
    let index: Arc<dyn meari_core::index::StateIndex> =
        Arc::<meari_index::sqlite::SqliteStateIndex>::clone(&a.index);
    disconnect_vault(
        index,
        Arc::new(DefaultPathFilter),
        state_dir.path(),
        VAULT,
        Duration::from_secs(1),
        &CancellationToken::new(),
    )
    .await?;
    assert!(
        !a.path("node_modules/.meari-xyz789.tmp").exists(),
        "disconnect_vault must clean generated temporaries inside node_modules when filter_preset=false"
    );
    assert_eq!(a.read("node_modules/pkg/index.js")?, b"module.exports = 1;");
    assert!(a.index.get_vault(VAULT)?.is_none());
    Ok(())
}
