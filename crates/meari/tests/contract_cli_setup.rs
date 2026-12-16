//! Contract tests for `meari setup` (docs/data-spec.md §5 `config.toml` and `credentials`;
//! docs/plans/M6.md "M6-c 설계" c-02 and Z1): it takes the remote and the device name from its
//! arguments, the current files, or prompts; reads the secret key only from standard input (a
//! hidden prompt on a terminal, the first line of a pipe); checks the connection with the new
//! values; and writes both files without losing what a person wrote in `config.toml`.
//! The fake host plays the terminal or the pipe.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use meari::{EXIT_ERROR, EXIT_OK};
use meari_core::index::{RemoteIdentity, StateIndex as _};
use meari_engine::lock::{LOCK_WAIT, lock_daemon};
use meari_storage::memory::InMemoryObjectStore;

use cli_support::{
    ACCESS_KEY, BUCKET, Device, ENDPOINT, Input, Output, SECRET, TestResult, UNREACHABLE_ENDPOINT,
    VAULT, path_str,
};

const OTHER_ENDPOINT: &str = "https://other.r2.example.com";
const OTHER_BUCKET: &str = "other-bucket";
const OLD_KEY: &str = "old-access-key";
const OLD_SECRET: &str = "old-secret-never-printed";

/// Every `MEARI_*` setting variable unset.
const NO_VARS: [(&str, Option<&str>); 7] = [
    ("MEARI_S3_ENDPOINT", None),
    ("MEARI_S3_BUCKET", None),
    ("MEARI_S3_ACCESS_KEY_ID", None),
    ("MEARI_S3_SECRET_ACCESS_KEY", None),
    ("MEARI_S3_REGION", None),
    ("MEARI_S3_ALLOW_HTTP", None),
    ("MEARI_DEVICE_NAME", None),
];

fn config_path(device: &Device) -> PathBuf {
    device.state_dir().join("config.toml")
}

fn credentials_path(device: &Device) -> PathBuf {
    device.state_dir().join("credentials")
}

/// The arguments for a whole setup on the shared remote.
fn full_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "setup",
        "--device-name",
        "pc-a",
        "--endpoint",
        ENDPOINT,
        "--bucket",
        BUCKET,
        "--access-key-id",
        ACCESS_KEY,
    ];
    args.extend_from_slice(extra);
    args
}

async fn setup(device: &Device, args: &[&str], input: Input) -> TestResult<Output> {
    let output = device.run_input(&NO_VARS, args, input).await?;
    for secret in [SECRET, OLD_SECRET] {
        if output.all_text().contains(secret) {
            return Err(format!("a secret key was printed: {output:?}").into());
        }
    }
    Ok(output)
}

fn expect_ok(output: &Output, what: &str) -> TestResult {
    if output.code != EXIT_OK {
        return Err(format!("{what} failed: {output:?}").into());
    }
    Ok(())
}

/// The names in the state folder, sorted.
fn state_files(device: &Device) -> TestResult<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(device.state_dir())?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    names.sort();
    Ok(names)
}

/// Exit 1 and the state folder exactly as it was.
fn expect_refused(device: &Device, output: &Output, before: &[String]) -> TestResult {
    if output.code != EXIT_ERROR || output.stderr.trim().is_empty() {
        return Err(format!("expected exit 1 with a message: {output:?}").into());
    }
    let after = state_files(device)?;
    if after != before {
        return Err(format!("the state folder changed: {before:?} -> {after:?}").into());
    }
    Ok(())
}

/// What `meari config` shows for `key`, as `(value, source)`.
async fn shown(device: &Device, key: &str) -> TestResult<(String, String)> {
    let output = device.run_with(&NO_VARS, &["config"]).await?;
    expect_ok(&output, "meari config")?;
    let prefix = format!("{key} = ");
    let line = output
        .stdout
        .lines()
        .find(|line| line.starts_with(&prefix))
        .ok_or_else(|| format!("no {key} in {output:?}"))?;
    let rest = line.get(prefix.len()..).unwrap_or_default();
    let (value, source) = rest
        .rsplit_once(" (")
        .and_then(|(value, source)| Some((value, source.strip_suffix(')')?)))
        .ok_or_else(|| format!("no source on {line:?}"))?;
    Ok((value.to_owned(), source.to_owned()))
}

