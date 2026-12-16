use std::fs;
use std::path::Path;

use crate::CommandResult;
use crate::atomic_file::TemporaryFile;

use super::super::files::{CONFIG_FILE, CREDENTIALS_FILE};

pub(crate) fn write(state_dir: &Path, credentials: &str, config: &str) -> CommandResult<()> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("could not create {}: {error}", state_dir.display()))?;
    let credentials_file = TemporaryFile::stage(
        state_dir,
        CREDENTIALS_FILE,
        credentials.as_bytes(),
        #[cfg(unix)]
        0o600,
    )?;
    let config_file = TemporaryFile::stage(
        state_dir,
        CONFIG_FILE,
        config.as_bytes(),
        #[cfg(unix)]
        0o600,
    )?;
    credentials_file.install(&state_dir.join(CREDENTIALS_FILE))?;
    config_file.install(&state_dir.join(CONFIG_FILE))
}
