use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::CommandResult;

use super::super::files::{CONFIG_FILE, CREDENTIALS_FILE};

pub(super) fn write(state_dir: &Path, credentials: &str, config: &str) -> CommandResult<()> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("could not create {}: {error}", state_dir.display()))?;
    let credentials_file = TemporaryFile::stage(state_dir, CREDENTIALS_FILE, credentials)?;
    let config_file = TemporaryFile::stage(state_dir, CONFIG_FILE, config)?;
    credentials_file.install(&state_dir.join(CREDENTIALS_FILE))?;
    config_file.install(&state_dir.join(CONFIG_FILE))
}

struct TemporaryFile {
    path: PathBuf,
    installed: bool,
}

impl TemporaryFile {
    fn stage(dir: &Path, name: &str, text: &str) -> CommandResult<Self> {
        let path = dir.join(temporary_name(name)?);
        let error_at_path = |error| format!("could not stage {}: {error}", path.display());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(error_at_path)?;
        let temporary = Self {
            path,
            installed: false,
        };
        // The file handle must close before cleanup or rename, including on Windows.
        let mut file = file;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("could not stage {}: {error}", temporary.path.display()))?;
        Ok(temporary)
    }

    fn install(mut self, path: &Path) -> CommandResult<()> {
        rename(&self.path, path)
            .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
        self.installed = true;
        Ok(())
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if !self.installed
            && let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %error, "could not remove temporary settings file");
        }
    }
}

fn temporary_name(name: &str) -> CommandResult<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("could not name temporary {name}: {error}"))?;
    let mut temporary = format!("{name}.tmp-");
    for byte in bytes {
        write!(temporary, "{byte:02x}").map_err(|_| format!("could not name temporary {name}"))?;
    }
    Ok(temporary)
}

#[cfg(windows)]
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    use std::thread;
    use std::time::Duration;

    for _ in 0..10 {
        match fs::rename(from, to) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
    fs::rename(from, to)
}

#[cfg(not(windows))]
use fs::rename;
