use axum::Router;
use erno::app::App;
use erno::database::migrations::Migrator;
use erno::jobs::advisory_lock::AdvisoryLockGuard;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use std::time::Duration;
use tokio::time::sleep;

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
