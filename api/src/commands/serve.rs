use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{routing::get, Router};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, Tokio1Executor};
use sea_orm_migration::MigratorTrait;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::{
    api::health_checks::ok,
    app::{App, WebSocketRequestHandler},
    auth::jwt::validate_jwt_secret,
    boot::StartHook,
    config::Config,
    database::setup_database,
    environment::Environment,
    jobs::{
        failure_handler::JobFailureHandler, job_registry::JobRegistry,
        job_supervisor::job_supervisor, scheduled_job::ScheduledJob,
    },
    metrics,
    router::router,
    sync::registry::SyncRegistry,
    web_app::WebAssets,
    websocket::connections::Connections,
};

// Boot wiring: every argument is a distinct subsystem the server needs.
#[allow(clippy::too_many_arguments)]
pub async fn handle_serve_command<AppMigrator: MigratorTrait + 'static, ExtraConfig>(
    environment: Environment,
    config: Config<ExtraConfig>,
    app_router: fn(App<ExtraConfig>) -> Router,
    job_registry: JobRegistry<ExtraConfig>,
    job_schedule: Vec<ScheduledJob>,
    sync_registry: SyncRegistry,
    job_failure_handler: Option<Arc<dyn JobFailureHandler>>,
    user_data_deleter: Option<Arc<dyn crate::account::UserDataDeleter>>,
    metrics_collectors: crate::metrics::collector::CollectorRegistry,
    app_info: crate::app_info::AppInfo,
    skip_default_cors: bool,
    post_migrate: Option<crate::boot::PostMigrateHook>,
    post_serve: Option<crate::boot::PostServeHook>,
    start: Option<StartHook<ExtraConfig>>,
    websocket_request_handler: Option<WebSocketRequestHandler<ExtraConfig>>,
    web_app: Option<Arc<dyn WebAssets>>,
) where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let port = config.server.port;

    // Validate JWT secret strength before starting.
    if let Err(msg) = validate_jwt_secret(&config) {
        if environment == Environment::Production {
            panic!("🔐 {msg} Refusing to start in production with a weak JWT secret.");
        } else {
            tracing::warn!("🔐 {msg}");
        }
    }

    // We start a temporary liveness server for Kubernetes to know that the application is alive
    let liveness_server_task = tokio::spawn(start_liveness_server(port));

    let (db, migration_receiver) = setup_database::<AppMigrator>(&config.database).await;

    // Wait for migrations to complete
    match migration_receiver.await {
        Ok(Ok(())) => {
            info!("✅ Database is ready!");
        }
        Ok(Err(e)) => {
            error!("❌ Database setup failed: {}", e);
            liveness_server_task.abort();
            std::process::exit(1);
        }
        Err(_) => {
            error!("❌ Database setup channel closed unexpectedly");
            liveness_server_task.abort();
            std::process::exit(1);
        }
    }

    // Post-migration hook: the application's own pre-serve work. Failing
    // here refuses the boot the same way a failed database setup does.
    if let Some(hook) = post_migrate {
        if let Err(e) = hook(db.clone()).await {
            error!("\u{274c} Post-migration setup failed: {e}");
            liveness_server_task.abort();
            std::process::exit(1);
        }
    }

    let mailer = match &config.email {
        crate::config::EmailConfig::Mock => crate::mailer::Mailer::mock(),
        crate::config::EmailConfig::Smtp {
            host,
            port,
            username,
            password,
            use_tls,
            ..
        } => {
            let mut mailer_builder = if *use_tls {
                AsyncSmtpTransport::<Tokio1Executor>::relay(host)
                    .expect("Failed to create mailer transport")
                    .port(*port)
            } else {
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host).port(*port)
            };

            if let (Some(username), Some(password)) = (username, password) {
                mailer_builder = mailer_builder
                    .credentials(Credentials::new(username.clone(), password.clone()));
            }

            crate::mailer::Mailer::smtp(mailer_builder.build())
        }
    };

    let job_queue = crate::job_queue::JobQueue::database();
    let sync_registry = Arc::new(sync_registry);

    // Initialize rate limiting state
    let rate_limit_state = crate::rate_limiting::RateLimitState::new(config.rate_limiting.clone());

    // Periodically clean up stale IP entries to prevent unbounded memory growth
    {
        let cleanup_state = rate_limit_state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            loop {
                interval.tick().await;
                cleanup_state.cleanup_expired_entries();
            }
        });
    }

    // Initialize WebSocket connections manager
    let websocket_connections = Connections::new();

    let storage = crate::storage::FileStorage::from_config(&config.storage);

    // Set up Prometheus metrics recorder
    let prometheus_handle = metrics::setup_metrics();

    // Metrics are pushed, not scraped: the collector never reaches into the
    // application's network. Inert without an OTLP endpoint.
    if config.tracing.otel.metrics_target().is_some() {
        let push_handle = prometheus_handle.clone();
        let push_config = config.tracing.otel.clone();
        let version = app_info.version.to_string();
        tokio::spawn(async move {
            metrics::otlp_push::push_loop(push_handle, push_config, version).await;
        });
    }
    let metrics_collectors = Arc::new(metrics_collectors);

    // Error reporting. The reporter is built before the App so the capture
    // hooks can be armed immediately: a panic during the rest of boot is
    // exactly the kind of failure worth catching.
    let error_reporting = Arc::new(config.error_reporting.clone());
    // Two-stage shutdown: `http_shutdown` fires immediately on SIGTERM/Ctrl-C
    // to stop accepting new HTTP requests and close WebSockets. `bg_shutdown`
    // fires AFTER in-flight HTTP requests have drained, so job workers and the
    // error reporter stay alive while those requests finish.
    let (_http_shutdown_signal, http_shutdown) = crate::shutdown::listen();
    let (bg_shutdown_signal, bg_shutdown) = crate::shutdown::Shutdown::channel();
    let (error_reporter, reporter_task) =
        crate::error_reporting::reporter::ErrorReporter::start_with_shutdown(
            &error_reporting,
            app_info,
            environment,
            bg_shutdown.clone(),
        );
    if error_reporter.is_active() {
        crate::error_reporting::reporter::capture::install(
            error_reporter.clone(),
            Arc::clone(&error_reporting),
        );
        if error_reporting.capture_panics {
            // Catches panics outside any request: job workers, the sync and
            // websocket listeners, background loops.
            crate::error_reporting::reporter::capture::install_panic_hook();
        }
    }

    // Subsystem health. Independent of error capture — a deployment may want
    // liveness without error reporting, or the reverse.
    let instance_name = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| format!("{}-local", app_info.name));
    if error_reporting.is_active() && error_reporting.report_health {
        crate::health::spawn_health_reporter(
            db.clone(),
            websocket_connections.clone(),
            crate::health::HealthReporterConfig {
                endpoint: error_reporting.health_endpoint(),
                token: error_reporting.ingest_token.clone(),
                interval: Duration::from_secs(error_reporting.health_interval_seconds.max(5)),
                request_timeout: Duration::from_millis(error_reporting.request_timeout_ms.max(1)),
                // Distinguishes replicas. The hostname is what a container
                // orchestrator sets, and is what an operator recognises.
                instance: instance_name,
                release: Some(app_info.version.to_string()),
                environment: environment.to_string(),
                job_timeout_seconds: config.jobs.defaults.job_timeout,
            },
        );
    } else if config.metrics.enabled {
        // Prometheus-only deployments still get subsystem health gauges even
        // when error reporting / collector health push is disabled.
        let health_db = db.clone();
        let health_ws = websocket_connections.clone();
        let interval = Duration::from_secs(config.metrics.db_stats_interval_seconds.max(5));
        let release = Some(app_info.version.to_string());
        let env_str = environment.to_string();
        let job_timeout = config.jobs.defaults.job_timeout;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let conns = i64::try_from(health_ws.user_count().await).unwrap_or(i64::MAX);
                if let Ok(snapshot) = crate::health::gather::gather(
                    &health_db,
                    instance_name.clone(),
                    release.clone(),
                    env_str.clone(),
                    job_timeout,
                    conns,
                )
                .await
                {
                    crate::health::gather::export_gauges(&snapshot);
                }
            }
        });
    }

    crate::dev::migrations::install::<AppMigrator>();

    let app = App {
        shutdown: bg_shutdown.clone(),
        config: config.clone(),
        environment,
        db: db.clone(),
        mailer,
        job_queue,
        sync_registry: sync_registry.clone(),
        rate_limit_state,
        websocket_connections: websocket_connections.clone(),
        storage,
        metrics_collectors: metrics_collectors.clone(),
        prometheus_handle,
        job_failure_handler,
        user_data_deleter,
        error_reporter,
        skip_default_cors,
        websocket_request_handler,
        web_app,
    };

    // The application's own long-running work. Before the workers and the
    // listeners, so a refused boot leaves nothing of ours running.
    if let Some(hook) = start {
        if let Err(e) = hook(app.clone()).await {
            error!("\u{274c} Application start failed: {e}");
            liveness_server_task.abort();
            std::process::exit(1);
        }
    }

    // Spawn workers in the background. The handle is retained: this is the one
    // task whose abrupt death corrupts state, by leaving job rows in `running`.
    let jobs_task = tokio::spawn(job_supervisor(
        config.jobs,
        app.clone(),
        job_registry,
        job_schedule,
        bg_shutdown.clone(),
    ));

    // Spawn sync push listener in the background
    let sync_listener_db = db.clone();
    let sync_listener_connections = websocket_connections.clone();
    let sync_listener_registry = sync_registry.clone();
    let sync_shutdown = bg_shutdown.clone();
    tokio::spawn(async move {
        crate::sync::listener::start_sync_listener(
            sync_listener_db,
            sync_listener_connections,
            sync_listener_registry,
            sync_shutdown,
        )
        .await;
    });

    // Spawn DB stats + custom metrics collector task
    if config.metrics.enabled {
        let stats_db = db.clone();
        let stats_config = config.metrics.clone();
        let stats_collectors = (*metrics_collectors).clone();
        tokio::spawn(async move {
            metrics::db_stats::db_stats_task(stats_db, stats_config, stats_collectors).await;
        });
    }

    // Stop the temporary liveness server
    liveness_server_task.abort();
    let _ = liveness_server_task.await;

    // Start the full server; close open WebSockets when HTTP shutdown fires so
    // graceful shutdown never hangs until SIGKILL.
    let router = router(app.clone(), app_router);
    start_server(router, port, http_shutdown, websocket_connections).await;

    // Past this point the listener is closed and in-flight HTTP requests have
    // finished (or hit the drain timeout). Now drain background workers & telemetry.
    bg_shutdown_signal.trigger();

    // Workers first: a job left in `running` is invisible until the stuck-job
    // sweeper reclaims it, which is the only shutdown failure that outlives the
    // process.
    match tokio::time::timeout(crate::shutdown::DRAIN_TIMEOUT, jobs_task).await {
        Ok(_) => info!("✅ Job workers stopped cleanly"),
        Err(_) => tracing::warn!(
            "Job workers did not stop within the drain timeout; \
             any job still running will be reclaimed by the stuck-job sweeper"
        ),
    }

    // The application's own drain — e.g. the collector flushing its telemetry
    // writers so a rolling deploy loses nothing buffered.
    if let Some(hook) = post_serve {
        match tokio::time::timeout(crate::shutdown::DRAIN_TIMEOUT, hook()).await {
            Ok(()) => info!("✅ Application drain finished"),
            Err(_) => tracing::warn!("Application drain did not finish within the timeout"),
        }
    }

    // Then the error reporter, so the errors that caused the shutdown are
    // actually reported rather than dying with the buffer.
    if let Some(task) = reporter_task {
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(_) => info!("✅ Error reports flushed"),
            Err(_) => tracing::warn!("Error reporter did not flush in time; reports were dropped"),
        }
    }

    // Outstanding spans last: anything still in the batch exporter after the
    // listener and workers have stopped.
    crate::tracing_otel::shutdown();

    info!("👋 Shutdown complete");
}

// Minimal server that only serves liveness endpoint during migrations
async fn start_liveness_server(port: u16) {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(addr).await.unwrap();

    let migration_router = Router::new().route("/liveness", get(ok));
    axum::serve(listener, migration_router).await.unwrap();
}

// Full server with all endpoints
async fn start_server(
    router: Router,
    port: u16,
    mut shutdown: crate::shutdown::Shutdown,
    websocket_connections: Connections,
) {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(addr).await.unwrap();

    info!("🌐 Server starting on http://{}", addr);
    let mut drain_shutdown = shutdown.clone();
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.recv().await;
        info!("🚪 No longer accepting connections; closing WebSockets and finishing in-flight requests");
        websocket_connections.disconnect_all().await;
    });

    tokio::select! {
        result = server => {
            if let Err(e) = result {
                error!("HTTP server error: {e}");
            }
        }
        () = async {
            drain_shutdown.recv().await;
            tokio::time::sleep(crate::shutdown::DRAIN_TIMEOUT).await;
        } => {
            tracing::warn!(
                "HTTP server did not finish draining within {:?}; proceeding with shutdown",
                crate::shutdown::DRAIN_TIMEOUT
            );
        }
    }
}
