//! Pool configuration, timeout scopes and cancellation cleanup for Horme queries.
#![forbid(unsafe_code)]
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use diesel::result::{Error, QueryResult};
use diesel_async::pooled_connection::deadpool::{Hook, HookError, Object, Pool};
use diesel_async::pooled_connection::{AsyncDieselConnectionManager, PoolError};
use diesel_async::{AsyncPgConnection, SimpleAsyncConnection};
use horme::GetConnection;
use tokio::sync::Semaphore;

tokio::task_local! {
    // Scope follows the polled future, including nested join!/select! branches.
    // Spawned tasks have independent scopes and remain bounded by admission/timeouts.
    static ACTIVE_DATABASES: Vec<usize>;
}

/// How long one operation of a pool made by `Database::connect` may take: all
/// its callback does, a transaction with its commit included. An operation
/// that takes longer is cancelled and rolled back, unless its commit was
/// already sent, which can then still land a moment later. Callers rely on
/// it: an operation that read the clock commits within about this of that
/// reading, or not at all.
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Database(Arc<Inner>);

struct Inner {
    // Horme owns only the pool handle. Raw provider access never leaves this crate.
    pool: horme::Db<Pool<AsyncPgConnection>>,
    admission: Arc<Semaphore>,
    checkout_timeout: Duration,
    operation_timeout: Duration,
    checkouts: AtomicU64,
    reset: String,
}

fn failure(message: impl Into<String>) -> Error {
    Error::QueryBuilderError(Box::new(std::io::Error::other(message.into())))
}

/// A dropped operation must close its session, never silently recycle an active query.
struct CheckedOut {
    connection: Option<Object<AsyncPgConnection>>,
    completed: bool,
    cleanup_timeout: Duration,
    admission: Option<tokio::sync::OwnedSemaphorePermit>,
}
impl Drop for CheckedOut {
    fn drop(&mut self) {
        if !self.completed
            && let Some(connection) = self.connection.take()
        {
            let connection = Object::take(connection);
            // A callback error does not prove SQL has finished: dropping an
            // unfinished row stream can leave its query executing on PostgreSQL.
            cancel_and_discard(connection, self.admission.take(), self.cleanup_timeout);
        }
    }
}

fn cancel_and_discard(
    mut connection: AsyncPgConnection,
    admission: Option<tokio::sync::OwnedSemaphorePermit>,
    cleanup_timeout: Duration,
) {
    let cancellation = connection.cancel_token();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            // Keep admission until cleanup completes, even though the pool slot is removed.
            let _admission = admission;
            let _ = tokio::time::timeout(cleanup_timeout, async {
                // Pool sessions are opened by Diesel's default `AsyncPgConnection::establish`,
                // which always connects with `NoTls`, so the cancel request matches them.
                // Pass the same connector here if pool connections ever use TLS.
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    cancellation.cancel_query(tokio_postgres::NoTls),
                )
                .await;
                let _ = connection.batch_execute("ROLLBACK").await;
            })
            .await;
            drop(connection);
        });
    }
    // Without a runtime, dropping the owned connection still closes its transport.
}

impl Database {
    pub fn connect(url: &str, pool_size: usize) -> QueryResult<Self> {
        Self::with_timeouts(url, pool_size, Duration::from_secs(5), OPERATION_TIMEOUT)
    }

    pub fn with_timeouts(
        url: &str,
        pool_size: usize,
        checkout_timeout: Duration,
        operation_timeout: Duration,
    ) -> QueryResult<Self> {
        Self::with_session_setup(url, pool_size, checkout_timeout, operation_timeout, "")
    }

