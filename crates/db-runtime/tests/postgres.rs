use std::time::Duration;

use diesel::{QueryableByName, sql_types::Bool};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
use hagency_db_runtime::Database;

fn url() -> String {
    std::env::var("DB_TEST_DATABASE_URL").expect("an isolated DB_TEST_DATABASE_URL is required")
}

async fn ping(db: &Database) {
    tokio::time::timeout(
        Duration::from_secs(3),
        db.with_connection(async |connection| {
            diesel::sql_query("SELECT 1").execute(connection).await
        }),
    )
    .await
    .expect("the next operation must make progress")
    .unwrap();
}

#[derive(Debug, QueryableByName)]
struct Backend {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pid: i32,
}

async fn readonly_backend(db: &Database) -> i32 {
    db.with_readonly_connection(async |connection| {
        diesel::sql_query("SELECT pg_backend_pid() AS pid")
            .get_result::<Backend>(connection)
            .await
    })
    .await
    .unwrap()
    .pid
}

async fn wait_for_backend_exit(observer: &mut AsyncPgConnection, pid: i32) {
    #[derive(QueryableByName)]
    struct Present {
        #[diesel(sql_type = Bool)]
        present: bool,
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let present = diesel::sql_query(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1) AS present",
            )
            .bind::<diesel::sql_types::Integer, _>(pid)
            .get_result::<Present>(observer)
            .await
            .unwrap()
            .present;
            if !present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the discarded physical session must close promptly");
}

#[tokio::test]
async fn readonly_success_reuses_session_and_releases_completed_future() {
    let db = Database::connect(&url(), 1).unwrap();
    let mut completed = Box::pin(db.with_readonly_connection(async |connection| {
        diesel::sql_query("SELECT pg_backend_pid() AS pid")
            .get_result::<Backend>(connection)
            .await
    }));
    let original = completed.as_mut().await.unwrap().pid;
    assert_eq!(db.status().available, 1);
    // Keep the completed future alive: it must not retain the only connection.
    for _ in 0..3 {
        let reused = tokio::time::timeout(Duration::from_secs(3), readonly_backend(&db))
            .await
            .expect("a completed read must release the only pool slot");
        assert_eq!(
            reused, original,
            "successful reads reuse the physical session"
        );
    }
    assert_eq!(db.checkout_count(), 4);
    drop(completed);
}

#[tokio::test]
async fn readonly_reads_alternate_with_writes_on_a_clean_session() {
    #[derive(QueryableByName)]
    struct Snapshot {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        pid: i32,
        #[diesel(sql_type = diesel::sql_types::Integer)]
        value: i32,
        #[diesel(sql_type = diesel::sql_types::Text)]
        lock_timeout: String,
        #[diesel(sql_type = Bool)]
        holds_lock: bool,
    }
    let db = Database::connect(&url(), 1).unwrap();
    db.with_connection(async |connection| {
        connection
            .batch_execute(
                "CREATE TEMP TABLE readonly_write_probe(value integer NOT NULL); \
                 INSERT INTO readonly_write_probe VALUES (0)",
            )
            .await
    })
    .await
    .unwrap();
    let snapshot = async || {
        db.with_readonly_connection(async |connection| {
            diesel::sql_query(
                "SELECT pg_backend_pid() AS pid, value, \
                 current_setting('lock_timeout') AS lock_timeout, \
                 EXISTS(SELECT 1 FROM pg_locks WHERE pid=pg_backend_pid() \
                        AND locktype='advisory' AND granted) AS holds_lock \
                 FROM readonly_write_probe",
            )
            .get_result::<Snapshot>(connection)
            .await
        })
        .await
        .unwrap()
    };
    let initial = snapshot().await;
    assert_eq!(initial.value, 0);
    assert!(!initial.holds_lock);
    for expected in 1..=3 {
        db.with_connection(async |connection| {
            connection
                .batch_execute(
                    "BEGIN; UPDATE readonly_write_probe SET value=value+1; COMMIT; \
                     SET lock_timeout='123ms'; SELECT pg_advisory_lock(5210750088328995)",
                )
                .await
        })
        .await
        .unwrap();
        let current = snapshot().await;
        assert_eq!(
            current.pid, initial.pid,
            "reads and writes share one session"
        );
        assert_eq!(
            current.value, expected,
            "the read observes the committed write"
        );
        assert_eq!(current.lock_timeout, initial.lock_timeout);
        assert!(
            !current.holds_lock,
            "the writer's session lock was released"
        );
    }
    assert_eq!(db.status().available, 1);
}

