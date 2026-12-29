use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Once};

use axum::Router;
use axum_test::TestServer;
use chrono::Utc;
use erno::app::App;
use erno::app_info::AppInfo;
use erno::auth::jwt::generate_token;
use erno::boot::{read_config, BootConfig};
use erno::config::{Config, EmailConfig};
use erno::database::models::user;
use erno::database::setup_database_connection;
use erno::dev::migrations::install as install_dev_migrations;
use erno::environment::Environment;
use erno::error_reporting::reporter::ErrorReporter;
use erno::job_queue::{EnqueuedJob, JobQueue};
use erno::jobs::job_registry::JobRegistry;
use erno::jobs::{Job, JobError};
use erno::mailer::{Mailer, MockEmailRecord};
use erno::metrics::collector::CollectorRegistry;
use erno::metrics::setup_metrics;
use erno::password::hash_password;
use erno::rate_limiting::rate_limit_state::RateLimitConfig;
use erno::rate_limiting::RateLimitState;
use erno::router::router;
use erno::shutdown::Shutdown;
use erno::storage::FileStorage;
use erno::sync::registry::SyncRegistry;
use erno::websocket::connections::Connections;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, Tokio1Executor};
use sea_orm::{
    ActiveModelTrait, ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbErr, Set,
    Statement,
};
use sea_orm_migration::MigratorTrait;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tracing::{debug, error, info, trace};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, registry, EnvFilter};

use crate::test_database::test_database_url;

static DB_SCHEMA_INITIALIZED: OnceCell<()> = OnceCell::const_new();
static TEST_DATABASE_URL: OnceCell<String> = OnceCell::const_new();
static TRACING_INITIALIZED: Once = Once::new();

fn init_tracing() {
    TRACING_INITIALIZED.call_once(|| {
        registry()
            .with(EnvFilter::from_default_env())
            .with(fmt::layer().with_test_writer())
            .init();
    });
}

/// A fixture loader inserts committed baseline rows once, before any test
/// transaction. Prefer [`verified_user`] and other factories for per-example data.
pub type FixtureLoader =
    for<'a> fn(&'a DatabaseConnection) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Empty [`FixtureLoader`] — the usual choice.
pub fn no_fixtures(db: &DatabaseConnection) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        let _ = db;
    })
}

/// Minimal [`BootConfig`] for Erno's own tests (`ExtraConfig = ()`).
pub fn test_boot(app_router: fn(App) -> Router) -> BootConfig {
    BootConfig::new(
        AppInfo::new("test", "0", ""),
        app_router,
        JobRegistry::new(),
        vec![],
    )
}

/// Fallback when the test role cannot `DROP SCHEMA public` (DB owned by another
/// role). Drops tables, sequences, and types in `public` that this role owns.
async fn drop_owned_public_objects(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_unprepared(
        r#"
        DO $$
        DECLARE r RECORD;
        BEGIN
          FOR r IN (SELECT tablename FROM pg_tables WHERE schemaname = 'public') LOOP
            BEGIN
              EXECUTE format('DROP TABLE IF EXISTS public.%I CASCADE', r.tablename);
            EXCEPTION WHEN insufficient_privilege THEN
              NULL;
            END;
          END LOOP;
          FOR r IN (
            SELECT sequence_name AS n FROM information_schema.sequences
            WHERE sequence_schema = 'public'
          ) LOOP
            BEGIN
              EXECUTE format('DROP SEQUENCE IF EXISTS public.%I CASCADE', r.n);
            EXCEPTION WHEN insufficient_privilege THEN
              NULL;
            END;
          END LOOP;
          FOR r IN (
            SELECT t.typname AS n
            FROM pg_type t
            JOIN pg_namespace n ON n.oid = t.typnamespace
            WHERE n.nspname = 'public' AND t.typtype IN ('e', 'c')
          ) LOOP
            BEGIN
              EXECUTE format('DROP TYPE IF EXISTS public.%I CASCADE', r.n);
            EXCEPTION WHEN insufficient_privilege THEN
              NULL;
            END;
          END LOOP;
          FOR r IN (
            SELECT p.proname AS n
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = 'public'
          ) LOOP
            BEGIN
              EXECUTE format('DROP FUNCTION IF EXISTS public.%I CASCADE', r.n);
            EXCEPTION WHEN insufficient_privilege OR dependent_objects_still_exist THEN
              NULL;
            END;
          END LOOP;
        END $$;
        "#,
    )
    .await?;
    Ok(())
}

/// The database this test program runs on: its own fresh one when possible.
///
/// Decided once per process; every later call returns the same URL. See
/// [`test_database`](crate::test_database).
pub async fn test_database_url_for_process(configured: &str) -> String {
    TEST_DATABASE_URL
        .get_or_init(|| test_database_url(configured))
        .await
        .clone()
}

