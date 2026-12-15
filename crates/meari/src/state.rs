use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use meari_core::index::{RemoteIdentity, StateIndex as _, VaultRecord};
use meari_index::sqlite::SqliteStateIndex;

use crate::settings::{Source, nonempty_var};
use crate::{CommandResult, Host};

const STATE_DIR: &str = "MEARI_STATE_DIR";

pub(super) fn required_dir(host: &dyn Host, flag: Option<PathBuf>) -> CommandResult<PathBuf> {
    require_resolved_dir(resolve_dir(host, flag)?)
}

pub(super) fn require_resolved_dir(path: Option<PathBuf>) -> CommandResult<PathBuf> {
    path.ok_or_else(|| {
        "could not determine the state directory; set --state-dir or MEARI_STATE_DIR".to_owned()
    })
}

pub(super) fn resolve_dir(
    host: &dyn Host,
    flag: Option<PathBuf>,
) -> CommandResult<Option<PathBuf>> {
    resolve_dir_with_source(host, flag).map(|(path, _)| path)
}

pub(crate) fn resolve_dir_with_source(
    host: &dyn Host,
    flag: Option<PathBuf>,
) -> CommandResult<(Option<PathBuf>, Source)> {
    let (path, source) = if let Some(path) = flag {
        (path, Source::Argument)
    } else if let Some(path) = nonempty_var(host, STATE_DIR) {
        (PathBuf::from(path), Source::Environment(STATE_DIR))
    } else if let Some(path) = default_dir(host) {
        (path, Source::Default)
    } else {
        return Ok((None, Source::NotSet));
    };
    if path.is_absolute() {
        return Ok((Some(path), source));
    }
    std::path::absolute(&path)
        .map(|absolute| (Some(absolute), source))
        .map_err(|error| {
            format!(
                "could not resolve state directory {}: {error}",
                path.display()
            )
        })
}

#[cfg(windows)]
fn default_dir(host: &dyn Host) -> Option<PathBuf> {
    absolute_var(host, "LOCALAPPDATA").map(|path| path.join("meari"))
}

#[cfg(not(windows))]
fn default_dir(host: &dyn Host) -> Option<PathBuf> {
    absolute_var(host, "XDG_DATA_HOME")
        .map(|path| path.join("meari"))
        .or_else(|| {
            nonempty_var(host, "HOME")
                .map(PathBuf::from)
                .map(|path| path.join(".local/share/meari"))
        })
}

pub(super) fn absolute_var(host: &dyn Host, name: &str) -> Option<PathBuf> {
    nonempty_var(host, name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub(super) fn open_existing(state_dir: &Path) -> CommandResult<Option<SqliteStateIndex>> {
    let path = state_dir.join("state.db");
    match fs::metadata(&path) {
        Ok(_) => SqliteStateIndex::open(path)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "could not access index {}: {error}",
            path.display()
        )),
    }
}

pub(super) fn registered_vault(
    index: &SqliteStateIndex,
    vault_id: &str,
) -> CommandResult<Option<VaultRecord>> {
    index.get_vault(vault_id).map_err(|error| error.to_string())
}

pub(super) fn check_remote(
    registered: &RemoteIdentity,
    configured: &RemoteIdentity,
) -> CommandResult<()> {
    if registered != configured {
        return Err(remote_mismatch(registered, configured));
    }
    Ok(())
}

pub(super) fn remote_mismatch(registered: &RemoteIdentity, configured: &RemoteIdentity) -> String {
    format!(
        "registered remote ({}, bucket {}) differs from configured remote ({}, bucket {})",
        registered.endpoint(),
        registered.bucket(),
        configured.endpoint(),
        configured.bucket()
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    use meari_core::storage::{ObjectStore, StorageError};
    use meari_storage::s3::S3Config;

    use super::*;

    #[derive(Default)]
    struct Env(HashMap<&'static str, OsString>);

    impl Host for Env {
        fn var_os(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }

        fn open_store(&self, _config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
            panic!("state directory resolution does not need a store");
        }
    }

    #[test]
    fn resolves_flag_then_environment_to_absolute_paths() {
        let root = tempfile::tempdir().expect("temporary parent");
        let flag = root.path().join("explicit");
        let mut host = Env::default();
        host.0
            .insert("MEARI_STATE_DIR", OsString::from("relative/state"));
        assert_eq!(resolve_dir(&host, Some(flag.clone())), Ok(Some(flag)));
        assert_eq!(
            resolve_dir(&host, None),
            Ok(Some(
                std::path::absolute("relative/state").expect("working directory")
            ))
        );
        host.0.insert("MEARI_STATE_DIR", OsString::new());
        assert_eq!(resolve_dir(&host, None), Ok(None));
        let error = required_dir(&host, None).expect_err("no default");
        assert!(error.contains("--state-dir") && error.contains("MEARI_STATE_DIR"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_uses_only_absolute_local_app_data() {
        let root = tempfile::tempdir().expect("temporary parent");
        let mut host = Env::default();
        host.0.insert("APPDATA", root.path().as_os_str().to_owned());
        host.0
            .insert("USERPROFILE", root.path().as_os_str().to_owned());
        host.0.insert("LOCALAPPDATA", OsString::from("relative"));
        assert_eq!(resolve_dir(&host, None), Ok(None));
        host.0
            .insert("LOCALAPPDATA", root.path().as_os_str().to_owned());
        assert_eq!(
            resolve_dir(&host, None),
            Ok(Some(root.path().join("meari")))
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_uses_absolute_xdg_data_home_then_home() {
        let root = tempfile::tempdir().expect("temporary parent");
        let mut host = Env::default();
        let home = root.path().join("home");
        host.0.insert("HOME", home.as_os_str().to_owned());
        host.0.insert("XDG_DATA_HOME", OsString::from("relative"));
        assert_eq!(
            resolve_dir(&host, None),
            Ok(Some(home.join(".local/share/meari")))
        );
        host.0
            .insert("XDG_DATA_HOME", root.path().as_os_str().to_owned());
        assert_eq!(
            resolve_dir(&host, None),
            Ok(Some(root.path().join("meari")))
        );
    }
}