    /// Additional trusted, fixed session defaults, applied on creation and after RESET ALL.
    pub fn with_session_setup(
        url: &str,
        pool_size: usize,
        checkout_timeout: Duration,
        operation_timeout: Duration,
        session_setup: &'static str,
    ) -> QueryResult<Self> {
        if pool_size == 0 {
            return Err(failure("database pool size must be positive"));
        }
        if checkout_timeout.is_zero() || operation_timeout.is_zero() {
            return Err(failure("database timeouts must be positive"));
        }
        let manager = AsyncDieselConnectionManager::<AsyncPgConnection>::new(url);
        let statement_ms = operation_timeout.as_millis().max(1);
        let setup = format!(
            "SET TIME ZONE 'UTC'; SET CLIENT_ENCODING TO 'UTF8'; SET statement_timeout = {statement_ms}; SET lock_timeout = {statement_ms}; SET idle_in_transaction_session_timeout = {statement_ms}; {session_setup}"
        );
        let reset = format!("ROLLBACK; SELECT pg_advisory_unlock_all(); RESET ALL; {setup}");
        let pool = Pool::builder(manager)
            .max_size(pool_size)
            .runtime(deadpool::Runtime::Tokio1)
            .post_create(Hook::async_fn(
                move |connection: &mut AsyncPgConnection, _| {
                    let setup = setup.clone();
                    Box::pin(async move {
                        connection
                            .batch_execute(&setup)
                            .await
                            .map_err(|e| HookError::Backend(PoolError::QueryError(e)))
                    })
                },
            ))
            .build()
            .map_err(|e| failure(e.to_string()))?;
        Ok(Self(Arc::new(Inner {
            pool: horme::Db::new(pool),
            admission: Arc::new(Semaphore::new(pool_size.saturating_mul(2))),
            checkout_timeout,
            operation_timeout,
            checkouts: AtomicU64::new(0),
            reset,
        })))
    }

