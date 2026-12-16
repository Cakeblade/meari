//! Contract tests for M7-c-02 CLI exclusion rules and hold-path exclusion
//! (docs/modules/frontend/interface.md §5②·§7①②; docs/plans/M7.md "M7-c 설계 (v2)" c-02).
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_OK, EXIT_USAGE};
use meari_core::api::HttpDiscovery;
use meari_core::builtin::MAX_EXCLUSION_RULES;
use meari_core::index::{
    ConflictCopyRecord, IssueInbox as _, IssueKind, IssueResolution, RoundRecord, StateIndex as _,
};
use meari_engine::daemon::outcome::CONFLICT_COPY_DETAIL;
use meari_engine::lock::{LOCK_WAIT, LockGuard, lock_daemon};
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use cli_support::{
    Device, Output, TestResult, VAULT, eventually, path_str, remote_files, run_meari, state_args,
};

const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

async fn quick(device: &Device, args: &[&str]) -> TestResult<Output> {
    tokio::time::timeout(Duration::from_secs(15), device.run(args))
        .await
        .map_err(|_| "the command did not return within 15 s")?
}

async fn run_no_env(
    store: &Arc<InMemoryObjectStore>,
    state_dir: &Path,
    args: &[&str],
) -> TestResult<Output> {
    tokio::time::timeout(
        Duration::from_secs(15),
        run_meari(store, HashMap::new(), state_args(state_dir, args)),
    )
    .await
    .map_err(|_| "the command did not return within 15 s")?
}

fn expect_ok(output: &Output) -> TestResult {
    if output.code != EXIT_OK {
        return Err(format!("expected exit 0: {output:?}").into());
    }
    Ok(())
}

fn expect_failed(output: &Output, mentions: &str) -> TestResult {
    if output.code != EXIT_ERROR {
        return Err(format!("expected exit 1: {output:?}").into());
    }
    if !mentions.is_empty() && !output.stderr.contains(mentions) {
        return Err(format!("expected stderr mentioning {mentions:?}: {output:?}").into());
    }
    if output.all_text().contains(TOKEN) {
        return Err("the token was printed".into());
    }
    Ok(())
}

fn hold_record(at_ms: i64, token: &str, target_path: &str, excludable: bool) -> RoundRecord {
    RoundRecord::NeedsApproval {
        at_ms,
        token: token.to_owned(),
        target_path: target_path.to_owned(),
        detail: format!("mass create: 501 entries under {target_path}"),
        excludable,
    }
}

fn open_issue_id(device: &Device, vault_id: &str, kind: IssueKind) -> TestResult<i64> {
    let mut found: Vec<_> = device
        .index()?
        .list_issues(false)?
        .into_iter()
        .filter(|issue| issue.vault_id == vault_id && issue.kind == kind)
        .collect();
    match (found.pop(), found.is_empty()) {
        (Some(issue), true) => Ok(issue.issue_id),
        (other, _) => Err(format!("expected one open {kind:?} issue: {other:?}").into()),
    }
}

async fn alongside_daemon(device: &Device, body: impl AsyncFnOnce() -> TestResult) -> TestResult {
    let stop = CancellationToken::new();
    let daemon = device.run_until(&["daemon", "--http-port", "0"], stop.clone());
    let driver = async {
        let result = body().await;
        stop.cancel();
        result
    };
    let (output, checked) = tokio::join!(daemon, driver);
    let output = output?;
    match checked {
        Ok(()) if output.code == EXIT_OK => Ok(()),
        Ok(()) => Err(format!("the daemon failed: {output:?}").into()),
        Err(error) => Err(format!("{error}; the daemon said {output:?}").into()),
    }
}

async fn wait_daemon_ready(device: &Device) -> TestResult<HttpDiscovery> {
    let path = device.state_dir().join("http.json");
    let mut found = None;
    eventually("the daemon writes http.json", WAIT, async || {
        found = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HttpDiscovery>(&bytes).ok())
            .filter(|discovery| discovery.pid == std::process::id());
        Ok(found.is_some())
    })
    .await?;
    eventually("the daemon records a round", WAIT, async || {
        Ok(device
            .index()?
            .get_vault(VAULT)?
            .is_some_and(|vault| vault.last_synced_at_ms.is_some()))
    })
    .await?;
    found.ok_or_else(|| "no discovery file".into())
}

