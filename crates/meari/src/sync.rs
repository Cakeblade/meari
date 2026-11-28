use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::index::RemoteIdentity;
use meari_core::names::{NameRules, check_name};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::ObjectStore;
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::{EngineError, SyncEngine, SyncOptions, SyncReport};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;

use crate::{CommandResult, Host, config, paths, report, state};

pub(super) async fn once(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
    accept_token: Option<String>,
) -> CommandResult<SyncReport> {
    config::validate_vault_id(vault_id)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let (settings, device_name) = config::sync_settings(host)?;
    check_name(&device_name, NameRules::Windows).map_err(|problem| {
        format!(
            "invalid device name {device_name:?}: {}",
            report::name_problem(problem)
        )
    })?;
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    let (index, _lock) = prepare(state_dir, vault_id.to_owned(), remote.clone()).await?;
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    engine(index, store)
        .sync_once(
            vault_id,
            &SyncOptions {
                device_name,
                remote,
                safety_limits: SafetyThresholds::default(),
                accept_token,
            },
        )
        .await
        .map_err(|error| engine_error(&error))
}

async fn prepare(
    state_dir: PathBuf,
    vault_id: String,
    remote: RemoteIdentity,
) -> CommandResult<(SqliteStateIndex, File)> {
    tokio::task::spawn_blocking(move || {
        let missing = || format!("vault {vault_id} is not registered; run meari vault add");
        let index = state::open_existing(&state_dir)?.ok_or_else(missing)?;
        let vault = state::registered_vault(&index, &vault_id)?.ok_or_else(missing)?;
        state::check_remote(&vault.remote, &remote)?;
        let state_dir = paths::state_outside_vault(&state_dir, Path::new(&vault.local_path))?;
        let lock = state::lock_vault(&state_dir, &vault_id)?;
        Ok((index, lock))
    })
    .await
    .map_err(|error| format!("could not prepare sync: {error}"))?
}

fn engine(index: SqliteStateIndex, store: Arc<dyn ObjectStore>) -> SyncEngine {
    SyncEngine {
        store,
        codec: Arc::new(EnvelopeManifestCodec::default()),
        index: Arc::new(index),
        planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
        conflict_namer: Arc::new(DefaultConflictNamer),
        gc_planner: Arc::new(DefaultGcPlanner),
        hasher: Arc::new(Blake3Hasher::default()),
        path_filter: Arc::new(DefaultPathFilter),
    }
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
