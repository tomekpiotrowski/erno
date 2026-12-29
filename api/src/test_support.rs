//! Internal database-backed test harness for `erno`'s own unit tests.
//!
//! Public consumer test helpers live in the `erno-test-utils` crate. Unit
//! tests inside `api/src/` that exercise private functions cannot pass
//! `crate::boot::BootConfig` to `erno_test_utils::setup_test` because Rust
//! compiles a crate's unit test harness as a separate crate from `liberno`.
//! This private helper reuses `erno_test_utils`'s per-process database logic
//! and runs each unit test inside a rolled-back transaction.

use std::sync::Arc;

use axum::Router;
use axum_test::TestServer;
use chrono::Utc;
use erno_test_utils::setup_test::test_database_url_for_process;
use sea_orm::{
    ActiveModelTrait, ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbErr, Set,
    Statement,
};
use sea_orm_migration::MigratorTrait;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;

use crate::app::App;
use crate::app_info::AppInfo;
use crate::boot::{read_config, BootConfig};
use crate::config::Config;
use crate::database::migrations::Migrator;
use crate::database::models::user;
use crate::database::setup_database_connection;
use crate::environment::Environment;
use crate::error_reporting::reporter::ErrorReporter;
use crate::job_queue::JobQueue;
use crate::jobs::job_registry::JobRegistry;
use crate::mailer::Mailer;
use crate::metrics::collector::CollectorRegistry;
use crate::metrics::setup_metrics;
use crate::password::hash_password;
use crate::rate_limiting::rate_limit_state::RateLimitConfig;
use crate::rate_limiting::RateLimitState;
use crate::router::router;
use crate::shutdown::Shutdown;
use crate::storage::FileStorage;
use crate::sync::registry::SyncRegistry;
use crate::websocket::connections::Connections;

static DB_SCHEMA_INITIALIZED: OnceCell<()> = OnceCell::const_new();

pub struct InternalTestUtils {
    pub server: TestServer,
    pub db: DatabaseConnection,
    pub mailer: Mailer,
    pub job_queue: JobQueue,
    pub websocket_connections: Connections,
    pub config: Config,
    pub environment: Environment,
}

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

async fn read_test_config() -> Config {
    let mut config = read_config::<()>(&Environment::Test);
    config.database.url = test_database_url_for_process(&config.database.url).await;
    config
}

async fn initialize_schema() {
    let config = read_test_config().await;
    let db = setup_database_connection(&config.database).await;
    if db
        .execute_unprepared(
            "DROP SCHEMA public CASCADE; CREATE SCHEMA public; GRANT ALL ON SCHEMA public TO public;",
        )
        .await
        .is_err()
    {
        drop_owned_public_objects(&db)
            .await
            .expect("reset test schema");
    }
    Migrator::up(&db, None)
        .await
        .expect("apply database migrations");
}

fn empty_router(_app: App) -> Router {
    Router::new()
}

pub fn test_boot(app_router: fn(App) -> Router) -> BootConfig {
    BootConfig::new(
        AppInfo::new("test", "0", ""),
        app_router,
        JobRegistry::new(),
        vec![],
    )
}

pub async fn setup_internal_test() -> InternalTestUtils {
    setup_internal_test_with_boot(test_boot(empty_router)).await
}

pub async fn setup_internal_test_with_boot(boot: BootConfig) -> InternalTestUtils {
    DB_SCHEMA_INITIALIZED.get_or_init(initialize_schema).await;

    let environment = Environment::Test;
    let config = read_test_config().await;

    let mut options = ConnectOptions::new(config.database.url.clone());
    options.sqlx_logging(false);
    options.max_connections(1);
    options.min_connections(1);
    let db = Database::connect(options)
        .await
        .expect("connect to test database");

    db.execute(Statement::from_string(db.get_database_backend(), "BEGIN"))
        .await
        .expect("begin test transaction");

    let mailer = Mailer::mock();
    let job_queue = JobQueue::mock();
    let websocket_connections = Connections::new();

    let app = App {
        shutdown: Shutdown::never(),
        config: config.clone(),
        environment,
        db: db.clone(),
        mailer: mailer.clone(),
        job_queue: job_queue.clone(),
        sync_registry: Arc::new(boot.sync_registry),
        rate_limit_state: RateLimitState::new(RateLimitConfig::default()),
        websocket_connections: websocket_connections.clone(),
        storage: FileStorage::mock(),
        prometheus_handle: setup_metrics(),
        metrics_collectors: Arc::new(boot.metrics_collectors),
        job_failure_handler: boot.job_failure_handler,
        user_data_deleter: boot.user_data_deleter,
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

    let server = TestServer::new(router(app, boot.app_router)).expect("create test server");

    InternalTestUtils {
        server,
        db,
        mailer,
        job_queue,
        websocket_connections,
        config,
        environment,
    }
}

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

impl InternalTestUtils {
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
}

impl Drop for InternalTestUtils {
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
