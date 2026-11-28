use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::CommandResult;

pub(super) fn vault_path(path: &Path) -> CommandResult<String> {
    if path.as_os_str().is_empty() {
        return Err("vault path is empty".to_owned());
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("could not resolve vault path {}: {error}", path.display()))?;
    let metadata = fs::metadata(&canonical)
        .map_err(|error| format!("could not read vault path {}: {error}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("vault path is not a directory: {}", path.display()));
    }
    let canonical = without_extended_prefix(canonical);
    if !canonical.is_absolute() {
        return Err(format!(
            "vault path is not absolute: {}",
            canonical.display()
        ));
    }
    canonical
        .into_os_string()
        .into_string()
        .map_err(|path| format!("vault path must be valid UTF-8: {}", path.to_string_lossy()))
}

pub(super) fn state_outside_vault(state_dir: &Path, vault_dir: &Path) -> CommandResult<PathBuf> {
    let resolved = resolve_missing_path(state_dir)?;
    if resolved.starts_with(vault_dir) {
        return Err(format!(
            "state directory {} must be outside vault {}",
            state_dir.display(),
            vault_dir.display()
        ));
    }
    Ok(resolved)
}

fn resolve_missing_path(path: &Path) -> CommandResult<PathBuf> {
    let mut suffix = Vec::new();
    let mut ancestor = path;
    let mut resolved = loop {
        match fs::canonicalize(ancestor) {
            Ok(canonical) => break without_extended_prefix(canonical),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let (Some(parent), Some(last)) =
                    (ancestor.parent(), ancestor.components().next_back())
                else {
                    return Err(format!(
                        "could not resolve state directory {}: {error}",
                        path.display()
                    ));
                };
                suffix.push(last);
                ancestor = parent;
            }
            Err(error) => {
                return Err(format!(
                    "could not resolve state directory {}: {error}",
                    path.display()
                ));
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
fn without_extended_prefix(path: PathBuf) -> PathBuf {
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
fn without_extended_prefix(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
mod tests {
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
        let canonical = PathBuf::from(vault_path(&vault).expect("canonical vault"));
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
        let canonical = PathBuf::from(vault_path(&vault).expect("canonical vault"));
        let inside = root.path().join("missing/../link/state");
        assert!(state_outside_vault(&inside, &canonical).is_err());
    }
}
