use std::future::Future;
use std::ops::DerefMut;

use diesel_async::{AsyncConnection, AsyncConnectionCore};

use crate::{Error, Result, TransactionCallback, transaction};

/// Provide a short-lived connection lease when an operation actually runs.
///
/// A pooled provider must return the checkout guard, rather than caching it in
/// itself. Dropping that guard must release the lease. A direct connection
/// returns a borrow and remains owned by its caller.
pub trait GetConnection: Send {
    /// The underlying async connection.
    type Connection: AsyncConnectionCore;
    /// An owned pool checkout or a borrow of an existing connection.
    type Lease<'a>: DerefMut<Target = Self::Connection> + Send
    where
        Self: 'a;

    /// Acquire a lease. Queries call this inside their future, once per operation.
    fn get_mut_conn(&mut self) -> impl Future<Output = Result<Self::Lease<'_>>> + Send;
}

impl<C: AsyncConnectionCore> GetConnection for C {
    type Connection = C;
    type Lease<'a>
        = &'a mut C
    where
        Self: 'a;

    async fn get_mut_conn(&mut self) -> Result<Self::Lease<'_>> {
        Ok(self)
    }
}

/// A cloneable pool handle that never stores a checked-out connection.
///
/// Clone this handle for concurrent tasks. Pass `&mut db` through ordinary
/// business functions, and pass the callback's connection through transactional
/// business functions. Neither constructing nor cloning `Db` acquires a lease.
#[derive(Clone, Debug)]
pub struct Db<P> {
    pool: P,
}

impl<P> Db<P> {
    /// Wrap an existing pool without acquiring a connection.
    pub fn new(pool: P) -> Self {
        Self { pool }
    }

    /// Access the upstream pool, for example to inspect pool metrics.
    pub fn pool(&self) -> &P {
        &self.pool
    }

    /// Consume the handle and return its upstream pool.
    pub fn into_pool(self) -> P {
        self.pool
    }

    /// Hold one lease for a complete upstream transaction.
    ///
    /// Use the supplied connection for every operation in the transaction.
    /// Starting another transaction on that connection uses upstream savepoints.
    pub fn transaction<'a, 'conn, F, T, E>(
        &'conn mut self,
        callback: F,
    ) -> impl Future<Output = std::result::Result<T, E>> + Send + 'conn
    where
        Self: GetConnection,
        <Self as GetConnection>::Connection: AsyncConnection,
        for<'r> F: AsyncFnOnce(&'r mut <Self as GetConnection>::Connection) -> std::result::Result<T, E>
            + TransactionCallback<
                &'r mut <Self as GetConnection>::Connection,
                std::result::Result<T, E>,
            > + Send
            + 'a,
        T: Send + 'a,
        E: From<Error> + From<diesel::result::Error> + Send + 'a,
        'a: 'conn,
    {
        transaction(self, callback)
    }
}

#[cfg(feature = "deadpool")]
impl<C> GetConnection for Db<diesel_async::pooled_connection::deadpool::Pool<C>>
where
    C: diesel_async::pooled_connection::PoolableConnection + 'static,
    diesel_async::pooled_connection::AsyncDieselConnectionManager<C>:
        deadpool::managed::Manager<Type = C, Error = diesel_async::pooled_connection::PoolError>,
{
    type Connection = C;
    type Lease<'a>
        = diesel_async::pooled_connection::deadpool::Object<C>
    where
        Self: 'a;

    async fn get_mut_conn(&mut self) -> Result<Self::Lease<'_>> {
        self.pool
            .get()
            .await
            .map_err(|error| Error::Acquire(Box::new(error)))
    }
}

#[cfg(feature = "bb8")]
impl<C> GetConnection for Db<diesel_async::pooled_connection::bb8::Pool<C>>
where
    C: diesel_async::pooled_connection::PoolableConnection + 'static,
    diesel_async::pooled_connection::AsyncDieselConnectionManager<C>:
        bb8::ManageConnection<Connection = C, Error = diesel_async::pooled_connection::PoolError>,
{
    type Connection = C;
    type Lease<'a>
        = diesel_async::pooled_connection::bb8::PooledConnection<'a, C>
    where
        Self: 'a;

    async fn get_mut_conn(&mut self) -> Result<Self::Lease<'_>> {
        self.pool
            .get()
            .await
            .map_err(|error| Error::Acquire(Box::new(error)))
    }
}
