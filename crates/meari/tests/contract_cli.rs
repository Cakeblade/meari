//! Contract tests for the `meari` command line (docs/plans/M2.md M2-e): vault registration,
//! state folder resolution, sync exit codes and reports, and manifest inspection. Commands run
//! in-process through `meari::run` with a fake host that supplies the environment and a shared
//! in-memory store, so two "devices" are two state folders and two vault folders.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use meari::{EXIT_ERROR, EXIT_NEEDS_APPROVAL, EXIT_OK, EXIT_USAGE, Host};
use meari_core::index::{RemoteIdentity, StateIndex};
use meari_core::model::{ManifestEntry, TaggedHash, TrashEntry, VaultManifest};
use meari_core::storage::{CompressorId, ManifestCodec, ObjectStore, SerializerId, StorageError};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use meari_storage::s3::S3Config;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const VAULT: &str = "papers";
const ENDPOINT: &str = "https://account.r2.example.com";
const BUCKET: &str = "meari-test";
const ACCESS_KEY: &str = "access-key-id";
const SECRET: &str = "secret-value-that-must-never-be-printed";

/// The non-secret parts of an `S3Config` the command line passed to `Host::open_store`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenedStore {
    endpoint: String,
    region: String,
    bucket: String,
    access_key_id: String,
    secret_matches: bool,
    allow_http: bool,
}

struct FakeHost {
    vars: HashMap<String, OsString>,
    store: Arc<InMemoryObjectStore>,
    opened: Mutex<Vec<OpenedStore>>,
}

impl Host for FakeHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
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
        Ok(Arc::<InMemoryObjectStore>::clone(&self.store))
    }
}

#[derive(Debug)]
struct Output {
    code: u8,
    stdout: String,
    stderr: String,
    opened: Vec<OpenedStore>,
}

impl Output {
    fn all_text(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

fn sync_vars(device: &str) -> HashMap<String, OsString> {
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

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// `meari --state-dir <state> <args>`.
fn state_args(state: &Path, rest: &[&str]) -> Vec<OsString> {
    let mut command_line = vec![
        OsString::from("meari"),
        OsString::from("--state-dir"),
        state.as_os_str().to_owned(),
    ];
    command_line.extend(rest.iter().map(OsString::from));
    command_line
}

async fn run_meari(
    store: &Arc<InMemoryObjectStore>,
    vars: HashMap<String, OsString>,
    argv: Vec<OsString>,
) -> TestResult<Output> {
    let host = FakeHost {
        vars,
        store: Arc::clone(store),
        opened: Mutex::new(Vec::new()),
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = meari::run(argv, &host, &mut stdout, &mut stderr).await;
    let opened = host.opened.into_inner().map_err(|_| "poisoned")?;
    Ok(Output {
        code,
        stdout: String::from_utf8(stdout)?,
        stderr: String::from_utf8(stderr)?,
        opened,
    })
}

fn path_str(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 path".into())
}

/// The form `vault add` stores: canonical, without the Windows extended-length prefix.
fn normalized(path: &Path) -> TestResult<String> {
    let canonical = std::fs::canonicalize(path)?;
    let text = path_str(&canonical)?;
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    })
}

fn entry_count(dir: &Path) -> TestResult<usize> {
    Ok(std::fs::read_dir(dir)?.count())
}

fn approval_token(output: &Output) -> TestResult<String> {
    output
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("approval token: "))
        .map(str::to_owned)
        .ok_or_else(|| format!("no approval token in {output:?}").into())
}

/// Exit 1 with a message, before the store was opened, and without printing the secret.
fn expect_refusal(output: &Output, mentions: &[&str]) -> TestResult {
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
struct Device {
    state: tempfile::TempDir,
    vault: tempfile::TempDir,
    store: Arc<InMemoryObjectStore>,
    vars: HashMap<String, OsString>,
}

impl Device {
    fn new(name: &str, store: &Arc<InMemoryObjectStore>) -> TestResult<Self> {
        Ok(Self {
            state: tempfile::tempdir()?,
            vault: tempfile::tempdir()?,
            store: Arc::clone(store),
            vars: sync_vars(name),
        })
    }

    fn state_dir(&self) -> &Path {
        self.state.path()
    }

    fn vault_dir(&self) -> &Path {
        self.vault.path()
    }

    async fn run(&self, args: &[&str]) -> TestResult<Output> {
        self.run_with(&[], args).await
    }

    /// Runs with environment changes: `Some` sets a variable and `None` removes it.
    async fn run_with(
        &self,
        changes: &[(&str, Option<&str>)],
        args: &[&str],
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
        run_meari(&self.store, vars, state_args(self.state_dir(), args)).await
    }

    async fn add(&self) -> TestResult {
        let output = self
            .run(&["vault", "add", VAULT, path_str(self.vault_dir())?])
            .await?;
        if output.code != EXIT_OK {
            return Err(format!("vault add failed: {output:?}").into());
        }
        Ok(())
    }

    async fn sync(&self) -> TestResult<Output> {
        self.run(&["sync", VAULT]).await
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> TestResult {
        std::fs::write(self.vault_dir().join(rel), bytes)?;
        Ok(())
    }

    fn index(&self) -> TestResult<SqliteStateIndex> {
        Ok(SqliteStateIndex::open(self.state_dir().join("state.db"))?)
    }
}

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 32])
}