async fn spawn_fake_error_daemon(
    state_dir: &Path,
    status_line: &str,
    body: String,
) -> TestResult<(
    LockGuard,
    tokio::task::JoinHandle<Result<String, Box<dyn std::error::Error + Send + Sync>>>,
)> {
    let lock = lock_daemon(state_dir, LOCK_WAIT)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    std::fs::write(
        state_dir.join("http.json"),
        format!(
            r#"{{"port":{port},"pid":{},"started_at_ms":0}}"#,
            std::process::id()
        ),
    )?;
    std::fs::write(state_dir.join("api.token"), TOKEN)?;
    let response = format!(
        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut head = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !String::from_utf8_lossy(&head).contains("\r\n\r\n") {
            let read = stream.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(buffer.get(..read).ok_or("read past buffer")?);
        }
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(String::from_utf8(head)?)
    });
    Ok((lock, handle))
}

// ---------------------------------------------------------------------------------------------
// 1. `meari vault add --no-default-filter`

#[tokio::test]
async fn vault_add_no_default_filter_stores_filter_preset_false() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let second_dir = tempfile::tempdir()?;

    let added_off = quick(
        &device,
        &[
            "vault",
            "add",
            VAULT,
            path_str(device.vault_dir())?,
            "--no-default-filter",
        ],
    )
    .await?;
    expect_ok(&added_off)?;

    let added_on = quick(
        &device,
        &["vault", "add", "notes", path_str(second_dir.path())?],
    )
    .await?;
    expect_ok(&added_on)?;

    let index = device.index()?;
    let papers = index.get_vault(VAULT)?.ok_or("papers missing")?;
    let notes = index.get_vault("notes")?.ok_or("notes missing")?;
    assert!(!papers.filter_preset, "expected filter_preset == false");
    assert!(notes.filter_preset, "expected filter_preset == true");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2. `meari vault exclude <id>` read

#[tokio::test]
async fn vault_exclude_read_works_without_remote_settings_and_validates_vault() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let fresh = Device::new("pc-a", &store)?;

    let missing = run_no_env(&store, fresh.state_dir(), &["vault", "exclude", VAULT]).await?;
    expect_failed(&missing, "not registered")?;
    let invalid = run_no_env(&store, fresh.state_dir(), &["vault", "exclude", "Papers"]).await?;
    expect_failed(&invalid, "")?;
    assert!(
        !fresh.state_dir().join("state.db").exists(),
        "reading against an empty state dir must not create state.db"
    );

    let device = Device::new("pc-a", &store)?;
    device.add().await?;

    let empty = run_no_env(&store, device.state_dir(), &["vault", "exclude", VAULT]).await?;
    expect_ok(&empty)?;
    assert_eq!(
        empty.stdout.lines().collect::<Vec<_>>(),
        ["default filter: on", "no user exclusion rules"]
    );

    let index = device.index()?;
    index.add_exclusion(VAULT, "zeta.tmp")?;
    index.add_exclusion(VAULT, "/alpha")?;
    index.set_filter_preset(VAULT, false)?;

    let listed = run_no_env(&store, device.state_dir(), &["vault", "exclude", VAULT]).await?;
    expect_ok(&listed)?;
    assert_eq!(
        listed.stdout.lines().collect::<Vec<_>>(),
        ["default filter: off", "/alpha", "zeta.tmp"]
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 3. `meari vault exclude` clap edge cases, offline writes, online daemon, and errors

#[tokio::test]
async fn vault_exclude_clap_handles_reserved_ids_hyphen_patterns_and_state_dir() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let add_dir = tempfile::tempdir()?;
    let help_dir = tempfile::tempdir()?;
    let dash_dir = tempfile::tempdir()?;

    expect_ok(&quick(&device, &["vault", "add", "add", path_str(add_dir.path())?]).await?)?;
    expect_ok(
        &quick(
            &device,
            &["vault", "add", "help", path_str(help_dir.path())?],
        )
        .await?,
    )?;
    expect_ok(
        &quick(
            &device,
            &["vault", "add", "--", "-notes", path_str(dash_dir.path())?],
        )
        .await?,
    )?;

    // Reading vaults whose IDs collide with action words or start with `-`.
    for args in [
        &["vault", "exclude", "add"][..],
        &["vault", "exclude", "help"][..],
        &["vault", "exclude", "--", "-notes"][..],
    ] {
        let out = quick(&device, args).await?;
        expect_ok(&out)?;
        assert!(out.stdout.contains("default filter: on"), "{out:?}");
    }

    // Writing with reserved vault IDs and hyphen-prefixed patterns.
    expect_ok(&quick(&device, &["vault", "exclude", "add", "add", "--", "-dash"]).await?)?;
    expect_ok(&quick(&device, &["vault", "exclude", "help", "add", "*.log"]).await?)?;
    expect_ok(
        &quick(
            &device,
            &["vault", "exclude", "--", "-notes", "add", "-dash"],
        )
        .await?,
    )?;

    // Global `--state-dir` placed after the subcommand arguments.
    let argv: Vec<OsString> = vec![
        OsString::from("meari"),
        OsString::from("vault"),
        OsString::from("exclude"),
        OsString::from("add"),
        OsString::from("add"),
        OsString::from("build_out"),
        OsString::from("--state-dir"),
        device.state_dir().as_os_str().to_owned(),
    ];
    expect_ok(&run_meari(&store, HashMap::new(), argv).await?)?;

    let index = device.index()?;
    assert_eq!(index.list_exclusions("add")?, vec!["-dash", "build_out"]);
    assert_eq!(index.list_exclusions("help")?, vec!["*.log"]);
    assert_eq!(index.list_exclusions("-notes")?, vec!["-dash"]);

    // Invalid default-filter mode and missing value are usage errors.
    let bad_mode = quick(
        &device,
        &["vault", "exclude", "add", "default-filter", "yes"],
    )
    .await?;
    assert_eq!(bad_mode.code, EXIT_USAGE, "{bad_mode:?}");
    let missing_val = quick(&device, &["vault", "exclude", "add", "add"]).await?;
    assert_eq!(missing_val.code, EXIT_USAGE, "{missing_val:?}");
    Ok(())
}

