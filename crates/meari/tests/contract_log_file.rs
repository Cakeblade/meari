//! Contract tests for the daemon's rotating log file (docs/modules/daemon/interface.md §6 "로그",
//! docs/plans/M5.md "M5-f 설계" 1): rotation past the limit without losing an event, three old
//! files at most, a big file at startup, a failed rotation that keeps writing and waits before it
//! tries again without touching the old files, a rotation interrupted earlier, and the
//! `--log-max-size` argument.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use meari::EXIT_USAGE;
use meari::log_file::RotatingLog;
use meari_storage::memory::InMemoryObjectStore;
use tracing_subscriber::fmt::MakeWriter as _;

use cli_support::{TestResult, run_meari, state_args, sync_vars};

/// One log event: one `make_writer` and one write, as `tracing-subscriber` does.
fn event(log: &RotatingLog, text: &str) -> std::io::Result<()> {
    log.make_writer().write_all(text.as_bytes())
}

/// A 20-byte event numbered `n`.
fn line(n: usize) -> String {
    format!("event {n:>13}\n")
}

fn read(path: &Path) -> TestResult<String> {
    Ok(std::fs::read_to_string(path)?)
}

struct Files {
    _dir: tempfile::TempDir,
    log: PathBuf,
}

impl Files {
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("daemon.log");
        Ok(Self { _dir: dir, log })
    }

    /// `daemon.log` plus `suffix`, as in `daemon.log.1`.
    fn with(&self, suffix: &str) -> PathBuf {
        let mut name = self.log.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }
}

#[test]
fn a_log_past_its_limit_rotates_before_the_next_event() -> TestResult {
    assert_eq!(line(1).len(), 20);
    let files = Files::new()?;
    let log = RotatingLog::open(&files.log, 100)?;
    for n in 1..=6 {
        event(&log, &line(n))?;
    }
    // Five events make 100 bytes; the sixth sees the limit reached and rotates first.
    assert_eq!(
        read(&files.with(".1"))?,
        (1..=5).map(line).collect::<String>()
    );
    assert_eq!(read(&files.log)?, line(6), "the event is not lost");
    assert!(!files.with(".2").exists());
    assert!(!files.with(".rotating").exists());
    Ok(())
}

#[test]
fn at_most_three_old_logs_are_kept() -> TestResult {
    let files = Files::new()?;
    let log = RotatingLog::open(&files.log, 100)?;
    // Each file takes five events; 26 events make five rotations.
    for n in 1..=26 {
        event(&log, &line(n))?;
    }
    assert_eq!(RotatingLog::KEEP, 3);
    assert_eq!(read(&files.log)?, line(26));
    assert_eq!(
        read(&files.with(".1"))?,
        (21..=25).map(line).collect::<String>()
    );
    assert_eq!(
        read(&files.with(".2"))?,
        (16..=20).map(line).collect::<String>()
    );
    assert_eq!(
        read(&files.with(".3"))?,
        (11..=15).map(line).collect::<String>()
    );
    assert!(!files.with(".4").exists(), "no fourth old file");
    assert!(!files.with(".rotating").exists());
    Ok(())
}

#[test]
fn a_big_log_at_startup_rotates_on_the_first_event() -> TestResult {
    let files = Files::new()?;
    let old = "x".repeat(500);
    std::fs::write(&files.log, &old)?;
    let log = RotatingLog::open(&files.log, 100)?;
    assert_eq!(read(&files.log)?, old, "opening rotates nothing");
    event(&log, &line(1))?;
    assert_eq!(read(&files.with(".1"))?, old);
    assert_eq!(read(&files.log)?, line(1));
    Ok(())
}

#[test]
fn a_small_log_at_startup_is_appended_to() -> TestResult {
    let files = Files::new()?;
    std::fs::write(&files.log, line(0))?;
    let log = RotatingLog::open(&files.log, 100)?;
    for n in 1..=4 {
        event(&log, &line(n))?;
    }
    assert_eq!(
        read(&files.log)?,
        (0..=4).map(line).collect::<String>(),
        "five events fill 100 bytes without rotating"
    );
    event(&log, &line(5))?;
    assert_eq!(
        read(&files.with(".1"))?,
        (0..=4).map(line).collect::<String>()
    );
    Ok(())
}