fn file_entry(parent_dir: &str, name: &str, size: u64, content: u8) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(hash(content)),
        size,
        mtime_ns: 0,
    }
}

fn sample_manifest(updated_at_ms: i64) -> VaultManifest {
    VaultManifest {
        updated_at_ms,
        writer_device: "pc-a".to_owned(),
        entries: vec![
            file_entry("", "a.txt", 10, 1),
            ManifestEntry {
                parent_dir: String::new(),
                name: "docs".to_owned(),
                is_dir: true,
                blob_hash: None,
                size: 0,
                mtime_ns: 0,
            },
            file_entry("docs", "b.txt", 20, 2),
        ],
        trash: vec![TrashEntry {
            original_parent: String::new(),
            original_name: "old.txt".to_owned(),
            blob_hash: hash(3),
            size: 5,
            deleted_at_ms: 0,
        }],
    }
}

#[tokio::test]
async fn vault_add_stores_the_canonical_path_and_vault_list_shows_it() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // A `.` component and a trailing separator still store the canonical folder.
    let spelled = format!(
        "{}{sep}.{sep}",
        path_str(device.vault_dir())?,
        sep = std::path::MAIN_SEPARATOR
    );
    let added = device
        .run(&[
            "vault",
            "add",
            VAULT,
            &spelled,
            "--endpoint",
            "HTTPS://Account.R2.Example.com/",
            "--bucket",
            BUCKET,
        ])
        .await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");

    let expected = normalized(device.vault_dir())?;
    assert!(!expected.starts_with(r"\\?\"), "{expected}");
    let vault = device.index()?.get_vault(VAULT)?.ok_or("not registered")?;
    assert_eq!(vault.local_path, expected);
    assert_eq!(vault.remote, RemoteIdentity::new(ENDPOINT, BUCKET));
    assert_eq!(
        entry_count(device.vault_dir())?,
        0,
        "nothing is created inside the vault"
    );
    assert!(
        added.opened.is_empty(),
        "registration does not open the store"
    );

    let listed = device.run(&["vault", "list"]).await?;
    assert_eq!(listed.code, EXIT_OK, "{listed:?}");
    let line = listed
        .stdout
        .lines()
        .find(|line| line.starts_with(VAULT))
        .ok_or("papers is not listed")?;
    for part in [expected.as_str(), ENDPOINT, BUCKET] {
        assert!(line.contains(part), "{line:?} lacks {part:?}");
    }
    Ok(())
}

#[tokio::test]
async fn vault_add_takes_the_remote_from_the_environment_unless_flags_override_it() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let folders = ["first", "second", "third"].map(|name| device.vault_dir().join(name));
    for folder in &folders {
        std::fs::create_dir(folder)?;
    }
    let [first, second, third] = &folders;

    // Registration needs no credentials or device name.
    let env_only = device
        .run_with(
            &[
                ("MEARI_S3_BUCKET", Some("env-bucket")),
                ("MEARI_S3_ACCESS_KEY_ID", None),
                ("MEARI_S3_SECRET_ACCESS_KEY", None),
                ("MEARI_DEVICE_NAME", None),
            ],
            &["vault", "add", "first", path_str(first)?],
        )
        .await?;
    assert_eq!(env_only.code, EXIT_OK, "{env_only:?}");
    let flagged = device
        .run_with(
            &[("MEARI_S3_BUCKET", Some("env-bucket"))],
            &[
                "vault",
                "add",
                "second",
                path_str(second)?,
                "--bucket",
                "flag-bucket",
            ],
        )
        .await?;
    assert_eq!(flagged.code, EXIT_OK, "{flagged:?}");
    {
        let index = device.index()?;
        assert_eq!(
            index.get_vault("first")?.ok_or("first")?.remote,
            RemoteIdentity::new(ENDPOINT, "env-bucket")
        );
        assert_eq!(
            index.get_vault("second")?.ok_or("second")?.remote,
            RemoteIdentity::new(ENDPOINT, "flag-bucket")
        );
    }

    // Neither a flag nor a variable: the error names both ways to supply each value.
    let missing = device
        .run_with(
            &[("MEARI_S3_ENDPOINT", None), ("MEARI_S3_BUCKET", None)],
            &["vault", "add", "third", path_str(third)?],
        )
        .await?;
    expect_refusal(
        &missing,
        &[
            "MEARI_S3_ENDPOINT",
            "MEARI_S3_BUCKET",
            "--endpoint",
            "--bucket",
        ],
    )?;
    // A blank variable counts as unset, a blank flag is an error, and an endpoint needs a host.
    let third_path = path_str(third)?;
    let blank_var = device
        .run_with(
            &[("MEARI_S3_BUCKET", Some("   "))],
            &["vault", "add", "third", third_path],
        )
        .await?;
    expect_refusal(&blank_var, &["MEARI_S3_BUCKET"])?;
    for (flag, value) in [
        ("--bucket", "   "),
        ("--endpoint", " "),
        ("--endpoint", "https://"),
        ("--endpoint", "https:///path"),
    ] {
        let output = device
            .run(&["vault", "add", "third", third_path, flag, value])
            .await?;
        expect_refusal(&output, &[flag])?;
    }
    assert_eq!(device.index()?.get_vault("third")?, None);
    assert!(env_only.opened.is_empty() && flagged.opened.is_empty());
    Ok(())
}

