use std::{future::Future, time::Duration};

use sea_orm::{DatabaseConnection, DbErr};
use sqlx::{pool::PoolConnection, Connection, Postgres};
use tokio::time::sleep;
use tracing::{debug, error, warn};

/// Advisory lock keys for different background tasks.
pub mod lock_keys {
    /// Lock key for the job scheduler.
    pub const SCHEDULER: i64 = 0x5343_4845_4455_4C45; // "SCHEDULE" in hex

    /// Lock key for job cleanup task.
    pub const CLEANUP: i64 = 0x434C_4541_4E55_5000; // "CLEANUP" in hex

    /// Lock key for stuck job recovery.
    pub const RECOVERY: i64 = 0x5245_434F_5645_5259; // "RECOVERY" in hex
}

/// A PostgreSQL session advisory lock held on a dedicated pinned connection.
///
/// Session-level advisory locks belong to the specific PostgreSQL backend
/// session that acquired them. Holding them on a connection pool without
/// pinning would leak the lock on one pooled connection while attempting to
/// unlock on another.
///
/// Call [`Self::release`] to unlock cleanly and return the connection to the
/// pool. If the guard is dropped without a successful release (for instance on
/// panic, task cancellation, or unlock error), [`Drop`] detaches and closes
/// the PostgreSQL session so the lock is never leaked back into the pool.
pub struct AdvisoryLockGuard {
    conn: Option<PoolConnection<Postgres>>,
    key: i64,
}

impl AdvisoryLockGuard {
    /// Try to acquire a session-level advisory lock on a dedicated pooled connection.
    pub async fn try_acquire(db: &DatabaseConnection, key: i64) -> Result<Option<Self>, DbErr> {
        let mut conn = db
            .get_postgres_connection_pool()
            .acquire()
            .await
            .map_err(|e| DbErr::Custom(e.to_string()))?;

        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| DbErr::Custom(e.to_string()))?;

        if acquired {
            Ok(Some(Self {
                conn: Some(conn),
                key,
            }))
        } else {
            Ok(None)
        }
    }

    /// Explicitly unlock on the same pinned PostgreSQL session before returning
    /// the connection to the pool. If unlocking fails, the connection is
    /// detached and closed so the session lock is immediately released by
    /// PostgreSQL rather than returned locked to the pool.
    pub async fn release(mut self) -> Result<bool, DbErr> {
        let Some(mut conn) = self.conn.take() else {
            return Ok(false);
        };
        match sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(self.key)
            .fetch_one(&mut *conn)
            .await
        {
            Ok(released) => Ok(released),
            Err(e) => {
                // Never return a potentially still-locked connection to the pool.
                let _ = conn.detach().close().await;
                Err(DbErr::Custom(e.to_string()))
            }
        }
    }
}

impl Drop for AdvisoryLockGuard {
    fn drop(&mut self) {
        // Guard was dropped without calling `release()` (panic or cancellation).
        // Detach from the pool and close the PostgreSQL session so the advisory
        // lock is released immediately and never leaks onto a reused pooled conn.
        if let Some(conn) = self.conn.take() {
            let raw = conn.detach();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = raw.close().await;
                });
            }
        }
    }
}