async fn expect_file_value(device: &Device, key: &str, value: &str) -> TestResult {
    let (shown_value, source) = shown(device, key).await?;
    if shown_value != value || source != "file" {
        return Err(format!("{key}: expected {value} (file), got {shown_value} ({source})").into());
    }
    Ok(())
}

/// The credentials file holds exactly this pair.
fn expect_credentials(device: &Device, key: &str, secret: &str) -> TestResult {
    let parsed: toml::Table = toml::from_str(&std::fs::read_to_string(credentials_path(device))?)?;
    let get = |name: &str| {
        parsed
            .get(name)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    if get("access_key_id").as_deref() != Some(key)
        || get("secret_access_key").as_deref() != Some(secret)
    {
        return Err(format!(
            "credentials hold another pair (keys {:?})",
            parsed.keys().collect::<Vec<_>>()
        )
        .into());
    }
    if parsed.len() != 2 {
        return Err(format!(
            "credentials hold other keys: {:?}",
            parsed.keys().collect::<Vec<_>>()
        )
        .into());
    }
    Ok(())
}

#[cfg(unix)]
fn expect_private(path: &Path) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(format!("{} has mode {mode:o}", path.display()).into());
    }
    Ok(())
}

#[cfg(not(unix))]
#[expect(clippy::unnecessary_wraps, reason = "the Unix version can fail")]
fn expect_private(_path: &Path) -> TestResult {
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// A pipe: arguments and the secret on the first line

#[tokio::test]
async fn arguments_and_a_piped_secret_set_up_a_new_device() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // PowerShell pipes end lines with CRLF.
    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\r\n")),
    )
    .await?;
    expect_ok(&output, "setup")?;
    assert!(
        output.prompts.is_empty(),
        "a pipe is never prompted: {output:?}"
    );
    assert_eq!(
        state_files(&device)?,
        ["config.toml", "credentials"],
        "both files and nothing else (no temporary file, no state database)"
    );
    expect_credentials(&device, ACCESS_KEY, SECRET)?;
    expect_private(&credentials_path(&device))?;
    for (key, value) in [
        ("device_name", "pc-a"),
        ("remote.endpoint", ENDPOINT),
        ("remote.bucket", BUCKET),
    ] {
        expect_file_value(&device, key, value).await?;
    }
    let generated = std::fs::read_to_string(config_path(&device))?;
    for example in [
        "# [safety]",
        "# max_batch_create_count = 2000",
        "# max_batch_upload_bytes = \"2GiB\"",
        "# max_batch_delete_count = 200",
    ] {
        assert!(
            generated.contains(example),
            "new config.toml missing {example:?}:\n{generated}"
        );
    }
    let opened = output
        .opened
        .first()
        .ok_or("the connection was not checked")?;
    assert_eq!(opened.endpoint, ENDPOINT);
    assert!(opened.secret_matches, "the check used the piped secret");

    // Commands now run from the files alone.
    let listed = device.run_with(&NO_VARS, &["vault", "remote"]).await?;
    expect_ok(&listed, "vault remote after setup")?;
    let opened = listed.opened.first().ok_or("no store was opened")?;
    assert_eq!(opened.access_key_id, ACCESS_KEY);
    assert!(opened.secret_matches, "no \\r in the saved secret");
    Ok(())
}

