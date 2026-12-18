// Adapted from Horme 0.4.0 to use Diesel 2.4 query trait bounds.
use std::future::Future;

use diesel::query_dsl::{RunQueryDslSupport, methods::LimitDsl};
use diesel_async::methods::{ExecuteDsl, LoadQuery};

use crate::{GetConnection, Result};

/// Execute Diesel queries with a lease acquired inside each operation's future.
///
/// Buffered results are materialized before releasing the lease. For streaming,
/// acquire a lease explicitly and call `diesel_async::RunQueryDsl::load_stream`.
pub trait RunQueryDsl<P: GetConnection>: Sized + RunQueryDslSupport {
    /// Execute a command and release its lease before returning the row count.
    fn execute(self, source: &mut P) -> impl Future<Output = Result<usize>> + Send
    where
        Self: ExecuteDsl<P::Connection> + Send,
    {
        async move {
            let mut lease = source.get_mut_conn().await?;
            Ok(ExecuteDsl::execute(self, &mut *lease).await?)
        }
    }

    /// Load all rows and release the lease before returning the owned vector.
    fn load<'query, U: Send>(self, source: &mut P) -> impl Future<Output = Result<Vec<U>>> + Send
    where
        Self: LoadQuery<'query, P::Connection, U> + Send + 'query,
    {
        async move {
            let mut lease = source.get_mut_conn().await?;
            Ok(diesel_async::RunQueryDsl::load(self, &mut *lease).await?)
        }
    }

    /// Return the first affected row, or `Error::Query(NotFound)`.
    fn get_result<'query, U: Send>(self, source: &mut P) -> impl Future<Output = Result<U>> + Send
    where
        Self: LoadQuery<'query, P::Connection, U> + Send + 'query,
    {
        async move {
            let mut lease = source.get_mut_conn().await?;
            Ok(diesel_async::RunQueryDsl::get_result(self, &mut *lease).await?)
        }
    }

    /// Alias for `get_result`.
    fn get<'query, U: Send>(self, source: &mut P) -> impl Future<Output = Result<U>> + Send
    where
        Self: LoadQuery<'query, P::Connection, U> + Send + 'query,
    {
        RunQueryDsl::get_result(self, source)
    }

    /// Alias for `load`, useful with commands containing `RETURNING`.
    fn get_results<'query, U: Send>(
        self,
        source: &mut P,
    ) -> impl Future<Output = Result<Vec<U>>> + Send
    where
        Self: LoadQuery<'query, P::Connection, U> + Send + 'query,
    {
        RunQueryDsl::load(self, source)
    }

    /// Add `LIMIT 1` and return a row, or `Error::Query(NotFound)`.
    fn first<'query, U: Send>(self, source: &mut P) -> impl Future<Output = Result<U>> + Send
    where
        Self: LimitDsl + Send,
        diesel::dsl::Limit<Self>:
            RunQueryDslSupport + LoadQuery<'query, P::Connection, U> + Send + 'query,
    {
        let query = LimitDsl::limit(self, 1);
        async move {
            let mut lease = source.get_mut_conn().await?;
            Ok(diesel_async::RunQueryDsl::get_result(query, &mut *lease).await?)
        }
    }
}

impl<T, P: GetConnection> RunQueryDsl<P> for T where T: RunQueryDslSupport {}

/// Save a changeset using one lease for the whole upstream operation.
pub trait SaveChangesDsl<P: GetConnection>: Sized {
    /// Reuse one connection even when the backend needs more than one statement.
    fn save_changes<U: Send>(self, source: &mut P) -> impl Future<Output = Result<U>> + Send
    where
        Self: diesel::associations::Identifiable + Send,
        P::Connection: diesel_async::UpdateAndFetchResults<Self, U>,
    {
        async move {
            let mut lease = source.get_mut_conn().await?;
            Ok(diesel_async::UpdateAndFetchResults::update_and_fetch(&mut *lease, self).await?)
        }
    }
}

impl<T, P: GetConnection> SaveChangesDsl<P> for T where
    T: diesel_async::SaveChangesDsl<P::Connection>
{
}
