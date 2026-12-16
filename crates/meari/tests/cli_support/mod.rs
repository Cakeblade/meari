//! Shared setup for the `meari` command-line contract tests: a fake host that supplies the
//! environment and a shared in-memory store, so two "devices" are two state folders and two
//! vault folders, and helpers that run `meari::run` in-process.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meari::web::SettingsHost;
use meari::{
    BrowserOpening, EXIT_ERROR, EXIT_OK, Host, RegistryValue, ShutdownSignal, UserRegistry,
};
use meari_core::model::{join_rel_path, manifest_object_key};
use meari_core::storage::{ManifestCodec as _, ObjectStore, StorageError};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use meari_storage::s3::S3Config;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub const VAULT: &str = "papers";
pub const ENDPOINT: &str = "https://account.r2.example.com";
pub const BUCKET: &str = "meari-test";
pub const ACCESS_KEY: &str = "access-key-id";
pub const SECRET: &str = "secret-value-that-must-never-be-printed";

/// The non-secret parts of an `S3Config` the command line passed to `Host::open_store`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedStore {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_matches: bool,
    pub allow_http: bool,
}

/// What the user types for `meari setup` (M6-c-02): whether standard input is a terminal, the
/// answers to line and hidden prompts in order (`None` is end of input), and the piped input.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub terminal: bool,
    /// Answers to `prompt_line`, as typed with their line ending (`"pc-a\n"`, `"\n"` for Enter).
    pub lines: Vec<Option<String>>,
    /// Answers to `prompt_secret`, without a line ending, as `rpassword` returns them.
    pub secrets: Vec<Option<String>>,
    /// Everything piped to standard input when it is not a terminal.
    pub piped: String,
    /// The registry `meari install` sees (M6-d); `None` is a host without one.
    pub registry: Option<Arc<FakeRegistry>>,
    /// What `Host::current_exe` returns (M6-d); `None` is `Unsupported`.
    pub exe: Option<PathBuf>,
}

/// An in-memory `HKCU`: key paths and value names compare without regard to case, as in
/// Windows, and deleting a key deletes the keys under it (`key\…`) but not its siblings.
#[derive(Debug, Default)]
pub struct FakeRegistry {
    /// `(lower-case key, lower-case name)` -> value.
    values: Mutex<BTreeMap<(String, String), RegistryValue>>,
    /// Lower-case paths of keys that exist (with their parents).
    keys: Mutex<BTreeSet<String>>,
}

