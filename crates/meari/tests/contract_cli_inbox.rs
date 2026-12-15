//! Contract tests for `meari status`, `meari inbox`, and the round records of `meari sync`
//! (docs/plans/M3.md M3-e e-01; docs/modules/daemon/interface.md §2 7·8, §6 "보류와 결재").
//! Commands run in-process through `meari::run` with the fake host of `cli_support`.

#[expect(dead_code, reason = "the M2 command-line tests share this setup")]
mod cli_support;

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use meari::{EXIT_ERROR, EXIT_NEEDS_APPROVAL, EXIT_OK, EXIT_USAGE};
use meari_core::index::{
    ConflictCopyRecord, IssueInbox, IssueKind, IssueResolution, RoundRecord, StateIndex, TrashCheck,
};
use meari_core::model::{ManifestEntry, TaggedHash, VaultManifest, hash_algo, manifest_object_key};
use meari_core::storage::{ManifestCodec as _, ObjectStore as _, WriteCondition};
use meari_engine::daemon::outcome::CONFLICT_COPY_DETAIL;
use meari_engine::lock::{lock_daemon, lock_vault};
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;

use cli_support::{
    Device, Output, TestResult, VAULT, approval_token, normalized, run_meari, state_args,
};

fn has_line(output: &Output, wanted: &str) -> bool {
    output.stdout.lines().any(|line| line == wanted)
}

fn expect(output: &Output, code: u8, mentions: &[&str]) -> TestResult {
    if output.code != code {
        return Err(format!("expected exit code {code}: {output:?}").into());
    }
    let text = output.all_text();
    for mention in mentions {
        if !text.contains(mention) {
            return Err(format!("output does not mention {mention:?}: {output:?}").into());
        }
    }
    Ok(())
}

/// The id of the only open issue of `kind` in the test vault.
fn open_issue(device: &Device, kind: IssueKind) -> TestResult<i64> {
    let mut open: Vec<_> = device
        .index()?
        .list_issues(false)?
        .into_iter()
        .filter(|issue| issue.vault_id == VAULT && issue.kind == kind)
        .collect();
    match (open.pop(), open.is_empty()) {
        (Some(issue), true) => Ok(issue.issue_id),
        (found, _) => {
            Err(format!("expected one open {kind:?} issue, found more or none: {found:?}").into())
        }
    }
}

/// A registered vault whose three synced files were all deleted locally: `sync` holds it.
async fn held() -> TestResult<(Device, String, i64)> {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        device.write(name, name.as_bytes())?;
    }
    expect(&device.sync().await?, EXIT_OK, &[])?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::remove_file(device.vault_dir().join(name))?;
    }
    let judged = device.sync().await?;
    expect(&judged, EXIT_NEEDS_APPROVAL, &[])?;
    let token = approval_token(&judged)?;
    let issue = open_issue(&device, IssueKind::MassChangeHold)?;
    Ok((device, token, issue))
}

fn hold_record(at_ms: i64, token: &str) -> RoundRecord {
    RoundRecord::NeedsApproval {
        at_ms,
        token: token.to_owned(),
        target_path: "docs".to_owned(),
        detail: "mass delete: 300 entries, 1024 bytes under docs".to_owned(),
        excludable: false,
    }
}