#[test]
fn a_failed_rotation_keeps_writing_and_waits_before_trying_again() -> TestResult {
    let files = Files::new()?;
    std::fs::write(files.with(".1"), "old one")?;
    std::fs::write(files.with(".2"), "old two")?;
    // A non-empty folder where the third old file goes cannot be removed: rotation fails after
    // the current file was moved aside, and has to put it back.
    let blocker = files.with(".3");
    std::fs::create_dir(&blocker)?;
    std::fs::write(blocker.join("keep"), "keep")?;
    let start = "y".repeat(150);
    std::fs::write(&files.log, &start)?;

    let log = RotatingLog::open(&files.log, 100)?;
    event(&log, &line(1))?;
    assert_eq!(
        read(&files.log)?,
        format!("{start}{}", line(1)),
        "the event went to the same file"
    );
    assert_eq!(
        read(&files.with(".1"))?,
        "old one",
        "old files stay as they were"
    );
    assert_eq!(read(&files.with(".2"))?, "old two");
    assert!(blocker.join("keep").exists());
    assert!(
        !files.with(".rotating").exists(),
        "the move aside was undone"
    );

    // The next try waits for min(1 MiB, 100) = 100 more bytes past the 150 found on reopening.
    std::fs::remove_dir_all(&blocker)?;
    for n in 2..=5 {
        event(&log, &line(n))?;
    }
    assert_eq!(
        read(&files.with(".1"))?,
        "old one",
        "no retry before 250 bytes"
    );
    event(&log, &line(6))?;
    assert_eq!(
        read(&files.with(".1"))?,
        format!("{start}{}", (1..=5).map(line).collect::<String>())
    );
    assert_eq!(read(&files.with(".2"))?, "old one");
    assert_eq!(read(&files.with(".3"))?, "old two");
    assert_eq!(read(&files.log)?, line(6));
    Ok(())
}

#[test]
fn a_rotation_interrupted_earlier_is_finished_by_the_next_one() -> TestResult {
    let files = Files::new()?;
    std::fs::write(files.with(".1"), "old one")?;
    std::fs::write(files.with(".rotating"), "interrupted")?;
    let current = "z".repeat(120);
    std::fs::write(&files.log, &current)?;

    let log = RotatingLog::open(&files.log, 100)?;
    event(&log, &line(1))?;
    assert_eq!(read(&files.log)?, line(1));
    assert_eq!(read(&files.with(".1"))?, current);
    assert_eq!(read(&files.with(".2"))?, "interrupted");
    assert_eq!(read(&files.with(".3"))?, "old one");
    assert!(!files.with(".rotating").exists());
    Ok(())
}

#[test]
fn a_zero_limit_is_refused() -> TestResult {
    let files = Files::new()?;
    let refused = RotatingLog::open(&files.log, 0);
    assert!(
        matches!(&refused, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput),
        "{:?}",
        refused.as_ref().err()
    );
    Ok(())
}

/// A reader that opened the log without delete sharing (a log viewer, an antivirus scan) makes
/// moving it aside fail; nothing is lost and the old files are not pushed out.
#[cfg(windows)]
#[test]
fn a_reader_without_delete_sharing_blocks_rotation_but_loses_nothing() -> TestResult {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;

    let files = Files::new()?;
    std::fs::write(files.with(".1"), "old one")?;
    std::fs::write(files.with(".2"), "old two")?;
    std::fs::write(files.with(".3"), "old three")?;
    let start = "w".repeat(150);
    std::fs::write(&files.log, &start)?;
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&files.log)?;

    let log = RotatingLog::open(&files.log, 100)?;
    event(&log, &line(1))?;
    assert_eq!(read(&files.log)?, format!("{start}{}", line(1)));
    assert_eq!(read(&files.with(".1"))?, "old one");
    assert_eq!(read(&files.with(".2"))?, "old two");
    assert_eq!(read(&files.with(".3"))?, "old three");

    drop(reader);
    for n in 2..=6 {
        event(&log, &line(n))?;
    }
    assert_eq!(read(&files.log)?, line(6), "rotated once the reader let go");
    assert_eq!(read(&files.with(".2"))?, "old one");
    assert_eq!(read(&files.with(".3"))?, "old two");
    Ok(())
}

#[tokio::test]
async fn the_log_size_argument_needs_a_log_file_and_a_kibibyte() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("state");
    let log = dir.path().join("daemon.log");
    let log = log.to_str().ok_or("non-UTF-8 temp path")?;
    let refused: [&[&str]; 4] = [
        &["daemon", "--log-max-size", "1MiB"],
        &["daemon", "--log-file", log, "--log-max-size", "1023B"],
        &["daemon", "--log-file", log, "--log-max-size", "0B"],
        &["daemon", "--log-file", log, "--log-max-size", "10MB"],
    ];
    for args in refused {
        let output = run_meari(&store, sync_vars("pc-a"), state_args(&state, args)).await?;
        if output.code != EXIT_USAGE {
            return Err(format!("{args:?}: expected a usage error, got {output:?}").into());
        }
    }
    assert!(!state.exists(), "refused arguments touch nothing");
    Ok(())
}