    /// Borrow once for this callback; return the connection before returning its result.
    /// Keep callbacks limited to database work. Same-task reentry into this pool is
    /// rejected before checkout; pass this connection through helpers instead.
    /// External waits and separately spawned tasks still require caller discipline
    /// and remain bounded by admission and operation deadlines.
    ///
    /// Results cannot borrow the callback's connection:
    ///
    /// ```compile_fail
    /// use hagency_db_runtime::Database;
    /// use horme::diesel_async::AsyncPgConnection;
    ///
    /// async fn escape(db: &Database) -> &mut AsyncPgConnection {
    ///     db.with_connection(async |conn| Ok::<_, diesel::result::Error>(conn))
    ///         .await.unwrap()
    /// }
    /// ```
    #[allow(
        clippy::manual_async_fn,
        reason = "Borrowed async callbacks require an explicit Send future bound"
    )]
    pub fn with_connection<'a, 'conn, R, E, F>(
        &'conn self,
        callback: F,
    ) -> impl Future<Output = Result<R, E>> + Send + 'conn
    where
        for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> Result<R, E>
            + horme::TransactionCallback<&'r mut AsyncPgConnection, Result<R, E>>
            + Send
            + 'a,
        E: From<Error> + Send + 'a,
        R: Send + 'a,
        'a: 'conn,
    {
        self.with_connection_inner(true, callback)
    }

    /// Borrow once for a read-only single-statement query that does not open
    /// transactions, mutate session settings, or acquire session advisory locks.
    ///
    /// Skips the post-query `RESET ALL` round trip on success; errors, timeouts,
    /// cancellations, and panics still cancel and discard the physical connection.
    #[allow(
        clippy::manual_async_fn,
        reason = "Borrowed async callbacks require an explicit Send future bound"
    )]
    pub fn with_readonly_connection<'a, 'conn, R, E, F>(
        &'conn self,
        callback: F,
    ) -> impl Future<Output = Result<R, E>> + Send + 'conn
    where
        for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> Result<R, E>
            + horme::TransactionCallback<&'r mut AsyncPgConnection, Result<R, E>>
            + Send
            + 'a,
        E: From<Error> + Send + 'a,
        R: Send + 'a,
        'a: 'conn,
    {
        self.with_connection_inner(false, callback)
    }

    #[allow(
        clippy::manual_async_fn,
        reason = "Borrowed async callbacks require an explicit Send future bound"
    )]
    fn with_connection_inner<'a, 'conn, R, E, F>(
        &'conn self,
        reset_on_success: bool,
        callback: F,
    ) -> impl Future<Output = Result<R, E>> + Send + 'conn
    where
        for<'r> F: AsyncFnOnce(&'r mut AsyncPgConnection) -> Result<R, E>
            + horme::TransactionCallback<&'r mut AsyncPgConnection, Result<R, E>>
            + Send
            + 'a,
        E: From<Error> + Send + 'a,
        R: Send + 'a,
        'a: 'conn,
    {
        async move {
            let identity = Arc::as_ptr(&self.0) as usize;
            let mut active = ACTIVE_DATABASES.try_with(Clone::clone).unwrap_or_default();
            if active.contains(&identity) {
                return Err(failure(
                    "nested acquisition of the same database pool; reuse the callback connection",
                )
                .into());
            }
            active.push(identity);
            // Admission and checkout share one deadline, so a request queues for at
            // most the checkout timeout in total. Dropping this future while it waits
            // leaves the semaphore queue without consuming a permit.
            let deadline = tokio::time::Instant::now() + self.0.checkout_timeout;
            let admission =
                tokio::time::timeout_at(deadline, self.0.admission.clone().acquire_owned())
                    .await
                    .map_err(|_| self.timeout_error("database admission capacity exceeded"))?
                    .map_err(|_| failure("database admission capacity exceeded"))?;
            // Acquire through Horme only while the callback runs.
            let mut provider = self.0.pool.clone();
            let connection = tokio::time::timeout_at(deadline, provider.get_mut_conn())
                .await
                .map_err(|_| self.timeout_error("database connection checkout timed out"))?
                .map_err(|error| match error {
                    horme::Error::Query(error) => error,
                    horme::Error::Acquire(error) => Error::QueryBuilderError(error),
                })?;
            self.0.checkouts.fetch_add(1, Ordering::Relaxed);
            let mut checked = CheckedOut {
                connection: Some(connection),
                completed: false,
                cleanup_timeout: self
                    .0
                    .operation_timeout
                    .saturating_add(Duration::from_secs(2)),
                admission: Some(admission),
            };
            let result = tokio::time::timeout(
                self.0.operation_timeout,
                ACTIVE_DATABASES.scope(active, async {
                    let connection = checked.connection.as_mut().expect("checked out");
                    let output = callback(connection).await?;
                    if reset_on_success {
                        // Restore session state and release session locks before publishing the
                        // result. Cleanup is part of the operation deadline, not delayed until
                        // the next borrower.
                        connection
                            .batch_execute(&self.0.reset)
                            .await
                            .map_err(E::from)?;
                    }
                    Ok::<_, E>(output)
                }),
            )
            .await
            .map_err(|_| self.timeout_error("database operation timed out"))?;
            // An error can leave a transaction or protocol state behind: discard conservatively.
            checked.completed = result.is_ok();
            drop(checked);
            result
        }
    }

    fn timeout_error(&self, message: &'static str) -> Error {
        let pool = self.status();
        tracing::warn!(
            pool_size = pool.size,
            pool_max_size = pool.max_size,
            pool_available = pool.available,
            pool_waiting = pool.waiting,
            admission_available = self.0.admission.available_permits(),
            checkouts = self.checkout_count(),
            "{message}"
        );
        failure(message)
    }

    pub fn status(&self) -> deadpool::managed::Status {
        self.0.pool.pool().status()
    }
    pub fn checkout_count(&self) -> u64 {
        self.0.checkouts.load(Ordering::Relaxed)
    }
}