/// Run a singleton task under a pinned PostgreSQL advisory lock until `shutdown`.
///
/// The task is raced against `shutdown` and exits cleanly — releasing the lock
/// on its pinned session — so a draining replica hands leadership over immediately.
pub async fn run_singleton_until_shutdown<F, Fut>(
    db: DatabaseConnection,
    lock_key: i64,
    task_name: &str,
    mut shutdown: crate::shutdown::Shutdown,
    task_fn: F,
) where
    F: Fn(DatabaseConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        if shutdown.is_shutting_down() {
            return;
        }
        match AdvisoryLockGuard::try_acquire(&db, lock_key).await {
            Ok(Some(guard)) => {
                debug!("🔒 Acquired pinned advisory lock for {}", task_name);
                tokio::select! {
                    () = task_fn(db.clone()) => {
                        let _ = guard.release().await;
                        error!("💥 {} stopped unexpectedly - restarting in 10s...", task_name);
                        tokio::select! {
                            () = sleep(Duration::from_secs(10)) => {}
                            () = shutdown.recv() => return,
                        }
                    }
                    () = shutdown.recv() => {
                        let _ = guard.release().await;
                        debug!("🔓 Released advisory lock for {} on shutdown", task_name);
                        return;
                    }
                }
            }
            Ok(None) => {
                tokio::select! {
                    () = sleep(Duration::from_secs(30)) => {}
                    () = shutdown.recv() => return,
                }
            }
            Err(e) => {
                warn!("Could not try the advisory lock for {}: {}", task_name, e);
                tokio::select! {
                    () = sleep(Duration::from_secs(30)) => {}
                    () = shutdown.recv() => return,
                }
            }
        }
    }
}

/// Runs a task with pinned advisory lock protection until the process exits.
pub async fn run_with_advisory_lock<F, Fut>(
    db: DatabaseConnection,
    lock_key: i64,
    task_name: &str,
    task_fn: F,
) where
    F: Fn(DatabaseConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut restart_count = 0;

    loop {
        match AdvisoryLockGuard::try_acquire(&db, lock_key).await {
            Ok(Some(guard)) => {
                debug!("🔒 Acquired pinned advisory lock for {}", task_name);

                task_fn(db.clone()).await;

                match guard.release().await {
                    Ok(true) => debug!("🔓 Released advisory lock for {}", task_name),
                    Ok(false) => debug!(
                        "🔓 Advisory lock for {} was already released (possibly by connection close)",
                        task_name
                    ),
                    Err(e) => warn!("Failed to release advisory lock for {}: {}", task_name, e),
                }

                restart_count += 1;
                error!(
                    "💥 {} crashed (restart #{}) - restarting in 10s...",
                    task_name, restart_count
                );

                sleep(Duration::from_secs(10)).await;
            }
            Ok(None) => {
                debug!(
                    "🔒 Advisory lock for {} held by another instance, waiting...",
                    task_name
                );
                let sleep_duration =
                    Duration::from_secs(5) + Duration::from_millis(fastrand::u64(0..2000));
                sleep(sleep_duration).await;
            }
            Err(e) => {
                error!(
                    "❌ Failed to acquire advisory lock for {}: {}",
                    task_name, e
                );
                sleep(Duration::from_secs(10)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::tests::{no_fixtures, setup_test, test_boot};
    use axum::Router;

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    #[tokio::test]
    async fn dropping_guard_without_release_frees_advisory_lock() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        // `setup_test` uses a 1-connection pool for transaction isolation; open a
        // dedicated 2-connection pool so two sessions can race on the same lock.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&t.app().config.database.url)
            .await
            .unwrap();
        let db = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool);
        // Unique key so parallel tests never collide.
        let key = 0x5445_5354_0000_0000_i64 ^ (uuid::Uuid::new_v4().as_u128() as i64);

        let guard = AdvisoryLockGuard::try_acquire(&db, key)
            .await
            .unwrap()
            .expect("first acquire succeeds");

        // While guard is held, another acquire on a second session returns None.
        assert!(AdvisoryLockGuard::try_acquire(&db, key)
            .await
            .unwrap()
            .is_none());

        // Drop without calling release() — simulates panic / task cancellation.
        drop(guard);

        // Give the spawned close task a brief moment to close the detached PG session.
        let mut reacquired = None;
        for _ in 0..20 {
            if let Some(g) = AdvisoryLockGuard::try_acquire(&db, key).await.unwrap() {
                reacquired = Some(g);
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        let g = reacquired.expect("lock should be freed after guard drop");
        assert!(g.release().await.unwrap());
    }
}
