//! Client-side lookup of the running daemon's HTTP port.

use std::fs;
use std::io;
use std::path::Path;

use meari_core::api::{DISCOVERY_FILE, HttpDiscovery};
use meari_engine::lock::daemon_running;

/// Reads the daemon's discovery file if it is stable across a daemon lock check.
/// This performs blocking I/O and creates no files or directories.
pub fn discover(state_dir: &Path) -> io::Result<Option<HttpDiscovery>> {
    let path = state_dir.join(DISCOVERY_FILE);
    for _ in 0..3 {
        let Some(before) = read_discovery(&path)? else {
            return Ok(None);
        };
        if !daemon_running(state_dir)? {
            return Ok(None);
        }
        if read_discovery(&path)?.as_deref() == Some(before.as_slice()) {
            return serde_json::from_slice(&before)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
    Ok(None)
}

fn read_discovery(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
