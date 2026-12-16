//! Contract tests for the settings files (docs/data-spec.md §5 `config.toml` and `credentials`;
//! docs/modules/daemon/interface.md "바꾸는 곳"; docs/plans/M6.md "M6-c 설계" c-01): each key is
//! taken from the argument, then the environment, then `<state>/config.toml`, then its default;
//! the access key pair comes whole from the environment or whole from `<state>/credentials`;
//! `meari config` shows every key with its source. Most tests run `meari::run` in-process with
//! the fake host; the tests that read a daemon's log file run the real binary, because only the
//! real host opens log files and it can do so once per process.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use meari::{EXIT_ERROR, EXIT_NEEDS_APPROVAL, EXIT_OK};
use meari_core::index::{RemoteIdentity, StateIndex as _};
use meari_storage::memory::InMemoryObjectStore;

use cli_support::{
    ACCESS_KEY, BUCKET, Device, ENDPOINT, Output, SECRET, TestResult, VAULT, path_str,
};

const OTHER_ENDPOINT: &str = "https://other.r2.example.com";
const OTHER_BUCKET: &str = "other-bucket";
const FILE_KEY: &str = "file-access-key";

/// Every `MEARI_*` setting variable unset: values then come from the files or defaults.
const NO_VARS: [(&str, Option<&str>); 7] = [
    ("MEARI_S3_ENDPOINT", None),
    ("MEARI_S3_BUCKET", None),
    ("MEARI_S3_ACCESS_KEY_ID", None),
    ("MEARI_S3_SECRET_ACCESS_KEY", None),
    ("MEARI_S3_REGION", None),
    ("MEARI_S3_ALLOW_HTTP", None),
    ("MEARI_DEVICE_NAME", None),
];

fn new_device(store: &Arc<InMemoryObjectStore>) -> TestResult<Device> {
    Device::new("pc-a", store)
}

fn config_path(device: &Device) -> PathBuf {
    device.state_dir().join("config.toml")
}

fn write_config(device: &Device, text: &str) -> TestResult {
    std::fs::write(config_path(device), text)?;
    Ok(())
}

/// Writes `<state>/credentials`, private to the user on Unix as `meari setup` makes it.
fn write_credentials(device: &Device, key: &str, secret: &str) -> TestResult {
    let path = device.state_dir().join("credentials");
    std::fs::write(
        &path,
        format!("access_key_id = \"{key}\"\nsecret_access_key = \"{secret}\"\n"),
    )?;
    private(&path)
}

#[cfg(unix)]
fn private(path: &Path) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
#[expect(clippy::unnecessary_wraps, reason = "the Unix version can fail")]
fn private(_path: &Path) -> TestResult {
    Ok(())
}

/// A complete `config.toml` for the shared remote and device `pc-a`.
fn full_config() -> String {
    format!(
        "device_name = \"pc-a\"\n\n[remote]\nendpoint = \"{ENDPOINT}\"\nbucket = \"{BUCKET}\"\n"
    )
}

/// `NO_VARS` with `changes` applied on top.
fn vars_with<'a>(changes: &[(&'a str, Option<&'a str>)]) -> Vec<(&'a str, Option<&'a str>)> {
    let mut vars: Vec<_> = NO_VARS.to_vec();
    for (name, value) in changes {
        vars.retain(|(existing, _)| existing != name);
        vars.push((name, *value));
    }
    vars
}

fn expect_ok(output: &Output, what: &str) -> TestResult {
    if output.code != EXIT_OK {
        return Err(format!("{what} failed: {output:?}").into());
    }
    Ok(())
}

/// Exit 1 naming `<config path>:<line>:`, without printing the secret.
fn expect_file_error(output: &Output, path: &Path, line: Option<usize>) -> TestResult {
    let place = match line {
        Some(line) => format!("{}:{line}:", path.display()),
        None => path.display().to_string(),
    };
    if output.code != EXIT_ERROR || !output.stderr.contains(&place) {
        return Err(format!("expected exit 1 naming {place}: {output:?}").into());
    }
    if output.all_text().contains(SECRET) {
        return Err(format!("the secret was printed: {output:?}").into());
    }
    Ok(())
}

