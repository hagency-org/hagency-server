#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod connection;
mod error;
mod run_query_dsl;
mod transaction;

pub use connection::{Db, GetConnection};
/// The upstream Diesel query builder, types, and derive macros.
pub use diesel;
/// The upstream async connections and explicit streaming API.
pub use diesel_async;
pub use error::{Error, OptionalExtension, Result};
pub use run_query_dsl::{RunQueryDsl, SaveChangesDsl};
pub use transaction::{TransactionCallback, transaction};

/// Upstream connection pool builders and manager types.
pub mod pool {
    #[cfg(any(feature = "deadpool", feature = "bb8"))]
    pub use diesel_async::pooled_connection::AsyncDieselConnectionManager;
    #[cfg(feature = "bb8")]
    pub use diesel_async::pooled_connection::bb8;
    #[cfg(feature = "deadpool")]
    pub use diesel_async::pooled_connection::deadpool;
}

/// Diesel's query-building traits with Horme's async execution traits.
///
/// Prefer this prelude to importing multiple `RunQueryDsl` traits together.
pub mod prelude {
    pub use diesel::prelude::*;
    pub use diesel_async::AsyncConnection;

    pub use crate::{
        Db, Error, GetConnection, OptionalExtension, Result, RunQueryDsl, SaveChangesDsl,
    };
}
