use std::io;

use windows_registry::{CURRENT_USER, Type};

use crate::{RegistryValue, UserRegistry};

pub(super) struct CurrentUserRegistry;

impl UserRegistry for CurrentUserRegistry {
    fn get(&self, key: &str, name: &str) -> io::Result<Option<RegistryValue>> {
        let value = CURRENT_USER
            .open(key)
            .and_then(|opened| opened.get_value(name));
        let Some(value) = when_present(value, key)? else {
            return Ok(None);
        };
        match value.ty() {
            Type::String | Type::ExpandString => String::try_from(value)
                .map(RegistryValue::String)
                .map(Some)
                .map_err(|error| invalid_value(key, name, &error)),
            Type::Bytes => Ok(Some(RegistryValue::Binary(value.to_vec()))),
            Type::U32 | Type::U64 | Type::MultiString | Type::Other(_) => {
                Err(invalid_value(key, name, &"unsupported registry value type"))
            }
        }
    }

    fn set(&self, key: &str, name: &str, value: &RegistryValue) -> io::Result<()> {
        let result = CURRENT_USER.create(key).and_then(|opened| match value {
            RegistryValue::String(text) => opened.set_string(name, text),
            RegistryValue::Binary(bytes) => opened.set_bytes(name, Type::Bytes, bytes),
        });
        result.map_err(|error| registry_error(key, &error))
    }

    fn delete_value(&self, key: &str, name: &str) -> io::Result<()> {
        let result = CURRENT_USER
            .options()
            .write()
            .open(key)
            .and_then(|opened| opened.remove_value(name));
        when_present(result, key).map(|_| ())
    }

    fn delete_key(&self, key: &str) -> io::Result<()> {
        if key.is_empty() || key.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid HKCU key path: {key:?}"),
            ));
        }
        when_present(CURRENT_USER.remove_tree(key), key).map(|_| ())
    }
}

fn when_present<T>(result: windows_registry::Result<T>, key: &str) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        // HRESULT::from_win32(2) and HRESULT::from_win32(3). The registry crate does not
        // re-export HRESULT, and conversion to io::Error preserves the HRESULT as-is.
        Err(error) if matches!(error.code().0.cast_unsigned(), 0x8007_0002 | 0x8007_0003) => {
            Ok(None)
        }
        Err(error) => Err(registry_error(key, &error)),
    }
}

fn registry_error(key: &str, error: &impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("HKCU\\{key}: {error}"))
}

fn invalid_value(key: &str, name: &str, error: &impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("HKCU\\{key}\\{name}: {error}"),
    )
}