/// `meari config` as `key -> (value, source)`.
async fn shown(
    device: &Device,
    changes: &[(&str, Option<&str>)],
) -> TestResult<HashMap<String, (String, String)>> {
    let output = device.run_with(changes, &["config"]).await?;
    expect_ok(&output, "meari config")?;
    if output.all_text().contains(SECRET) || output.all_text().contains(FILE_KEY) {
        return Err(format!("meari config printed an access key: {output:?}").into());
    }
    let mut keys = HashMap::new();
    for line in output.stdout.lines() {
        let (key, rest) = line
            .split_once(" = ")
            .ok_or_else(|| format!("not `key = value (source)`: {line:?}"))?;
        let (value, source) = rest
            .rsplit_once(" (")
            .and_then(|(value, source)| Some((value, source.strip_suffix(')')?)))
            .ok_or_else(|| format!("no source on {line:?}"))?;
        keys.insert(key.to_owned(), (value.to_owned(), source.to_owned()));
    }
    Ok(keys)
}

fn expect_key(
    keys: &HashMap<String, (String, String)>,
    key: &str,
    value: &str,
    source: &str,
) -> TestResult {
    match keys.get(key) {
        Some((shown_value, shown_source)) if shown_value == value && shown_source == source => {
            Ok(())
        }
        other => Err(format!("{key}: expected {value} ({source}), got {other:?}").into()),
    }
}

// ---------------------------------------------------------------------------------------------
// `meari config`: values and their sources

#[tokio::test]
async fn config_shows_defaults_and_unset_keys_on_a_new_device() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    let keys = shown(&device, &NO_VARS).await?;

    let state = path_str(device.state_dir())?;
    expect_key(&keys, "state_dir", state, "argument")?;
    expect_key(
        &keys,
        "config_file",
        path_str(&config_path(&device))?,
        "not found",
    )?;
    let credentials = device.state_dir().join("credentials");
    expect_key(
        &keys,
        "credentials_file",
        path_str(&credentials)?,
        "not found",
    )?;
    for key in [
        "device_name",
        "remote.endpoint",
        "remote.bucket",
        "credentials",
        "daemon.log_file",
    ] {
        expect_key(&keys, key, "-", "not set")?;
    }
    for (key, value) in [
        ("remote.region", "auto"),
        ("remote.allow_http", "false"),
        ("daemon.http_port", "47700"),
        ("daemon.poll_interval", "15"),
        ("daemon.debounce", "2"),
        ("daemon.log_max_size", "10MiB"),
        ("trash.retention", "30d"),
        ("trash.limit_entries", "1000"),
        ("trash.limit_size", "1GiB"),
        ("gc.interval", "24h"),
        ("gc.grace", "7d"),
        ("safety.max_batch_create_count", "2000"),
        ("safety.max_batch_upload_bytes", "2GiB"),
        ("safety.max_batch_delete_count", "200"),
    ] {
        expect_key(&keys, key, value, "default")?;
    }
    assert!(
        !device.state_dir().join("state.db").exists(),
        "meari config creates no state database"
    );
    Ok(())
}

