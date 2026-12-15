use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::CommandResult;

pub(super) struct TemporaryFile {
    path: PathBuf,
    installed: bool,
}

impl TemporaryFile {
    pub(super) fn stage(
        dir: &Path,
        name: &str,
        bytes: &[u8],
        #[cfg(unix)] mode: u32,
    ) -> CommandResult<Self> {
        let path = dir.join(temporary_name(name)?);
        let error_at_path = |error| format!("could not stage {}: {error}", path.display());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        let file = options.open(&path).map_err(error_at_path)?;
        let temporary = Self {
            path,
            installed: false,
        };
        // The file handle must close before cleanup or rename, including on Windows.
        let mut file = file;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("could not stage {}: {error}", temporary.path.display()))?;
        Ok(temporary)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn set_mode(&self, mode: u32) -> CommandResult<()> {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(&self.path, fs::Permissions::from_mode(mode)).map_err(|error| {
            format!(
                "could not set permissions on {}: {error}",
                self.path.display()
            )
        })
    }

    pub(super) fn install(mut self, path: &Path) -> CommandResult<()> {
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
            tracing::warn!(path = %self.path.display(), %error, "could not remove temporary file");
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
