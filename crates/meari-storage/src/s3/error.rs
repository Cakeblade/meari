use meari_core::storage::StorageError;
use object_store::Error;
use object_store::client::{HttpError, HttpErrorKind};

#[derive(Clone, Copy, Debug)]
pub(super) enum Operation {
    Configure,
    Read,
    UnconditionalWrite,
    ConditionalWrite,
    Delete,
    List,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Operation::Configure => "configuration",
            Operation::Read => "read",
            Operation::UnconditionalWrite => "write",
            Operation::ConditionalWrite => "conditional write",
            Operation::Delete => "delete",
            Operation::List => "list",
        }
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "object_store::Error is non_exhaustive, so its remaining variants need a catch-all"
)]
pub(super) fn map_error(error: Error, operation: Operation) -> StorageError {
    // External error text may carry request details, so messages use only fixed labels:
    // the operation and, for transport failures, the error kind.
    let action = operation.label();
    match error {
        Error::NotFound { .. } => StorageError::NotFound,
        Error::Precondition { .. } | Error::AlreadyExists { .. } => match operation {
            Operation::ConditionalWrite => StorageError::PreconditionFailed,
            Operation::Configure
            | Operation::Read
            | Operation::UnconditionalWrite
            | Operation::Delete
            | Operation::List => StorageError::Other(format!(
                "unexpected S3 precondition failure during {action}"
            )),
        },
        Error::PermissionDenied { .. } => {
            StorageError::Unauthorized(format!("S3 {action} was denied"))
        }
        Error::Unauthenticated { .. } => {
            StorageError::Unauthorized(format!("S3 {action} was not authenticated"))
        }
        Error::Generic { source, .. } => match transport_kind(source.as_ref()) {
            Some(kind) => {
                StorageError::TransientNetwork(format!("S3 {action} failed: transport {kind:?}"))
            }
            None => StorageError::Other(format!("S3 {action} failed")),
        },
        _ => StorageError::Other(format!("S3 {action} failed")),
    }
}

/// Finds a transport error in the cause chain; `HttpError` is the only public way to tell
/// a connection or timeout failure from an HTTP error response.
fn transport_kind(source: &(dyn std::error::Error + 'static)) -> Option<HttpErrorKind> {
    let mut cause = Some(source);
    while let Some(error) = cause {
        if let Some(http) = error.downcast_ref::<HttpError>() {
            return Some(http.kind());
        }
        cause = error.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use object_store::client::HttpErrorKind;

    use super::*;

    const SECRET: &str = "secret-that-must-not-appear";
    const OPERATIONS: [Operation; 6] = [
        Operation::Configure,
        Operation::Read,
        Operation::UnconditionalWrite,
        Operation::ConditionalWrite,
        Operation::Delete,
        Operation::List,
    ];

    fn source() -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::other(SECRET))
    }

    #[test]
    fn not_found_is_preserved() {
        for operation in OPERATIONS {
            let error = Error::NotFound {
                path: SECRET.to_owned(),
                source: source(),
            };
            assert!(matches!(
                map_error(error, operation),
                StorageError::NotFound
            ));
        }
    }

    #[test]
    fn preconditions_only_apply_to_conditional_writes() {
        for operation in OPERATIONS {
            for error in [
                Error::Precondition {
                    path: SECRET.to_owned(),
                    source: source(),
                },
                Error::AlreadyExists {
                    path: SECRET.to_owned(),
                    source: source(),
                },
            ] {
                let mapped = map_error(error, operation);
                assert!(!mapped.to_string().contains(SECRET));
                match operation {
                    Operation::ConditionalWrite => {
                        assert!(matches!(mapped, StorageError::PreconditionFailed));
                    }
                    Operation::Configure
                    | Operation::Read
                    | Operation::UnconditionalWrite
                    | Operation::Delete
                    | Operation::List => {
                        assert!(matches!(mapped, StorageError::Other(_)));
                    }
                }
            }
        }
    }

    #[test]
    fn authorization_errors_are_preserved_without_secrets() {
        for operation in OPERATIONS {
            for error in [
                Error::PermissionDenied {
                    path: SECRET.to_owned(),
                    source: source(),
                },
                Error::Unauthenticated {
                    path: SECRET.to_owned(),
                    source: source(),
                },
            ] {
                let mapped = map_error(error, operation);
                assert!(matches!(mapped, StorageError::Unauthorized(_)));
                assert!(!mapped.to_string().contains(SECRET));
            }
        }
    }

    #[test]
    fn generic_transport_errors_are_found_through_the_source_chain() {
        for operation in OPERATIONS {
            for kind in [
                HttpErrorKind::Timeout,
                HttpErrorKind::Connect,
                HttpErrorKind::Interrupted,
            ] {
                let transport = HttpError::new(kind, std::io::Error::other(SECRET));
                let nested = Error::Generic {
                    store: "test",
                    source: Box::new(transport),
                };
                let error = Error::Generic {
                    store: "test",
                    source: Box::new(nested),
                };
                let mapped = map_error(error, operation);
                assert!(matches!(mapped, StorageError::TransientNetwork(_)));
                assert!(!mapped.to_string().contains(SECRET));
            }
        }
    }

    #[test]
    fn generic_errors_without_http_errors_remain_other() {
        for operation in OPERATIONS {
            let error = Error::Generic {
                store: "test",
                source: source(),
            };
            let mapped = map_error(error, operation);
            assert!(matches!(mapped, StorageError::Other(_)));
            assert!(!mapped.to_string().contains(SECRET));
        }
    }

    #[test]
    fn remaining_variants_remain_other() {
        for operation in OPERATIONS {
            for error in [
                Error::InvalidPath {
                    source: object_store::path::Path::parse("..").expect_err("invalid path"),
                },
                Error::NotSupported { source: source() },
                Error::NotModified {
                    path: SECRET.to_owned(),
                    source: source(),
                },
                Error::NotImplemented {
                    operation: SECRET.to_owned(),
                    implementer: SECRET.to_owned(),
                },
                Error::UnknownConfigurationKey {
                    store: "test",
                    key: SECRET.to_owned(),
                },
            ] {
                let mapped = map_error(error, operation);
                assert!(matches!(mapped, StorageError::Other(_)));
                assert!(!mapped.to_string().contains(SECRET));
            }
        }
    }
}