/// Read the test config, pointed at this process's database.
async fn read_test_config<ExtraConfig>() -> Config<ExtraConfig>
where
    ExtraConfig: Default + DeserializeOwned,
{
    let mut config = read_config::<ExtraConfig>(&Environment::Test);
    config.database.url = test_database_url_for_process(&config.database.url).await;
    config
}

async fn initialize_database_schema<AppMigrator: MigratorTrait>(fixture_loader: FixtureLoader) {
    info!("Initializing test database schema (one-time setup)");

    trace!("Reading test configuration");
    let app_config = read_test_config::<()>().await;

    debug!("Connecting to test database for schema setup");
    let db = setup_database_connection(&app_config.database).await;
    debug!("Database connection established");

    debug!("Resetting public schema");
    if let Err(e) = db
        .execute_unprepared(
            "DROP SCHEMA public CASCADE; CREATE SCHEMA public; GRANT ALL ON SCHEMA public TO public;",
        )
        .await
    {
        debug!("DROP SCHEMA failed ({e}); dropping objects the test role owns");
        if let Err(e) = drop_owned_public_objects(&db).await {
            error!("❌ Failed to reset test schema: {e}");
            panic!("Failed to reset test schema: {e}");
        }
    }

    debug!("Applying database migrations");
    match AppMigrator::up(&db, None).await {
        Ok(()) => {
            debug!("Database migrations applied successfully");
        }
        Err(e) => {
            error!("❌ Database migrations failed: {}", e);
            panic!("Database migrations failed: {e}");
        }
    }

    debug!("Loading test fixtures");
    fixture_loader(&db).await;
    debug!("Test fixtures loaded");

    info!("Test database schema initialization complete");
}

/// Boot a request-test server from the same [`BootConfig`] production uses.
///
/// Schema is created once; each call gets its own connection and a transaction
/// that rolls back when [`TestUtils`] is dropped.
///
/// # Panics
///
/// Panics if database setup or migrations fail.
pub async fn setup_test<AppMigrator, ExtraConfig>(
    boot: BootConfig<ExtraConfig>,
    fixture_loader: FixtureLoader,
) -> TestUtils
where
    AppMigrator: MigratorTrait + 'static,
    ExtraConfig: Clone + Send + Sync + DeserializeOwned + Default + 'static,
{
    init_tracing();
    install_dev_migrations::<AppMigrator>();

    debug!("Setting up test");

    DB_SCHEMA_INITIALIZED
        .get_or_init(|| async {
            debug!("Initializing database schema (first test only)");
            initialize_database_schema::<AppMigrator>(fixture_loader).await;
        })
        .await;

    let environment = Environment::Test;
    let app_config = read_test_config::<ExtraConfig>().await;
    // Token helpers only need the base config (`generate_token` reads `auth`).
    let base_config = read_test_config::<()>().await;

    debug!("Creating single-connection pool for test isolation");
    let db = {
        let mut options = ConnectOptions::new(app_config.database.url.clone());
        options.sqlx_logging(false);
        options.max_connections(1);
        options.min_connections(1);

        Database::connect(options)
            .await
            .expect("Failed to connect to the database")
    };

    debug!("Beginning transaction for test isolation");
    db.execute(Statement::from_string(db.get_database_backend(), "BEGIN"))
        .await
        .expect("Failed to begin transaction");

    let mailer = match &app_config.email {
        EmailConfig::Mock => Mailer::mock(),
        EmailConfig::Smtp {
            host,
            port,
            username,
            password,
            ..
        } => {
            let mut mailer_builder = AsyncSmtpTransport::<Tokio1Executor>::relay(host)
                .expect("Failed to create mailer transport")
                .port(*port);

            if let (Some(username), Some(password)) = (username, password) {
                mailer_builder = mailer_builder
                    .credentials(Credentials::new(username.clone(), password.clone()));
            }

            Mailer::smtp(mailer_builder.build())
        }
    };

    let job_queue = JobQueue::mock();

    let rate_limit_state = RateLimitState::new(RateLimitConfig::default());

    let websocket_connections = Connections::new();

    let app = App {
        shutdown: Shutdown::never(),
        config: app_config.clone(),
        environment,
        db: db.clone(),
        mailer: mailer.clone(),
        job_queue: job_queue.clone(),
        sync_registry: Arc::new(boot.sync_registry),
        rate_limit_state,
        websocket_connections: websocket_connections.clone(),
        storage: FileStorage::mock(),
        prometheus_handle: setup_metrics(),
        metrics_collectors: Arc::new(boot.metrics_collectors),
        job_failure_handler: boot.job_failure_handler,
        user_data_deleter: boot.user_data_deleter,
        // Tests never reach out to a collector; the reporting paths are
        // covered by unit tests and by the monitoring crate's request tests.
        error_reporter: ErrorReporter::disabled(),
        skip_default_cors: boot.skip_default_cors,
        websocket_request_handler: boot.websocket_request,
        web_app: boot.web_app,
    };

    if let Some(start) = boot.start {
        start(app.clone())
            .await
            .expect("Application start hook failed");
    }

    let test_router = router(app, boot.app_router);

    debug!("Creating test server");
    let server = TestServer::new(test_router).expect("Failed to create test server");

    TestUtils {
        server,
        db,
        mailer,
        job_queue,
        websocket_connections,
        config: base_config,
        environment,
    }
}