#[tokio::test]
async fn sync_records_its_rounds_and_status_shows_them() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    let path = format!("  path: {}", normalized(device.vault_dir())?);

    let before = device.run(&["status"]).await?;
    expect(&before, EXIT_OK, &[])?;
    assert_eq!(
        before.stdout.lines().collect::<Vec<_>>(),
        [
            "daemon: not running",
            "papers: synced",
            path.as_str(),
            "  last synced: never",
            "  open issues: 0",
        ]
    );

    device.write("a.txt", b"a")?;
    expect(&device.sync().await?, EXIT_OK, &[])?;
    let after = device.run(&["status"]).await?;
    let synced = after
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("  last synced: "))
        .ok_or("no last synced line")?;
    assert!(
        synced.starts_with("20") && synced.ends_with('Z'),
        "an RFC 3339 time: {after:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_hold_shows_in_status_and_inbox_and_sync_accept_resolves_it() -> TestResult {
    let (device, token, issue) = held().await?;
    let status = device.run(&["status"]).await?;
    assert!(has_line(&status, "papers: hold"), "{status:?}");
    assert!(has_line(&status, "  open issues: 1"), "{status:?}");

    let header = format!("#{issue} papers mass_change_hold (vault root)");
    let inbox = device.run(&["inbox"]).await?;
    expect(
        &inbox,
        EXIT_OK,
        &[
            "local folder is empty but 3 entries were synced before",
            &format!("approve: meari inbox approve {issue}"),
        ],
    )?;
    assert!(has_line(&inbox, &header), "{inbox:?}");

    // Without a daemon the approval is not recorded; the command shows the CLI way instead.
    let approve = device
        .run(&["inbox", "approve", &issue.to_string()])
        .await?;
    expect(
        &approve,
        EXIT_ERROR,
        &[
            "daemon is not running",
            &format!("meari sync papers --accept {token}"),
        ],
    )?;
    let still = device.index()?.get_issue(issue)?.ok_or("issue")?;
    assert!(!still.approval_requested, "nothing was recorded");

    // `sync --accept` records its round, which resolves the hold.
    expect(
        &device.run(&["sync", VAULT, "--accept", &token]).await?,
        EXIT_OK,
        &[],
    )?;
    let resolved = device.run(&["status"]).await?;
    assert!(has_line(&resolved, "papers: synced"), "{resolved:?}");
    assert!(has_line(&resolved, "  open issues: 0"), "{resolved:?}");
    assert_eq!(device.run(&["inbox"]).await?.stdout, "no open issues\n");
    let all = device.run(&["inbox", "--all"]).await?;
    expect(&all, EXIT_OK, &["completed"])?;
    assert!(has_line(&all, &header), "{all:?}");
    Ok(())
}

#[tokio::test]
async fn approving_while_a_daemon_runs_records_the_request() -> TestResult {
    let (device, _token, issue) = held().await?;
    let daemon = lock_daemon(device.state_dir(), Duration::ZERO)?;
    let id = issue.to_string();

    let first = device.run(&["inbox", "approve", &id]).await?;
    expect(
        &first,
        EXIT_OK,
        &[&format!("approval of #{issue} recorded")],
    )?;
    assert!(
        device
            .index()?
            .get_issue(issue)?
            .ok_or("issue")?
            .approval_requested
    );
    let again = device.run(&["inbox", "approve", &id]).await?;
    expect(&again, EXIT_OK, &["already requested"])?;
    expect(
        &device.run(&["inbox"]).await?,
        EXIT_OK,
        &["approval requested"],
    )?;
    let status = device.run(&["status"]).await?;
    assert!(has_line(&status, "daemon: running"), "{status:?}");
    drop(daemon);
    Ok(())
}

#[tokio::test]
async fn a_replaced_hold_points_to_its_replacement() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    let index = device.index()?;
    index.record_round(VAULT, &hold_record(1, "aaaaaaaaaaaa"))?;
    let old = open_issue(&device, IssueKind::MassChangeHold)?;
    index.record_round(VAULT, &hold_record(2, "bbbbbbbbbbbb"))?;
    let new = open_issue(&device, IssueKind::MassChangeHold)?;

    let replaced = format!("replaced by #{new}");
    let stopped = device.run(&["inbox", "approve", &old.to_string()]).await?;
    expect(&stopped, EXIT_ERROR, &[&replaced])?;
    let daemon = lock_daemon(device.state_dir(), Duration::ZERO)?;
    let running = device.run(&["inbox", "approve", &old.to_string()]).await?;
    expect(&running, EXIT_ERROR, &[&replaced])?;
    drop(daemon);
    Ok(())
}