#[tokio::test]
async fn the_environment_wins_over_the_file_unless_it_is_empty() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(
        &device,
        &format!(
            "device_name = \"pc-file\"\n\n[remote]\nendpoint = \"{ENDPOINT}\"\nbucket = \"{BUCKET}\"\nallow_http = true\n\n[daemon]\npoll_interval = 30\nlog_file = \"logs/daemon.log\"\n\n[trash]\nretention = \"7d\"\n"
        ),
    )?;
    write_credentials(&device, FILE_KEY, SECRET)?;
    let keys = shown(
        &device,
        &vars_with(&[
            ("MEARI_S3_BUCKET", Some(OTHER_BUCKET)),
            ("MEARI_DEVICE_NAME", Some("")),
            ("MEARI_S3_ALLOW_HTTP", Some("0")),
        ]),
    )
    .await?;

    expect_key(
        &keys,
        "config_file",
        path_str(&config_path(&device))?,
        "found",
    )?;
    expect_key(&keys, "device_name", "pc-file", "file")?;
    expect_key(&keys, "remote.endpoint", ENDPOINT, "file")?;
    expect_key(&keys, "remote.bucket", OTHER_BUCKET, "env MEARI_S3_BUCKET")?;
    expect_key(
        &keys,
        "remote.allow_http",
        "false",
        "env MEARI_S3_ALLOW_HTTP",
    )?;
    expect_key(&keys, "credentials", "set", "file")?;
    expect_key(&keys, "daemon.poll_interval", "30", "file")?;
    expect_key(&keys, "trash.retention", "7d", "file")?;
    // A relative log file in config.toml is under the state folder.
    let log = device.state_dir().join("logs").join("daemon.log");
    expect_key(&keys, "daemon.log_file", path_str(&log)?, "file")?;

    let from_env = shown(
        &device,
        &vars_with(&[
            ("MEARI_S3_ACCESS_KEY_ID", Some(ACCESS_KEY)),
            ("MEARI_S3_SECRET_ACCESS_KEY", Some(SECRET)),
        ]),
    )
    .await?;
    expect_key(&from_env, "credentials", "set", "env")?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Commands use the merged values

#[tokio::test]
async fn remote_values_from_the_files_reach_the_store() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(
        &device,
        &format!("{}region = \"eu\"\nallow_http = true\n", full_config()),
    )?;
    write_credentials(&device, FILE_KEY, SECRET)?;

    let added = device
        .run_with(
            &NO_VARS,
            &["vault", "add", VAULT, path_str(device.vault_dir())?],
        )
        .await?;
    expect_ok(&added, "vault add from config.toml")?;
    let record = device.index()?.get_vault(VAULT)?.ok_or("not registered")?;
    assert_eq!(record.remote, RemoteIdentity::new(ENDPOINT, BUCKET));

    let synced = device.run_with(&NO_VARS, &["sync", VAULT]).await?;
    expect_ok(&synced, "sync from the files")?;
    let opened = synced.opened.first().ok_or("no store was opened")?;
    assert_eq!(opened.endpoint, ENDPOINT);
    assert_eq!(opened.bucket, BUCKET);
    assert_eq!(opened.region, "eu");
    assert!(opened.allow_http, "allow_http from the file");
    assert_eq!(opened.access_key_id, FILE_KEY);
    assert!(opened.secret_matches, "the secret from credentials");
    Ok(())
}

#[tokio::test]
async fn sources_may_mix_and_an_empty_variable_falls_back_to_the_file() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(
        &device,
        &format!(
            "device_name = \"pc-a\"\n\n[remote]\nendpoint = \"{ENDPOINT}\"\nallow_http = true\n"
        ),
    )?;
    write_credentials(&device, FILE_KEY, SECRET)?;
    let vars = vars_with(&[
        ("MEARI_S3_ENDPOINT", Some("")),
        ("MEARI_S3_BUCKET", Some(BUCKET)),
        ("MEARI_S3_ALLOW_HTTP", Some("0")),
    ]);

    let listed = device.run_with(&vars, &["vault", "remote"]).await?;
    expect_ok(&listed, "vault remote")?;
    let opened = listed.opened.first().ok_or("no store was opened")?;
    assert_eq!(
        opened.endpoint, ENDPOINT,
        "the empty variable does not hide the file"
    );
    assert_eq!(opened.bucket, BUCKET, "the bucket from the environment");
    assert!(
        !opened.allow_http,
        "MEARI_S3_ALLOW_HTTP=0 overrides the file"
    );
    Ok(())
}