/// Preserve upstream Diesel errors, including NotFound, for application helpers.
pub fn query_error(error: horme::Error) -> Error {
    match error {
        horme::Error::Query(error) => error,
        horme::Error::Acquire(error) => Error::QueryBuilderError(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Nothing listens on port 1, so a checkout that gets past admission fails fast.
    const UNREACHABLE: &str = "postgres://hagency@127.0.0.1:1/unused";

    fn database(checkout_timeout: Duration) -> Database {
        Database::with_timeouts(UNREACHABLE, 1, checkout_timeout, Duration::from_secs(1)).unwrap()
    }

    fn exhaust_admission(db: &Database) -> Vec<tokio::sync::OwnedSemaphorePermit> {
        let permits = db.0.admission.available_permits();
        assert_eq!(permits, 2, "admission is twice the pool size");
        (0..permits)
            .map(|_| db.0.admission.clone().try_acquire_owned().unwrap())
            .collect()
    }

    async fn select_one(db: &Database) -> QueryResult<()> {
        db.with_connection(async |connection| connection.batch_execute("SELECT 1").await)
            .await
    }

    #[tokio::test]
    async fn exhausted_admission_waits_for_a_released_permit() {
        let db = database(Duration::from_secs(5));
        let mut held = exhaust_admission(&db);
        let waiter = tokio::spawn({
            let db = db.clone();
            async move { select_one(&db).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "a full admission queue must wait");
        held.pop();
        let error = tokio::time::timeout(Duration::from_secs(4), waiter)
            .await
            .expect("the waiter must proceed once a permit is released")
            .unwrap()
            .unwrap_err();
        // Admission succeeded; the unreachable server fails the checkout itself.
        assert!(!error.to_string().contains("admission"), "{error}");
        assert_eq!(db.checkout_count(), 0);
        assert_eq!(db.0.admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn admission_wait_is_bounded_by_the_checkout_timeout() {
        let db = database(Duration::from_millis(150));
        let _held = exhaust_admission(&db);
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(2), select_one(&db))
            .await
            .expect("admission must give up at the checkout timeout")
            .unwrap_err();
        assert!(
            error.to_string().contains("admission capacity exceeded"),
            "{error}"
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(db.0.admission.available_permits(), 0);
    }

    #[tokio::test]
    async fn cancelled_admission_wait_does_not_consume_a_permit() {
        let db = database(Duration::from_secs(5));
        let held = exhaust_admission(&db);
        let waiting = tokio::time::timeout(Duration::from_millis(100), select_one(&db)).await;
        assert!(
            waiting.is_err(),
            "the caller's own deadline cancels the wait"
        );
        drop(held);
        assert_eq!(db.0.admission.available_permits(), 2);
        // A later waiter is not starved by the cancelled one.
        let _held = exhaust_admission(&db);
    }

    #[tokio::test]
    async fn nested_acquisition_fails_before_waiting_for_admission() {
        let db = database(Duration::from_secs(5));
        let _held = exhaust_admission(&db);
        let identity = Arc::as_ptr(&db.0) as usize;
        let error = ACTIVE_DATABASES
            .scope(vec![identity], async {
                tokio::time::timeout(Duration::from_millis(200), select_one(&db))
                    .await
                    .expect("nested acquisition must not queue for admission")
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("nested acquisition"), "{error}");
    }

    #[tokio::test]
    async fn readonly_connection_enforces_admission_and_nested_guards() {
        let db = database(Duration::from_millis(150));
        let _held = exhaust_admission(&db);

        let identity = Arc::as_ptr(&db.0) as usize;
        let nested_err = ACTIVE_DATABASES
            .scope(vec![identity], async {
                db.with_readonly_connection(async |connection| {
                    connection.batch_execute("SELECT 1").await
                })
                .await
            })
            .await
            .unwrap_err();
        assert!(
            nested_err.to_string().contains("nested acquisition"),
            "{nested_err}"
        );

        let started = std::time::Instant::now();
        let timeout_err = db
            .with_readonly_connection(async |connection| connection.batch_execute("SELECT 1").await)
            .await
            .unwrap_err();
        assert!(
            timeout_err
                .to_string()
                .contains("admission capacity exceeded"),
            "{timeout_err}"
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
    }
}
