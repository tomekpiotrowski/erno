use axum::Router;

use erno::app::App;
use erno::billing::router::billing_router;
use erno::database::migrations::Migrator;
use erno_test_utils::{no_fixtures, setup_test, test_boot};

fn billing(app: App) -> Router {
    Router::new().nest("/billing", billing_router(app))
}

/// Whether a route is mounted, asked with a method none of them accept:
/// a mounted route answers 405, a missing one 404.
async fn mounted(path: &str) -> bool {
    let test = setup_test::<Migrator, _>(test_boot(billing), no_fixtures).await;
    match test.server.get(path).await.status_code().as_u16() {
        405 => true,
        404 => false,
        other => panic!("unexpected status {other} for {path}"),
    }
}

#[tokio::test]
async fn the_gift_route_is_mounted_with_or_without_stripe() {
    assert!(mounted("/api/billing/admin/gift").await);
}

#[tokio::test]
async fn the_stripe_routes_follow_the_stripe_feature() {
    for path in [
        "/api/billing/checkout",
        "/api/billing/portal",
        "/api/billing/webhooks",
    ] {
        assert_eq!(mounted(path).await, cfg!(feature = "stripe"), "{path}");
    }
}
