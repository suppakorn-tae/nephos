//! Test harness: every test gets its own fresh database.
//!
//! The harness creates a uniquely named, empty database on the test Postgres
//! server; migrations are applied by
//! [`Database::connect`](crate::Database::connect) on the database's URL.
//! The database is dropped when the handle is dropped. See the crate
//! `README.md` for the environment variables and a usage example.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPoolOptions;

use crate::Result;

/// The default admin URL: the superuser of the CI postgres:19 service.
const DEFAULT_ADMIN_URL: &str = "postgres://postgres:postgres@localhost:5432/postgres";

/// The environment variable with the admin URL (a role with `CREATE DATABASE`).
pub const ADMIN_URL_ENV: &str = "NEPHOS_TEST_ADMIN_URL";

/// How long a drop may take before the harness gives up and reports it.
const DROP_TIMEOUT: Duration = Duration::from_secs(15);

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A throwaway, freshly created database.
///
/// The database is empty: no migrations have run on it yet. Get a migrated
/// pool with [`Database::connect`](crate::Database::connect) on
/// [`Self::url`]. When this handle is dropped, remaining connections to the
/// database are terminated and the database is dropped (best effort — a
/// failure is reported on stderr).
///
/// Keep the `Database`/pool obtained from this handle alive no longer than
/// the handle itself (declare the handle first).
pub struct TestDatabase {
    name: String,
    url: String,
    admin_url: String,
}

impl TestDatabase {
    /// Creates a fresh, empty database.
    ///
    /// The server comes from [`ADMIN_URL_ENV`] (`NEPHOS_TEST_ADMIN_URL`), a
    /// URL whose role can create databases; the default is
    /// `postgres://postgres:postgres@localhost:5432/postgres` (the CI
    /// postgres:19 service).
    pub async fn new() -> Result<Self> {
        let admin_url =
            std::env::var(ADMIN_URL_ENV).unwrap_or_else(|_| DEFAULT_ADMIN_URL.to_owned());
        let admin: url::Url = admin_url.parse()?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time is after 1970")
            .subsec_nanos();
        let name = format!(
            "nephos_test_{}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        );

        let admin_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(admin.as_str())
            .await?;
        // Audited for SQL injection: `name` is generated as
        // `nephos_test_<pid>_<counter>_<subsec_nanos>` (lowercase letters,
        // digits, '_') and a database name cannot be a bind parameter, so it
        // is inlined. The sub-second nanoseconds make the name unique across
        // parallel test processes even when PIDs collide (container
        // namespacing).
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {}", name)))
            .execute(&admin_pool)
            .await?;

        let mut test_url = admin.clone();
        test_url.set_path(&format!("/{name}"));
        Ok(Self {
            name,
            url: test_url.to_string(),
            admin_url,
        })
    }

    /// The URL of the fresh database.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The database name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // The drop runs inside the test's own runtime context, where
        // `block_on` would panic; a runtime built on the spot would deadlock
        // a current-thread test runtime waiting for its own task. So the
        // drop runs on one dedicated cleanup thread and the drop waits for
        // it over a channel (never panics: failures go to stderr).
        let name = self.name.clone();
        let admin_url = self.admin_url.clone();
        let Some(rt) = cleanup_runtime() else {
            eprintln!("nephos-store: could not drop test database {name}: no cleanup runtime");
            return;
        };
        let (tx, rx) = mpsc::channel();
        rt.spawn(async move {
            let _ = drop_database(&name, &admin_url).await;
            let _ = tx.send(());
        });
        if rx.recv_timeout(DROP_TIMEOUT).is_err() {
            eprintln!(
                "nephos-store: timed out dropping test database {}",
                self.name
            );
        }
    }
}

/// The one cleanup runtime for the process; its worker thread is independent
/// of any test runtime, so cleanup can run while a test runtime is active.
/// Multi-threaded on purpose: a current-thread runtime would make no progress
/// unless someone `block_on`s it on its own thread.
fn cleanup_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RT: OnceLock<std::result::Result<tokio::runtime::Runtime, ()>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("nephos-store-test-cleanup")
            .enable_io()
            .enable_time()
            .build()
            .map_err(|_| ())
    })
    .as_ref()
    .ok()
}

/// Terminates other connections and drops the database.
async fn drop_database(name: &str, admin_url: &str) -> Result<()> {
    let admin_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(admin_url)
        .await?;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(name)
    .execute(&admin_pool)
    .await?;
    // Audited for SQL injection: the name is the generated
    // `nephos_test_<pid>_<counter>` value.
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE IF EXISTS {}", name)))
        .execute(&admin_pool)
        .await?;
    Ok(())
}
