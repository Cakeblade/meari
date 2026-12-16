//! Regression contract tests for post-M7 audit security/boundary fixes in `meari`:
//! - P1-3: `meari daemon` keeps its loopback HTTP port reserved across shutdown grace until
//!   `http.json` has been deleted, preventing local port-reuse hijacking.
//! - P1-4: On Unix, `http.json` is written with mode `0o600` and `discovery::discover` refuses
//!   group/world-writable (`mode & 0o022 != 0`) discovery files with `PermissionDenied`.
//! - P1-5: Both `meari setup` and `meari daemon` refuse a state directory placed inside any
//!   registered vault without writing settings, credentials, or daemon runtime files.
//!
//! Written by the lead before implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use meari::{EXIT_ERROR, EXIT_OK, Host, ShutdownSignal};
use meari_core::api::{DISCOVERY_FILE, HttpDiscovery, TOKEN_FILE};
use meari_core::index::{RemoteIdentity, StateIndex as _};
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::memory::InMemoryObjectStore;
use meari_storage::s3::S3Config;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use cli_support::{
    ACCESS_KEY, BUCKET, ENDPOINT, Input, SECRET, TestResult, VAULT, eventually, normalized,
    path_str, run_meari_input, state_args, sync_vars,
};

const WAIT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------------------------
// P1-3: Keep HTTP loopback port occupied across shutdown grace until http.json is deleted

struct HoldManifestStore {
    inner: Arc<InMemoryObjectStore>,
    armed: AtomicBool,
    manifest_entered: Arc<Notify>,
    release_manifest: Arc<Notify>,
}

#[async_trait]
impl ObjectStore for HoldManifestStore {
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
        if key.starts_with("vaults/") && self.armed.swap(false, Ordering::SeqCst) {
            self.manifest_entered.notify_one();
            self.release_manifest.notified().await;
        }
        self.inner
            .put_stream(key, body, content_len, condition)
            .await
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.inner.list(prefix).await
    }
}

struct DelayedDaemonHost {
    vars: HashMap<String, OsString>,
    store: Arc<dyn ObjectStore>,
    stop: CancellationToken,
}

impl Host for DelayedDaemonHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn open_store(&self, _config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        Ok(Arc::clone(&self.store))
    }

    fn shutdown_signal(&self) -> ShutdownSignal {
        let stop = self.stop.clone();
        Box::pin(async move { stop.cancelled().await })
    }
}

