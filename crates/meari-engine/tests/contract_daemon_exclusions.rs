//! Contract tests for M7-b-02 daemon runtime exclusion support
//! (`docs/modules/daemon/interface.md` §6 "`SyncRequests`", "`VaultFilterCache`", "`run_vault`",
//! "`run_daemon`"; `docs/plans/M7.md` "M7-b 설계 (v2)" b-02).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "each test binary uses part of the shared round setup"
)]
mod round_support;

#[expect(dead_code, reason = "the daemon tests share this setup")]
mod daemon_support;

use std::path::Path;
use std::sync::{Arc, Barrier};

use meari_core::builtin::DefaultPathFilter;
use meari_core::index::{
    IndexError, IndexMutation, IssueInbox as _, IssueResolution, RemoteIdentity, RoundRecord,
    SearchQuery, StateIndex, VaultRecord, VaultState,
};
use meari_core::model::{EntryRecord, TaggedHash};
use meari_core::policy::SafetyThresholds;
use meari_engine::daemon::runtime::VaultFilterCache;
use meari_engine::daemon::watch::event_changes;
use meari_index::sqlite::SqliteStateIndex;
use notify::event::{CreateKind, ModifyKind};
use notify::{Event, EventKind};

use daemon_support::{
    DaemonRun, FlakyIndex, LoopOptions, StoreProbe, VaultLoop, eventually, memory, names,
    quiet_polls, remote_files_in, secs,
};
use round_support::{Device, TestResult, VAULT, remote_identity, unlimited};

fn file_event(root: &Path, rel: &str) -> Event {
    let path = rel
        .split('/')
        .fold(root.to_path_buf(), |acc, part| acc.join(part));
    Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path)
}

fn create_event(root: &Path, rel: &str) -> Event {
    let path = rel
        .split('/')
        .fold(root.to_path_buf(), |acc, part| acc.join(part));
    Event::new(EventKind::Create(CreateKind::File)).add_path(path)
}

// ---------------------------------------------------------------------------------------------
// 1. Immediate replan while held via exclude_hold_issue + SyncRequests