#[tokio::test]
async fn a_pipe_missing_a_value_or_the_secret_changes_nothing() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let before = state_files(&device)?;

    let no_bucket = setup(
        &device,
        &[
            "setup",
            "--device-name",
            "pc-a",
            "--endpoint",
            ENDPOINT,
            "--access-key-id",
            ACCESS_KEY,
        ],
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_refused(&device, &no_bucket, &before)?;
    assert!(no_bucket.stderr.contains("--bucket"), "{no_bucket:?}");

    for piped in ["", "\n", "\r\n"] {
        let output = setup(&device, &full_args(&[]), Input::piped(piped)).await?;
        expect_refused(&device, &output, &before).map_err(|error| format!("{piped:?}: {error}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_connection_check_saves_nothing_unless_skipped() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let before = state_files(&device)?;
    let args = [
        "setup",
        "--device-name",
        "pc-a",
        "--endpoint",
        UNREACHABLE_ENDPOINT,
        "--bucket",
        BUCKET,
        "--access-key-id",
        ACCESS_KEY,
    ];

    let failed = setup(&device, &args, Input::piped(&format!("{SECRET}\n"))).await?;
    expect_refused(&device, &failed, &before)?;

    let mut skipped_args = args.to_vec();
    skipped_args.push("--no-check");
    let skipped = setup(&device, &skipped_args, Input::piped(&format!("{SECRET}\n"))).await?;
    expect_ok(&skipped, "setup --no-check")?;
    expect_file_value(&device, "remote.endpoint", UNREACHABLE_ENDPOINT).await?;
    Ok(())
}

#[tokio::test]
async fn the_check_uses_the_new_values_and_names_overriding_variables() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // The environment still points at the old remote.
    let vars = [
        ("MEARI_S3_ENDPOINT", Some(ENDPOINT)),
        ("MEARI_S3_BUCKET", Some(BUCKET)),
        ("MEARI_S3_ACCESS_KEY_ID", None),
        ("MEARI_S3_SECRET_ACCESS_KEY", None),
        ("MEARI_DEVICE_NAME", None),
    ];
    let output = device
        .run_input(
            &vars,
            &[
                "setup",
                "--device-name",
                "pc-a",
                "--endpoint",
                OTHER_ENDPOINT,
                "--bucket",
                OTHER_BUCKET,
                "--access-key-id",
                ACCESS_KEY,
            ],
            Input::piped(&format!("{SECRET}\n")),
        )
        .await?;
    expect_ok(&output, "setup")?;
    let opened = output
        .opened
        .first()
        .ok_or("the connection was not checked")?;
    assert_eq!(
        opened.endpoint, OTHER_ENDPOINT,
        "the check used the new endpoint"
    );
    assert_eq!(opened.bucket, OTHER_BUCKET);
    for name in ["MEARI_S3_ENDPOINT", "MEARI_S3_BUCKET"] {
        assert!(
            output.stdout.contains(name),
            "{name} overrides the file: {output:?}"
        );
    }
    assert!(!output.all_text().contains(SECRET), "{output:?}");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// A terminal: prompts, Enter keeps, the secret last

#[tokio::test]
async fn a_terminal_is_asked_for_missing_values_and_the_secret_last() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let input = Input::terminal(
        &[
            Some("pc-a\n"),
            Some(&format!("{ENDPOINT}\n")),
            Some(&format!("{BUCKET}\r\n")),
            Some(&format!("{ACCESS_KEY}\n")),
        ],
        &[Some(SECRET)],
    );
    let output = setup(&device, &["setup"], input).await?;
    expect_ok(&output, "setup on a terminal")?;
    assert_eq!(output.prompts.len(), 5, "{:?}", output.prompts);
    assert!(
        output
            .prompts
            .last()
            .is_some_and(|prompt| prompt.starts_with("secret: ")),
        "the hidden prompt comes last: {:?}",
        output.prompts
    );
    assert!(
        output
            .prompts
            .iter()
            .take(4)
            .all(|prompt| prompt.starts_with("line: ")),
        "{:?}",
        output.prompts
    );
    expect_credentials(&device, ACCESS_KEY, SECRET)?;
    expect_file_value(&device, "remote.bucket", BUCKET).await?;
    Ok(())
}

#[tokio::test]
async fn enter_keeps_the_current_values_and_the_secret() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let first = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&first, "first setup")?;

    let input = Input::terminal(
        &[Some("\n"), Some("\n"), Some("\r\n"), Some("\n")],
        &[Some("")],
    );
    let again = setup(&device, &["setup"], input).await?;
    expect_ok(&again, "setup keeping everything")?;
    let shows_current = again.prompts.iter().any(|prompt| prompt.contains(BUCKET));
    assert!(
        shows_current,
        "prompts show the current values: {:?}",
        again.prompts
    );
    assert!(
        again.prompts.iter().all(|prompt| !prompt.contains(SECRET)),
        "{:?}",
        again.prompts
    );
    expect_credentials(&device, ACCESS_KEY, SECRET)?;
    expect_file_value(&device, "remote.bucket", BUCKET).await?;
    expect_file_value(&device, "device_name", "pc-a").await?;
    Ok(())
}