#[tokio::test]
async fn arguments_win_over_the_environment_and_the_file() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(&device, &full_config())?;
    let added = device
        .run_with(
            &vars_with(&[("MEARI_S3_BUCKET", Some(OTHER_BUCKET))]),
            &[
                "vault",
                "add",
                VAULT,
                path_str(device.vault_dir())?,
                "--endpoint",
                OTHER_ENDPOINT,
                "--bucket",
                "arg-bucket",
            ],
        )
        .await?;
    expect_ok(&added, "vault add with arguments")?;
    let record = device.index()?.get_vault(VAULT)?.ok_or("not registered")?;
    assert_eq!(
        record.remote,
        RemoteIdentity::new(OTHER_ENDPOINT, "arg-bucket")
    );
    Ok(())
}

#[tokio::test]
async fn the_access_key_pair_comes_whole_from_one_source() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(&device, &full_config())?;
    write_credentials(&device, FILE_KEY, "file-secret")?;

    // Both variables: the file is not used at all.
    let both = device
        .run_with(
            &vars_with(&[
                ("MEARI_S3_ACCESS_KEY_ID", Some(ACCESS_KEY)),
                ("MEARI_S3_SECRET_ACCESS_KEY", Some(SECRET)),
            ]),
            &["vault", "remote"],
        )
        .await?;
    expect_ok(&both, "vault remote with both variables")?;
    let opened = both.opened.first().ok_or("no store was opened")?;
    assert_eq!(opened.access_key_id, ACCESS_KEY);
    assert!(opened.secret_matches);

    // One variable: never paired with the file's other half.
    for (set, missing) in [
        ("MEARI_S3_ACCESS_KEY_ID", "MEARI_S3_SECRET_ACCESS_KEY"),
        ("MEARI_S3_SECRET_ACCESS_KEY", "MEARI_S3_ACCESS_KEY_ID"),
    ] {
        let value = if set == "MEARI_S3_ACCESS_KEY_ID" {
            ACCESS_KEY
        } else {
            SECRET
        };
        let half = device
            .run_with(&vars_with(&[(set, Some(value))]), &["vault", "remote"])
            .await?;
        assert_eq!(half.code, EXIT_ERROR, "{set} alone: {half:?}");
        assert!(half.stderr.contains(missing), "{set} alone: {half:?}");
        assert!(half.opened.is_empty(), "{set} alone: no store was opened");
        assert!(
            !half.all_text().contains(SECRET),
            "{set} alone printed the secret"
        );
    }

    // A credentials file with one key is an error.
    std::fs::write(
        device.state_dir().join("credentials"),
        format!("access_key_id = \"{FILE_KEY}\"\n"),
    )?;
    let one_key = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    assert_eq!(one_key.code, EXIT_ERROR, "{one_key:?}");
    assert!(one_key.stderr.contains("credentials"), "{one_key:?}");
    assert!(one_key.opened.is_empty(), "no store was opened");
    Ok(())
}

/// M6-c-02: registering a vault never contacts the remote, so it needs no access keys.
#[tokio::test]
async fn vault_add_needs_no_access_keys() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(&device, &full_config())?;
    // Half a key pair in the environment, and a credentials file with one key.
    std::fs::write(
        device.state_dir().join("credentials"),
        format!("access_key_id = \"{FILE_KEY}\"\n"),
    )?;
    let added = device
        .run_with(
            &vars_with(&[("MEARI_S3_ACCESS_KEY_ID", Some(ACCESS_KEY))]),
            &["vault", "add", VAULT, path_str(device.vault_dir())?],
        )
        .await?;
    expect_ok(&added, "vault add without a key pair")?;
    let record = device.index()?.get_vault(VAULT)?.ok_or("not registered")?;
    assert_eq!(record.remote, RemoteIdentity::new(ENDPOINT, BUCKET));
    Ok(())
}