#[tokio::test]
async fn readonly_operation_timeout_discards_session() {
    let db = Database::with_timeouts(
        &url(),
        1,
        Duration::from_secs(1),
        Duration::from_millis(250),
    )
    .unwrap();
    let original = readonly_backend(&db).await;
    let mut observer = AsyncPgConnection::establish(&url()).await.unwrap();
    let error = db
        .with_readonly_connection(async |connection| {
            diesel::sql_query("SELECT 1").execute(connection).await?;
            // Exceed the callback deadline after SQL completes so this exercises
            // the runtime timeout, independently of PostgreSQL statement_timeout.
            std::future::pending::<diesel::QueryResult<()>>().await
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("database operation timed out"));
    wait_for_backend_exit(&mut observer, original).await;
    assert_ne!(readonly_backend(&db).await, original);
    assert_eq!(db.status().available, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_cancelled_running_query_discards_session() {
    #[derive(QueryableByName)]
    struct Running {
        #[diesel(sql_type = Bool)]
        running: bool,
    }
    let db = Database::connect(&url(), 1).unwrap();
    let original = readonly_backend(&db).await;
    let mut observer = AsyncPgConnection::establish(&url()).await.unwrap();
    let task = tokio::spawn({
        let db = db.clone();
        async move {
            db.with_readonly_connection(async |connection| {
                diesel::sql_query("SELECT pg_sleep(20) /* readonly_cancel_probe */")
                    .execute(connection)
                    .await
            })
            .await
        }
    });
    // Observe actual SQL execution before aborting, rather than racing checkout.
    let observed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let running = diesel::sql_query(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE pid=$1 AND state='active' AND wait_event='PgSleep' \
                 AND query LIKE '%readonly_cancel_probe%') AS running",
            )
            .bind::<diesel::sql_types::Integer, _>(original)
            .get_result::<Running>(&mut observer)
            .await
            .unwrap()
            .running;
            if running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    observed.expect("observe the read running before cancelling it");
    wait_for_backend_exit(&mut observer, original).await;
    assert_ne!(readonly_backend(&db).await, original);
    assert_eq!(db.status().available, 1);
}

#[tokio::test]
async fn nested_same_pool_fails_before_checkout_and_independent_pools_work() {
    let db = Database::connect(&url(), 1).unwrap();
    let clone = db.clone();
    db.with_connection(async |connection| {
        let error = tokio::time::timeout(
            Duration::from_millis(200),
            clone.with_connection(async |inner| diesel::sql_query("SELECT 1").execute(inner).await),
        )
        .await
        .expect("nested acquisition must fail without waiting for the held slot")
        .unwrap_err();
        assert!(error.to_string().contains("nested acquisition"), "{error}");
        diesel::sql_query("SELECT 1").execute(connection).await
    })
    .await
    .unwrap();
    assert_eq!(db.checkout_count(), 1);
    assert_eq!(db.status().available, 1);

    // Task-local scope must not mark unrelated futures as nested or leak after an error.
    let ((), ()) = tokio::join!(ping(&db), ping(&clone));
    let other = Database::connect(&url(), 1).unwrap();
    db.with_connection(async |connection| {
        ping(&other).await;
        diesel::sql_query("SELECT 1").execute(connection).await
    })
    .await
    .unwrap();
    ping(&db).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_running_query_releases_database_lock_and_pool_slot() {
    let db = Database::connect(&url(), 1).unwrap();
    let task_db = db.clone();
    let (ready, started) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        task_db
            .with_connection(async |connection| {
                connection
                    .batch_execute("BEGIN; SELECT pg_advisory_xact_lock(5210750088328998)")
                    .await?;
                ready.send(()).unwrap();
                diesel::sql_query("SELECT pg_sleep(20)")
                    .execute(connection)
                    .await
            })
            .await
    });
    started.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    #[derive(QueryableByName)]
    struct Acquired {
        #[diesel(sql_type = Bool)]
        acquired: bool,
    }
    let mut observer = AsyncPgConnection::establish(&url()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let acquired =
                diesel::sql_query("SELECT pg_try_advisory_xact_lock(5210750088328998) AS acquired")
                    .get_result::<Acquired>(&mut observer)
                    .await
                    .unwrap()
                    .acquired;
            if acquired {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cancellation must stop SQL and release transaction locks");
    ping(&db).await;
}

#[tokio::test]
async fn operation_deadline_releases_slot_and_unpolled_or_completed_futures_do_not_hold_it() {
    let db = Database::with_timeouts(
        &url(),
        1,
        Duration::from_secs(1),
        Duration::from_millis(200),
    )
    .unwrap();
    let future = db.with_connection(async |connection| {
        diesel::sql_query("SELECT 1").execute(connection).await
    });
    drop(future);
    assert_eq!(db.checkout_count(), 0);
    let mut completed = Box::pin(db.with_connection(async |connection| {
        diesel::sql_query("SELECT 1").execute(connection).await
    }));
    completed.as_mut().await.unwrap();
    assert_eq!(
        db.status().available,
        1,
        "release before the completed future is dropped"
    );
    let error = db
        .with_connection(async |_connection| {
            std::future::pending::<diesel::QueryResult<()>>().await
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("operation timed out"));
    ping(&db).await;
}

#[test]
fn zero_pool_size_or_timeouts_are_rejected() {
    assert!(Database::connect("postgres://unused", 0).is_err());
    assert!(
        Database::with_timeouts(
            "postgres://unused",
            1,
            Duration::ZERO,
            Duration::from_secs(1)
        )
        .is_err()
    );
    assert!(
        Database::with_timeouts(
            "postgres://unused",
            1,
            Duration::from_secs(1),
            Duration::ZERO
        )
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_beyond_admission_capacity_queue_until_checkout_timeout() {
    // One connection admits two requests; the rest must queue rather than fail.
    let db =
        Database::with_timeouts(&url(), 1, Duration::from_secs(5), Duration::from_secs(5)).unwrap();
    let tasks = (0..5)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move {
                db.with_connection(async |connection| {
                    diesel::sql_query("SELECT pg_sleep(0.2)")
                        .execute(connection)
                        .await
                })
                .await
            })
        })
        .collect::<Vec<_>>();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(db.checkout_count(), 5);
    assert_eq!(db.status().available, 1);

    // The wait stays bounded: a held connection still times out queued requests.
    let short = Database::with_timeouts(
        &url(),
        1,
        Duration::from_millis(300),
        Duration::from_secs(5),
    )
    .unwrap();
    let (ready, started) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn({
        let short = short.clone();
        async move {
            short
                .with_connection(async |connection| {
                    ready.send(()).unwrap();
                    diesel::sql_query("SELECT pg_sleep(1.5)")
                        .execute(connection)
                        .await
                })
                .await
        }
    });
    started.await.unwrap();
    let waiters = (0..2)
        .map(|_| {
            let short = short.clone();
            tokio::spawn(async move {
                short
                    .with_connection(async |connection| {
                        diesel::sql_query("SELECT 1").execute(connection).await
                    })
                    .await
            })
        })
        .collect::<Vec<_>>();
    for waiter in waiters {
        let error = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("queued requests give up at the checkout timeout")
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("checkout timed out") || error.contains("admission capacity exceeded"),
            "{error}"
        );
    }
    holder.await.unwrap().unwrap();
    ping(&short).await;
}

#[tokio::test]
async fn terminated_idle_connection_is_replaced_before_the_next_query() {
    #[derive(QueryableByName)]
    struct Backend {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        pid: i32,
    }
    let db = Database::connect(&url(), 1).unwrap();
    let previous = db
        .with_connection(async |connection| {
            diesel::sql_query("SELECT pg_backend_pid() AS pid")
                .get_result::<Backend>(connection)
                .await
        })
        .await
        .unwrap()
        .pid;
    let mut observer = AsyncPgConnection::establish(&url()).await.unwrap();
    diesel::sql_query("SELECT pg_terminate_backend($1)")
        .bind::<diesel::sql_types::Integer, _>(previous)
        .execute(&mut observer)
        .await
        .unwrap();
    let replacement = db
        .with_connection(async |connection| {
            diesel::sql_query("SELECT pg_backend_pid() AS pid")
                .get_result::<Backend>(connection)
                .await
        })
        .await
        .unwrap()
        .pid;
    assert_ne!(previous, replacement);
    assert_eq!(db.status().available, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_callback_with_abandoned_stream_stops_sql_and_releases_locks() {
    // Flush an initial result batch before the backend sleeps, so load_stream
    // returns while SQL is still executing rather than waiting for its first row.
    const QUERY: &str = "SELECT true AS acquired FROM generate_series(1,1000) UNION ALL SELECT true AS acquired FROM pg_sleep(20) /* callback_error_probe */";
    #[derive(QueryableByName)]
    struct Acquired {
        #[diesel(sql_type = Bool)]
        acquired: bool,
    }
    let db = Database::connect(&url(), 1).unwrap();
    let task_db = db.clone();
    let (ready, started) = tokio::sync::oneshot::channel();
    let (finish, released) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        task_db
            .with_connection(async |connection| {
                connection
                    .batch_execute("BEGIN; SELECT pg_advisory_xact_lock(5210750088328996)")
                    .await?;
                let stream = diesel::sql_query(QUERY)
                    .load_stream::<Acquired>(connection)
                    .await?;
                ready.send(()).unwrap();
                released.await.unwrap();
                drop(stream);
                Err::<(), _>(diesel::result::Error::QueryBuilderError(Box::new(
                    std::io::Error::other("callback failed"),
                )))
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    let mut observer = AsyncPgConnection::establish(&url()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let running = diesel::sql_query("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND state='active' AND wait_event='PgSleep' AND query=$1) AS acquired")
                .bind::<diesel::sql_types::Text,_>(QUERY).get_result::<Acquired>(&mut observer).await.unwrap().acquired;
            if running { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("observe SQL execution before abandoning the stream");
    finish.send(()).unwrap();
    assert!(
        task.await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("callback failed")
    );
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if diesel::sql_query("SELECT pg_try_advisory_xact_lock(5210750088328996) AS acquired")
                .get_result::<Acquired>(&mut observer)
                .await
                .unwrap()
                .acquired
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an error must cancel unfinished SQL and release its transaction lock");
    ping(&db).await;
}
