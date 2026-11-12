use std::{env, future::Future, pin::Pin, str::FromStr as _};

use axum::Router;
use clap::Parser as _;
use config_rs::Config as ConfigRs;
use sea_orm_migration::MigratorTrait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::{debug, trace};

#[cfg(feature = "stripe")]
use crate::billing::jobs::{
    cancel_stripe_subscription_job::CancelStripeSubscriptionJob,
    delete_stripe_customer_job::DeleteStripeCustomerJob,
};
use crate::{
    account::UserDataDeleter,
    app::{App, WebSocketRequestHandler},
    app_info::AppInfo,
    cli::{Cli, Commands},
    commands::{db, db_reset, migrate, routes, serve, users, version},
    config::Config,
    environment::Environment,
    jobs::{
        failure_handler::JobFailureHandler, job_registry::JobRegistry, scheduled_job::ScheduledJob,
        send_already_registered_email_job::SendAlreadyRegisteredEmailJob,
        send_password_reset_email_job::SendPasswordResetEmailJob,
        send_verification_email_job::SendVerificationEmailJob,
    },
    setup_tracing::setup_tracing_for_command,
    share::principal::Principal,
    storage::delete_user_files_job::DeleteUserFilesJob,
    sync::registry::SyncRegistry,
    web_app::WebAssets,
};
use std::sync::Arc;

const ENVIRONMENT_VARIABLE: &str = "APP_ENVIRONMENT";

