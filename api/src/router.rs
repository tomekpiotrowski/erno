use axum::{
    extract::Request,
    http::{HeaderValue, Method, Uri},
    middleware::Next,
    response::Response,
    routing::get,
    Router,
};
use tower_http::cors::CorsLayer;

use crate::{
    api,
    app::App,
    auth::router::auth_router,
    config::EmailConfig,
    dev,
    environment::Environment,
    metrics::{self, http::metrics_middleware, MetricsEndpointState},
    rate_limiting::action::RateLimitAction,
    rate_limiting::middleware::{rate_limit_middleware, RateLimitActionExt},
    web_app::serve,
    websocket::auth::authenticated_ws_handler,
};

/// Tags each request with a rate-limit action name based on path so that the
/// rate-limit middleware can apply per-endpoint quotas.  This runs as the
/// outermost layer (before rate limiting) so the extension is available when
/// `rate_limit_middleware` inspects it.
async fn tag_rate_limit_action(mut req: Request, next: Next) -> Response {
    let action = rate_limit_action_for(req.uri().path());
    req.extensions_mut()
        .insert(RateLimitActionExt(RateLimitAction::new(action)));
    next.run(req).await
}

fn rate_limit_action_for(path: &str) -> &'static str {
    match path {
        "/api/auth/login" => "user_login",
        "/api/auth/register" => "user_create",
        "/api/auth/email/verify" => "user_verify",
        "/api/auth/email/resend-verification" => "resend_verification",
        "/api/auth/password-reset/request" => "password_reset_request",
        "/api/auth/password-reset/confirm" => "password_reset_confirm",
        "/api/account" => "account_delete",
        _ => "default",
    }
}

pub fn router<ExtraConfig>(
    app: App<ExtraConfig>,
    app_router: fn(App<ExtraConfig>) -> Router,
) -> Router
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let rate_limit_state = app.rate_limit_state.clone();
    let rate_limiting_enabled = app.config.rate_limiting.enabled;
    let metrics_enabled = app.config.metrics.enabled;
    let traces_enabled = app.config.tracing.otel.traces_enabled();
    let cors_origins: Vec<HeaderValue> = cors_origin_list(&app.config.cors.allowed_origins);
    let skip_default_cors = app.skip_default_cors;
    let web_app = app.web_app.clone();
    let metrics_state = MetricsEndpointState {
        handle: app.prometheus_handle.clone(),
        auth_token: app.config.metrics.auth_token.clone(),
    };
    let metrics_path = app.config.metrics.path.clone();
    // Mock inbox is for local/test only. Production must never expose it, even
    // if someone sets `email.type = "mock"` by mistake.
    let expose_dev = expose_dev(app.environment);
    let expose_dev_inbox = expose_dev_inbox(&app.config.email, app.environment);

    // WebSocket route needs App state resolved before merging into the rate-limited group
    let ws_router = Router::new()
        .route("/ws", get(authenticated_ws_handler))
        .with_state(app.clone());

    let db_for_readiness = app.db.clone();
    let app_for_dev = app.clone();
    // Auth routes are auto-mounted alongside user routes under /api.
    let mut rate_limited = Router::new()
        .nest("/api", auth_router(app.clone()).merge(app_router(app)))
        .merge(ws_router);

    if metrics_enabled || traces_enabled {
        rate_limited = rate_limited.layer(axum::middleware::from_fn(metrics_middleware));
    }

    // Apply rate limiting to all API and WebSocket routes.
    // tag_rate_limit_action is applied last so it runs first (outermost layer),
    // ensuring the action extension is set before rate_limit_middleware reads it.
    if rate_limiting_enabled {
        rate_limited = rate_limited
            .layer(axum::middleware::from_fn_with_state(
                rate_limit_state,
                rate_limit_middleware,
            ))
            .layer(axum::middleware::from_fn(tag_rate_limit_action));
    }

    // Health check and metrics endpoints are excluded from rate limiting intentionally
    let mut base = Router::new()
        .route("/liveness", get(api::health_checks::ok))
        .route(
            "/readiness",
            get(api::health_checks::readiness).with_state(db_for_readiness),
        )
        .merge(rate_limited)
        // A panicking handler would otherwise be caught by hyper and surface as
        // a dropped connection: no status, no log, nothing to report. This turns
        // it into a clean 500. The report itself comes from the panic hook, so
        // the default responder is used deliberately — a custom one here would
        // report the same panic twice.
        .layer(tower_http::catch_panic::CatchPanicLayer::new());

    if metrics_enabled {
        base = base.route(
            &metrics_path,
            get(metrics::metrics_handler).with_state(metrics_state),
        );
    }

    if expose_dev {
        base = base.merge(dev::router::jobs_router(app_for_dev.clone()));
    }
    if expose_dev_inbox {
        base = base.merge(dev::router::email_router(app_for_dev));
    }

    // Whatever matched no route above belongs to the browser application.
    if let Some(assets) = web_app {
        base = base.fallback(move |method: Method, uri: Uri| serve(assets.clone(), method, uri));
    }

    if !skip_default_cors && !cors_origins.is_empty() {
        base = base.layer(
            CorsLayer::new()
                .allow_origin(cors_origins)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any)
                .allow_credentials(false),
        );
    }

    base
}

/// Configured CORS origins plus any `ERNO_DEV_CORS_ORIGINS` (comma-separated)
/// injected by `erno dev --ios` / `--android`.
pub fn cors_origin_list(configured: &[String]) -> Vec<HeaderValue> {
    configured
        .iter()
        .cloned()
        .chain(parse_extra_cors_origins(
            &std::env::var("ERNO_DEV_CORS_ORIGINS").unwrap_or_default(),
        ))
        .filter_map(|o| o.parse().ok())
        .collect()
}

fn expose_dev(environment: Environment) -> bool {
    matches!(environment, Environment::Development | Environment::Test)
}

fn expose_dev_inbox(email: &EmailConfig, environment: Environment) -> bool {
    matches!(email, EmailConfig::Mock) && expose_dev(environment)
}

pub fn parse_extra_cors_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
mod extra_cors_tests {
    use super::parse_extra_cors_origins;

    #[test]
    fn splits_and_trims_extra_origins() {
        assert_eq!(
            parse_extra_cors_origins(" http://192.168.1.5:4200, capacitor://localhost ,"),
            vec![
                "http://192.168.1.5:4200".to_string(),
                "capacitor://localhost".to_string()
            ]
        );
        assert!(parse_extra_cors_origins("").is_empty());
    }
}

#[cfg(test)]
mod rate_limit_action_tests {
    use super::rate_limit_action_for;

    #[test]
    fn maps_auth_routes_and_defaults_other_paths() {
        assert_eq!(rate_limit_action_for("/api/auth/login"), "user_login");
        assert_eq!(rate_limit_action_for("/api/widgets"), "default");
    }
}

#[cfg(test)]
mod dev_inbox_tests {
    use super::expose_dev_inbox;
    use crate::config::EmailConfig;
    use crate::environment::Environment;

    #[test]
    fn mock_inbox_is_dev_and_test_only() {
        assert!(expose_dev_inbox(&EmailConfig::Mock, Environment::Test));
        assert!(expose_dev_inbox(
            &EmailConfig::Mock,
            Environment::Development
        ));
        assert!(!expose_dev_inbox(
            &EmailConfig::Mock,
            Environment::Production
        ));
    }
}