#[tokio::test]
async fn vault_add_refuses_what_it_cannot_register_and_leaves_the_vault_untouched() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let vault = path_str(device.vault_dir())?.to_owned();
    let outside = tempfile::tempdir()?;
    let a_file = outside.path().join("file.txt");
    std::fs::write(&a_file, b"x")?;
    let missing = outside.path().join("missing");

    for (id, path) in [
        ("Papers", vault.as_str()),
        ("../escape", vault.as_str()),
        ("papers.v2", vault.as_str()),
        (VAULT, path_str(&missing)?),
        (VAULT, path_str(&a_file)?),
    ] {
        let output = device.run(&["vault", "add", id, path]).await?;
        expect_refusal(&output, &[])?;
    }
    // Empty values may be refused while parsing or afterwards, never accepted.
    for (id, path) in [("", vault.as_str()), (VAULT, "")] {
        let output = device.run(&["vault", "add", id, path]).await?;
        assert!(
            output.code == EXIT_ERROR || output.code == EXIT_USAGE,
            "{id:?} {path:?}: {output:?}"
        );
    }

    // A state folder inside the vault, or the vault itself, is refused before it is created.
    let inside = device.vault_dir().join(".meari");
    for state in [inside.as_path(), device.vault_dir()] {
        let output = run_meari(
            &store,
            sync_vars("pc-a"),
            state_args(state, &["vault", "add", VAULT, &vault]),
        )
        .await?;
        expect_refusal(&output, &[])?;
    }
    assert_eq!(
        entry_count(device.vault_dir())?,
        0,
        "nothing was created inside the vault"
    );

    // Duplicate ids and overlapping folders are refused by the index.
    device.add().await?;
    let sub = device.vault_dir().join("sub");
    std::fs::create_dir(&sub)?;
    let other = tempfile::tempdir()?;
    for (id, path) in [(VAULT, path_str(other.path())?), ("inner", path_str(&sub)?)] {
        let output = device.run(&["vault", "add", id, path]).await?;
        expect_refusal(&output, &[])?;
    }
    let ids: Vec<String> = device
        .index()?
        .list_vaults()?
        .into_iter()
        .map(|vault| vault.vault_id)
        .collect();
    assert_eq!(ids, [VAULT]);
    Ok(())
}

