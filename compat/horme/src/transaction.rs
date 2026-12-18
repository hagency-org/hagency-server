use std::future::Future;

use diesel_async::AsyncConnection;

use crate::{Error, GetConnection};

/// A bound that makes the future returned by an async callback `Send`.
///
/// This bridge is needed while `AsyncFnOnce::CallOnceFuture` cannot be named on
/// stable Rust. It lets transaction callbacks borrow their connection and
/// outside data without boxing the callback's future.
#[doc(hidden)]
pub trait TransactionCallback<A, R>:
    AsyncFnOnce(A) -> R + FnOnce(A) -> <Self as TransactionCallback<A, R>>::Future
{
    /// The callback's sendable future.
    type Future: Future<Output = R> + Send;
}

impl<F, A, R, Fut> TransactionCallback<A, R> for F
where
    F: AsyncFnOnce(A) -> R + FnOnce(A) -> Fut,
    Fut: Future<Output = R> + Send,
{
    type Future = Fut;
}

/// Run a transaction on one lease from any provider.
///
/// Acquisition, commit, rollback, and savepoints use the upstream pool and
/// Diesel-async implementations. Pass the callback's connection to nested
/// business functions; acquiring from the pool creates another lease.
// Using `async fn` loses the explicit future bound and makes nested borrowed
// callbacks fail with "implementation of Send is not general enough".
#[allow(
    clippy::manual_async_fn,
    reason = "Nested transaction callbacks require the explicit Send + 'conn future bound"
)]
pub fn transaction<'a, 'conn, P, F, T, E>(
    source: &'conn mut P,
    callback: F,
) -> impl Future<Output = std::result::Result<T, E>> + Send + 'conn
where
    P: GetConnection,
    P::Connection: AsyncConnection,
    for<'r> F: AsyncFnOnce(&'r mut P::Connection) -> std::result::Result<T, E>
        + TransactionCallback<&'r mut P::Connection, std::result::Result<T, E>>
        + Send
        + 'a,
    T: Send + 'a,
    E: From<Error> + From<diesel::result::Error> + Send + 'a,
    'a: 'conn,
{
    async move {
        let mut lease = source.get_mut_conn().await.map_err(E::from)?;
        AsyncConnection::transaction(&mut *lease, callback).await
    }
}
