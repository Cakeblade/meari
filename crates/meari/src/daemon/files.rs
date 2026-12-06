use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use meari_core::api::{DISCOVERY_FILE, HttpDiscovery, TOKEN_FILE};

use crate::CommandResult;
use crate::web::ApiToken;

pub(super) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) fn load_api_token(state_dir: &Path) -> CommandResult<ApiToken> {
    let path = state_dir.join(TOKEN_FILE);
    read_or_create_token(&path).map_err(|error| {
        format!(
            "could not prepare API token file {}: {error}",
            path.display()
        )
    })
}

fn read_or_create_token(path: &Path) -> io::Result<ApiToken> {
    match read_token(path) {
        Ok(token) => return Ok(token),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let token = ApiToken::generate().map_err(io::Error::other)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return read_token(path),
        Err(error) => return Err(error),
    };
    if let Err(error) = file.write_all(token.expose().as_bytes()) {
        drop(file);
        remove_incomplete_file(path);
        return Err(error);
    }
    Ok(token)
}

fn read_token(path: &Path) -> io::Result<ApiToken> {
    let opened = File::open(path);
    #[cfg(unix)]
    check_token_permissions(path, &opened)?;
    let mut text = String::new();
    opened?.read_to_string(&mut text)?;
    ApiToken::parse(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(unix)]
fn check_token_permissions(path: &Path, opened: &io::Result<File>) -> io::Result<()> {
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

pub(super) fn write_discovery(state_dir: &Path, discovery: &HttpDiscovery) -> CommandResult<()> {
    let path = state_dir.join(DISCOVERY_FILE);
    let temporary = state_dir.join("http.json.tmp");
    let result = (|| {
        let bytes = serde_json::to_vec(discovery).map_err(io::Error::other)?;
        remove_if_present(&temporary)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?
            .write_all(&bytes)?;
        fs::rename(&temporary, &path)
    })();
    if result.is_err() {
        remove_incomplete_file(&temporary);
    }
    result.map_err(|error| format!("could not write discovery file {}: {error}", path.display()))
}

fn remove_incomplete_file(path: &Path) {
    if let Err(error) = remove_if_present(path) {
        tracing::warn!(path = %path.display(), %error, "could not remove incomplete daemon file");
    }
}