/// Configuration for bootstrapping the application.
///
/// Contains all the necessary components to start the application,
/// including metadata, routing, job processing, and scheduling.
/// Async work an application needs on the serve path, after migrations have
/// completed and before anything serves traffic. An `Err` refuses the boot.
///
/// An application uses this for pre-serve work that needs the database (for
/// an advisory lock that keeps replicas from racing) and that must fail
/// loudly, which rules out running it as a side effect of building a router.
pub type PostMigrateHook = Arc<
    dyn Fn(
            sea_orm::DatabaseConnection,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// Async work an application runs after the server has stopped accepting and
/// in-flight requests have finished — the drain hook. Monitoring uses this to
/// flush its telemetry writers so a rolling deploy loses nothing buffered.
pub type PostServeHook =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Start long-running work of the application's own, once everything it could need exists.
///
/// An application that keeps connections open for its whole life (to devices,
/// to another service's event stream) needs somewhere to start them that has
/// the database, the WebSocket connections and the job queue at hand, and that
/// can refuse the boot when a required connection cannot be set up.
///
/// The hook receives the finished [`App`] after migrations and before the
/// server accepts requests. It should spawn its tasks and return; an `Err`
/// refuses the boot. Spawned tasks stop cleanly by watching `app.shutdown`.
/// Request tests run the hook too (see `setup_test`), so a hook that must not
/// run there checks `app.environment`.
pub type StartHook<ExtraConfig> = Arc<
    dyn Fn(App<ExtraConfig>) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

pub struct BootConfig<ExtraConfig = ()> {
    pub app_info: AppInfo,
    pub app_router: fn(App<ExtraConfig>) -> Router,
    pub job_registry: JobRegistry<ExtraConfig>,
    pub job_schedule: Vec<ScheduledJob>,
    pub sync_registry: SyncRegistry,
    pub job_failure_handler: Option<Arc<dyn JobFailureHandler>>,
    pub user_data_deleter: Option<Arc<dyn UserDataDeleter>>,
    pub metrics_collectors: crate::metrics::collector::CollectorRegistry,
    /// When true, [`crate::router::router`] does not attach its static CORS
    /// layer so the caller can attach one of its own. Monitoring uses this so
    /// the collector has a single origin-set layer.
    pub skip_default_cors: bool,
    /// Runs on the serve path once migrations are done; `Err` refuses to boot.
    pub post_migrate: Option<PostMigrateHook>,
    /// Runs after the server has stopped, inside the drain window.
    pub post_serve: Option<PostServeHook>,
    /// Runs once the [`App`] exists, before serving; `Err` refuses to boot.
    pub start: Option<StartHook<ExtraConfig>>,
    /// Answers `application` requests sent over the WebSocket.
    pub websocket_request: Option<WebSocketRequestHandler<ExtraConfig>>,
    /// The browser application to serve from this origin.
    pub web_app: Option<Arc<dyn WebAssets>>,
}

impl<ExtraConfig> BootConfig<ExtraConfig> {
    #[must_use]
    pub fn new(
        app_info: AppInfo,
        app_router: fn(App<ExtraConfig>) -> Router,
        job_registry: JobRegistry<ExtraConfig>,
        job_schedule: Vec<ScheduledJob>,
    ) -> Self {
        Self {
            app_info,
            app_router,
            job_registry,
            job_schedule,
            sync_registry: SyncRegistry::new(),
            job_failure_handler: None,
            user_data_deleter: None,
            metrics_collectors: crate::metrics::collector::CollectorRegistry::default(),
            skip_default_cors: false,
            post_migrate: None,
            post_serve: None,
            start: None,
            websocket_request: None,
            web_app: None,
        }
    }

    /// Serve the browser application from this origin: every request that
    /// matches no route is answered from `assets`. See [`WebAssets`].
    #[must_use]
    pub fn with_web_app(mut self, assets: impl WebAssets) -> Self {
        self.web_app = Some(Arc::new(assets));
        self
    }

    /// Answer `application` requests that browsers send over the WebSocket.
    /// See [`WebSocketRequestHandler`].
    #[must_use]
    pub fn on_websocket_request<Handler, Answering>(mut self, handler: Handler) -> Self
    where
        Handler: Fn(App<ExtraConfig>, Principal, Value) -> Answering + Send + Sync + 'static,
        Answering: Future<Output = Result<Value, String>> + Send + 'static,
    {
        self.websocket_request = Some(Arc::new(move |app, principal, request| {
            Box::pin(handler(app, principal, request))
        }));
        self
    }

    /// Register work to start once the [`App`] exists. See [`StartHook`].
    #[must_use]
    pub fn on_start<Hook, Starting>(mut self, hook: Hook) -> Self
    where
        Hook: Fn(App<ExtraConfig>) -> Starting + Send + Sync + 'static,
        Starting: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.start = Some(Arc::new(move |app| Box::pin(hook(app))));
        self
    }

    /// Register work to run after migrations, before serving. See
    /// [`PostMigrateHook`].
    #[must_use]
    pub fn with_post_migrate(mut self, hook: PostMigrateHook) -> Self {
        self.post_migrate = Some(hook);
        self
    }

    /// Register drain work to run after the server has stopped. See
    /// [`PostServeHook`].
    #[must_use]
    pub fn with_post_serve(mut self, hook: PostServeHook) -> Self {
        self.post_serve = Some(hook);
        self
    }

    /// Skip the framework `CorsLayer`. Monitoring sets this so it can attach
    /// one origin-set layer of its own.
    #[must_use]
    pub fn skip_default_cors(mut self) -> Self {
        self.skip_default_cors = true;
        self
    }

    /// Replace the sync registry (tests that build a registry by hand).
    #[must_use]
    pub fn with_sync_registry(mut self, sync_registry: SyncRegistry) -> Self {
        self.sync_registry = sync_registry;
        self
    }

    /// Register a syncable entity in the sync registry.
    #[must_use]
    pub fn with_sync<E>(mut self) -> Self
    where
        E: crate::sync::syncable::Syncable,
        E::Policy: crate::sync::from_user::FromUser,
        E::Model: serde::de::DeserializeOwned,
    {
        self.sync_registry = self.sync_registry.register::<E>();
        self
    }

    /// Register a shareable syncable entity in the sync registry.
    ///
    /// The entity's policy must implement `FromPrincipal`; active shares held
    /// by a request or connection then widen read access, and shares may be
    /// created for this entity type via the share endpoints.
    #[must_use]
    pub fn with_sync_shared<E>(mut self) -> Self
    where
        E: crate::sync::syncable::Syncable,
        E::Policy: crate::share::principal::FromPrincipal,
        E::Model: serde::de::DeserializeOwned,
        <E::PrimaryKey as sea_orm::PrimaryKeyTrait>::ValueType: From<uuid::Uuid>,
    {
        self.sync_registry = self.sync_registry.register_shareable::<E>();
        self
    }

    /// Register an app-wide handler invoked whenever any job permanently fails.
    #[must_use]
    pub fn on_job_failure(mut self, handler: Arc<dyn JobFailureHandler>) -> Self {
        self.job_failure_handler = Some(handler);
        self
    }

    /// Register a hook that deletes app-owned per-user data on account deletion.
    #[must_use]
    pub fn on_delete_user(mut self, deleter: Arc<dyn UserDataDeleter>) -> Self {
        self.user_data_deleter = Some(deleter);
        self
    }

    /// Register a periodic Prometheus collector (must not `COUNT(*)` large tables).
    #[must_use]
    pub fn with_metrics_collector<C>(mut self, collector: C) -> Self
    where
        C: crate::metrics::collector::MetricsCollector + 'static,
    {
        self.metrics_collectors.add(collector);
        self
    }
}