#[tokio::test]
async fn the_state_folder_comes_from_the_flag_then_meari_state_dir() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let flag = tempfile::tempdir()?;
    let from_env = tempfile::tempdir()?;
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let mut vars = sync_vars("pc-a");
    vars.insert(
        "MEARI_STATE_DIR".to_owned(),
        from_env.path().as_os_str().to_owned(),
    );

    let added = run_meari(
        &store,
        vars.clone(),
        state_args(
            flag.path(),
            &["vault", "add", "first", path_str(first.path())?],
        ),
    )
    .await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");
    assert!(flag.path().join("state.db").is_file());
    assert!(!from_env.path().join("state.db").exists());

    // `--state-dir` is a global flag, so it may also follow the subcommand.
    let listed = run_meari(
        &store,
        vars.clone(),
        os_args(&[
            "meari",
            "vault",
            "list",
            "--state-dir",
            path_str(flag.path())?,
        ]),
    )
    .await?;
    assert_eq!(listed.code, EXIT_OK, "{listed:?}");
    assert!(listed.stdout.lines().any(|line| line.starts_with("first")));

    let added = run_meari(
        &store,
        vars,
        os_args(&["meari", "vault", "add", "second", path_str(second.path())?]),
    )
    .await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");
    assert!(from_env.path().join("state.db").is_file());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn the_default_state_folder_is_under_local_app_data() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let local = tempfile::tempdir()?;
    let roaming = tempfile::tempdir()?;
    let vault = tempfile::tempdir()?;
    let mut vars = sync_vars("pc-a");
    vars.insert(
        "LOCALAPPDATA".to_owned(),
        local.path().as_os_str().to_owned(),
    );
    vars.insert("APPDATA".to_owned(), roaming.path().as_os_str().to_owned());
    let add = ["meari", "vault", "add", VAULT, path_str(vault.path())?];

    let added = run_meari(&store, vars.clone(), os_args(&add)).await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");
    assert!(local.path().join("meari").join("state.db").is_file());
    assert_eq!(
        entry_count(roaming.path())?,
        0,
        "the roaming profile is not used"
    );

    // Without LOCALAPPDATA there is no default; the error names the overrides.
    vars.remove("LOCALAPPDATA");
    let output = run_meari(&store, vars, os_args(&add)).await?;
    expect_refusal(&output, &["--state-dir", "MEARI_STATE_DIR"])?;
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn the_default_state_folder_follows_xdg_data_home() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let xdg = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let mut vars = sync_vars("pc-a");
    vars.insert(
        "XDG_DATA_HOME".to_owned(),
        xdg.path().as_os_str().to_owned(),
    );
    vars.insert("HOME".to_owned(), home.path().as_os_str().to_owned());

    let added = run_meari(
        &store,
        vars.clone(),
        os_args(&["meari", "vault", "add", "first", path_str(first.path())?]),
    )
    .await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");
    assert!(xdg.path().join("meari").join("state.db").is_file());

    // A relative XDG_DATA_HOME is ignored (XDG Base Directory spec); HOME is the fallback.
    vars.insert("XDG_DATA_HOME".to_owned(), OsString::from("relative/data"));
    let added = run_meari(
        &store,
        vars.clone(),
        os_args(&["meari", "vault", "add", "second", path_str(second.path())?]),
    )
    .await?;
    assert_eq!(added.code, EXIT_OK, "{added:?}");
    assert!(
        home.path()
            .join(".local")
            .join("share")
            .join("meari")
            .join("state.db")
            .is_file()
    );

    vars.remove("XDG_DATA_HOME");
    vars.remove("HOME");
    let output = run_meari(&store, vars, os_args(&["meari", "vault", "list"])).await?;
    expect_refusal(&output, &["--state-dir", "MEARI_STATE_DIR"])?;
    Ok(())
}