impl FakeRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Every value as `(key, name, value)`, keys and names lower-cased.
    pub fn dump(&self) -> Vec<(String, String, RegistryValue)> {
        self.values
            .lock()
            .map(|values| {
                values
                    .iter()
                    .map(|((key, name), value)| (key.clone(), name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn key_exists(&self, key: &str) -> bool {
        self.keys
            .lock()
            .is_ok_and(|keys| keys.contains(&key.to_lowercase()))
    }

    fn poisoned() -> std::io::Error {
        std::io::Error::other("poisoned")
    }
}

impl UserRegistry for FakeRegistry {
    fn get(&self, key: &str, name: &str) -> std::io::Result<Option<RegistryValue>> {
        let values = self.values.lock().map_err(|_| Self::poisoned())?;
        Ok(values
            .get(&(key.to_lowercase(), name.to_lowercase()))
            .cloned())
    }

    fn set(&self, key: &str, name: &str, value: &RegistryValue) -> std::io::Result<()> {
        if key.is_empty() {
            return Err(std::io::Error::other("empty key path"));
        }
        let key = key.to_lowercase();
        let mut keys = self.keys.lock().map_err(|_| Self::poisoned())?;
        let mut path = String::new();
        for part in key.split('\\') {
            if !path.is_empty() {
                path.push('\\');
            }
            path.push_str(part);
            keys.insert(path.clone());
        }
        self.values
            .lock()
            .map_err(|_| Self::poisoned())?
            .insert((key, name.to_lowercase()), value.clone());
        Ok(())
    }

    fn delete_value(&self, key: &str, name: &str) -> std::io::Result<()> {
        self.values
            .lock()
            .map_err(|_| Self::poisoned())?
            .remove(&(key.to_lowercase(), name.to_lowercase()));
        Ok(())
    }

    fn delete_key(&self, key: &str) -> std::io::Result<()> {
        if key.is_empty() {
            return Err(std::io::Error::other("refusing to delete HKCU itself"));
        }
        let key = key.to_lowercase();
        let below = format!("{key}\\");
        let inside = |path: &str| path == key || path.starts_with(&below);
        self.keys
            .lock()
            .map_err(|_| Self::poisoned())?
            .retain(|path| !inside(path));
        self.values
            .lock()
            .map_err(|_| Self::poisoned())?
            .retain(|(path, _), _| !inside(path));
        Ok(())
    }
}

impl Input {
    /// Standard input is a pipe holding `text`.
    pub fn piped(text: &str) -> Self {
        Self {
            piped: text.to_owned(),
            ..Self::default()
        }
    }

    /// A terminal where the user types these lines, then these hidden answers.
    pub fn terminal(lines: &[Option<&str>], secrets: &[Option<&str>]) -> Self {
        Self {
            terminal: true,
            lines: lines.iter().map(|line| line.map(str::to_owned)).collect(),
            secrets: secrets.iter().map(|line| line.map(str::to_owned)).collect(),
            ..Self::default()
        }
    }
}

/// An endpoint whose store cannot be opened (the connection check of `meari setup` fails).
pub const UNREACHABLE_ENDPOINT: &str = "https://unreachable.example.com";

struct FakeSettingsHost {
    vars: HashMap<String, OsString>,
    store: Arc<InMemoryObjectStore>,
    serve: Option<Arc<dyn ObjectStore>>,
}

impl SettingsHost for FakeSettingsHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        if config.endpoint == UNREACHABLE_ENDPOINT {
            return Err(StorageError::TransientNetwork(
                "the test endpoint is unreachable".to_owned(),
            ));
        }
        if let Some(serve) = &self.serve {
            return Ok(Arc::clone(serve));
        }
        Ok(Arc::<InMemoryObjectStore>::clone(&self.store))
    }
}

pub struct FakeHost {
    pub vars: HashMap<String, OsString>,
    pub store: Arc<InMemoryObjectStore>,
    /// The store commands get instead of `store` when set (a wrapper over it).
    pub serve: Option<Arc<dyn ObjectStore>>,
    pub opened: Mutex<Vec<OpenedStore>>,
    /// Cancelling it is the stop signal; `None` never signals.
    pub stop: Option<CancellationToken>,
    /// Every address `meari dashboard` asked the browser to open.
    pub browsed: Mutex<Vec<String>>,
    pub terminal: bool,
    pub lines: Mutex<VecDeque<Option<String>>>,
    pub secrets: Mutex<VecDeque<Option<String>>>,
    pub piped: Mutex<VecDeque<String>>,
    /// Every prompt shown, as `line: <text>` or `secret: <text>`, in order.
    pub prompts: Mutex<Vec<String>>,
    pub registry: Option<Arc<FakeRegistry>>,
    pub exe: Option<PathBuf>,
}

impl FakeHost {
    fn prompted(&self, kind: &str, prompt: &str) -> std::io::Result<()> {
        self.prompts
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?
            .push(format!("{kind}: {prompt}"));
        Ok(())
    }

    fn next(queue: &Mutex<VecDeque<Option<String>>>) -> std::io::Result<Option<String>> {
        Ok(queue
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?
            .pop_front()
            .flatten())
    }
}

impl Host for FakeHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn shutdown_signal(&self) -> ShutdownSignal {
        match &self.stop {
            Some(stop) => Box::pin(stop.clone().cancelled_owned()),
            None => Box::pin(std::future::pending()),
        }
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        if config.endpoint == UNREACHABLE_ENDPOINT {
            return Err(StorageError::TransientNetwork(
                "the test endpoint is unreachable".to_owned(),
            ));
        }
        let secret_matches = config.secret_access_key.expose() == SECRET;
        let opened = OpenedStore {
            endpoint: config.endpoint,
            region: config.region,
            bucket: config.bucket,
            access_key_id: config.access_key_id,
            secret_matches,
            allow_http: config.allow_http,
        };
        self.opened
            .lock()
            .map_err(|_| StorageError::Other("poisoned".to_owned()))?
            .push(opened);
        if let Some(serve) = &self.serve {
            return Ok(Arc::clone(serve));
        }
        Ok(Arc::<InMemoryObjectStore>::clone(&self.store))
    }

    fn stdin_is_terminal(&self) -> bool {
        self.terminal
    }

    fn user_registry(&self) -> Option<&dyn UserRegistry> {
        self.registry
            .as_deref()
            .map(|registry| registry as &dyn UserRegistry)
    }

    fn settings_host(&self) -> Arc<dyn SettingsHost> {
        Arc::new(FakeSettingsHost {
            vars: self.vars.clone(),
            store: Arc::clone(&self.store),
            serve: self.serve.clone(),
        })
    }

    fn current_exe(&self) -> std::io::Result<PathBuf> {
        self.exe
            .clone()
            .ok_or_else(|| std::io::ErrorKind::Unsupported.into())
    }

    fn prompt_line(&self, prompt: &str) -> std::io::Result<Option<String>> {
        self.prompted("line", prompt)?;
        Self::next(&self.lines)
    }

    fn prompt_secret(&self, prompt: &str) -> std::io::Result<Option<String>> {
        self.prompted("secret", prompt)?;
        Self::next(&self.secrets)
    }

    /// The next line of the piped input with its line ending, `None` at its end.
    fn read_stdin_line(&self) -> std::io::Result<Option<String>> {
        let mut piped = self
            .piped
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?;
        Ok(piped.pop_front())
    }

    /// Records the address; fails instead when the variable `FAKE_BROWSER` is `fail`.
    fn open_browser(&self, url: String) -> BrowserOpening {
        if self
            .vars
            .get("FAKE_BROWSER")
            .is_some_and(|value| value == "fail")
        {
            return Box::pin(async { Err(std::io::Error::other("no browser in this test")) });
        }
        let recorded = self
            .browsed
            .lock()
            .map(|mut browsed| browsed.push(url))
            .map_err(|_| std::io::Error::other("poisoned"));
        Box::pin(async move { recorded })
    }
}

#[derive(Debug)]
pub struct Output {
    pub code: u8,
    pub stdout: String,
    pub stderr: String,
    pub opened: Vec<OpenedStore>,
    /// Every address the command asked the browser to open.
    pub browsed: Vec<String>,
    /// Every prompt `meari setup` showed (`line: …` or `secret: …`), in order.
    pub prompts: Vec<String>,
}

impl Output {
    pub fn all_text(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

pub fn sync_vars(device: &str) -> HashMap<String, OsString> {
    [
        ("MEARI_S3_ENDPOINT", ENDPOINT),
        ("MEARI_S3_BUCKET", BUCKET),
        ("MEARI_S3_ACCESS_KEY_ID", ACCESS_KEY),
        ("MEARI_S3_SECRET_ACCESS_KEY", SECRET),
        ("MEARI_DEVICE_NAME", device),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), OsString::from(value)))
    .collect()
}

pub fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// `meari --state-dir <state> <args>`.
pub fn state_args(state: &Path, rest: &[&str]) -> Vec<OsString> {
    let mut command_line = vec![
        OsString::from("meari"),
        OsString::from("--state-dir"),
        state.as_os_str().to_owned(),
    ];
    command_line.extend(rest.iter().map(OsString::from));
    command_line
}

pub async fn run_meari(
    store: &Arc<InMemoryObjectStore>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
) -> TestResult<Output> {
    run_meari_until(store, vars, argv, None).await
}

/// `run_meari` whose stop signal fires when `stop` is cancelled.
pub async fn run_meari_until(
    store: &Arc<InMemoryObjectStore>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
    stop: Option<CancellationToken>,
) -> TestResult<Output> {
    run_host(store, None, vars, argv, stop, Input::default()).await
}

/// `run_meari` with this standard input.
pub async fn run_meari_input(
    store: &Arc<InMemoryObjectStore>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
    input: Input,
) -> TestResult<Output> {
    run_host(store, None, vars, argv, None, input).await
}

/// `run_meari_until`, but commands get `serve` (a wrapper over `store`) as their store.
pub async fn run_meari_serving(
    store: &Arc<InMemoryObjectStore>,
    serve: Arc<dyn ObjectStore>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
    stop: Option<CancellationToken>,
) -> TestResult<Output> {
    run_host(store, Some(serve), vars, argv, stop, Input::default()).await
}

async fn run_host(
    store: &Arc<InMemoryObjectStore>,
    serve: Option<Arc<dyn ObjectStore>>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
    stop: Option<CancellationToken>,
    input: Input,
) -> TestResult<Output> {
    // Piped input splits after each `\n`, keeping the line endings as `read_line` does.
    let piped = input
        .piped
        .split_inclusive('\n')
        .map(str::to_owned)
        .collect();
    let host = FakeHost {
        vars,
        store: Arc::clone(store),
        serve,
        opened: Mutex::new(Vec::new()),
        stop,
        browsed: Mutex::new(Vec::new()),
        terminal: input.terminal,
        lines: Mutex::new(input.lines.into()),
        secrets: Mutex::new(input.secrets.into()),
        piped: Mutex::new(piped),
        prompts: Mutex::new(Vec::new()),
        registry: input.registry,
        exe: input.exe,
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = meari::run(argv, &host, &mut stdout, &mut stderr).await;
    let opened = host.opened.into_inner().map_err(|_| "poisoned")?;
    let browsed = host.browsed.into_inner().map_err(|_| "poisoned")?;
    let prompts = host.prompts.into_inner().map_err(|_| "poisoned")?;
    Ok(Output {
        code,
        stdout: String::from_utf8(stdout)?,
        stderr: String::from_utf8(stderr)?,
        opened,
        browsed,
        prompts,
    })
}

/// Checks `check` every 100 ms until it holds, for at most `limit` of real time.
pub async fn eventually(
    what: &str,
    limit: Duration,
    mut check: impl AsyncFnMut() -> TestResult<bool>,
) -> TestResult {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if check().await? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{what}: not within {limit:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Relative paths of the files in `vault_id`'s remote manifest (empty when there is none).
pub async fn remote_files(
    store: &InMemoryObjectStore,
    vault_id: &str,
) -> TestResult<BTreeSet<String>> {
    let (_, mut stream) = match store.get_stream(&manifest_object_key(vault_id)).await {
        Ok(object) => object,
        Err(StorageError::NotFound) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let manifest = EnvelopeManifestCodec::default().decode(&bytes)?;
    Ok(manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| join_rel_path(&entry.parent_dir, &entry.name))
        .collect())
}

pub fn path_str(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 path".into())
}

/// The form `vault add` stores: canonical, without the Windows extended-length prefix.
pub fn normalized(path: &Path) -> TestResult<String> {
    let canonical = std::fs::canonicalize(path)?;
    let text = path_str(&canonical)?;
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    })
}

pub fn entry_count(dir: &Path) -> TestResult<usize> {
    Ok(std::fs::read_dir(dir)?.count())
}

pub fn approval_token(output: &Output) -> TestResult<String> {
    output
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("approval token: "))
        .map(str::to_owned)
        .ok_or_else(|| format!("no approval token in {output:?}").into())
}

/// Exit 1 with a message, before the store was opened, and without printing the secret.
pub fn expect_refusal(output: &Output, mentions: &[&str]) -> TestResult {
    if output.code != EXIT_ERROR {
        return Err(format!("expected exit code 1: {output:?}").into());
    }
    if output.stderr.trim().is_empty() {
        return Err(format!("expected an error message: {output:?}").into());
    }
    if !output.opened.is_empty() {
        return Err(format!("the store was opened: {output:?}").into());
    }
    if output.all_text().contains(SECRET) {
        return Err("the secret was printed".into());
    }
    for mention in mentions {
        if !output.stderr.contains(mention) {
            return Err(format!("stderr does not mention {mention:?}: {output:?}").into());
        }
    }
    Ok(())
}

/// One device: its own state folder, vault folder, and environment, sharing a store.
pub struct Device {
    pub state: tempfile::TempDir,
    pub vault: tempfile::TempDir,
    pub store: Arc<InMemoryObjectStore>,
    pub vars: HashMap<String, OsString>,
    /// This device's registry for `meari install` (M6-d).
    pub registry: Arc<FakeRegistry>,
}

impl Device {
    pub fn new(name: &str, store: &Arc<InMemoryObjectStore>) -> TestResult<Self> {
        Ok(Self {
            state: tempfile::tempdir()?,
            vault: tempfile::tempdir()?,
            store: Arc::clone(store),
            vars: sync_vars(name),
            registry: FakeRegistry::new(),
        })
    }

    /// Runs with this device's registry and `exe` as the running meari executable.
    pub async fn run_installed(
        &self,
        changes: &[(&str, Option<&str>)],
        args: &[&str],
        exe: &Path,
    ) -> TestResult<Output> {
        let input = Input {
            registry: Some(Arc::clone(&self.registry)),
            exe: Some(exe.to_owned()),
            ..Input::default()
        };
        self.run_input(changes, args, input).await
    }

    pub fn state_dir(&self) -> &Path {
        self.state.path()
    }

    pub fn vault_dir(&self) -> &Path {
        self.vault.path()
    }

    pub async fn run(&self, args: &[&str]) -> TestResult<Output> {
        self.run_with(&[], args).await
    }

    /// Runs a long-running command (the daemon) until `stop` is cancelled.
    pub async fn run_until(&self, args: &[&str], stop: CancellationToken) -> TestResult<Output> {
        self.run_with_until(&[], args, stop).await
    }

    /// Runs a long-running command with environment changes until `stop` is cancelled.
    pub async fn run_with_until(
        &self,
        changes: &[(&str, Option<&str>)],
        args: &[&str],
        stop: CancellationToken,
    ) -> TestResult<Output> {
        let mut vars = self.vars.clone();
        for (name, value) in changes {
            match value {
                Some(value) => {
                    vars.insert((*name).to_owned(), OsString::from(value));
                }
                None => {
                    vars.remove(*name);
                }
            }
        }
        run_meari_until(
            &self.store,
            vars,
            state_args(self.state_dir(), args),
            Some(stop),
        )
        .await
    }

    /// Runs with environment changes: `Some` sets a variable and `None` removes it.
    pub async fn run_with(
        &self,
        changes: &[(&str, Option<&str>)],
        args: &[&str],
    ) -> TestResult<Output> {
        self.run_input(changes, args, Input::default()).await
    }

    /// `run_with` with this standard input (`meari setup`).
    pub async fn run_input(
        &self,
        changes: &[(&str, Option<&str>)],
        args: &[&str],
        input: Input,
    ) -> TestResult<Output> {
        let mut vars = self.vars.clone();
        for (name, value) in changes {
            match value {
                Some(value) => {
                    vars.insert((*name).to_owned(), OsString::from(value));
                }
                None => {
                    vars.remove(*name);
                }
            }
        }
        // Boxed: the command future is large and the callers await it inside other futures.
        Box::pin(run_meari_input(
            &self.store,
            vars,
            state_args(self.state_dir(), args),
            input,
        ))
        .await
    }

    pub async fn add(&self) -> TestResult {
        let output = self
            .run(&["vault", "add", VAULT, path_str(self.vault_dir())?])
            .await?;
        if output.code != EXIT_OK {
            return Err(format!("vault add failed: {output:?}").into());
        }
        Ok(())
    }

    pub async fn sync(&self) -> TestResult<Output> {
        self.run(&["sync", VAULT]).await
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) -> TestResult {
        std::fs::write(self.vault_dir().join(rel), bytes)?;
        Ok(())
    }

    pub fn index(&self) -> TestResult<SqliteStateIndex> {
        Ok(SqliteStateIndex::open(self.state_dir().join("state.db"))?)
    }
}
