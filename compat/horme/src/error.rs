use std::error::Error as StdError;
use std::fmt;

/// A result that distinguishes pool acquisition failures from query failures.
pub type Result<T> = std::result::Result<T, Error>;

/// An error acquiring a lease or executing a Diesel query.
#[derive(Debug)]
pub enum Error {
    /// The connection pool could not provide a connection.
    Acquire(Box<dyn StdError + Send + Sync>),
    /// Diesel failed to execute or deserialize a query or transaction.
    Query(diesel::result::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Acquire(error) => write!(f, "connection acquisition failed: {error}"),
            Self::Query(error) => error.fmt(f),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(match self {
            Self::Acquire(error) => error.as_ref(),
            Self::Query(error) => error,
        })
    }
}

impl From<diesel::result::Error> for Error {
    fn from(error: diesel::result::Error) -> Self {
        Self::Query(error)
    }
}

/// Convert only Diesel's `NotFound` error into `Ok(None)`.
pub trait OptionalExtension<T> {
    /// Keep acquisition and other query errors intact.
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::Query(diesel::result::Error::NotFound)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
