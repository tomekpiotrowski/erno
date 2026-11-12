use axum::{routing::post, Router};

#[cfg(feature = "stripe")]
use crate::billing::handlers::{checkout::checkout, portal::portal, webhooks::webhooks};
use crate::{app::App, billing::handlers::admin_gift::admin_gift};

/// Mount all billing routes.
///
/// Usage in your app router:
/// ```rust,ignore
/// app_router.nest("/billing", billing_router(app.clone()));
/// ```
///
/// Routes:
/// - `POST /checkout`      — create Stripe Checkout Session (requires JWT)
/// - `POST /portal`        — create Stripe Customer Portal session (requires JWT)
/// - `POST /webhooks`      — receive Stripe webhook events (no auth, HMAC-validated)
/// - `POST /admin/gift`    — gift a subscription to a user (admin bearer token)
///
/// The three Stripe routes exist only with the `stripe` feature (on by default).
pub fn billing_router<ExtraConfig: Clone + Send + Sync + 'static>(app: App<ExtraConfig>) -> Router {
    let router = Router::new().route("/admin/gift", post(admin_gift::<ExtraConfig>));

    #[cfg(feature = "stripe")]
    let router = router
        .route("/checkout", post(checkout::<ExtraConfig>))
        .route("/portal", post(portal::<ExtraConfig>))
        .route("/webhooks", post(webhooks::<ExtraConfig>));

    router.with_state(app)
}

#[cfg(test)]
mod tests {
    use axum::Router;

    use super::billing_router;
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::tests::{no_fixtures, setup_test, test_boot};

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
}