pub async fn boot<AppMigrator: MigratorTrait + 'static, ExtraConfig>(
    config: BootConfig<ExtraConfig>,
) where
    ExtraConfig: Clone + Default + DeserializeOwned + Send + Sync + 'static,
{
    let cli = Cli::parse();

    if matches!(cli.command, Some(Commands::Version)) {
        version::print_version_info(config.app_info);
        return;
    }

    let environment = set_environment();

    let app_config = read_config::<ExtraConfig>(&environment);

    // Set up tracing with appropriate level based on command
    setup_tracing_for_command(&cli.command, &app_config.tracing);

    debug!("Environment set to: {:?}", environment);
    trace!("Configuration loaded");

    let mut job_registry = config.job_registry;
    register_builtin_jobs::<ExtraConfig>(&mut job_registry);

    handle_command::<AppMigrator, ExtraConfig>(
        environment,
        app_config,
        cli,
        config.app_router,
        job_registry,
        config.job_schedule,
        config.sync_registry,
        config.app_info,
        config.job_failure_handler,
        config.user_data_deleter,
        config.metrics_collectors,
        config.skip_default_cors,
        config.post_migrate,
        config.post_serve,
        config.start,
        config.websocket_request,
        config.web_app,
    )
    .await;
}

pub(crate) fn register_builtin_jobs<ExtraConfig>(job_registry: &mut JobRegistry<ExtraConfig>)
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    job_registry.register_job::<SendVerificationEmailJob<ExtraConfig>>();
    job_registry.register_job::<SendPasswordResetEmailJob<ExtraConfig>>();
    job_registry.register_job::<SendAlreadyRegisteredEmailJob<ExtraConfig>>();
    // Account-deletion cleanup jobs.
    #[cfg(feature = "stripe")]
    {
        job_registry.register_job::<CancelStripeSubscriptionJob<ExtraConfig>>();
        job_registry.register_job::<DeleteStripeCustomerJob<ExtraConfig>>();
    }
    job_registry.register_job::<DeleteUserFilesJob<ExtraConfig>>();
    job_registry
        .register_job::<crate::storage::delete_record_attachments_job::DeleteRecordAttachmentsJob<ExtraConfig>>();
    job_registry
        .register_job::<crate::error_reporting::anonymize_user_job::AnonymizeCollectorEventsJob<ExtraConfig>>();
}

/// Job types the framework registers on every app's behalf.
///
/// Derived from [`register_builtin_jobs`] rather than listed by hand, so the
/// two cannot drift — adding a built-in automatically makes it known here.
///
/// Used by the worker-coverage check: an app author cannot be expected to have
/// listed a job type that did not exist when they wrote their config.
pub(crate) fn builtin_job_names() -> std::collections::HashSet<&'static str> {
    let mut registry = JobRegistry::<()>::new();
    register_builtin_jobs(&mut registry);
    registry.job_names().copied().collect()
}

