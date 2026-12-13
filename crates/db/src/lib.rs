use std::{str::FromStr, sync::Arc, time::Duration};

use sqlx::{
    ConnectOptions, Connection, Error, Pool, Sqlite, SqlitePool, Transaction,
    migrate::MigrateError,
    query_scalar,
    sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePoolOptions, SqliteSynchronous},
};
use utils::assets::asset_dir;

pub mod models;

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(30);

fn sqlite_connect_options(database_url: &str) -> Result<SqliteConnectOptions, Error> {
    sqlite_connect_options_with_timeout(database_url, SQLITE_BUSY_TIMEOUT)
}

fn sqlite_connect_options_with_timeout(
    database_url: &str,
    busy_timeout: Duration,
) -> Result<SqliteConnectOptions, Error> {
    Ok(SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(busy_timeout))
}

/// Pool options shared by every coordinator SQLite pool.
///
/// SQLite has a single writer, so a pooled connection left inside a
/// transaction holds the write lock and stops every write in the service.
/// sqlx 0.8 can hand such a connection back: a future cancelled during the
/// `begin` handshake (after the worker ran `BEGIN` but before the
/// `Transaction` guard exists) leaves the connection at transaction depth 1
/// with nothing to roll it back. Every later `begin_with` on it fails with
/// `InvalidSavePointStatement`, and every other writer gets `database is
/// locked`. The hooks below close such a connection instead of reusing it.
/// Closing the SQLite handle rolls the transaction back and releases its locks.
fn sqlite_pool_options() -> SqlitePoolOptions {
    SqlitePoolOptions::new()
        .after_release(|conn, _meta| {
            Box::pin(async move {
                // A dropped `Transaction` only queues its rollback. The worker
                // processes commands in order, so a ping drains it, and only
                // a genuinely leaked transaction remains.
                conn.ping().await?;
                Ok(connection_is_reusable(conn, "release"))
            })
        })
        .before_acquire(|conn, _meta| {
            Box::pin(async move { Ok(connection_is_reusable(conn, "acquire")) })
        })
}

/// Returns false, and logs, when a pooled connection is still inside a
/// transaction and must be closed rather than handed to another borrower.
fn connection_is_reusable(conn: &SqliteConnection, stage: &'static str) -> bool {
    if !conn.is_in_transaction() {
        return true;
    }
    tracing::error!(
        stage,
        transaction_depth = sqlite_transaction_depth(conn),
        "closing pooled SQLite connection left inside a transaction"
    );
    false
}

fn sqlite_transaction_depth(conn: &SqliteConnection) -> usize {
    use sqlx::{Database, TransactionManager};
    <Sqlite as Database>::TransactionManager::get_transaction_depth(conn)
}

/// Opens a `BEGIN IMMEDIATE` transaction in a way that the caller's
/// cancellation cannot interrupt.
///
/// sqlx 0.8 builds the rollback guard only after the begin handshake finishes.
/// For a custom begin statement, that handshake has a second await after
/// `BEGIN` has already run. A request future dropped in that window (for
/// example on a client disconnect) would leak a write-locked transaction.
///
/// The connection is acquired in the caller, so an abandoned caller still
/// leaves the pool queue. Only the handshake runs on its own task, so it always
/// finishes once it starts. If the caller is gone by then, the finished
/// `Transaction` is dropped with the task and rolls back normally.
/// `Transaction::begin` is what `Pool::begin_with` calls internally. It is
/// `#[doc(hidden)]` but public in sqlx 0.8.
pub async fn begin_immediate(pool: &SqlitePool) -> Result<Transaction<'static, Sqlite>, Error> {
    let conn = pool.acquire().await?;
    tokio::spawn(Transaction::begin(conn, Some("BEGIN IMMEDIATE".into())))
        .await
        .map_err(|_| Error::WorkerCrashed)?
}

