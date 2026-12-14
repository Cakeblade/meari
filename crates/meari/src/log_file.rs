//! Size-based rotation for the daemon's log file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tracing_subscriber::fmt::MakeWriter;

/// Appends log events to a file and keeps its three most recent backups.
#[derive(Debug)]
pub struct RotatingLog {
    state: Mutex<LogState>,
}

#[derive(Debug)]
struct LogState {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    next_rotation: u64,
    max_bytes: u64,
}

impl RotatingLog {
    /// Number of rotated files to retain.
    pub const KEEP: usize = 3;

    /// Opens the log for appending. Rotation is deferred until an event is written.
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if max_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log size limit must be positive",
            ));
        }
        let (file, size) = open_append(path)?;
        Ok(Self {
            state: Mutex::new(LogState {
                path: path.to_path_buf(),
                file: Some(file),
                size,
                next_rotation: max_bytes,
                max_bytes,
            }),
        })
    }
}

impl<'a> MakeWriter<'a> for RotatingLog {
    type Writer = LogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter {
            state: self.state.lock().unwrap_or_else(PoisonError::into_inner),
            prepared: false,
        }
    }
}

/// Holds the log lock while one event is written.
#[derive(Debug)]
pub struct LogWriter<'a> {
    state: MutexGuard<'a, LogState>,
    prepared: bool,
}

impl Write for LogWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.prepared {
            self.state.prepare()?;
            self.prepared = true;
        }
        let Some(file) = self.state.file.as_mut() else {
            return Err(io::Error::other("log file is not open"));
        };
        let written = file.write(bytes)?;
        self.state.size = self
            .state
            .size
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.state.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl LogState {
    fn prepare(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            return self.reopen();
        }
        if self.size >= self.next_rotation
            && let Err(error) = self.rotate()
        {
            drop(writeln!(
                io::stderr().lock(),
                "meari: could not rotate {}: {error}",
                self.path.display()
            ));
            self.reopen()?;
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let rotating = with_name_suffix(&self.path, ".rotating");
        if rotating.try_exists()? {
            push_backups(&self.path, &rotating)?;
        }
        // Move the active log first so a reader holding it open cannot cost us a backup.
        fs::rename(&self.path, &rotating)?;
        if let Err(error) = push_backups(&self.path, &rotating) {
            return match fs::rename(&rotating, &self.path) {
                Ok(()) => Err(error),
                Err(rollback) => Err(io::Error::other(format!(
                    "{error}; could not restore the active log: {rollback}"
                ))),
            };
        }
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&self.path)?;
        self.file = Some(file);
        self.size = 0;
        self.next_rotation = self.max_bytes;
        Ok(())
    }

    fn reopen(&mut self) -> io::Result<()> {
        let (file, size) = open_append(&self.path)?;
        self.file = Some(file);
        self.size = size;
        self.next_rotation = if size >= self.max_bytes {
            size.saturating_add(self.max_bytes.min(1 << 20))
        } else {
            self.max_bytes
        };
        Ok(())
    }
}

fn push_backups(path: &Path, rotating: &Path) -> io::Result<()> {
    let backup = |number| with_name_suffix(path, &format!(".{number}"));
    ignore_missing(fs::remove_file(backup(RotatingLog::KEEP)))?;
    for number in (1..RotatingLog::KEEP).rev() {
        ignore_missing(fs::rename(backup(number), backup(number + 1)))?;
    }
    ignore_missing(fs::rename(rotating, backup(1)))
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn with_name_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn open_append(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}