#[tokio::test]
async fn conflict_copies_are_acknowledged_and_holds_are_approved() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    let copies = RoundRecord::Completed {
        at_ms: 1,
        conflict_copies: vec![ConflictCopyRecord {
            copy_path: "b (pc-b).txt".to_owned(),
            detail: CONFLICT_COPY_DETAIL.to_owned(),
        }],
        trash: None,
        blocked: None,
    };
    device.index()?.record_round(VAULT, &copies)?;
    let conflict = open_issue(&device, IssueKind::Conflict)?;
    let id = conflict.to_string();

    let inbox = device.run(&["inbox"]).await?;
    expect(
        &inbox,
        EXIT_OK,
        &[
            CONFLICT_COPY_DETAIL,
            &format!("acknowledge: meari inbox ack {conflict}"),
        ],
    )?;
    assert!(
        has_line(&inbox, &format!("#{conflict} papers conflict b (pc-b).txt")),
        "{inbox:?}"
    );
    let approve = device.run(&["inbox", "approve", &id]).await?;
    expect(
        &approve,
        EXIT_ERROR,
        &[&format!("meari inbox ack {conflict}")],
    )?;
    let ack = device.run(&["inbox", "ack", &id]).await?;
    expect(&ack, EXIT_OK, &[&format!("acknowledged #{conflict}")])?;
    expect(
        &device.run(&["inbox", "ack", &id]).await?,
        EXIT_ERROR,
        &["already closed"],
    )?;
    // A closed issue reports that it is closed before what its kind allows.
    expect(
        &device.run(&["inbox", "approve", &id]).await?,
        EXIT_ERROR,
        &["already closed"],
    )?;
    assert_eq!(device.run(&["inbox"]).await?.stdout, "no open issues\n");

    device
        .index()?
        .record_round(VAULT, &hold_record(2, "cccccccccccc"))?;
    let hold = open_issue(&device, IssueKind::MassChangeHold)?;
    let ack_hold = device.run(&["inbox", "ack", &hold.to_string()]).await?;
    expect(
        &ack_hold,
        EXIT_ERROR,
        &[&format!("meari inbox approve {hold}")],
    )?;
    Ok(())
}

#[tokio::test]
async fn status_shows_running_rounds_errors_and_watch_problems() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    device.write("a.txt", b"a")?;
    expect(&device.sync().await?, EXIT_OK, &[])?;

    let round = lock_vault(device.state_dir(), VAULT, Duration::ZERO)?;
    let syncing = device.run(&["status"]).await?;
    assert!(has_line(&syncing, "papers: syncing"), "{syncing:?}");
    drop(round);

    device
        .index()?
        .set_watch_error(VAULT, Some("inotify watch limit reached"))?;
    let watch = device.run(&["status"]).await?;
    assert!(
        has_line(&watch, "  watch error: inotify watch limit reached"),
        "{watch:?}"
    );

    // A round that fails is recorded as the vault's last error, and a good round clears it.
    let root = device.vault_dir().to_path_buf();
    let mut away_name = root.file_name().ok_or("vault name")?.to_owned();
    away_name.push("-away");
    let away = root.with_file_name(away_name);
    std::fs::rename(&root, &away)?;
    expect(&device.sync().await?, EXIT_ERROR, &[])?;
    let failed = device.run(&["status"]).await?;
    let error = failed
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("  last error: "))
        .ok_or("no last error line")?;
    assert!(error.contains("vault root is missing"), "{failed:?}");
    std::fs::rename(&away, &root)?;
    expect(&device.sync().await?, EXIT_OK, &[])?;
    let recovered = device.run(&["status"]).await?;
    assert!(!recovered.stdout.contains("last error"), "{recovered:?}");
    Ok(())
}

#[tokio::test]
async fn status_and_inbox_need_no_vault_and_create_nothing() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let state = tempfile::tempdir()?;
    // No settings at all: these commands only read the state folder.
    let run = |args: &'static [&'static str]| {
        run_meari(&store, HashMap::new(), state_args(state.path(), args))
    };
    let status = run(&["status"]).await?;
    expect(&status, EXIT_OK, &[])?;
    assert_eq!(status.stdout, "daemon: not running\nno vaults registered\n");
    assert_eq!(run(&["inbox"]).await?.stdout, "no open issues\n");
    expect(
        &run(&["inbox", "approve", "1"]).await?,
        EXIT_ERROR,
        &["issue #1 not found"],
    )?;
    expect(
        &run(&["inbox", "ack", "1"]).await?,
        EXIT_ERROR,
        &["issue #1 not found"],
    )?;
    expect(&run(&["inbox", "approve", "one"]).await?, EXIT_USAGE, &[])?;
    assert!(
        std::fs::read_dir(state.path())?.next().is_none(),
        "reading status or the inbox creates nothing"
    );
    Ok(())
}

/// A registered vault whose last daemon round found its trash over the limit.
async fn trash_over_limit() -> TestResult<(Device, i64)> {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    device.index()?.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: 1,
            conflict_copies: Vec::new(),
            trash: Some(TrashCheck {
                over_limit: true,
                detail: "trash holds 1001 entries, 5 bytes; the limit is 1000 entries or 1073741824 bytes"
                    .to_owned(),
            }),
            blocked: None,
        },
    )?;
    let issue = open_issue(&device, IssueKind::TrashThreshold)?;
    Ok((device, issue))
}

