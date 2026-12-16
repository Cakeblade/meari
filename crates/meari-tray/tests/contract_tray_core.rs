//! Contract tests for the platform-independent core of `meari-tray` (docs/plans/M4.md "M4-f 설계"
//! and its advisor review, f-01): arguments and the state folder, discovery and the daemon and
//! tray locks, the API token, the tray model (icon state, tooltip, menu, new issues, start
//! failures), the login address check, the daemon command line, and the icon images. These run
//! on Windows and Linux alike.
//! Written by the lead before the implementation; workers must not edit this file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use meari_core::api::{
    ActiveTransfers, DaemonState, DaemonStatusResponse, HttpDiscovery, SessionCodeResponse,
    VaultStatusDto,
};
use meari_core::index::VaultState;
use meari_engine::lock::{LOCK_WAIT, lock_daemon};
use meari_tray::{
    ApiToken, ICON_SIZE, TrayLockError, TrayModel, TrayState, daemon_args, daemon_program,
    daemon_running, discover, icon_rgba, lock_tray, new_issue_message, parse_args, read_token,
    resolve_state_dir, tray_state, validate_login_url,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CODE: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn vault(id: &str, last_error: Option<&str>, watch_error: Option<&str>) -> VaultStatusDto {
    VaultStatusDto {
        vault_id: id.to_owned(),
        local_path: format!("C:\\vaults\\{id}"),
        state: VaultState::Synced,
        last_synced_at_ms: Some(1),
        last_error: last_error.map(str::to_owned),
        watch_error: watch_error.map(str::to_owned),
        hold_issue_id: None,
    }
}

fn status(
    daemon_state: DaemonState,
    open: usize,
    latest: Option<i64>,
    vaults: Vec<VaultStatusDto>,
) -> DaemonStatusResponse {
    DaemonStatusResponse {
        daemon_state,
        unresolved_issue_count: open,
        latest_issue_id: latest,
        active_transfers: ActiveTransfers {
            uploading: 0,
            downloading: 0,
        },
        vaults,
    }
}

fn idle(latest: Option<i64>) -> DaemonStatusResponse {
    status(
        DaemonState::Idle,
        0,
        latest,
        vec![vault("papers", None, None)],
    )
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn os(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

// ---------------------------------------------------------------------------------------------
// Arguments and the state folder (same rules as the CLI, crates/meari/src/state.rs)

/// Arguments, then the expected state folder and `start_daemon`.
type ArgsCase = (&'static [&'static str], Option<PathBuf>, bool);

#[test]
fn arguments_take_the_state_folder_and_start_daemon() {
    let folder = Some(PathBuf::from("D:\\meari"));
    // M4-g f-03: `--start-daemon` is a bare flag, so a logon task can start the daemon with the
    // tray; without it the tray leaves the daemon alone.
    let cases: [ArgsCase; 8] = [
        (&[], None, false),
        (&["--state-dir", "D:\\meari"], folder.clone(), false),
        (&["--state-dir=D:\\meari"], folder.clone(), false),
        (&["--start-daemon"], None, true),
        (
            &["--state-dir", "D:\\meari", "--start-daemon"],
            folder.clone(),
            true,
        ),
        (
            &["--start-daemon", "--state-dir", "D:\\meari"],
            folder.clone(),
            true,
        ),
        (&["--start-daemon", "--state-dir=D:\\meari"], folder, true),
        (&["--start-daemon", "--start-daemon"], None, true),
    ];
    for (input, state_dir, start_daemon) in cases {
        let parsed = parse_args(os(input)).map(|args| (args.state_dir, args.start_daemon));
        assert_eq!(parsed.ok(), Some((state_dir, start_daemon)), "{input:?}");
    }

    for bad in [
        &["--state-dir"][..],
        &["--bogus"][..],
        &["daemon"][..],
        &["--state-dir="][..],
        // The folder value is missing, not "--start-daemon".
        &["--state-dir", "--start-daemon"][..],
        &["--start-daemon=1"][..],
        &["--start-daemon="][..],
        &["start-daemon"][..],
        &["--start"][..],
    ] {
        assert!(parse_args(os(bad)).is_err(), "{bad:?} is refused");
    }
}

#[test]
fn the_state_folder_follows_the_cli_order() -> TestResult {
    let root = tempfile::tempdir()?;
    let flag = root.path().join("from-flag");
    let env_dir = root.path().join("from-env");
    let env_text = env_dir.clone().into_os_string();
    let with_env = |name: &str| (name == "MEARI_STATE_DIR").then(|| env_text.clone());

    assert_eq!(
        resolve_state_dir(Some(flag.clone()), with_env),
        Some(flag),
        "the flag comes first"
    );
    assert_eq!(resolve_state_dir(None, with_env), Some(env_dir));

    let relative = |name: &str| (name == "MEARI_STATE_DIR").then(|| OsString::from("rel/state"));
    let resolved = resolve_state_dir(None, relative).ok_or("a relative variable resolves")?;
    assert!(resolved.is_absolute(), "{}", resolved.display());
    assert!(resolved.ends_with(Path::new("rel").join("state")));
    let relative_flag = resolve_state_dir(Some(PathBuf::from("rel-flag")), |_| None)
        .ok_or("a relative flag resolves")?;
    assert!(relative_flag.is_absolute());

    let empty = |name: &str| (name == "MEARI_STATE_DIR").then(OsString::new);
    let base = root.path().join("base");
    let base_text = base.clone().into_os_string();
    if cfg!(windows) {
        let defaults = |name: &str| match name {
            "MEARI_STATE_DIR" => Some(OsString::new()),
            "LOCALAPPDATA" => Some(base_text.clone()),
            _ => None,
        };
        assert_eq!(
            resolve_state_dir(None, defaults),
            Some(base.join("meari")),
            "an empty variable is ignored; the default is %LOCALAPPDATA%\\meari"
        );
        let relative_base = |name: &str| (name == "LOCALAPPDATA").then(|| OsString::from("rel"));
        assert_eq!(
            resolve_state_dir(None, relative_base),
            None,
            "only an absolute LOCALAPPDATA counts"
        );
    } else {
        let xdg = |name: &str| match name {
            "XDG_DATA_HOME" => Some(base_text.clone()),
            "HOME" => Some(OsString::from("/home/someone")),
            _ => None,
        };
        assert_eq!(resolve_state_dir(None, xdg), Some(base.join("meari")));
        let home = |name: &str| match name {
            "XDG_DATA_HOME" => Some(OsString::from("relative")),
            "HOME" => Some(OsString::from("/home/someone")),
            _ => None,
        };
        assert_eq!(
            resolve_state_dir(None, home),
            Some(PathBuf::from("/home/someone/.local/share/meari"))
        );
    }
    assert_eq!(resolve_state_dir(None, empty), None, "nothing to go by");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Discovery and locks (frontend §2③, daemon §6 "잠금"), cross-checked with the engine

fn write_discovery(state: &Path, port: u16) -> TestResult<HttpDiscovery> {
    let discovery = HttpDiscovery {
        port,
        pid: 4242,
        started_at_ms: 1_000,
    };
    std::fs::write(state.join("http.json"), serde_json::to_vec(&discovery)?)?;
    Ok(discovery)
}

#[test]
fn discovery_trusts_the_file_only_while_the_daemon_lock_is_held() -> TestResult {
    let state = tempfile::tempdir()?;
    assert_eq!(discover(state.path())?, None, "no file, no daemon");
    assert!(!daemon_running(state.path())?);
    assert!(
        !state.path().join("locks").exists(),
        "looking creates nothing"
    );

    let expected = write_discovery(state.path(), 47_700)?;
    assert_eq!(
        discover(state.path())?,
        None,
        "a file left behind without the lock is not trusted"
    );

    let lock = lock_daemon(state.path(), LOCK_WAIT)?;
    assert!(daemon_running(state.path())?);
    assert_eq!(discover(state.path())?, Some(expected));

    std::fs::write(state.path().join("http.json"), b"{not json")?;
    let broken = discover(state.path());
    assert!(
        matches!(&broken, Err(error) if error.kind() == std::io::ErrorKind::InvalidData),
        "{broken:?}"
    );

    drop(lock);
    assert!(!daemon_running(state.path())?);
    assert_eq!(discover(state.path())?, None);
    Ok(())
}

#[test]
fn one_tray_holds_the_tray_lock_at_a_time() -> TestResult {
    let state = tempfile::tempdir()?;
    let first = lock_tray(state.path()).map_err(|error| format!("{error:?}"))?;
    assert!(state.path().join("locks").join(".tray.lock").is_file());
    assert!(
        matches!(lock_tray(state.path()), Err(TrayLockError::Busy)),
        "a second tray sees the lock taken"
    );
    drop(first);
    let again = lock_tray(state.path()).map_err(|error| format!("{error:?}"))?;
    drop(again);
    assert!(
        state.path().join("locks").join(".tray.lock").is_file(),
        "the lock file stays"
    );

    let file = state.path().join("not-a-folder");
    std::fs::write(&file, b"x")?;
    assert!(
        matches!(lock_tray(&file), Err(TrayLockError::Io(_))),
        "other failures are not a busy lock"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The API token (frontend §2④, data-spec §5)

#[test]
fn the_token_is_64_lower_case_hex_digits_and_never_shown() -> TestResult {
    let parsed = ApiToken::parse(&format!("  {TOKEN}\r\n")).map_err(|error| format!("{error}"))?;
    assert_eq!(parsed.expose(), TOKEN, "surrounding whitespace is dropped");
    assert!(
        !format!("{parsed:?}").contains(TOKEN),
        "Debug hides the value"
    );

    for bad in [
        TOKEN.to_ascii_uppercase(),
        TOKEN.get(..63).unwrap_or_default().to_owned(),
        format!("{TOKEN}0"),
        "g".repeat(64),
        String::new(),
    ] {
        assert!(ApiToken::parse(&bad).is_err(), "{bad:?}");
    }

    let state = tempfile::tempdir()?;
    let missing = read_token(state.path())
        .map(|_| ())
        .err()
        .ok_or("no file")?;
    assert!(missing.contains("api.token"), "{missing}");
    let secret_looking = "not-a-token-but-maybe-a-secret";
    std::fs::write(state.path().join("api.token"), secret_looking)?;
    let invalid = read_token(state.path())
        .map(|_| ())
        .err()
        .ok_or("bad file")?;
    assert!(invalid.contains("api.token"), "{invalid}");
    assert!(
        !invalid.contains(secret_looking),
        "the content is never echoed"
    );
    std::fs::write(state.path().join("api.token"), format!("{TOKEN}\n"))?;
    let read = read_token(state.path())?;
    assert_eq!(read.expose(), TOKEN);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Icon state and the tooltip (W6, frontend §5①)

#[test]
fn the_icon_follows_the_daemon_state() {
    assert_eq!(tray_state(None), TrayState::Offline);
    assert_eq!(tray_state(Some(&idle(None))), TrayState::Normal);
    let syncing = status(DaemonState::Syncing, 0, None, Vec::new());
    assert_eq!(tray_state(Some(&syncing)), TrayState::Transferring);
    let attention = status(DaemonState::AttentionRequired, 1, Some(3), Vec::new());
    assert_eq!(tray_state(Some(&attention)), TrayState::Attention);
    let erring = status(
        DaemonState::Idle,
        0,
        None,
        vec![vault("papers", Some("network down"), Some("watch failed"))],
    );
    assert_eq!(
        tray_state(Some(&erring)),
        TrayState::Normal,
        "errors do not change the daemon state (frontend §5①)"
    );
}

fn view_of(status: Option<DaemonStatusResponse>) -> meari_tray::View {
    let mut model = TrayModel::new();
    model.on_status(status);
    model.view()
}

#[test]
fn the_tooltip_says_what_the_daemon_is_doing() {
    let offline = view_of(None);
    assert!(offline.tooltip.contains("데몬 꺼짐"), "{}", offline.tooltip);
    assert!(view_of(Some(idle(None))).tooltip.contains("정상"));

    let mut syncing = status(DaemonState::Syncing, 0, None, Vec::new());
    syncing.active_transfers = ActiveTransfers {
        uploading: 2,
        downloading: 3,
    };
    let syncing = view_of(Some(syncing)).tooltip;
    assert!(syncing.contains("동기화 중"), "{syncing}");
    assert!(syncing.contains('2') && syncing.contains('3'), "{syncing}");

    let issues = view_of(Some(status(
        DaemonState::AttentionRequired,
        2,
        Some(9),
        Vec::new(),
    )));
    assert!(
        issues.tooltip.contains("열린 이슈 2건"),
        "{}",
        issues.tooltip
    );
    let held = view_of(Some(status(
        DaemonState::AttentionRequired,
        0,
        None,
        Vec::new(),
    )));
    assert!(
        held.tooltip.contains("확인 필요"),
        "a hold seen before its issue: {}",
        held.tooltip
    );
    let setup = view_of(Some(status(
        DaemonState::SetupRequired,
        0,
        Some(4),
        Vec::new(),
    )));
    assert_eq!(setup.state, TrayState::Attention);
    assert_eq!(setup.tooltip, "Meari: 초기 설정 필요");
    assert!(setup.can_open && !setup.can_start && setup.can_stop);

    for view in [offline, held, setup] {
        assert!(view.tooltip.starts_with("Meari"), "{}", view.tooltip);
    }
}

#[test]
fn setup_required_preserves_issue_baseline_across_activation() {
    let mut model = TrayModel::new();
    assert_eq!(
        model.on_status(Some(status(
            DaemonState::SetupRequired,
            0,
            Some(12),
            Vec::new(),
        ))),
        None
    );
    assert_eq!(
        model.on_status(Some(idle(Some(12)))),
        None,
        "activating the daemon must not re-announce historical issues"
    );
    assert_eq!(model.on_status(Some(idle(Some(14)))), Some(2));
}

#[test]
fn the_tooltip_names_at_most_two_vaults_with_errors_and_stays_short() {
    let vaults = vec![
        vault("alpha", Some("connection refused"), None),
        vault("beta", None, Some("too many watched folders")),
        vault("gamma", Some("unauthorized"), None),
        vault("delta", None, None),
    ];
    let tooltip = view_of(Some(status(DaemonState::Idle, 0, None, vaults))).tooltip;
    assert!(
        tooltip.contains("alpha") && tooltip.contains("beta"),
        "{tooltip}"
    );
    assert!(!tooltip.contains("gamma"), "only two: {tooltip}");
    assert!(tooltip.contains('…'), "and a mark for the rest: {tooltip}");
    assert!(!tooltip.contains("delta"), "vaults without errors stay out");

    let long = "오류 😀 ".repeat(60);
    let crowded = vec![
        vault("한글볼트", Some(&long), None),
        vault("second-vault-with-a-long-name", None, Some(&long)),
    ];
    let tooltip = view_of(Some(status(
        DaemonState::AttentionRequired,
        7,
        Some(9),
        crowded,
    )))
    .tooltip;
    assert!(
        utf16_len(&tooltip) <= 127,
        "{} UTF-16 units: {tooltip}",
        utf16_len(&tooltip)
    );
    for view in [
        view_of(None),
        view_of(Some(idle(None))),
        view_of(Some(status(DaemonState::Syncing, 0, None, Vec::new()))),
    ] {
        assert!(utf16_len(&view.tooltip) <= 127);
    }
}

// ---------------------------------------------------------------------------------------------
// The menu and start failures

#[test]
fn the_menu_offers_what_the_daemon_state_allows() {
    let offline = view_of(None);
    assert!(offline.can_start && !offline.can_open && !offline.can_stop);
    let online = view_of(Some(idle(None)));
    assert!(!online.can_start && online.can_open && online.can_stop);
}

#[test]
fn a_start_failure_stays_until_the_daemon_answers() {
    let mut model = TrayModel::new();
    model.on_status(None);
    model.on_start_requested();
    let starting = model.view();
    assert!(!starting.can_start, "no second start while one is watched");

    model.on_start_finished(Some("exited with code 1; see daemon.log".to_owned()));
    let failed = model.view();
    assert!(failed.can_start, "a failed start can be tried again");
    assert!(failed.tooltip.contains("시작 실패"), "{}", failed.tooltip);
    assert!(failed.tooltip.contains("daemon.log"), "{}", failed.tooltip);
    assert!(utf16_len(&failed.tooltip) <= 127);

    model.on_status(None);
    model.on_status(None);
    assert!(
        model.view().tooltip.contains("시작 실패"),
        "later offline polls keep the failure"
    );
    model.on_status(Some(idle(None)));
    let recovered = model.view();
    assert!(!recovered.tooltip.contains("실패"), "{}", recovered.tooltip);

    model.on_status(None);
    model.on_start_requested();
    model.on_start_finished(None);
    let started = model.view();
    assert!(
        started.can_start,
        "offline until the next poll sees the daemon"
    );
    assert!(!started.tooltip.contains("실패"));
}

// ---------------------------------------------------------------------------------------------
// New issues (W6; advisor review: a two-stage baseline)

#[test]
fn issues_present_at_start_are_not_announced() {
    let mut model = TrayModel::new();
    assert_eq!(model.on_status(Some(idle(Some(5)))), None);
    assert_eq!(model.on_status(Some(idle(Some(5)))), None);
    assert_eq!(model.on_status(Some(idle(Some(8)))), Some(3), "grouped");
    assert_eq!(model.on_status(Some(idle(Some(8)))), None);
}

#[test]
fn a_first_answer_without_issues_still_counts_the_first_issue() {
    let mut model = TrayModel::new();
    assert_eq!(model.on_status(Some(idle(None))), None);
    assert_eq!(model.on_status(Some(idle(Some(1)))), Some(1));
}

#[test]
fn the_baseline_waits_for_the_first_answer() {
    let mut model = TrayModel::new();
    assert_eq!(model.on_status(None), None);
    assert_eq!(model.on_status(None), None);
    assert_eq!(
        model.on_status(Some(idle(Some(5)))),
        None,
        "the first answer sets the baseline"
    );
}

#[test]
fn issues_raised_while_disconnected_are_announced_on_return() {
    let mut model = TrayModel::new();
    assert_eq!(model.on_status(Some(idle(Some(5)))), None);
    assert_eq!(model.on_status(None), None);
    assert_eq!(model.on_status(Some(idle(Some(7)))), Some(2));
}

#[test]
fn a_shrinking_latest_issue_resets_the_baseline_quietly() {
    let mut model = TrayModel::new();
    assert_eq!(model.on_status(Some(idle(Some(10)))), None);
    assert_eq!(model.on_status(Some(idle(Some(3)))), None);
    assert_eq!(model.on_status(Some(idle(Some(4)))), Some(1));
    assert_eq!(model.on_status(Some(idle(None))), None);
    assert_eq!(model.on_status(Some(idle(Some(2)))), Some(2));
}

#[test]
fn issue_notices_say_meari_and_count() {
    let (one, _) = new_issue_message(1);
    assert!(one.starts_with("Meari:"), "{one}");
    assert!(one.contains("새 이슈 1건"), "{one}");
    let (three, body) = new_issue_message(3);
    assert!(
        three.starts_with("Meari:") && three.contains("새 이슈 3건"),
        "{three}"
    );
    assert!(!body.trim().is_empty(), "the notice says what to do");
}

// ---------------------------------------------------------------------------------------------
// The login address (frontend §8①, same check as `meari dashboard`)

fn code_response(login_url: &str, code: &str) -> SessionCodeResponse {
    SessionCodeResponse {
        code: code.to_owned(),
        login_url: login_url.to_owned(),
        expires_in_secs: 60,
    }
}

#[test]
fn only_the_exact_loopback_login_address_is_opened() {
    let good = format!("http://127.0.0.1:47700/login?code={CODE}");
    assert_eq!(
        validate_login_url(47_700, &code_response(&good, CODE)),
        Some(good.clone())
    );
    let upper = CODE.to_ascii_uppercase();
    let bad = [
        (format!("http://localhost:47700/login?code={CODE}"), CODE),
        (format!("http://127.0.0.1:47701/login?code={CODE}"), CODE),
        (format!("https://127.0.0.1:47700/login?code={CODE}"), CODE),
        (
            format!("http://127.0.0.1:47700/login?code={CODE}&x=1"),
            CODE,
        ),
        (
            format!("http://127.0.0.1:47700/login?code={upper}"),
            upper.as_str(),
        ),
        (good.clone(), TOKEN),
        (
            "http://127.0.0.1:47700/login?code=short".to_owned(),
            "short",
        ),
    ];
    for (url, code) in bad {
        assert_eq!(
            validate_login_url(47_700, &code_response(&url, code)),
            None,
            "{url}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The daemon command line and the icons

#[test]
fn the_daemon_runs_from_next_to_the_tray_with_the_state_folder_and_a_log() -> TestResult {
    let tray_dir = tempfile::tempdir()?;
    assert_eq!(
        daemon_program(tray_dir.path()),
        PathBuf::from("meari"),
        "without a sibling it is looked up on PATH"
    );
    let sibling = tray_dir
        .path()
        .join(format!("meari{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&sibling, b"")?;
    assert_eq!(daemon_program(tray_dir.path()), sibling);

    let state = PathBuf::from(if cfg!(windows) { r"C:\state" } else { "/state" });
    assert_eq!(
        daemon_args(&state),
        vec![
            OsString::from("--state-dir"),
            state.clone().into_os_string(),
            OsString::from("daemon"),
            OsString::from("--allow-setup"),
            OsString::from("--log-file"),
            state.join("daemon.log").into_os_string(),
        ]
    );
    Ok(())
}

#[test]
fn each_state_has_its_own_32_by_32_icon() {
    assert_eq!(ICON_SIZE, 32);
    let icons: Vec<Vec<u8>> = [
        TrayState::Offline,
        TrayState::Normal,
        TrayState::Transferring,
        TrayState::Attention,
    ]
    .into_iter()
    .map(icon_rgba)
    .collect();
    for icon in &icons {
        assert_eq!(icon.len(), 32 * 32 * 4, "RGBA");
    }
    for (index, icon) in icons.iter().enumerate() {
        for other in icons.iter().skip(index + 1) {
            assert_ne!(icon, other, "states look different");
        }
    }
}