#[tokio::test]
async fn missing_settings_name_every_place_to_set_them() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    let output = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    for name in [
        "MEARI_S3_ENDPOINT",
        "MEARI_S3_BUCKET",
        "MEARI_S3_ACCESS_KEY_ID",
        "MEARI_S3_SECRET_ACCESS_KEY",
        "meari setup",
    ] {
        assert!(output.stderr.contains(name), "{name}: {output:?}");
    }
    assert!(output.opened.is_empty(), "no store was opened");
    Ok(())
}

#[tokio::test]
async fn gc_reads_the_settings_of_its_state_folder() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    // A grace under 60 s is refused, from the file as from the argument.
    write_config(&device, "[gc]\ngrace = \"30s\"\n")?;
    let output = device.run(&["gc", "--dry-run"]).await?;
    expect_file_error(&output, &config_path(&device), Some(2))?;

    // The argument wins over the file's value.
    write_config(&device, "[gc]\ngrace = \"8d\"\n")?;
    let output = device.run(&["gc", "--dry-run", "--gc-grace", "7d"]).await?;
    expect_ok(&output, "gc with an argument")?;
    let mut left: Vec<String> = std::fs::read_dir(device.state_dir())?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    left.sort();
    assert_eq!(left, ["config.toml"], "meari gc keeps no local state");
    Ok(())
}

#[tokio::test]
async fn safety_settings_from_config_reach_sync_and_config_output() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(
        &device,
        &format!(
            "{}\n[safety]\nmax_batch_create_count = 3\nmax_batch_upload_bytes = \"1MiB\"\nmax_batch_delete_count = 10\n",
            full_config()
        ),
    )?;
    write_credentials(&device, FILE_KEY, SECRET)?;

    let keys = shown(&device, &NO_VARS).await?;
    expect_key(&keys, "safety.max_batch_create_count", "3", "file")?;
    expect_key(&keys, "safety.max_batch_upload_bytes", "1MiB", "file")?;
    expect_key(&keys, "safety.max_batch_delete_count", "10", "file")?;

    let added = device
        .run_with(
            &NO_VARS,
            &["vault", "add", VAULT, path_str(device.vault_dir())?],
        )
        .await?;
    expect_ok(&added, "vault add")?;
    for idx in 0..4 {
        std::fs::write(device.vault_dir().join(format!("item-{idx}.txt")), b"hello")?;
    }

    let synced = device.run_with(&NO_VARS, &["sync", VAULT]).await?;
    assert_eq!(
        synced.code, EXIT_NEEDS_APPROVAL,
        "4 created files exceed safety.max_batch_create_count = 3: {synced:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors in the files

#[tokio::test]
async fn file_errors_name_the_file_and_line_without_printing_secrets() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    let cases: Vec<(String, usize)> = vec![
        ("device_name = \"pc-a\"\ncolour = \"blue\"\n".to_owned(), 2),
        (
            format!("device_name = \"pc-a\"\n\n[remote]\nsecret_access_key = \"{SECRET}\"\n"),
            4,
        ),
        (
            format!("[remote]\nendpoint = \"{ENDPOINT}\"\naccess_key_id = \"{SECRET}\"\n"),
            3,
        ),
        ("[daemon]\npoll_interval = 0\n".to_owned(), 2),
        ("[daemon]\n\nhttp_port = 80\n".to_owned(), 3),
        ("[daemon]\nhttp_port = \"47700\"\n".to_owned(), 2),
        ("[trash]\nretention = \"30x\"\n".to_owned(), 2),
        ("[daemon]\nlog_max_size = \"1000B\"\n".to_owned(), 2),
        ("[gc]\ninterval = \"30s\"\n".to_owned(), 2),
        ("[remote]\nendpoint = \n".to_owned(), 2),
        // M6-c-02: empty strings are refused where they are written.
        ("[remote]\nbucket = \"\"\n".to_owned(), 2),
        ("[remote]\nendpoint = \" \"\n".to_owned(), 2),
        ("device_name = \"\"\n".to_owned(), 1),
        ("[remote]\nregion = \"\"\n".to_owned(), 2),
        ("[safety]\nmax_batch_create_count = 0\n".to_owned(), 2),
        ("[safety]\nmax_batch_delete_count = 0\n".to_owned(), 2),
        ("[safety]\nmax_batch_upload_bytes = \"0B\"\n".to_owned(), 2),
        ("[safety]\nmax_batch_create_count = -1\n".to_owned(), 2),
        (
            "[safety]\nmax_batch_create_count = \"2000\"\n".to_owned(),
            2,
        ),
        ("[safety]\nunknown_key = 1\n".to_owned(), 2),
    ];
    for (text, line) in cases {
        write_config(&device, &text)?;
        for args in [&["config"][..], &["sync", VAULT][..]] {
            let output = device.run(args).await?;
            expect_file_error(&output, &config_path(&device), Some(line))
                .map_err(|error| format!("{text:?} with {args:?}: {error}"))?;
        }
    }

    // Not UTF-8, and a byte order mark: the file is named.
    for bytes in [
        b"device_name = \"pc-\xff\"\n".to_vec(),
        b"\xef\xbb\xbfdevice_name = \"pc-a\"\n".to_vec(),
    ] {
        std::fs::write(config_path(&device), &bytes)?;
        let output = device.run(&["config"]).await?;
        expect_file_error(&output, &config_path(&device), None)?;
    }

    // An unknown key in credentials names that file, without its values.
    write_config(&device, &full_config())?;
    let credentials = device.state_dir().join("credentials");
    std::fs::write(
        &credentials,
        format!(
            "access_key_id = \"{FILE_KEY}\"\nsecret_access_key = \"{SECRET}\"\nsecret = \"{SECRET}\"\n"
        ),
    )?;
    private(&credentials)?;
    let output = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    expect_file_error(&output, &credentials, Some(3))?;
    assert!(!output.all_text().contains(FILE_KEY), "{output:?}");
    Ok(())
}