/// Performs the persistent DELETE-to-WAL transition once, before a pool can
/// create concurrent connections. The transition needs an exclusive database
/// lock; startup therefore fails clearly if an older process still owns an
/// active transaction instead of letting mixed journal modes race.
///
/// WAL requires a local filesystem with reliable shared-memory locking. The
/// application data directory must not be placed on NFS or a similar network
/// filesystem.
async fn prepare_database_for_concurrency(database_url: &str) -> Result<(), Error> {
    prepare_database_for_concurrency_with_timeout(database_url, SQLITE_BUSY_TIMEOUT).await
}

async fn prepare_database_for_concurrency_with_timeout(
    database_url: &str,
    busy_timeout: Duration,
) -> Result<(), Error> {
    let mut connection = SqliteConnection::connect_with(&sqlite_connect_options_with_timeout(
        database_url,
        busy_timeout,
    )?)
    .await?;
    let current_mode: String = query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut connection)
        .await?;

    if current_mode != "wal" {
        let selected_mode: String = query_scalar("PRAGMA journal_mode = WAL")
            .fetch_one(&mut connection)
            .await?;
        if selected_mode != "wal" {
            return Err(Error::Protocol(format!(
                "failed to enable SQLite WAL mode; database selected {selected_mode}"
            )));
        }
    }

    connection.close().await
}

