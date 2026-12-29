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