/// Wrapper around `TestServer` that also provides database access for tests.
///
/// Each test gets its own single-connection pool with a transaction that rolls
/// back on drop.
pub struct TestUtils {
    pub server: TestServer,
    pub db: DatabaseConnection,
    pub mailer: Mailer,
    pub job_queue: JobQueue,
    /// The same `Connections` instance the app uses — lets tests observe
    /// live share fan-in/fan-out triggered by handlers.
    pub websocket_connections: Connections,
    pub config: Config,
    pub environment: Environment,
}

/// Insert a verified email/password user.
pub async fn verified_user(db: &DatabaseConnection, email: &str, password: &str) -> user::Model {
    user::ActiveModel {
        email: Set(email.to_string()),
        password_hash: Set(Some(hash_password(password).expect("hash password"))),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert verified user")
}

/// Insert an unverified email/password user.
pub async fn unverified_user(db: &DatabaseConnection, email: &str, password: &str) -> user::Model {
    user::ActiveModel {
        email: Set(email.to_string()),
        password_hash: Set(Some(hash_password(password).expect("hash password"))),
        email_verified_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert unverified user")
}

/// `Authorization: Bearer …` header value for `user`.
pub fn bearer(t: &TestUtils, user: &user::Model) -> String {
    format!(
        "Bearer {}",
        generate_token(&t.config, user.id, user.token_version).expect("sign test token")
    )
}

impl TestUtils {
    /// Get a reference to the underlying `TestServer`.
    pub fn server(&self) -> &TestServer {
        &self.server
    }

    /// Get sent emails from the mock mailer.
    pub fn sent_emails(&self) -> Vec<MockEmailRecord> {
        self.mailer
            .records()
            .expect("Mock mailer should be used in tests")
    }

    /// Clear all sent emails from the mock mailer.
    pub fn clear_sent_emails(&self) {
        self.mailer.clear_messages();
    }

    /// Get all scheduled jobs from the mock job queue.
    pub fn enqueued_jobs(&self) -> Vec<EnqueuedJob> {
        self.job_queue
            .enqueued_jobs()
            .expect("Mock job queue should be used in tests")
    }

    /// Get scheduled jobs of a specific type from the mock job queue.
    pub fn enqueued_jobs_of_type(&self, job_type: &str) -> Vec<EnqueuedJob> {
        self.job_queue
            .enqueued_jobs_of_type(job_type)
            .expect("Mock job queue should be used in tests")
    }

    /// Clear all scheduled jobs from the mock job queue.
    pub fn clear_scheduled_jobs(&self) {
        self.job_queue.clear_scheduled_jobs();
    }

    /// An [`App`] on this test's transaction, for calling code that takes one
    /// directly or for serving a router with changed configuration.
    ///
    /// It is a second `App`, not the one behind [`Self::server`]: it shares the
    /// database connection, mailer and job queue, but changing its
    /// configuration does not affect the server.
    pub fn app(&self) -> App {
        App {
            shutdown: Shutdown::never(),
            config: self.config.clone(),
            environment: self.environment,
            db: self.db.clone(),
            mailer: self.mailer.clone(),
            job_queue: self.job_queue.clone(),
            sync_registry: Arc::new(SyncRegistry::new()),
            rate_limit_state: RateLimitState::new(self.config.rate_limiting.clone()),
            websocket_connections: Connections::new(),
            storage: FileStorage::mock(),
            prometheus_handle: setup_metrics(),
            metrics_collectors: Arc::new(CollectorRegistry::default()),
            job_failure_handler: None,
            user_data_deleter: None,
            error_reporter: ErrorReporter::disabled(),
            skip_default_cors: false,
            websocket_request_handler: None,
            web_app: None,
        }
    }

    /// Execute a job directly in tests.
    pub async fn execute_job<J: Job>(&self, args: J::Arguments) -> Result<(), JobError>
    where
        J::Arguments: Serialize + DeserializeOwned,
    {
        let app = self.app();

        J::execute(&app, args).await
    }
}

impl Drop for TestUtils {
    fn drop(&mut self) {
        let db = self.db.clone();
        if let Ok(handle) = Handle::try_current() {
            handle.spawn(async move {
                let _ = db
                    .execute(Statement::from_string(
                        db.get_database_backend(),
                        "ROLLBACK",
                    ))
                    .await;
            });
        }
    }
}