#[tokio::test]
async fn commands_without_settings_ignore_a_broken_config_file() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    device.add().await?;
    write_config(&device, "this is not toml\n")?;

    for args in [&["status"][..], &["inbox"][..], &["vault", "list"][..]] {
        let output = device.run(args).await?;
        expect_ok(&output, &format!("{args:?} with a broken config.toml"))?;
    }
    let removed = device.run(&["vault", "remove", VAULT]).await?;
    expect_ok(&removed, "vault remove with a broken config.toml")?;
    assert!(device.index()?.get_vault(VAULT)?.is_none(), "removed");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn credentials_readable_by_others_are_refused() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(&device, &full_config())?;
    write_credentials(&device, FILE_KEY, SECRET)?;
    let credentials = device.state_dir().join("credentials");
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o644))?;

    let output = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("chmod 600"), "{output:?}");
    assert!(output.opened.is_empty(), "no store was opened");

    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600))?;
    let output = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    expect_ok(&output, "vault remote with private credentials")?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The daemon's log (the real binary)

/// The real binary with `--state-dir <state>` and none of this process's `MEARI_*`, `AWS_*`, or
/// `RUST_LOG` variables.
fn meari(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meari"));
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("MEARI_") || text.starts_with("AWS_") {
            command.env_remove(&name);
        }
    }
    command
        .env_remove("RUST_LOG")
        .arg("--state-dir")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Waits for a daemon that must stop by itself, killing it after 20 s.
fn finished(mut child: Child) -> TestResult<std::process::Output> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            return Err("the daemon did not stop by itself".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child.wait_with_output()?)
}