#[tokio::test]
async fn vault_exclude_offline_modifies_db_without_remote_settings_and_enforces_limits()
-> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let fresh = Device::new("pc-a", &store)?;
    let missing = run_no_env(
        &store,
        fresh.state_dir(),
        &["vault", "exclude", VAULT, "add", "*.log"],
    )
    .await?;
    expect_failed(&missing, "not registered")?;
    assert!(
        !fresh.state_dir().join("state.db").exists(),
        "offline write against an empty state dir must not create state.db"
    );

    let device = Device::new("pc-a", &store)?;
    device.add().await?;

    // Normalize, add idempotently, reject invalid rules, toggle default filter, remove idempotently.
    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "add", "/project/build_out"],
        )
        .await?,
    )?;
    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "add", "project/build_out"],
        )
        .await?,
    )?;
    assert_eq!(
        device.index()?.list_exclusions(VAULT)?,
        vec!["project/build_out"]
    );

    for bad in ["/project/build_out/", "a//b"] {
        let out = run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "add", bad],
        )
        .await?;
        expect_failed(&out, "")?;
    }

    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "default-filter", "off"],
        )
        .await?,
    )?;
    assert!(
        !device
            .index()?
            .get_vault(VAULT)?
            .ok_or("vault")?
            .filter_preset
    );
    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "default-filter", "on"],
        )
        .await?,
    )?;
    assert!(
        device
            .index()?
            .get_vault(VAULT)?
            .ok_or("vault")?
            .filter_preset
    );

    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "remove", "/project/build_out"],
        )
        .await?,
    )?;
    expect_ok(
        &run_no_env(
            &store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "remove", "nonexistent"],
        )
        .await?,
    )?;
    assert_eq!(
        device.index()?.list_exclusions(VAULT)?,
        Vec::<String>::new()
    );
    check_offline_exclusion_limit(&store, &device).await?;
    Ok(())
}

