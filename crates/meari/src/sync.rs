use std::path::{Path, PathBuf};
use std::sync::Arc;

use meari_core::builtin::{DefaultConflictNamer, DefaultPathFilter, DefaultSyncPlanner};
use meari_core::index::{RemoteIdentity, RoundRecord, StateIndex as _};
use meari_core::storage::ObjectStore;
use meari_engine::daemon::outcome::round_record;
use meari_engine::gc::Collector;
use meari_engine::hasher::Blake3Hasher;
use meari_engine::lock::{LOCK_WAIT, LockError, LockGuard, lock_vault};
use meari_engine::sync::{EngineError, SyncEngine, SyncOptions, SyncReport};
use meari_index::sqlite::SqliteStateIndex;

use crate::rules::vault::validate_cli_id;
use crate::settings::{self, RemoteSettings, SafetySettings};
use crate::{CommandResult, Host, gc, paths, state, timestamp};

pub(super) async fn once(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
    accept_token: Option<String>,
) -> CommandResult<SyncReport> {
    let state_dir = state::required_dir(host, state_dir)?;
    let config = settings::read_config(Some(&state_dir))
        .await?
        .unwrap_or_default();
    let safety_limits = SafetySettings::resolve(&config).to_thresholds();
    let settings = RemoteSettings::resolve(host, Some(&state_dir), config).await?;
    validate_cli_id(vault_id)?;
    let (settings, device_name) = settings.sync_settings()?;
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    let (index, lock) = prepare(state_dir, vault_id.to_owned(), remote.clone()).await?;
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let result = engine(Arc::clone(&index), store)
        .sync_once(
            vault_id,
            &SyncOptions {
                device_name,
                remote,
                safety_limits,
                accept_token,
            },
        )
        .await;
    if let Some(record) = round_record(&result, timestamp::now_ms(), None) {
        write_round(index, lock, vault_id.to_owned(), record).await?;
    }
    result.map_err(|error| engine_error(&error))
}

async fn prepare(
    state_dir: PathBuf,
    vault_id: String,
    remote: RemoteIdentity,
) -> CommandResult<(Arc<SqliteStateIndex>, LockGuard)> {
    tokio::task::spawn_blocking(move || {
        let missing = || format!("vault {vault_id} is not registered; run meari vault add");
        let index = state::open_existing(&state_dir)?.ok_or_else(missing)?;
        let vault = state::registered_vault(&index, &vault_id)?.ok_or_else(missing)?;
        state::check_remote(&vault.remote, &remote)?;
        let state_dir = paths::state_outside_vault(&state_dir, Path::new(&vault.local_path))?;
        let lock = lock_vault(&state_dir, &vault_id, LOCK_WAIT).map_err(|error| match error {
            LockError::Busy => format!("vault {vault_id} is locked by another meari process"),
            LockError::Io(error) => format!("could not lock vault {vault_id}: {error}"),
        })?;
        Ok((Arc::new(index), lock))
    })
    .await
    .map_err(|error| format!("could not prepare sync: {error}"))?
}

pub(super) fn engine(index: Arc<SqliteStateIndex>, store: Arc<dyn ObjectStore>) -> SyncEngine {
    let Collector {
        store,
        codec,
        gc_planner,
    } = gc::collector(store);
    SyncEngine {
        store,
        codec,
        index,
        planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
        conflict_namer: Arc::new(DefaultConflictNamer),
        gc_planner,
        hasher: Arc::new(Blake3Hasher::default()),
        path_filter: Arc::new(DefaultPathFilter),
    }
}

async fn write_round(
    index: Arc<SqliteStateIndex>,
    lock: LockGuard,
    vault_id: String,
    record: RoundRecord,
) -> CommandResult<()> {
    let result = tokio::task::spawn_blocking(move || {
        // Keep the lock through the write even if the command future is dropped.
        let result = index.record_round(&vault_id, &record);
        drop(lock);
        result
    })
    .await;
    let result = result.map_err(|error| record_error(&error))?;
    result.map_err(|error| record_error(&error))
}

fn record_error(error: &dyn std::fmt::Display) -> String {
    format!("the round finished but its result could not be recorded: {error}")
}

fn engine_error(error: &EngineError) -> String {
    if let EngineError::RemoteMismatch {
        registered,
        configured,
    } = error
    {
        return state::remote_mismatch(registered, configured);
    }
    error.to_string()
}