async fn wait_for_discovery(path: &Path) -> TestResult<HttpDiscovery> {
    let mut found = None;
    eventually("daemon publishes http.json", WAIT, async || {
        found = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HttpDiscovery>(&bytes).ok())
            .filter(|entry| entry.pid == std::process::id());
        Ok(found.is_some())
    })
    .await?;
    found.ok_or_else(|| "missing http.json".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_holds_http_port_until_discovery_file_is_removed() -> TestResult {
    let state = tempfile::tempdir()?;
    let vault = tempfile::tempdir()?;
    std::fs::write(vault.path().join("note.txt"), b"hello")?;
    let index = SqliteStateIndex::open(state.path().join("state.db"))?;
    index.register_vault(
        VAULT,
        &normalized(vault.path())?,
        &RemoteIdentity::new(ENDPOINT, BUCKET),
    )?;
    drop(index);

    let manifest_entered = Arc::new(Notify::new());
    let release_manifest = Arc::new(Notify::new());
    let store: Arc<dyn ObjectStore> = Arc::new(HoldManifestStore {
        inner: Arc::new(InMemoryObjectStore::new()),
        armed: AtomicBool::new(true),
        manifest_entered: Arc::clone(&manifest_entered),
        release_manifest: Arc::clone(&release_manifest),
    });
    let stop = CancellationToken::new();
    let host = DelayedDaemonHost {
        vars: sync_vars("pc-a"),
        store,
        stop: stop.clone(),
    };
    let state_arg = path_str(state.path())?.to_owned();
    let discovery_path = state.path().join(DISCOVERY_FILE);

    let daemon = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = meari::run(
            [
                "meari",
                "--state-dir",
                &state_arg,
                "daemon",
                "--http-port",
                "0",
            ],
            &host,
            &mut out,
            &mut err,
        )
        .await;
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    };

    let driver = async {
        let discovery = wait_for_discovery(&discovery_path).await?;
        tokio::time::timeout(WAIT, manifest_entered.notified())
            .await
            .map_err(|_| "manifest commit did not start in time")?;

        // Trigger shutdown while the manifest commit keeps the daemon in its shutdown grace.
        stop.cancel();
        for delay_ms in [150_u64, 250_u64] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if !discovery_path.exists() {
                release_manifest.notify_one();
                return Err("http.json vanished while manifest commit was still blocked".into());
            }
            match TcpListener::bind(("127.0.0.1", discovery.port)) {
                Err(error) if error.kind() == ErrorKind::AddrInUse => {}
                Err(error) => {
                    release_manifest.notify_one();
                    return Err(format!("unexpected bind error during grace: {error}").into());
                }
                Ok(_) => {
                    release_manifest.notify_one();
                    return Err(format!(
                        "port {} was released before http.json was deleted",
                        discovery.port
                    )
                    .into());
                }
            }
        }
        release_manifest.notify_one();
        Ok::<u16, Box<dyn std::error::Error>>(discovery.port)
    };

    let ((code, stdout, stderr), checked) = tokio::join!(daemon, driver);
    let port = checked.map_err(|error| format!("{error} (daemon: {code} {stdout} {stderr})"))?;
    assert_eq!(code, EXIT_OK, "daemon failed: {stdout} {stderr}");
    assert!(
        !discovery_path.exists(),
        "http.json must be deleted on clean exit"
    );
    TcpListener::bind(("127.0.0.1", port))
        .map_err(|error| format!("port {port} stayed occupied after exit: {error}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// P1-4: Unix private mode on http.json and writable-bit check on discovery

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_discovery_file_is_mode_0600_and_rejects_writable_permissions() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    use meari::discovery::discover;
    use meari_engine::lock::{LOCK_WAIT, lock_daemon};

    let store = Arc::new(InMemoryObjectStore::new());
    let device = cli_support::Device::new("pc-unix", &store)?;
    device.add().await?;
    let discovery_path = device.state_dir().join(DISCOVERY_FILE);

    let stop = CancellationToken::new();
    let daemon = device.run_until(&["daemon", "--http-port", "0"], stop.clone());
    let driver = async {
        let _ = wait_for_discovery(&discovery_path).await?;
        let mode = std::fs::metadata(&discovery_path)?.permissions().mode() & 0o777;
        stop.cancel();
        if mode & 0o077 != 0 {
            return Err(format!("expected http.json mode 0600, got {mode:04o}").into());
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (output, checked) = tokio::join!(daemon, driver);
    checked?;
    assert_eq!(output?.code, EXIT_OK);

    // Check discovery::discover permission rules against a held daemon lock.
    let dir = tempfile::tempdir()?;
    let _lock = lock_daemon(dir.path(), LOCK_WAIT)?;
    let path = dir.path().join(DISCOVERY_FILE);
    std::fs::write(&path, br#"{"port":45123,"pid":42,"started_at_ms":1}"#)?;

    for allowed_mode in [0o600_u32, 0o644_u32] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(allowed_mode))?;
        let found = discover(dir.path())?;
        assert!(
            found.is_some(),
            "mode {allowed_mode:04o} should remain readable"
        );
    }
    for rejected_mode in [0o664_u32, 0o666_u32] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(rejected_mode))?;
        let error = discover(dir.path())
            .err()
            .ok_or_else(|| format!("mode {rejected_mode:04o} must be rejected"))?;
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// P1-5: setup and daemon refuse a state directory located inside any registered vault

#[tokio::test]
async fn setup_and_daemon_refuse_state_dir_inside_registered_vault() -> TestResult {
    let vault = tempfile::tempdir()?;
    let nested_state = vault.path().join(".meari-state");
    std::fs::create_dir_all(&nested_state)?;

    let index = SqliteStateIndex::open(nested_state.join("state.db"))?;
    index.register_vault(
        VAULT,
        &normalized(vault.path())?,
        &RemoteIdentity::new(ENDPOINT, BUCKET),
    )?;
    drop(index);

    let store = Arc::new(InMemoryObjectStore::new());
    // 1. `meari setup --no-check` must refuse before writing credentials or config.toml.
    let setup_output = run_meari_input(
        &store,
        HashMap::new(),
        state_args(
            &nested_state,
            &[
                "setup",
                "--no-check",
                "--device-name",
                "pc-a",
                "--endpoint",
                ENDPOINT,
                "--bucket",
                BUCKET,
                "--access-key-id",
                ACCESS_KEY,
            ],
        ),
        Input {
            piped: format!("{SECRET}\n"),
            ..Input::default()
        },
    )
    .await?;
    assert_eq!(setup_output.code, EXIT_ERROR, "{setup_output:?}");
    assert!(
        setup_output.stderr.contains("outside vault"),
        "expected outside-vault error: {setup_output:?}"
    );
    assert!(
        !nested_state.join("credentials").exists(),
        "setup must not write credentials inside a vault"
    );
    assert!(
        !nested_state.join("config.toml").exists(),
        "setup must not write config.toml inside a vault"
    );

    // 2. `meari daemon` must refuse before creating api.token or http.json.
    let daemon_output = run_meari_input(
        &store,
        sync_vars("pc-a"),
        state_args(&nested_state, &["daemon", "--http-port", "0"]),
        Input::default(),
    )
    .await?;
    assert_eq!(daemon_output.code, EXIT_ERROR, "{daemon_output:?}");
    assert!(
        daemon_output.stderr.contains("outside vault"),
        "expected outside-vault error: {daemon_output:?}"
    );
    assert!(
        !nested_state.join(TOKEN_FILE).exists(),
        "daemon must not create api.token inside a vault"
    );
    assert!(
        !nested_state.join(DISCOVERY_FILE).exists(),
        "daemon must not create http.json inside a vault"
    );
    Ok(())
}