#[tokio::test]
async fn sync_uploads_downloads_and_then_has_nothing_to_do() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("pc-a", &store)?;
    let b = Device::new("pc-b", &store)?;
    a.add().await?;
    b.add().await?;
    a.write("notes.txt", b"hello")?;
    a.write("todo.txt", b"buy milk")?;

    let uploaded = a.sync().await?;
    assert_eq!(uploaded.code, EXIT_OK, "{uploaded:?}");
    assert!(uploaded.stdout.contains("2 uploaded"), "{uploaded:?}");
    let downloaded = b.sync().await?;
    assert_eq!(downloaded.code, EXIT_OK, "{downloaded:?}");
    assert!(downloaded.stdout.contains("2 downloaded"), "{downloaded:?}");
    assert_eq!(std::fs::read(b.vault_dir().join("notes.txt"))?, b"hello");
    let idle = b.sync().await?;
    assert_eq!(idle.code, EXIT_OK, "{idle:?}");
    assert!(
        idle.stdout.contains("0 uploaded") && idle.stdout.contains("0 downloaded"),
        "{idle:?}"
    );

    // The lock file stays in the state folder; the vault holds only the synced files.
    assert!(a.state_dir().join("locks").join("papers.lock").is_file());
    assert_eq!(entry_count(b.vault_dir())?, 2);

    // Settings reach the store as given; the region defaults to `auto`.
    assert_eq!(
        uploaded.opened,
        [OpenedStore {
            endpoint: ENDPOINT.to_owned(),
            region: "auto".to_owned(),
            bucket: BUCKET.to_owned(),
            access_key_id: ACCESS_KEY.to_owned(),
            secret_matches: true,
            allow_http: false,
        }]
    );
    let custom = a
        .run_with(
            &[
                ("MEARI_S3_REGION", Some("eu-west-1")),
                ("MEARI_S3_ALLOW_HTTP", Some("1")),
            ],
            &["sync", VAULT],
        )
        .await?;
    assert_eq!(custom.code, EXIT_OK, "{custom:?}");
    assert_eq!(
        custom
            .opened
            .first()
            .map(|opened| (opened.region.as_str(), opened.allow_http)),
        Some(("eu-west-1", true))
    );
    for output in [&uploaded, &downloaded, &idle, &custom] {
        assert!(!output.all_text().contains(SECRET), "{output:?}");
    }
    Ok(())
}

#[tokio::test]
async fn an_emptied_vault_waits_for_the_approval_token() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("pc-a", &store)?;
    let b = Device::new("pc-b", &store)?;
    a.add().await?;
    b.add().await?;
    a.write("notes.txt", b"hello")?;
    a.write("todo.txt", b"buy milk")?;
    assert_eq!(a.sync().await?.code, EXIT_OK);
    assert_eq!(b.sync().await?.code, EXIT_OK);

    std::fs::remove_file(a.vault_dir().join("notes.txt"))?;
    std::fs::remove_file(a.vault_dir().join("todo.txt"))?;
    let held = a.sync().await?;
    assert_eq!(held.code, EXIT_NEEDS_APPROVAL, "{held:?}");
    assert!(held.stdout.contains("empty"), "{held:?}");
    let token = approval_token(&held)?;
    assert!(
        held.stdout
            .contains(&format!("meari sync {VAULT} --accept {token}")),
        "{held:?}"
    );

    // Nothing changed remotely while waiting.
    let remote = a.run(&["inspect-manifest", "--vault", VAULT]).await?;
    assert_eq!(remote.code, EXIT_OK, "{remote:?}");
    assert!(remote.stdout.contains("entries: 2 files"), "{remote:?}");

    // A token that does not match the current plan only asks again.
    let wrong = a.run(&["sync", VAULT, "--accept", "000000000000"]).await?;
    assert_eq!(wrong.code, EXIT_NEEDS_APPROVAL, "{wrong:?}");
    let accepted = a.run(&["sync", VAULT, "--accept", &token]).await?;
    assert_eq!(accepted.code, EXIT_OK, "{accepted:?}");
    assert!(
        accepted.stdout.contains("2 moved to remote trash"),
        "{accepted:?}"
    );

    // The other device now sees an emptied remote and also asks first.
    let other = b.sync().await?;
    assert_eq!(other.code, EXIT_NEEDS_APPROVAL, "{other:?}");
    assert_eq!(
        entry_count(b.vault_dir())?,
        2,
        "nothing deleted while waiting"
    );
    let token = approval_token(&other)?;
    let applied = b.run(&["sync", VAULT, "--accept", &token]).await?;
    assert_eq!(applied.code, EXIT_OK, "{applied:?}");
    assert!(applied.stdout.contains("2 deleted locally"), "{applied:?}");
    assert_eq!(entry_count(b.vault_dir())?, 0);
    Ok(())
}