#[tokio::test]
async fn an_empty_secret_is_refused_unless_the_same_key_pair_is_kept() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());

    // A new device has no secret to keep.
    let fresh = Device::new("pc-a", &store)?;
    let before = state_files(&fresh)?;
    let input = Input::terminal(&[], &[Some("")]);
    let output = setup(&fresh, &full_args(&[]), input).await?;
    expect_refused(&fresh, &output, &before)?;

    // A new access key id must come with its own secret.
    let device = Device::new("pc-b", &store)?;
    std::fs::write(
        credentials_path(&device),
        format!("access_key_id = \"{OLD_KEY}\"\nsecret_access_key = \"{OLD_SECRET}\"\n"),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            credentials_path(&device),
            std::fs::Permissions::from_mode(0o600),
        )?;
    }
    let before = state_files(&device)?;
    let input = Input::terminal(&[], &[Some("")]);
    let output = setup(&device, &full_args(&[]), input).await?;
    expect_refused(&device, &output, &before)?;
    expect_credentials(&device, OLD_KEY, OLD_SECRET)?;
    Ok(())
}

#[tokio::test]
async fn end_of_input_at_any_prompt_cancels_without_saving() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let before = state_files(&device)?;
    let cases = [
        Input::terminal(&[None], &[]),
        Input::terminal(&[Some("pc-a\n"), None], &[]),
        Input::terminal(
            &[
                Some("pc-a\n"),
                Some(&format!("{ENDPOINT}\n")),
                Some(&format!("{BUCKET}\n")),
                Some(&format!("{ACCESS_KEY}\n")),
            ],
            &[None],
        ),
    ];
    for input in cases {
        let output = setup(&device, &["setup"], input.clone()).await?;
        expect_refused(&device, &output, &before).map_err(|error| format!("{input:?}: {error}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Notices

#[tokio::test]
async fn a_running_daemon_is_told_to_restart() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&output, "setup with a daemon")?;
    assert!(output.stdout.contains("restart the daemon"), "{output:?}");
    drop(lock);

    let quiet = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&quiet, "setup without a daemon")?;
    assert!(!quiet.stdout.contains("restart the daemon"), "{quiet:?}");
    Ok(())
}