#[tokio::test(start_paused = true)]
async fn exclude_hold_issue_and_sync_request_replan_immediately_while_held() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("anchor.txt", b"stay")?;
    let options = LoopOptions {
        limits: SafetyThresholds {
            max_batch_create_count: 2,
            ..unlimited()
        },
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let vault_loop = VaultLoop::start(device, remote, options)?;
    vault_loop.synced(&["anchor.txt"]).await?;

    vault_loop.device.write("build_out/f1.txt", b"1")?;
    vault_loop.device.write("build_out/f2.txt", b"2")?;
    vault_loop.device.write("build_out/f3.txt", b"3")?;
    vault_loop.events.emit(None)?;
    eventually("mass create hold opens", secs(10), async || {
        Ok(vault_loop.open_holds()?.len() == 1)
    })
    .await?;
    let issue = vault_loop
        .open_holds()?
        .pop()
        .ok_or("expected hold issue")?;
    assert!(
        issue.excludable,
        "single MassCreate hold must be excludable"
    );
    assert_eq!(issue.target_path, "build_out");

    // 1 second is far shorter than hold_replan_min (30 s).
    tokio::time::sleep(secs(1)).await;
    vault_loop.device.index.exclude_hold_issue(issue.issue_id)?;
    vault_loop.sync_requests.request(VAULT);

    eventually(
        "hold resolves immediately without waiting 30 s",
        secs(5),
        async || {
            Ok(vault_loop.open_holds()?.is_empty()
                && vault_loop.vault()?.state == VaultState::Synced)
        },
    )
    .await?;
    assert_eq!(
        vault_loop.issue(issue.issue_id)?.resolution,
        Some(IssueResolution::Completed)
    );
    assert_eq!(vault_loop.remote_files().await?, names(&["anchor.txt"]));
    vault_loop.stop().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. SyncRequest arriving during an in-flight round runs a second round immediately

#[tokio::test(start_paused = true)]
async fn sync_request_during_running_round_triggers_immediate_second_round() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    device.write("later.log", b"log")?;
    device.index.add_exclusion(VAULT, "*.log")?;
    let options = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let vault_loop = VaultLoop::start(device, remote, options)?;
    vault_loop.synced(&["a.txt"]).await?;

    let probe = Arc::clone(&vault_loop.probe);
    probe.set_commit_gate(true);
    vault_loop.edit("b.txt", b"b")?;
    probe.commit_waiting().await;

    // Rule removed and sync requested while round 1 is committing.
    vault_loop.device.index.remove_exclusion(VAULT, "*.log")?;
    vault_loop.sync_requests.request(VAULT);
    probe.set_commit_gate(false);

    eventually(
        "second round picks up newly unexcluded file immediately",
        secs(5),
        async || Ok(vault_loop.remote_files().await? == names(&["a.txt", "b.txt", "later.log"])),
    )
    .await?;
    vault_loop.stop().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. Other vault requests ignored, Lagged recovery, and preservation during record retry

#[tokio::test(start_paused = true)]
async fn sync_requests_ignore_other_vaults_and_recover_from_lag() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    device.write("later.log", b"log")?;
    device.index.add_exclusion(VAULT, "*.log")?;
    let options = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let vault_loop = VaultLoop::start(device, remote, options)?;
    vault_loop.synced(&["a.txt"]).await?;

    vault_loop.device.index.remove_exclusion(VAULT, "*.log")?;
    let gets = vault_loop.probe.manifest_gets();
    vault_loop.sync_requests.request("other-vault");
    tokio::time::sleep(secs(10)).await;
    assert_eq!(
        vault_loop.probe.manifest_gets(),
        gets,
        "another vault's sync request must be ignored"
    );
    assert_eq!(vault_loop.remote_files().await?, names(&["a.txt"]));

    // Overflow the broadcast channel (capacity 64) so this loop observes RecvError::Lagged.
    for _ in 0..100 {
        vault_loop.sync_requests.request("other-vault");
    }
    eventually("lagged receiver triggers a replan", secs(5), async || {
        Ok(vault_loop.remote_files().await? == names(&["a.txt", "later.log"]))
    })
    .await?;
    vault_loop.stop().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn sync_request_arriving_during_record_retry_runs_once_record_succeeds() -> TestResult {
    let remote = memory();
    let device = Device::new("pc-a", Arc::clone(&remote))?;
    device.write("a.txt", b"a")?;
    device.write("later.log", b"log")?;
    device.index.add_exclusion(VAULT, "*.log")?;
    let flaky = Arc::new(FlakyIndex::new(Arc::clone(&device.index)));
    let options = LoopOptions {
        config: quiet_polls(),
        index: Some(Arc::<FlakyIndex>::clone(&flaky)),
        ..LoopOptions::default()
    };
    let vault_loop = VaultLoop::start(device, remote, options)?;
    vault_loop.synced(&["a.txt"]).await?;

    // Fail record_round once so the loop enters wait_for_retry while holding the vault lock.
    flaky.fail_records(1)?;
    vault_loop.edit("b.txt", b"b")?;
    eventually("b.txt commits before record retry", secs(10), async || {
        Ok(vault_loop.remote_files().await? == names(&["a.txt", "b.txt"]))
    })
    .await?;

    // Send exclusion removal + sync_request while the loop is waiting to retry record_round.
    vault_loop.device.index.remove_exclusion(VAULT, "*.log")?;
    vault_loop.sync_requests.request(VAULT);

    eventually(
        "preserved sync request runs after record retry succeeds",
        secs(15),
        async || Ok(vault_loop.remote_files().await? == names(&["a.txt", "b.txt", "later.log"])),
    )
    .await?;
    vault_loop.stop().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 4. VaultFilterCache dynamic updates, fallback on failure, race safety, and supervisor cleanup

struct FailingVaultFilterIndex;

impl StateIndex for FailingVaultFilterIndex {
    fn get_entry(&self, _: &str, _: &str, _: &str) -> Result<Option<EntryRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn list_dir(&self, _: &str, _: &str) -> Result<Vec<EntryRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn search_by_name(&self, _: &str, _: &SearchQuery) -> Result<Vec<EntryRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn contains_hash(&self, _: &TaggedHash) -> Result<bool, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn apply_batch(&self, _: &str, _: &[IndexMutation], _: Option<&str>) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn register_vault_with_filter(
        &self,
        _: &str,
        _: &str,
        _: &RemoteIdentity,
        _: bool,
    ) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn get_vault(&self, _: &str) -> Result<Option<VaultRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn remove_vault(&self, _: &str) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn list_exclusions(&self, _: &str) -> Result<Vec<String>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn add_exclusion(&self, _: &str, _: &str) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn remove_exclusion(&self, _: &str, _: &str) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn set_filter_preset(&self, _: &str, _: bool) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn list_entries(&self, _: &str) -> Result<Vec<EntryRecord>, IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn record_round(&self, _: &str, _: &RoundRecord) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
    fn set_watch_error(&self, _: &str, _: Option<&str>) -> Result<(), IndexError> {
        Err(IndexError::Backend("unavailable".to_owned()))
    }
}

struct BarrierIndex {
    inner: Arc<SqliteStateIndex>,
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}

impl StateIndex for BarrierIndex {
    fn get_entry(&self, v: &str, p: &str, n: &str) -> Result<Option<EntryRecord>, IndexError> {
        self.inner.get_entry(v, p, n)
    }
    fn list_dir(&self, v: &str, p: &str) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.list_dir(v, p)
    }
    fn search_by_name(&self, v: &str, q: &SearchQuery) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.search_by_name(v, q)
    }
    fn contains_hash(&self, h: &TaggedHash) -> Result<bool, IndexError> {
        self.inner.contains_hash(h)
    }
    fn apply_batch(&self, v: &str, m: &[IndexMutation], e: Option<&str>) -> Result<(), IndexError> {
        self.inner.apply_batch(v, m, e)
    }
    fn register_vault_with_filter(
        &self,
        v: &str,
        p: &str,
        r: &RemoteIdentity,
        f: bool,
    ) -> Result<(), IndexError> {
        self.inner.register_vault_with_filter(v, p, r, f)
    }
    fn get_vault(&self, v: &str) -> Result<Option<VaultRecord>, IndexError> {
        self.inner.get_vault(v)
    }
    fn vault_filter(&self, v: &str) -> Result<Option<(VaultRecord, Vec<String>)>, IndexError> {
        let result = self.inner.vault_filter(v);
        self.entered.wait();
        self.release.wait();
        result
    }
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError> {
        self.inner.list_vaults()
    }
    fn remove_vault(&self, v: &str) -> Result<(), IndexError> {
        self.inner.remove_vault(v)
    }
    fn list_exclusions(&self, v: &str) -> Result<Vec<String>, IndexError> {
        self.inner.list_exclusions(v)
    }
    fn add_exclusion(&self, v: &str, p: &str) -> Result<(), IndexError> {
        self.inner.add_exclusion(v, p)
    }
    fn remove_exclusion(&self, v: &str, p: &str) -> Result<(), IndexError> {
        self.inner.remove_exclusion(v, p)
    }
    fn set_filter_preset(&self, v: &str, e: bool) -> Result<(), IndexError> {
        self.inner.set_filter_preset(v, e)
    }
    fn list_entries(&self, v: &str) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.list_entries(v)
    }
    fn record_round(&self, v: &str, r: &RoundRecord) -> Result<(), IndexError> {
        self.inner.record_round(v, r)
    }
    fn set_watch_error(&self, v: &str, e: Option<&str>) -> Result<(), IndexError> {
        self.inner.set_watch_error(v, e)
    }
}