#[tokio::test]
async fn sync_refuses_bad_settings_before_opening_the_store() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;

    // Every missing setting is named at once.
    let missing = device
        .run_with(
            &[
                ("MEARI_S3_SECRET_ACCESS_KEY", None),
                ("MEARI_DEVICE_NAME", None),
            ],
            &["sync", VAULT],
        )
        .await?;
    expect_refusal(
        &missing,
        &["MEARI_S3_SECRET_ACCESS_KEY", "MEARI_DEVICE_NAME"],
    )?;
    let bad_device = device
        .run_with(&[("MEARI_DEVICE_NAME", Some("pc/a"))], &["sync", VAULT])
        .await?;
    expect_refusal(&bad_device, &["pc/a"])?;
    // The configured bucket is not the one the vault was registered with (U6).
    let wrong_bucket = device
        .run_with(
            &[("MEARI_S3_BUCKET", Some("other-bucket"))],
            &["sync", VAULT],
        )
        .await?;
    expect_refusal(&wrong_bucket, &[BUCKET, "other-bucket"])?;
    let ghost = device.run(&["sync", "ghost"]).await?;
    expect_refusal(&ghost, &["ghost"])?;
    let escape = device.run(&["sync", "../escape"]).await?;
    expect_refusal(&escape, &[])?;

    // Another process holds the vault lock.
    let locks = device.state_dir().join("locks");
    std::fs::create_dir_all(&locks)?;
    let held = std::fs::File::create(locks.join("papers.lock"))?;
    held.try_lock()?;
    let busy = device.sync().await?;
    expect_refusal(&busy, &[])?;
    assert!(busy.stderr.to_lowercase().contains("lock"), "{busy:?}");
    drop(held);

    // Refused ids leave no lock files behind.
    let lock_files: Vec<OsString> = std::fs::read_dir(&locks)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(lock_files, [OsString::from("papers.lock")]);
    assert!(!device.state_dir().join("escape.lock").exists());

    let unlocked = device.sync().await?;
    assert_eq!(unlocked.code, EXIT_OK, "{unlocked:?}");
    let usage = device.run(&["sync"]).await?;
    assert_eq!(usage.code, EXIT_USAGE, "{usage:?}");
    Ok(())
}

#[tokio::test]
async fn inspect_manifest_describes_a_manifest_file() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let dir = tempfile::tempdir()?;
    let default_file = dir.path().join("manifest");
    let default_bytes =
        EnvelopeManifestCodec::default().encode(&sample_manifest(1_700_000_000_123))?;
    std::fs::write(&default_file, &default_bytes)?;
    let json = EnvelopeManifestCodec {
        serializer: SerializerId::Json,
        compressor: CompressorId::None,
    };
    let leap_day = dir.path().join("leap-day");
    std::fs::write(&leap_day, json.encode(&sample_manifest(951_782_400_000))?)?;
    let before_epoch = dir.path().join("before-epoch");
    std::fs::write(&before_epoch, json.encode(&sample_manifest(-1))?)?;

    // Reading a file needs neither a state folder nor any setting.
    let inspect = |path: &Path| -> TestResult<Vec<OsString>> {
        Ok(os_args(&["meari", "inspect-manifest", path_str(path)?]))
    };
    let output = run_meari(&store, HashMap::new(), inspect(&default_file)?).await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    for line in [
        format!(
            "format: MARI schema 1, serializer postcard, compressor zstd, {} bytes",
            default_bytes.len()
        ),
        "writer: pc-a".to_owned(),
        "updated: 2023-11-14T22:13:20.123Z (1700000000123 ms)".to_owned(),
        "entries: 2 files (30 bytes), 1 folders".to_owned(),
        "trash: 1 entries (5 bytes)".to_owned(),
    ] {
        assert!(
            output.stdout.lines().any(|printed| printed == line),
            "missing {line:?} in:\n{}",
            output.stdout
        );
    }
    let output = run_meari(&store, HashMap::new(), inspect(&leap_day)?).await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(
        output.stdout.contains("serializer json, compressor none"),
        "{output:?}"
    );
    assert!(
        output
            .stdout
            .contains("updated: 2000-02-29T00:00:00.000Z (951782400000 ms)"),
        "{output:?}"
    );
    let output = run_meari(&store, HashMap::new(), inspect(&before_epoch)?).await?;
    assert!(
        output
            .stdout
            .contains("updated: 1969-12-31T23:59:59.999Z (-1 ms)"),
        "{output:?}"
    );

    // Damaged and missing files are errors.
    let truncated = dir.path().join("truncated");
    std::fs::write(&truncated, b"MAR")?;
    let garbage = dir.path().join("garbage");
    std::fs::write(&garbage, b"not a manifest at all")?;
    for path in [truncated, garbage, dir.path().join("missing")] {
        let output = run_meari(&store, HashMap::new(), inspect(&path)?).await?;
        expect_refusal(&output, &[])?;
    }

    // Exactly one source: a file or `--vault`.
    let neither = run_meari(
        &store,
        HashMap::new(),
        os_args(&["meari", "inspect-manifest"]),
    )
    .await?;
    assert_eq!(neither.code, EXIT_USAGE, "{neither:?}");
    let both = run_meari(
        &store,
        sync_vars("pc-a"),
        os_args(&[
            "meari",
            "inspect-manifest",
            path_str(&default_file)?,
            "--vault",
            VAULT,
        ]),
    )
    .await?;
    assert_eq!(both.code, EXIT_USAGE, "{both:?}");
    Ok(())
}