async fn check_offline_exclusion_limit(
    store: &Arc<InMemoryObjectStore>,
    device: &Device,
) -> TestResult {
    // 500-rule limit: adding a 501st distinct rule fails, re-adding an existing one succeeds.
    let index = device.index()?;
    for idx in 0..MAX_EXCLUSION_RULES {
        index.add_exclusion(VAULT, &format!("rule-{idx:03}"))?;
    }
    let overflow = run_no_env(
        store,
        device.state_dir(),
        &["vault", "exclude", VAULT, "add", "rule-overflow"],
    )
    .await?;
    expect_failed(&overflow, "")?;
    expect_ok(
        &run_no_env(
            store,
            device.state_dir(),
            &["vault", "exclude", VAULT, "add", "rule-000"],
        )
        .await?,
    )?;

    let unknown = run_no_env(
        store,
        device.state_dir(),
        &["vault", "exclude", "ghost", "add", "*.log"],
    )
    .await?;
    expect_failed(&unknown, "not registered")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vault_exclude_online_wakes_daemon_and_handles_transitional_and_token_redaction()
-> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    device.index()?.add_exclusion(VAULT, "/hidden.txt")?;
    device.write("a.txt", b"visible")?;
    device.write("hidden.txt", b"secret-until-unexcluded")?;

    alongside_daemon(&device, async || {
        wait_daemon_ready(&device).await?;
        let before = remote_files(&store, VAULT).await?;
        if !before.contains("a.txt") || before.contains("hidden.txt") {
            return Err(format!("unexpected initial remote files: {before:?}").into());
        }

        // Remove the rule through the running daemon: it must wake the loop and upload hidden.txt.
        expect_ok(
            &quick(
                &device,
                &["vault", "exclude", VAULT, "remove", "/hidden.txt"],
            )
            .await?,
        )?;
        eventually("hidden.txt uploaded after rule removal", WAIT, async || {
            Ok(remote_files(&store, VAULT).await?.contains("hidden.txt"))
        })
        .await?;

        expect_ok(
            &quick(
                &device,
                &["vault", "exclude", VAULT, "default-filter", "off"],
            )
            .await?,
        )?;
        if device
            .index()?
            .get_vault(VAULT)?
            .ok_or("vault")?
            .filter_preset
        {
            return Err("default filter stayed on".into());
        }

        expect_ok(&quick(&device, &["vault", "exclude", VAULT, "add", "*.bak"]).await?)?;
        if device.index()?.list_exclusions(VAULT)? != vec!["*.bak"] {
            return Err("rule *.bak was not stored".into());
        }
        Ok(())
    })
    .await?;

    // Transitional daemon (lock held, no http.json): must refuse and leave DB unchanged.
    let lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
    let transitional = quick(&device, &["vault", "exclude", VAULT, "add", "*.tmp"]).await?;
    expect_failed(&transitional, "try again")?;
    assert_eq!(device.index()?.list_exclusions(VAULT)?, vec!["*.bak"]);
    drop(lock);

    // Fake daemon echoing TOKEN in ApiError.message: CLI must redact TOKEN and not touch DB.
    let body =
        format!(r#"{{"error":"internal","message":"leaked {TOKEN} here","replaced_by":null}}"#);
    let (_lock, answer) =
        spawn_fake_error_daemon(device.state_dir(), "500 Internal Server Error", body).await?;
    let failed = quick(&device, &["vault", "exclude", VAULT, "add", "*.tmp"]).await?;
    expect_failed(&failed, "[redacted]")?;
    assert_eq!(device.index()?.list_exclusions(VAULT)?, vec!["*.bak"]);
    let head = tokio::time::timeout(WAIT, answer)
        .await??
        .map_err(|error| error.to_string())?;
    assert!(
        head.starts_with(&format!(
            "POST /api/v1/vaults/{VAULT}/exclusions/add HTTP/1.1"
        )),
        "{head}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 4. `meari inbox` hint display

#[tokio::test]
async fn inbox_list_shows_exclude_hint_only_for_excludable_holds() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    let notes_dir = tempfile::tempdir()?;
    device.add().await?;
    expect_ok(
        &quick(
            &device,
            &["vault", "add", "notes", path_str(notes_dir.path())?],
        )
        .await?,
    )?;

    let index = device.index()?;
    index.record_round(VAULT, &hold_record(1, "aaaaaaaaaaaa", "build_out", true))?;
    index.record_round("notes", &hold_record(2, "bbbbbbbbbbbb", "", false))?;
    let excludable_id = open_issue_id(&device, VAULT, IssueKind::MassChangeHold)?;
    let non_excludable_id = open_issue_id(&device, "notes", IssueKind::MassChangeHold)?;

    let inbox = quick(&device, &["inbox"]).await?;
    expect_ok(&inbox)?;
    assert!(
        inbox
            .stdout
            .contains(&format!("meari inbox exclude {excludable_id}")),
        "{inbox:?}"
    );
    assert!(
        inbox
            .stdout
            .contains(&format!("meari inbox approve {non_excludable_id}")),
        "{inbox:?}"
    );
    assert!(
        !inbox
            .stdout
            .contains(&format!("meari inbox exclude {non_excludable_id}")),
        "{inbox:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 5. `meari inbox exclude <id>` offline and online

#[tokio::test]
async fn inbox_exclude_offline_and_validation_edges() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let fresh = Device::new("pc-a", &store)?;
    let negative = quick(&fresh, &["inbox", "exclude", "-1"]).await?;
    expect_failed(&negative, "not found")?;
    assert!(
        !fresh.state_dir().join("state.db").exists(),
        "inbox exclude on empty state dir must not create state.db"
    );

    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    let index = device.index()?;

    // Excludable hold -> adds normalized rule, keeps issue open, prints rule and sync notice.
    index.record_round(
        VAULT,
        &hold_record(1, "aaaaaaaaaaaa", "project/build_out", true),
    )?;
    let excludable_id = open_issue_id(&device, VAULT, IssueKind::MassChangeHold)?;
    let excluded = quick(&device, &["inbox", "exclude", &excludable_id.to_string()]).await?;
    expect_ok(&excluded)?;
    assert!(
        excluded.stdout.contains("project/build_out"),
        "{excluded:?}"
    );
    assert!(
        excluded.stdout.to_ascii_lowercase().contains("sync"),
        "{excluded:?}"
    );
    assert_eq!(index.list_exclusions(VAULT)?, vec!["project/build_out"]);
    assert!(
        index
            .get_issue(excludable_id)?
            .ok_or("issue")?
            .resolution
            .is_none(),
        "issue must remain open until re-evaluated"
    );

    // Already approval-requested hold -> error.
    index.request_approval(excludable_id)?;
    let requested = quick(&device, &["inbox", "exclude", &excludable_id.to_string()]).await?;
    expect_failed(&requested, "")?;

    // Superseded hold -> mentions replacement issue ID.
    index.record_round(VAULT, &hold_record(2, "bbbbbbbbbbbb", "other_dir", false))?;
    let non_excludable_id = open_issue_id(&device, VAULT, IssueKind::MassChangeHold)?;
    let superseded = quick(&device, &["inbox", "exclude", &excludable_id.to_string()]).await?;
    expect_failed(&superseded, &format!("#{non_excludable_id}"))?;

    // Non-excludable hold -> error.
    let not_excludable = quick(
        &device,
        &["inbox", "exclude", &non_excludable_id.to_string()],
    )
    .await?;
    expect_failed(&not_excludable, "")?;

    // Non-hold issue (conflict) -> error.
    let conflict_round = RoundRecord::Completed {
        at_ms: 3,
        conflict_copies: vec![ConflictCopyRecord {
            copy_path: "a (pc-b).txt".to_owned(),
            detail: CONFLICT_COPY_DETAIL.to_owned(),
        }],
        trash: None,
        blocked: None,
    };
    index.record_round(VAULT, &conflict_round)?;
    let conflict_id = open_issue_id(&device, VAULT, IssueKind::Conflict)?;
    let conflict_err = quick(&device, &["inbox", "exclude", &conflict_id.to_string()]).await?;
    expect_failed(&conflict_err, "")?;

    // 500-rule limit -> error when adding a distinct hold path.
    index.remove_exclusion(VAULT, "project/build_out")?;
    for idx in 0..MAX_EXCLUSION_RULES {
        index.add_exclusion(VAULT, &format!("rule-{idx:03}"))?;
    }
    index.record_round(VAULT, &hold_record(4, "cccccccccccc", "overflow_dir", true))?;
    let overflow_id = open_issue_id(&device, VAULT, IssueKind::MassChangeHold)?;
    let overflow = quick(&device, &["inbox", "exclude", &overflow_id.to_string()]).await?;
    expect_failed(&overflow, "")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_exclude_online_resolves_hold_reports_replaced_by_and_redacts_token() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    device.write("anchor.txt", b"anchor")?;
    expect_ok(&device.sync().await?)?;

    // Lower the create threshold via config.toml so 6 files under `build_out/` trigger an
    // excludable MassCreate hold quickly.
    std::fs::write(
        device.state_dir().join("config.toml"),
        "[safety]\nmax_batch_create_count = 5\n",
    )?;
    let build_out = device.vault_dir().join("build_out");
    std::fs::create_dir_all(&build_out)?;
    for idx in 0..6 {
        std::fs::write(build_out.join(format!("f{idx:03}.dat")), b"x")?;
    }

    let notes_dir = tempfile::tempdir()?;
    expect_ok(
        &quick(
            &device,
            &["vault", "add", "notes", path_str(notes_dir.path())?],
        )
        .await?,
    )?;

    alongside_daemon(&device, async || {
        wait_daemon_ready(&device).await?;
        let mut hold_id = None;
        eventually("daemon opens excludable MassChangeHold", WAIT, async || {
            hold_id = device
                .index()?
                .list_issues(false)?
                .into_iter()
                .find(|issue| {
                    issue.vault_id == VAULT
                        && issue.kind == IssueKind::MassChangeHold
                        && issue.excludable
                })
                .map(|issue| issue.issue_id);
            Ok(hold_id.is_some())
        })
        .await?;
        let hold_id = hold_id.ok_or("hold issue missing")?;

        let excluded = quick(&device, &["inbox", "exclude", &hold_id.to_string()]).await?;
        expect_ok(&excluded)?;
        if !excluded.stdout.contains(&format!("#{hold_id}")) {
            return Err(format!("stdout missing issue id: {excluded:?}").into());
        }

        eventually("daemon resolves hold to Completed", WAIT, async || {
            Ok(device
                .index()?
                .get_issue(hold_id)?
                .is_some_and(|issue| issue.resolution == Some(IssueResolution::Completed)))
        })
        .await?;
        if device.index()?.list_exclusions(VAULT)? != vec!["/build_out"] {
            return Err("expected /build_out exclusion rule".into());
        }

        // HTTP 409 issue_closed must display replaced_by from the API response.
        let index = device.index()?;
        index.record_round("notes", &hold_record(10, "dddddddddddd", "dir_a", true))?;
        let old_id = open_issue_id(&device, "notes", IssueKind::MassChangeHold)?;
        index.record_round("notes", &hold_record(11, "eeeeeeeeeeee", "dir_b", true))?;
        let new_id = open_issue_id(&device, "notes", IssueKind::MassChangeHold)?;
        let replaced = quick(&device, &["inbox", "exclude", &old_id.to_string()]).await?;
        expect_failed(&replaced, &format!("#{new_id}"))?;
        Ok(())
    })
    .await?;

    // Transitional daemon: must fail with "try again" and not add a rule.
    let pending_id = open_issue_id(&device, "notes", IssueKind::MassChangeHold)?;
    let lock = lock_daemon(device.state_dir(), LOCK_WAIT)?;
    let transitional = quick(&device, &["inbox", "exclude", &pending_id.to_string()]).await?;
    expect_failed(&transitional, "try again")?;
    assert_eq!(
        device.index()?.list_exclusions("notes")?,
        Vec::<String>::new()
    );
    drop(lock);

    // Fake daemon leaking TOKEN: must redact TOKEN.
    let body = format!(r#"{{"error":"internal","message":"token {TOKEN}","replaced_by":null}}"#);
    let (_lock, answer) =
        spawn_fake_error_daemon(device.state_dir(), "500 Internal Server Error", body).await?;
    let failed = quick(&device, &["inbox", "exclude", &pending_id.to_string()]).await?;
    expect_failed(&failed, "[redacted]")?;
    let head = tokio::time::timeout(WAIT, answer)
        .await??
        .map_err(|error| error.to_string())?;
    assert!(
        head.starts_with(&format!("POST /api/v1/inbox/{pending_id}/resolve HTTP/1.1")),
        "{head}"
    );
    Ok(())
}
