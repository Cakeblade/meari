use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use crate::CommandResult;

#[derive(Debug)]
pub(crate) enum StatePathError {
    Resolve { path: PathBuf, error: io::Error },
    InsideVault,
}

#[cfg(unix)]
pub(crate) fn check_private_file_permissions(
    path: &Path,
    opened: &io::Result<fs::File>,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let metadata = match opened {
        Ok(file) => file.metadata()?,
        // The owner may lack read access even though the group or others have it.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => fs::metadata(path)?,
        Err(_) => return Ok(()),
    };
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "permissions are too broad; run chmod 600 {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

pub(super) fn state_outside_vault(state_dir: &Path, vault_dir: &Path) -> CommandResult<PathBuf> {
    validate_state_dir(state_dir, vault_dir).map_err(|error| match error {
        StatePathError::Resolve { path, error } => {
            format!(
                "could not resolve state directory {}: {error}",
                path.display()
            )
        }
        StatePathError::InsideVault => format!(
            "state directory {} must be outside vault {}",
            state_dir.display(),
            vault_dir.display()
        ),
    })
}

pub(crate) fn validate_state_dir(
    state_dir: &Path,
    vault_dir: &Path,
) -> Result<PathBuf, StatePathError> {
    let resolved = resolve_missing_path(state_dir)?;
    if resolved.starts_with(vault_dir) {
        return Err(StatePathError::InsideVault);
    }
    Ok(resolved)
}

fn resolve_missing_path(path: &Path) -> Result<PathBuf, StatePathError> {
    let mut suffix = Vec::new();
    let mut ancestor = path;
    let mut resolved = loop {
        match fs::canonicalize(ancestor) {
            Ok(canonical) => break without_extended_prefix(canonical),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let (Some(parent), Some(last)) =
                    (ancestor.parent(), ancestor.components().next_back())
                else {
                    return Err(StatePathError::Resolve {
                        path: path.to_owned(),
                        error,
                    });
                };
                suffix.push(last);
                ancestor = parent;
            }
            Err(error) => {
                return Err(StatePathError::Resolve {
                    path: path.to_owned(),
                    error,
                });
            }
        }
    };

    let mut removed_parent = false;
    for component in suffix.into_iter().rev() {
        if component == Component::ParentDir {
            resolved.pop();
            removed_parent = true;
        } else {
            resolved.push(component.as_os_str());
        }
    }
    if removed_parent {
        // Removing a missing component may expose a symlink in the remaining path.
        return resolve_missing_path(&resolved);
    }
    Ok(resolved)
}

#[cfg(windows)]
pub(crate) fn without_extended_prefix(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
    let Some(rest) = wide.strip_prefix(prefix.as_slice()) else {
        return path;
    };
    let unc: Vec<u16> = r"UNC\".encode_utf16().collect();
    if let Some(share) = rest.strip_prefix(unc.as_slice()) {
        let mut normal: Vec<u16> = r"\\".encode_utf16().collect();
        normal.extend_from_slice(share);
        return PathBuf::from(OsString::from_wide(&normal));
    }
    if let [drive, colon, ..] = rest
        && *colon == u16::from(b':')
        && u8::try_from(*drive).is_ok_and(|value| value.is_ascii_alphabetic())
    {
        return PathBuf::from(OsString::from_wide(rest));
    }
    path
}

#[cfg(not(windows))]
pub(crate) fn without_extended_prefix(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
mod tests {
    use crate::rules::vault::validate_local_path;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn strips_only_drive_and_unc_prefixes() {
        for (input, expected) in [
            (r"\\?\C:\Vault", r"C:\Vault"),
            (r"\\?\z:\Vault", r"z:\Vault"),
            (r"\\?\UNC\server\share\vault", r"\\server\share\vault"),
            (r"\\?\Volume{123}\vault", r"\\?\Volume{123}\vault"),
            (r"\\?\1:\vault", r"\\?\1:\vault"),
            (r"C:\Vault", r"C:\Vault"),
        ] {
            assert_eq!(
                without_extended_prefix(PathBuf::from(input)),
                Path::new(expected)
            );
        }
    }

    #[test]
    fn refuses_a_missing_state_directory_beneath_the_vault() {
        let root = tempfile::tempdir().expect("temporary parent");
        let vault = root.path().join("vault");
        fs::create_dir(&vault).expect("vault directory");
        let canonical = PathBuf::from(validate_local_path(&vault).expect("canonical vault"));
        let inside = vault.join("state").join("nested");
        let sibling = root.path().join("vault2").join("state");
        assert!(state_outside_vault(&inside, &canonical).is_err());
        assert!(state_outside_vault(&sibling, &canonical).is_ok());
        assert!(!inside.exists());
    }

    #[cfg(unix)]
    #[test]
    fn resolves_symlinks_after_a_missing_parent_component() {
        let root = tempfile::tempdir().expect("temporary parent");
        let vault = root.path().join("vault");
        fs::create_dir(&vault).expect("vault directory");
        std::os::unix::fs::symlink(&vault, root.path().join("link")).expect("vault alias");
        let canonical = PathBuf::from(validate_local_path(&vault).expect("canonical vault"));
        let inside = root.path().join("missing/../link/state");
        assert!(state_outside_vault(&inside, &canonical).is_err());
    }
}