#[test]
fn vault_filter_cache_tracks_rules_falls_back_on_error_and_serializes_remove() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let local_path = root.to_str().ok_or("non-UTF-8 path")?;
    let index = Arc::new(SqliteStateIndex::open_in_memory()?);
    let cache = VaultFilterCache::new(Arc::new(DefaultPathFilter));

    // Unloaded vault falls back to Allow so no event is dropped before refresh.
    assert!(
        !event_changes(
            VAULT,
            root,
            &cache,
            &Ok(file_event(root, "node_modules/a.js"))
        )
        .is_empty(),
        "unloaded vault must allow events"
    );

    // filter_preset = false allows .git and node_modules.
    index.register_vault_with_filter(VAULT, local_path, &remote_identity(), false)?;
    cache.refresh_from_index(index.as_ref(), VAULT)?;
    assert!(
        !event_changes(VAULT, root, &cache, &Ok(file_event(root, ".git/config"))).is_empty(),
        "filter_preset=false must allow .git"
    );
    assert!(
        !event_changes(
            VAULT,
            root,
            &cache,
            &Ok(file_event(root, "node_modules/pkg/index.js"))
        )
        .is_empty(),
        "filter_preset=false must allow node_modules"
    );

    // Adding `*.log` drops app.log while keeping app.txt.
    index.add_exclusion(VAULT, "*.log")?;
    cache.refresh_from_index(index.as_ref(), VAULT)?;
    assert!(
        event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.log"))).is_empty(),
        "*.log must filter app.log"
    );
    assert!(
        !event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.txt"))).is_empty(),
        "app.txt must pass"
    );

    // Refresh failure removes stale cache entry and falls back to Allow.
    assert!(
        cache
            .refresh_from_index(&FailingVaultFilterIndex, VAULT)
            .is_err()
    );
    assert!(
        !event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.log"))).is_empty(),
        "refresh error must fall back to Allow"
    );

    // Reload, then verify concurrent refresh + remove serializes so remove is never resurrected.
    cache.refresh_from_index(index.as_ref(), VAULT)?;
    assert_eq!(
        event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.log"))),
        Vec::new()
    );

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let barrier_index = Arc::new(BarrierIndex {
        inner: Arc::clone(&index),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let cache_refresh = cache.clone();
    let refresh_thread =
        std::thread::spawn(move || cache_refresh.refresh_from_index(barrier_index.as_ref(), VAULT));
    entered.wait();
    let cache_remove = cache.clone();
    let remove_thread = std::thread::spawn(move || cache_remove.remove(VAULT));
    release.wait();
    refresh_thread
        .join()
        .map_err(|_| "refresh thread panicked")??;
    remove_thread.join().map_err(|_| "remove thread panicked")?;
    assert!(
        !event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.log"))).is_empty(),
        "serialized remove after in-flight refresh must clear cache entry"
    );

    // Re-registering the same vault_id with clean rules leaves no stale exclusion behind.
    index.remove_vault(VAULT)?;
    index.register_vault_with_filter(VAULT, local_path, &remote_identity(), false)?;
    cache.refresh_from_index(index.as_ref(), VAULT)?;
    assert!(
        !event_changes(VAULT, root, &cache, &Ok(create_event(root, "app.log"))).is_empty(),
        "re-registered vault must not retain old exclusion rules"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn supervisor_populates_and_clears_filter_cache_on_disconnect_and_external_remove()
-> TestResult {
    let state = tempfile::tempdir()?;
    let v1_dir = tempfile::tempdir()?;
    let v2_dir = tempfile::tempdir()?;
    std::fs::write(v1_dir.path().join("a.txt"), b"a")?;
    std::fs::write(v2_dir.path().join("b.txt"), b"b")?;

    let index = Arc::new(SqliteStateIndex::open_in_memory()?);
    let v1_path = v1_dir.path().to_str().ok_or("non-UTF-8 v1")?;
    let v2_path = v2_dir.path().to_str().ok_or("non-UTF-8 v2")?;
    index.register_vault("v1", v1_path, &remote_identity())?;
    index.register_vault("v2", v2_path, &remote_identity())?;
    index.add_exclusion("v1", "*.log")?;
    index.add_exclusion("v2", "*.log")?;

    let remote = memory();
    let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
    let options = LoopOptions {
        config: quiet_polls(),
        ..LoopOptions::default()
    };
    let daemon = DaemonRun::start(state.path(), &index, &probe, options);
    eventually("both vaults sync on startup", secs(10), async || {
        Ok(
            remote_files_in(remote.as_ref(), "v1").await? == names(&["a.txt"])
                && remote_files_in(remote.as_ref(), "v2").await? == names(&["b.txt"]),
        )
    })
    .await?;

    let cache = daemon.context.filter_cache.clone();
    assert!(
        event_changes(
            "v1",
            v1_dir.path(),
            &cache,
            &Ok(create_event(v1_dir.path(), "x.log"))
        )
        .is_empty(),
        "supervisor must load v1 filter cache"
    );
    assert!(
        event_changes(
            "v2",
            v2_dir.path(),
            &cache,
            &Ok(create_event(v2_dir.path(), "y.log"))
        )
        .is_empty(),
        "supervisor must load v2 filter cache"
    );

    // 1. Supervised disconnect via VaultRemovals clears v1 from filter_cache.
    daemon.context.removals.remove("v1").await?;
    assert!(
        !event_changes(
            "v1",
            v1_dir.path(),
            &cache,
            &Ok(create_event(v1_dir.path(), "x.log"))
        )
        .is_empty(),
        "supervised disconnect must remove v1 from filter_cache"
    );

    // 2. External removal causing VaultExit::Removed also clears v2 from filter_cache.
    index.remove_vault("v2")?;
    daemon.context.sync_requests.request("v2");
    eventually(
        "VaultExit::Removed clears v2 from filter_cache",
        secs(10),
        async || {
            Ok(!event_changes(
                "v2",
                v2_dir.path(),
                &cache,
                &Ok(create_event(v2_dir.path(), "y.log")),
            )
            .is_empty())
        },
    )
    .await?;

    let (result, _) = daemon.stop().await?;
    result?;
    Ok(())
}