#[must_use]
pub fn set_environment() -> Environment {
    env::var(ENVIRONMENT_VARIABLE)
        .ok()
        .and_then(|s| Environment::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn read_config<ExtraConfig>(environment: &Environment) -> Config<ExtraConfig>
where
    ExtraConfig: Default + DeserializeOwned,
{
    let config_file_name = format!("config/{environment}");

    trace!("Reading configuration from: {}", config_file_name);

    ConfigRs::builder()
        .add_source(config_rs::File::with_name(&config_file_name))
        .add_source(
            config_rs::Environment::with_prefix("APP")
                .separator("__")
                .try_parsing(true),
        )
        .build()
        .unwrap()
        .try_deserialize()
        .expect("Failed to deserialize configuration")
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_command<AppMigrator: MigratorTrait + 'static, ExtraConfig>(
    environment: Environment,
    config: Config<ExtraConfig>,
    cli: Cli,
    app_router: fn(App<ExtraConfig>) -> Router,
    job_registry: JobRegistry<ExtraConfig>,
    job_schedule: Vec<ScheduledJob>,
    sync_registry: SyncRegistry,
    app_info: AppInfo,
    job_failure_handler: Option<Arc<dyn JobFailureHandler>>,
    user_data_deleter: Option<Arc<dyn UserDataDeleter>>,
    metrics_collectors: crate::metrics::collector::CollectorRegistry,
    skip_default_cors: bool,
    post_migrate: Option<PostMigrateHook>,
    post_serve: Option<PostServeHook>,
    start: Option<StartHook<ExtraConfig>>,
    websocket_request: Option<WebSocketRequestHandler<ExtraConfig>>,
    web_app: Option<Arc<dyn WebAssets>>,
) where
    ExtraConfig: Clone + Default + DeserializeOwned + Send + Sync + 'static,
{
    match cli.command {
        Some(Commands::Db { action }) => match action {
            Some(crate::cli::DbAction::Console) | None => {
                db::handle_db_console_command(&config);
            }
            Some(crate::cli::DbAction::Reset) => {
                db_reset::handle_db_reset_command::<AppMigrator, ExtraConfig>(&config).await;
            }
            Some(crate::cli::DbAction::Migrate { action }) => {
                migrate::handle_migrate_command::<AppMigrator, ExtraConfig>(&config, action).await;
            }
        },
        Some(Commands::GenerateJwtSecret) => {
            crate::commands::generate_secret::handle_generate_secret_command();
        }
        Some(Commands::Version) => {
            version::print_version_info(app_info);
        }
        Some(Commands::Routes) => {
            routes::handle_routes_command::<ExtraConfig>(config, app_router).await;
        }
        Some(Commands::Users { action }) => {
            users::handle_users_command(&config, action).await;
        }
        Some(Commands::Serve) | None => {
            serve::handle_serve_command::<AppMigrator, ExtraConfig>(
                environment,
                config,
                app_router,
                job_registry,
                job_schedule,
                sync_registry,
                job_failure_handler,
                user_data_deleter,
                metrics_collectors,
                app_info,
                skip_default_cors,
                post_migrate,
                post_serve,
                start,
                websocket_request,
                web_app,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod start_hook_tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::database::models::user::{Column, Entity as User};
    use crate::environment::Environment;
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user};

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    #[tokio::test]
    async fn runs_once_with_the_app_before_serving() {
        let seen: Arc<Mutex<Vec<Environment>>> = Arc::default();
        let record = seen.clone();
        let boot = test_boot(empty_router).on_start(move |app: App| {
            let record = record.clone();
            async move {
                // The database is usable from the hook.
                verified_user(&app.db, "started@example.com", "password123").await;
                record.lock().unwrap().push(app.environment);
                Ok(())
            }
        });

        let test = setup_test::<Migrator, _>(boot, no_fixtures).await;

        assert_eq!(*seen.lock().unwrap(), vec![Environment::Test]);
        let started = User::find()
            .filter(Column::Email.eq("started@example.com"))
            .count(&test.db)
            .await
            .unwrap();
        assert_eq!(started, 1);
    }

    #[tokio::test]
    #[should_panic(expected = "device bus unreachable")]
    async fn an_error_refuses_the_boot() {
        let boot = test_boot(empty_router)
            .on_start(|_app: App| async { Err("device bus unreachable".to_string()) });

        setup_test::<Migrator, _>(boot, no_fixtures).await;
    }

    #[tokio::test]
    async fn boots_without_a_hook() {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;

        assert_eq!(test.server.get("/liveness").await.status_code(), 200);
    }
}
