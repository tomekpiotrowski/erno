use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use sea_orm::DatabaseConnection;
use serde_json::Value;
use std::sync::Arc;

use crate::{
    account::UserDataDeleter,
    config::Config,
    database::DatabaseSetupStatus,
    environment::Environment,
    error_reporting::reporter::ErrorReporter,
    job_queue::JobQueue,
    jobs::failure_handler::JobFailureHandler,
    jobs::Job,
    mailer::Mailer,
    metrics::{collector::CollectorRegistry, PrometheusHandle},
    rate_limiting::RateLimitState,
    share::principal::Principal,
    storage::FileStorage,
    sync::queue::SyncQueue,
    sync::registry::SyncRegistry,
    web_app::WebAssets,
    websocket::connections::Connections,
};

/// Answers `application` requests that browsers send over the WebSocket.
///
/// Some commands belong on the open socket rather than in an HTTP endpoint:
/// they are answered in order, on the connection that already carries the
/// live updates the command will cause.
///
/// Receives the `App`, the principal of the asking connection (an anonymous
/// share-link visitor has no user — check before acting), and the request
/// body. `Ok(value)` is sent back as an `application` response, `Err(text)`
/// as an `error` response. Requests of one connection are handled one at a time.
pub type WebSocketRequestHandler<ExtraConfig> = Arc<
    dyn Fn(App<ExtraConfig>, Principal, Value) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct App<ExtraConfig = ()> {
    pub config: Config<ExtraConfig>,
    pub environment: Environment,
    pub db: DatabaseConnection,
    pub mailer: Mailer,
    pub job_queue: JobQueue,
    pub sync_queue: SyncQueue,
    pub sync_registry: Arc<SyncRegistry>,
    pub rate_limit_state: RateLimitState,
    pub websocket_connections: Connections,
    pub storage: FileStorage,
    pub metrics_collectors: Arc<CollectorRegistry>,
    pub prometheus_handle: PrometheusHandle,
    /// Optional app-wide hook invoked when any job permanently fails.
    pub job_failure_handler: Option<Arc<dyn JobFailureHandler>>,
    /// Optional hook for deleting app-owned per-user data on account deletion.
    pub user_data_deleter: Option<Arc<dyn UserDataDeleter>>,
    /// Sends this application's own errors to a monitoring collector.
    /// [`ErrorReporter::Disabled`] when no collector is configured.
    pub error_reporter: ErrorReporter,
    /// Fires when the process should stop. [`crate::shutdown::Shutdown::never`]
    /// outside serve.
    pub shutdown: crate::shutdown::Shutdown,
    /// When true, [`crate::router::router`] does not attach its static CORS
    /// layer. Copied from [`crate::boot::BootConfig`].
    pub skip_default_cors: bool,
    /// Answers `application` WebSocket requests; `None` refuses them.
    pub websocket_request_handler: Option<WebSocketRequestHandler<ExtraConfig>>,
    /// The browser application served from this origin; `None` serves none.
    pub web_app: Option<Arc<dyn WebAssets>>,
}

impl<ExtraConfig> App<ExtraConfig> {
    pub async fn run_job<J>(&self, arguments: J::Arguments) -> Result<(), sea_orm::DbErr>
    where
        J: Job<ExtraConfig>,
        J::Arguments: serde::Serialize,
    {
        self.job_queue
            .add::<J, ExtraConfig>(&self.db, arguments)
            .await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReadinessError {
    #[error("Database connection error")]
    DatabaseError(#[from] sea_orm::DbErr),
    #[error("Database setup error: {0}")]
    DatabaseSetupError(DatabaseSetupStatus),
}

impl IntoResponse for ReadinessError {
    fn into_response(self) -> Response {
        (StatusCode::SERVICE_UNAVAILABLE, self.to_string()).into_response()
    }
}