#[tokio::test]
async fn inspect_manifest_reads_a_vault_manifest_from_the_remote() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    device.write("notes.txt", b"hello")?;
    device.write("todo.txt", b"buy milk")?;
    assert_eq!(device.sync().await?.code, EXIT_OK);

    // The device name is not needed to read.
    let output = device
        .run_with(
            &[("MEARI_DEVICE_NAME", None)],
            &["inspect-manifest", "--vault", VAULT],
        )
        .await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    for part in [
        "key: vaults/papers/manifest",
        "etag: ",
        "writer: pc-a",
        "entries: 2 files (13 bytes), 0 folders",
        "trash: 0 entries (0 bytes)",
    ] {
        assert!(
            output.stdout.contains(part),
            "missing {part:?} in {output:?}"
        );
    }
    assert_eq!(output.opened.len(), 1);

    // A vault registered against another bucket is refused before the store is opened.
    let wrong = device
        .run_with(
            &[("MEARI_S3_BUCKET", Some("other-bucket"))],
            &["inspect-manifest", "--vault", VAULT],
        )
        .await?;
    expect_refusal(&wrong, &[BUCKET, "other-bucket"])?;
    // An unregistered vault is read from the configured remote; no manifest is an error.
    let ghost = device
        .run(&["inspect-manifest", "--vault", "ghost"])
        .await?;
    assert_eq!(ghost.code, EXIT_ERROR, "{ghost:?}");
    assert!(ghost.stderr.contains("vaults/ghost/manifest"), "{ghost:?}");
    let invalid = device.run(&["inspect-manifest", "--vault", "../x"]).await?;
    expect_refusal(&invalid, &[])?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn remote_names_windows_cannot_hold_are_reported_as_skipped() -> TestResult {
    use std::io::Cursor;

    use meari_core::model::manifest_object_key;
    use meari_core::storage::WriteCondition;

    let store = Arc::new(InMemoryObjectStore::new());
    let manifest = VaultManifest {
        updated_at_ms: 1,
        writer_device: "linux-pc".to_owned(),
        entries: vec![file_entry("", "a:b.txt", 3, 1)],
        trash: Vec::new(),
    };
    let bytes = EnvelopeManifestCodec::default().encode(&manifest)?;
    let length = u64::try_from(bytes.len())?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes)),
            length,
            WriteCondition::IfNotExists,
        )
        .await?;

    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    let output = device.sync().await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(
        output
            .stdout
            .lines()
            .any(|line| line.starts_with("skipped ") && line.contains("a:b.txt")),
        "{output:?}"
    );
    assert_eq!(entry_count(device.vault_dir())?, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_names_that_are_not_utf8_are_reported_as_skipped() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    std::fs::write(
        device.vault_dir().join(OsStr::from_bytes(b"bad\xff.txt")),
        b"x",
    )?;
    device.write("ok.txt", b"ok")?;
    let output = device.sync().await?;
    assert_eq!(output.code, EXIT_OK, "{output:?}");
    assert!(output.stdout.contains("1 uploaded"), "{output:?}");
    assert!(
        output
            .stdout
            .lines()
            .any(|line| line.starts_with("skipped ") && line.contains("UTF-8")),
        "{output:?}"
    );
    Ok(())
}
