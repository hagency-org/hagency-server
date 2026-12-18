//! Only fixed labels may cross the logging boundary. Driver errors can
//! contain SQL, row data, credential material or connection strings.
use diesel::result::{DatabaseErrorKind, Error};

pub(crate) fn category(error: &Error) -> &'static str {
    match error {
        // Diesel does not expose SQLSTATE for these PostgreSQL errors.
        // Localized or unfamiliar messages safely fall back to "query".
        Error::DatabaseError(kind, info) => match info.message() {
            "canceling statement due to lock timeout" => "lock_timeout",
            "canceling statement due to statement timeout" => "statement_timeout",
            "deadlock detected" => "deadlock",
            _ => match kind {
                DatabaseErrorKind::SerializationFailure => "serialization_failure",
                DatabaseErrorKind::ClosedConnection | DatabaseErrorKind::UnableToSendCommand => {
                    "connection"
                }
                DatabaseErrorKind::UniqueViolation
                | DatabaseErrorKind::ForeignKeyViolation
                | DatabaseErrorKind::CheckViolation
                | DatabaseErrorKind::NotNullViolation
                | DatabaseErrorKind::ExclusionViolation
                | DatabaseErrorKind::RestrictViolation => "constraint",
                DatabaseErrorKind::ReadOnlyTransaction => "read_only",
                _ => "query",
            },
        },
        Error::QueryBuilderError(source) => match source.downcast_ref::<std::io::Error>() {
            Some(io) => match io.to_string().as_str() {
                "database admission capacity exceeded" => "pool_admission",
                "database connection checkout timed out" => "pool_checkout_timeout",
                "database operation timed out" => "operation_timeout",
                _ => "query_builder_or_acquire",
            },
            None => "query_builder_or_acquire",
        },
        Error::NotFound => "not_found",
        Error::DeserializationError(_) => "deserialization",
        Error::SerializationError(_) => "serialization",
        Error::RollbackErrorOnCommit { .. }
        | Error::RollbackTransaction
        | Error::AlreadyInTransaction
        | Error::NotInTransaction
        | Error::BrokenTransactionManager => "transaction",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_diagnostics_distinguish_timeouts_without_exposing_details() {
        for (message, expected) in [
            ("database admission capacity exceeded", "pool_admission"),
            (
                "database connection checkout timed out",
                "pool_checkout_timeout",
            ),
            ("database operation timed out", "operation_timeout"),
            ("postgres://private", "query_builder_or_acquire"),
        ] {
            let error = Error::QueryBuilderError(Box::new(std::io::Error::other(message)));
            assert_eq!(category(&error), expected);
        }
        for (kind, message, expected) in [
            (
                DatabaseErrorKind::Unknown,
                "canceling statement due to lock timeout",
                "lock_timeout",
            ),
            (
                DatabaseErrorKind::Unknown,
                "canceling statement due to statement timeout",
                "statement_timeout",
            ),
            (DatabaseErrorKind::Unknown, "private query text", "query"),
            (
                DatabaseErrorKind::UniqueViolation,
                "private value",
                "constraint",
            ),
            (
                DatabaseErrorKind::ClosedConnection,
                "private host",
                "connection",
            ),
        ] {
            let error = Error::DatabaseError(kind, Box::new(message.to_owned()));
            assert_eq!(category(&error), expected);
            let public = crate::Error::from(error);
            assert_eq!(public.status(), 503);
            assert_eq!(public.to_string(), "storage_unavailable");
        }
    }
}