async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), Error> {
    use std::collections::HashSet;

    let migrator = sqlx::migrate!("./migrations");
    let mut processed_versions: HashSet<i64> = HashSet::new();

    loop {
        match migrator.run(pool).await {
            Ok(()) => return Ok(()),
            Err(MigrateError::VersionMismatch(version)) => {
                if cfg!(debug_assertions) {
                    // return the error in debug mode to catch migration issues early
                    return Err(sqlx::Error::Migrate(Box::new(
                        MigrateError::VersionMismatch(version),
                    )));
                }

                if !cfg!(windows) {
                    // On non-Windows platforms, we do not attempt to auto-fix checksum mismatches
                    return Err(sqlx::Error::Migrate(Box::new(
                        MigrateError::VersionMismatch(version),
                    )));
                }

                // Guard against infinite loop
                if !processed_versions.insert(version) {
                    return Err(sqlx::Error::Migrate(Box::new(
                        MigrateError::VersionMismatch(version),
                    )));
                }

                // On Windows, there can be checksum mismatches due to line ending differences
                // or other platform-specific issues. Update the stored checksum and retry.
                tracing::warn!(
                    "Migration version {} has checksum mismatch, updating stored checksum (likely platform-specific difference)",
                    version
                );

                // Find the migration with the mismatched version and get its current checksum
                if let Some(migration) = migrator.iter().find(|m| m.version == version) {
                    // Update the checksum in _sqlx_migrations to match the current file
                    sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                        .bind(&*migration.checksum)
                        .bind(version)
                        .execute(pool)
                        .await?;
                } else {
                    // Migration not found in current set, can't fix
                    return Err(sqlx::Error::Migrate(Box::new(
                        MigrateError::VersionMismatch(version),
                    )));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[derive(Clone)]
pub struct DBService {
    pub pool: Pool<Sqlite>,
}

impl DBService {
    pub async fn new() -> Result<DBService, Error> {
        let database_url = format!(
            "sqlite://{}",
            asset_dir().join("db.v2.sqlite").to_string_lossy()
        );
        prepare_database_for_concurrency(&database_url).await?;
        let options = sqlite_connect_options(&database_url)?;
        let pool = sqlite_pool_options().connect_with(options).await?;
        run_migrations(&pool).await?;
        Ok(DBService { pool })
    }

    pub async fn new_migration_pool() -> Result<Pool<Sqlite>, Error> {
        let database_url = format!(
            "sqlite://{}",
            asset_dir().join("db.v2.sqlite").to_string_lossy()
        );
        prepare_database_for_concurrency(&database_url).await?;
        let options = sqlite_connect_options(&database_url)?.disable_statement_logging();
        sqlite_pool_options()
            .max_connections(64)
            .connect_with(options)
            .await
    }

    pub async fn new_with_after_connect<F>(after_connect: F) -> Result<DBService, Error>
    where
        F: for<'a> Fn(
                &'a mut SqliteConnection,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), Error>> + Send + 'a>,
            > + Send
            + Sync
            + 'static,
    {
        let pool = Self::create_pool(Some(Arc::new(after_connect))).await?;
        Ok(DBService { pool })
    }

    async fn create_pool<F>(after_connect: Option<Arc<F>>) -> Result<Pool<Sqlite>, Error>
    where
        F: for<'a> Fn(
                &'a mut SqliteConnection,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), Error>> + Send + 'a>,
            > + Send
            + Sync
            + 'static,
    {
        let database_url = format!(
            "sqlite://{}",
            asset_dir().join("db.v2.sqlite").to_string_lossy()
        );
        prepare_database_for_concurrency(&database_url).await?;
        let options = sqlite_connect_options(&database_url)?;

        let pool = if let Some(hook) = after_connect {
            sqlite_pool_options()
                .after_connect(move |conn, _meta| {
                    let hook = hook.clone();
                    Box::pin(async move {
                        hook(conn).await?;
                        Ok(())
                    })
                })
                .connect_with(options)
                .await?
        } else {
            sqlite_pool_options().connect_with(options).await?
        };

        run_migrations(&pool).await?;
        Ok(pool)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        str::FromStr,
        time::{Duration, SystemTime},
    };

    use futures::FutureExt;
    use sqlx::{
        Connection, SqlitePool, query, query_scalar,
        sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    };

    use super::{
        SQLITE_BUSY_TIMEOUT, begin_immediate, prepare_database_for_concurrency,
        prepare_database_for_concurrency_with_timeout, sqlite_connect_options, sqlite_pool_options,
    };

    #[tokio::test]
    async fn wal_transition_is_explicit_and_preserves_an_existing_database() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let database_path = std::env::temp_dir().join(format!(
            "vibe-kanban-sqlite-transition-{}-{unique}.sqlite",
            std::process::id()
        ));
        let database_url = format!("sqlite://{}", database_path.to_string_lossy());

        let delete_options = SqliteConnectOptions::from_str(&database_url)
            .unwrap()
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Delete);
        let old_pool = SqlitePool::connect_with(delete_options).await.unwrap();
        query("CREATE TABLE existing_data (value TEXT NOT NULL)")
            .execute(&old_pool)
            .await
            .unwrap();
        query("INSERT INTO existing_data(value) VALUES ('preserved')")
            .execute(&old_pool)
            .await
            .unwrap();

        let mut old_reader = old_pool.acquire().await.unwrap();
        query("BEGIN").execute(&mut *old_reader).await.unwrap();
        query_scalar::<_, i64>("SELECT count(*) FROM existing_data")
            .fetch_one(&mut *old_reader)
            .await
            .unwrap();
        assert!(
            prepare_database_for_concurrency_with_timeout(
                &database_url,
                Duration::from_millis(25),
            )
            .await
            .is_err(),
            "journal transition must fail while an old transaction is active"
        );
        query("ROLLBACK").execute(&mut *old_reader).await.unwrap();
        drop(old_reader);
        old_pool.close().await;

        prepare_database_for_concurrency(&database_url)
            .await
            .unwrap();
        let pool = SqlitePool::connect_with(sqlite_connect_options(&database_url).unwrap())
            .await
            .unwrap();

        let journal_mode: String = query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        let synchronous: i64 = query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .unwrap();
        let busy_timeout_ms: i64 = query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        let preserved: String = query_scalar("SELECT value FROM existing_data")
            .fetch_one(&pool)
            .await
            .unwrap();

        assert_eq!(journal_mode, "wal");
        assert_eq!(synchronous, 1, "SQLITE_SYNC_NORMAL");
        assert_eq!(busy_timeout_ms, SQLITE_BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(preserved, "preserved");

        pool.close().await;
        for suffix in ["", "-shm", "-wal"] {
            let _ = std::fs::remove_file(format!("{}{}", database_path.display(), suffix));
        }
    }
    /// A WAL database file under the temp dir, removed on drop.
    struct TempDatabase {
        path: std::path::PathBuf,
    }

    impl TempDatabase {
        async fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "vibe-kanban-{label}-{}-{unique}.sqlite",
                std::process::id()
            ));
            let db = Self { path };
            prepare_database_for_concurrency(&db.url()).await.unwrap();
            db
        }

        fn url(&self) -> String {
            format!("sqlite://{}", self.path.to_string_lossy())
        }

        fn options(&self) -> SqliteConnectOptions {
            sqlite_connect_options(&self.url()).unwrap()
        }

        /// The production pool options (with the transaction guards).
        async fn guarded_pool(&self, max_connections: u32) -> SqlitePool {
            let pool = sqlite_pool_options()
                .max_connections(max_connections)
                .connect_with(self.options())
                .await
                .unwrap();
            query("CREATE TABLE IF NOT EXISTS items (value TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            pool
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            for suffix in ["", "-shm", "-wal"] {
                let _ = std::fs::remove_file(format!("{}{}", self.path.display(), suffix));
            }
        }
    }

    /// Recreates the incident state: a pooled connection goes back to the pool
    /// inside an open `BEGIN IMMEDIATE` that nothing will ever roll back (as when a
    /// future is cancelled inside sqlx's begin handshake).
    async fn leak_immediate_transaction(pool: &SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let mut tx = Connection::begin_with(&mut *conn, "BEGIN IMMEDIATE")
            .await
            .unwrap();
        query("INSERT INTO items(value) VALUES ('leaked')")
            .execute(&mut *tx)
            .await
            .unwrap();
        std::mem::forget(tx);
        assert!(conn.is_in_transaction());
        drop(conn);
    }

    async fn count(pool: &SqlitePool, value: &str) -> i64 {
        query_scalar("SELECT count(*) FROM items WHERE value = ?")
            .bind(value)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn leaked_transaction_is_not_returned_to_the_pool() {
        let db = TempDatabase::new("leaked-tx").await;
        let pool = db.guarded_pool(1).await;

        leak_immediate_transaction(&pool).await;

        // Without the guard, this reuses the poisoned connection and fails with
        // `InvalidSavePointStatement` ("begin_with at non-zero transaction depth").
        let mut tx = begin_immediate(&pool).await.unwrap();
        query("INSERT INTO items(value) VALUES ('committed')")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(count(&pool, "committed").await, 1);
        assert_eq!(count(&pool, "leaked").await, 0, "leaked write rolled back");
        pool.close().await;
    }

    #[tokio::test]
    async fn leaked_write_lock_is_released_for_other_connections() {
        let db = TempDatabase::new("leaked-lock").await;
        let pool = db.guarded_pool(2).await;

        leak_immediate_transaction(&pool).await;

        // An independent writer (no guards, short busy timeout) must not see
        // `database is locked`: the leaked write lock was released.
        let other = SqlitePool::connect_with(db.options().busy_timeout(Duration::from_millis(500)))
            .await
            .unwrap();
        query("INSERT INTO items(value) VALUES ('other')")
            .execute(&other)
            .await
            .unwrap();
        assert_eq!(count(&pool, "other").await, 1);
        other.close().await;
        pool.close().await;
    }

    #[tokio::test]
    async fn dropped_transaction_keeps_connection_pooled() {
        let db = TempDatabase::new("dropped-tx").await;
        let pool = db.guarded_pool(1).await;

        let mut conn = pool.acquire().await.unwrap();
        // A TEMP table exists only on this connection, so it identifies it.
        query("CREATE TEMP TABLE connection_marker (x INTEGER)")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        {
            let mut tx = begin_immediate(&pool).await.unwrap();
            query("INSERT INTO items(value) VALUES ('dropped')")
                .execute(&mut *tx)
                .await
                .unwrap();
            // Dropped without commit: rollback is queued, not yet run.
        }

        let mut conn = pool.acquire().await.unwrap();
        assert!(!conn.is_in_transaction());
        let marker: i64 = query_scalar(
            "SELECT count(*) FROM sqlite_temp_master WHERE name = 'connection_marker'",
        )
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(marker, 1, "healthy connection was reused, not closed");
        drop(conn);
        assert_eq!(count(&pool, "dropped").await, 0);
        pool.close().await;
    }

    /// True when another connection holds SQLite's write lock.
    async fn write_lock_is_held(probe: &mut sqlx::SqliteConnection) -> bool {
        match query("BEGIN IMMEDIATE").execute(&mut *probe).await {
            Ok(_) => {
                query("ROLLBACK").execute(&mut *probe).await.unwrap();
                false
            }
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("5") => true,
            Err(e) => panic!("probe failed: {e}"),
        }
    }

    /// Drops `begin` after SQLite has executed its `BEGIN IMMEDIATE` but before
    /// the caller has received a `Transaction`.
    ///
    /// With `take_ack`, the caller is polled once more first. It takes the
    /// worker's acknowledgement (depth is now 1) and moves on to sqlx 0.8's
    /// `lock_handle()` await, where no rollback guard exists yet. That is the
    /// window that leaked in production. Without `take_ack`, the worker is still
    /// blocked on its rendezvous reply. Returns false when `begin` completed
    /// before it could be dropped.
    async fn cancel_after_begin_acknowledged<F>(
        begin: F,
        probe: &mut sqlx::SqliteConnection,
        take_ack: bool,
    ) -> bool
    where
        F: std::future::Future<
                Output = Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error>,
            >,
    {
        let mut begin = Box::pin(begin);
        for _ in 0..2000 {
            if futures::poll!(&mut begin).is_ready() {
                return false;
            }
            // Leave the begin time to run before probing. The probe briefly takes
            // the write lock itself, and probing back to back would starve the
            // begin in SQLite's busy-handler backoff.
            tokio::time::sleep(Duration::from_millis(2)).await;
            if write_lock_is_held(probe).await {
                // BEGIN has run, and the worker is blocked handing over its
                // acknowledgement. One more poll takes it and moves the caller
                // on to `lock_handle()`. Drop the caller there.
                if take_ack && futures::poll!(&mut begin).is_ready() {
                    return false;
                }
                drop(begin);
                return true;
            }
        }
        panic!("BEGIN IMMEDIATE never reached SQLite");
    }

    #[tokio::test]
    async fn begin_immediate_survives_caller_cancellation() {
        let db = TempDatabase::new("cancel-begin").await;
        // Deliberately unguarded, so this exercises `begin_immediate` alone.
        // With `pool.begin_with("BEGIN IMMEDIATE")` in place of the helper, the
        // connection comes back at transaction depth 1 holding the write lock.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(db.options())
            .await
            .unwrap();
        query("CREATE TABLE items (value TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let mut probe =
            sqlx::SqliteConnection::connect_with(&db.options().busy_timeout(Duration::ZERO))
                .await
                .unwrap();

        let mut hit = 0;
        for attempt in 0..100 {
            let take_ack = attempt % 2 == 1;
            if cancel_after_begin_acknowledged(begin_immediate(&pool), &mut probe, take_ack).await {
                hit += 1;
            }
            // max_connections(1): this waits until the begin hands its connection back.
            let conn = tokio::time::timeout(Duration::from_secs(10), pool.acquire())
                .await
                .expect("cancelled begin returned its connection")
                .unwrap();
            assert!(
                !conn.is_in_transaction(),
                "cancelled begin leaked a transaction"
            );
            drop(conn);
            assert!(!write_lock_is_held(&mut probe).await, "write lock leaked");
        }
        assert!(
            hit > 0,
            "the post-BEGIN cancellation window was never reached"
        );

        query("INSERT INTO items(value) VALUES ('after')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(count(&pool, "after").await, 1);

        // A caller that is cancelled while waiting for a connection never starts
        // a transaction and leaves the pool queue.
        let held = pool.acquire().await.unwrap();
        assert!(begin_immediate(&pool).now_or_never().is_none());
        drop(held);
        let conn = pool.acquire().await.unwrap();
        assert!(!conn.is_in_transaction());
        drop(conn);

        probe.close().await.unwrap();
        pool.close().await;
    }
}