#[tokio::test]
async fn vaults_of_another_remote_are_named() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // Registered with the environment's remote (ENDPOINT, BUCKET).
    device.add().await?;
    let output = setup(
        &device,
        &[
            "setup",
            "--device-name",
            "pc-a",
            "--endpoint",
            OTHER_ENDPOINT,
            "--bucket",
            OTHER_BUCKET,
            "--access-key-id",
            ACCESS_KEY,
        ],
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&output, "setup with another remote")?;
    assert!(
        output.stdout.contains(VAULT),
        "the vault is named: {output:?}"
    );

    let same = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&same, "setup with the same remote")?;
    assert!(
        !same.stdout.contains(VAULT),
        "no warning for the same remote: {same:?}"
    );
    let record = device
        .index()?
        .get_vault(VAULT)?
        .ok_or("the registration is kept")?;
    assert_eq!(
        record.remote,
        RemoteIdentity::new(ENDPOINT, BUCKET),
        "setup changes no registration"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Editing an existing config.toml (Z1)

#[tokio::test]
async fn comments_and_other_keys_survive_an_edit() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let original = "\
# Meari settings, written by hand
device_name = \"pc#1\"   # the # inside quotes is no comment

[remote]
# where the vaults live
endpoint = \"https://old.r2.example.com\" # old account
bucket = \"old\" # keep this comment

[daemon]
poll_interval = 30 # seconds

[safety]
max_batch_create_count = 5000 # bulk import
max_batch_upload_bytes = \"4GiB\"
max_batch_delete_count = 300
";
    std::fs::write(config_path(&device), original)?;
    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&output, "setup editing config.toml")?;

    let edited = std::fs::read_to_string(config_path(&device))?;
    for kept in [
        "# Meari settings, written by hand",
        "# the # inside quotes is no comment",
        "# where the vaults live",
        "# old account",
        "# keep this comment",
        "poll_interval = 30 # seconds",
        "max_batch_create_count = 5000 # bulk import",
    ] {
        assert!(edited.contains(kept), "lost {kept:?}:\n{edited}");
    }
    assert!(
        !edited.contains("old.r2.example.com"),
        "the old endpoint is replaced:\n{edited}"
    );
    expect_file_value(&device, "device_name", "pc-a").await?;
    expect_file_value(&device, "remote.endpoint", ENDPOINT).await?;
    expect_file_value(&device, "remote.bucket", BUCKET).await?;
    expect_file_value(&device, "daemon.poll_interval", "30").await?;
    expect_file_value(&device, "safety.max_batch_create_count", "5000").await?;
    expect_file_value(&device, "safety.max_batch_upload_bytes", "4GiB").await?;
    expect_file_value(&device, "safety.max_batch_delete_count", "300").await?;
    Ok(())
}

#[tokio::test]
async fn missing_keys_are_added_in_their_tables_and_crlf_stays() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // No device_name and no [remote]; Windows line endings.
    std::fs::write(
        config_path(&device),
        "# daemon settings\r\n[daemon]\r\nhttp_port = 47800\r\n",
    )?;
    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_ok(&output, "setup adding keys")?;

    let edited = std::fs::read_to_string(config_path(&device))?;
    assert!(edited.contains("# daemon settings"), "{edited}");
    let lone_newlines = edited
        .char_indices()
        .filter(|&(index, character)| {
            character == '\n'
                && !edited
                    .get(..index)
                    .is_some_and(|before| before.ends_with('\r'))
        })
        .count();
    assert_eq!(lone_newlines, 0, "every line ends with CRLF:\n{edited:?}");
    expect_file_value(&device, "device_name", "pc-a").await?;
    expect_file_value(&device, "remote.endpoint", ENDPOINT).await?;
    expect_file_value(&device, "remote.bucket", BUCKET).await?;
    expect_file_value(&device, "daemon.http_port", "47800").await?;
    Ok(())
}

#[tokio::test]
async fn a_shape_the_edit_cannot_handle_is_left_alone() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    // The remote is an inline table, so a new bucket key has no table to go into.
    let original = format!("device_name = \"pc-a\"\nremote = {{ endpoint = \"{ENDPOINT}\" }}\n");
    std::fs::write(config_path(&device), &original)?;
    let before = state_files(&device)?;

    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_refused(&device, &output, &before)?;
    assert!(
        output.stderr.contains(path_str(&config_path(&device))?),
        "the file is named: {output:?}"
    );
    assert_eq!(
        std::fs::read_to_string(config_path(&device))?,
        original,
        "unchanged"
    );
    Ok(())
}

#[tokio::test]
async fn a_broken_config_file_is_not_overwritten() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    std::fs::write(config_path(&device), "device_name = \n")?;
    let before = state_files(&device)?;
    let output = setup(
        &device,
        &full_args(&[]),
        Input::piped(&format!("{SECRET}\n")),
    )
    .await?;
    expect_refused(&device, &output, &before)?;
    assert!(
        output
            .stderr
            .contains(&format!("{}:1:", config_path(&device).display())),
        "{output:?}"
    );
    assert_eq!(
        std::fs::read_to_string(config_path(&device))?,
        "device_name = \n"
    );
    Ok(())
}