#[tokio::test]
async fn a_trash_issue_is_emptied_through_a_running_daemon() -> TestResult {
    let (device, issue) = trash_over_limit().await?;
    let id = issue.to_string();

    let inbox = device.run(&["inbox"]).await?;
    expect(
        &inbox,
        EXIT_OK,
        &[&format!(
            "empty the trash: meari inbox approve {issue}; or acknowledge: meari inbox ack {issue}"
        )],
    )?;
    assert!(
        has_line(
            &inbox,
            &format!("#{issue} papers trash_threshold (vault root)")
        ),
        "{inbox:?}"
    );

    // Without a daemon nothing is recorded, and the answer says to start one.
    let stopped = device.run(&["inbox", "approve", &id]).await?;
    expect(&stopped, EXIT_ERROR, &["meari daemon"])?;
    assert!(
        !stopped.all_text().contains("approval token"),
        "a trash issue has no approval token: {stopped:?}"
    );
    assert!(
        !device
            .index()?
            .get_issue(issue)?
            .ok_or("issue")?
            .approval_requested
    );

    let daemon = lock_daemon(device.state_dir(), Duration::ZERO)?;
    let first = device.run(&["inbox", "approve", &id]).await?;
    expect(
        &first,
        EXIT_OK,
        &[&format!("approval of #{issue} recorded")],
    )?;
    assert_eq!(
        device
            .index()?
            .pending_gc_approvals()?
            .iter()
            .map(|issue| issue.issue_id)
            .collect::<Vec<_>>(),
        vec![issue]
    );
    let again = device.run(&["inbox", "approve", &id]).await?;
    expect(&again, EXIT_OK, &["already requested"])?;
    expect(
        &device.run(&["inbox"]).await?,
        EXIT_OK,
        &["approval requested"],
    )?;

    // Acknowledging withdraws the request and closes the issue.
    let ack = device.run(&["inbox", "ack", &id]).await?;
    expect(&ack, EXIT_OK, &[&format!("acknowledged #{issue}")])?;
    let closed = device.index()?.get_issue(issue)?.ok_or("issue")?;
    assert_eq!(closed.resolution, Some(IssueResolution::Acknowledged));
    assert!(
        device.index()?.pending_gc_approvals()?.is_empty(),
        "withdrawn"
    );
    drop(daemon);
    Ok(())
}

/// Writes the test vault's remote manifest with one file per name, as another device would.
async fn remote_names(store: &InMemoryObjectStore, names: &[&str]) -> TestResult {
    let manifest = VaultManifest {
        updated_at_ms: 1_000,
        writer_device: "pc-b".to_owned(),
        entries: names
            .iter()
            .map(|name| ManifestEntry {
                parent_dir: String::new(),
                name: (*name).to_owned(),
                is_dir: false,
                blob_hash: Some(TaggedHash::new(hash_algo::BLAKE3, vec![7; 32])),
                size: 1,
                mtime_ns: 0,
            })
            .collect(),
        trash: Vec::new(),
    };
    let bytes = EnvelopeManifestCodec::default().encode(&manifest)?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes.clone())),
            u64::try_from(bytes.len())?,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_blocked_path_shows_in_the_inbox_until_meari_sync_sees_it_fixed() -> TestResult {
    const BAD: &str = "bad\u{0}name.txt";
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;
    device.add().await?;
    remote_names(&store, &[BAD]).await?;

    expect(&device.sync().await?, EXIT_OK, &[])?;
    let issue = open_issue(&device, IssueKind::Blocked)?;
    let inbox = device.run(&["inbox"]).await?;
    expect(
        &inbox,
        EXIT_OK,
        &[
            "contains a NUL character",
            &format!("acknowledge: meari inbox ack {issue}"),
        ],
    )?;
    assert!(
        has_line(&inbox, &format!("#{issue} papers blocked {BAD}")),
        "{inbox:?}"
    );

    // Another device renames the file away; the next `meari sync` closes the issue.
    remote_names(&store, &[]).await?;
    expect(&device.sync().await?, EXIT_OK, &[])?;
    let closed = device.index()?.get_issue(issue)?.ok_or("issue")?;
    assert_eq!(closed.resolution, Some(IssueResolution::Completed));
    assert_eq!(device.run(&["inbox"]).await?.stdout, "no open issues\n");
    Ok(())
}