/// Kills the child when dropped, so a failed test leaves no daemon behind.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // Best effort: the child may already have stopped.
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn a_broken_config_file_is_logged_to_the_log_file_argument() -> TestResult {
    let state = tempfile::tempdir()?;
    let config = state.path().join("config.toml");
    std::fs::write(&config, "[daemon]\nunknown_key = 1\n")?;
    let log = state.path().join("tray-daemon.log");

    let child = meari(state.path())
        .args(["daemon", "--http-port", "0", "--log-file"])
        .arg(&log)
        .spawn()?;
    let output = finished(child)?;
    assert_eq!(
        output.status.code(),
        Some(i32::from(EXIT_ERROR)),
        "{output:?}"
    );
    let logged = std::fs::read_to_string(&log)?;
    assert!(
        logged.contains(&format!("{}:2:", config.display())),
        "the log names the file and line: {logged}"
    );
    Ok(())
}

#[test]
fn the_config_file_log_records_a_failure_after_it_is_read() -> TestResult {
    let state = tempfile::tempdir()?;
    // A relative log file is under the state folder; no access keys anywhere.
    std::fs::write(
        state.path().join("config.toml"),
        format!(
            "device_name = \"pc-a\"\n\n[remote]\nendpoint = \"{ENDPOINT}\"\nbucket = \"{BUCKET}\"\n\n[daemon]\nlog_file = \"logs/daemon.log\"\nlog_max_size = \"1MiB\"\n"
        ),
    )?;
    std::fs::create_dir(state.path().join("logs"))?;

    let child = meari(state.path())
        .args(["daemon", "--http-port", "0"])
        .spawn()?;
    let output = finished(child)?;
    assert_eq!(
        output.status.code(),
        Some(i32::from(EXIT_ERROR)),
        "{output:?}"
    );
    let logged = std::fs::read_to_string(state.path().join("logs").join("daemon.log"))?;
    assert!(
        logged.contains("MEARI_S3_SECRET_ACCESS_KEY"),
        "the log says what is missing: {logged}"
    );
    Ok(())
}

#[test]
fn the_daemon_uses_the_port_and_log_file_of_config_toml() -> TestResult {
    let state = tempfile::tempdir()?;
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port();
    std::fs::write(
        state.path().join("config.toml"),
        format!(
            "device_name = \"pc-a\"\n\n[remote]\nendpoint = \"{ENDPOINT}\"\nbucket = \"{BUCKET}\"\n\n[daemon]\nhttp_port = {port}\nlog_file = \"daemon.log\"\n"
        ),
    )?;
    let credentials = state.path().join("credentials");
    std::fs::write(
        &credentials,
        format!("access_key_id = \"{FILE_KEY}\"\nsecret_access_key = \"{SECRET}\"\n"),
    )?;
    private(&credentials)?;

    let mut daemon = Running(meari(state.path()).arg("daemon").spawn()?);
    let discovery = state.path().join("http.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    let served = loop {
        if let Some(status) = daemon.0.try_wait()? {
            return Err(format!("the daemon stopped: {status}").into());
        }
        if let Ok(bytes) = std::fs::read(&discovery)
            && let Ok(found) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            break found;
        }
        if Instant::now() >= deadline {
            return Err("the daemon wrote no http.json".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        served.get("port").and_then(serde_json::Value::as_u64),
        Some(u64::from(port)),
        "the port from config.toml"
    );
    let log = state.path().join("daemon.log");
    let logged = std::fs::read_to_string(&log)?;
    assert!(logged.contains("starting meari daemon"), "{logged}");
    assert!(!logged.contains(SECRET), "the log holds no secret");
    Ok(())
}

#[tokio::test]
async fn a_log_size_in_the_file_without_a_log_file_is_no_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = new_device(&store)?;
    write_config(&device, "[daemon]\nlog_max_size = \"5MiB\"\n")?;
    let keys = shown(&device, &NO_VARS).await?;
    expect_key(&keys, "daemon.log_max_size", "5MiB", "file")?;
    expect_key(&keys, "daemon.log_file", "-", "not set")?;
    Ok(())
}
