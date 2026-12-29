use std::sync::Arc;

use axum::Router;
use axum_test::TestServer;
use chrono::Utc;
use erno::app::App;
use erno::config::EmailConfig;
use erno::database::migrations::Migrator;
use erno::database::models::{job, job_execution, job_result::JobResult, job_status::JobStatus};
use erno::environment::Environment;
use erno::error_reporting::reporter::ErrorReporter;
use erno::mailer::MockEmailRecord;
use erno::metrics::collector::CollectorRegistry;
use erno::metrics::setup_metrics;
use erno::rate_limiting::RateLimitState;
use erno::router::router;
use erno::shutdown::Shutdown;
use erno::storage::FileStorage;
use erno::sync::registry::SyncRegistry;
use erno::websocket::connections::Connections;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::{json, Value};
use uuid::Uuid;

fn empty_router(_app: App) -> Router {
    Router::new()
}

#[tokio::test]
async fn test_environment_serves_the_mock_inbox() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    assert_eq!(t.server.get("/dev/emails").await.status_code(), 200);
}

#[tokio::test]
async fn preview_serves_the_email_body_verbatim() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let id = Uuid::new_v4();
    t.mailer.store_record(MockEmailRecord {
        id,
        to: "user@example.com".to_string(),
        from: "app@example.com".to_string(),
        subject: "Verify <your> email".to_string(),
        body_html: Some(
            "<html><head><style>b{color:red}</style></head><body><b>Hi</b></body></html>"
                .to_string(),
        ),
        body_text: None,
        created_at: Utc::now(),
    });

    let preview = t.server.get(&format!("/dev/emails/{id}/preview")).await;
    preview.assert_status_ok();
    let page = preview.text();
    // The subject is escaped in the chrome, and the body loads in an iframe
    // so the email's own <style> survives instead of being sanitised away.
    assert!(page.contains("Verify &lt;your&gt; email"));
    assert!(page.contains(r#"<iframe src="body""#));

    let body = t.server.get(&format!("/dev/emails/{id}/body")).await;
    body.assert_status_ok();
    assert!(body.text().contains("<style>b{color:red}</style>"));

    let missing = t
        .server
        .get(&format!("/dev/emails/{}/preview", Uuid::new_v4()))
        .await;
    assert_eq!(missing.status_code(), 404);
}

#[tokio::test]
async fn preview_wraps_text_only_bodies() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let id = Uuid::new_v4();
    t.mailer.store_record(MockEmailRecord {
        id,
        to: "user@example.com".to_string(),
        from: "app@example.com".to_string(),
        subject: "Plain".to_string(),
        body_html: None,
        body_text: Some("line one\nline two".to_string()),
        created_at: Utc::now(),
    });

    let body = t.server.get(&format!("/dev/emails/{id}/body")).await;
    body.assert_status_ok();
    assert!(body.text().contains("<pre"));
    assert!(body.text().contains("line two"));
}

#[tokio::test]
async fn production_does_not_serve_the_mock_inbox() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let app = App {
        shutdown: Shutdown::never(),
        config: t.config.clone(),
        environment: Environment::Production,
        db: t.db.clone(),
        mailer: t.mailer.clone(),
        job_queue: t.job_queue.clone(),
        sync_registry: Arc::new(SyncRegistry::new()),
        rate_limit_state: RateLimitState::new(t.config.rate_limiting.clone()),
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
    };
    let server = TestServer::new(router(app, empty_router)).expect("test server");
    assert_eq!(server.get("/dev/emails").await.status_code(), 404);
    assert_eq!(server.get("/dev/jobs").await.status_code(), 404);
    assert_eq!(server.get("/dev/migrations").await.status_code(), 404);
}

#[tokio::test]
async fn development_serves_jobs_and_migrations_without_mock_mail() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let mut config = t.config.clone();
    config.email = EmailConfig::Smtp {
        host: "localhost".into(),
        port: 25,
        sender: "app@example.com".parse().unwrap(),
        username: None,
        password: None,
        use_tls: false,
    };
    let app = App {
        shutdown: Shutdown::never(),
        config,
        environment: Environment::Development,
        db: t.db.clone(),
        mailer: t.mailer.clone(),
        job_queue: t.job_queue.clone(),
        sync_registry: Arc::new(SyncRegistry::new()),
        rate_limit_state: RateLimitState::new(t.config.rate_limiting.clone()),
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
    };
    let server = TestServer::new(router(app, empty_router)).expect("test server");
    assert_eq!(server.get("/dev/jobs").await.status_code(), 200);
    assert_eq!(server.get("/dev/migrations").await.status_code(), 200);
    assert_eq!(server.get("/dev/emails").await.status_code(), 404);
    let status = server.get("/dev/migrations").await;
    let body: Value = status.json();
    assert!(body.get("applied").is_some(), "{body}");
    assert!(body.get("pending").is_some(), "{body}");
}

#[tokio::test]
async fn jobs_list_includes_executions() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let now = Utc::now();
    let inserted = job::ActiveModel {
        r#type: Set("charge_pending_orders".to_string()),
        arguments: Set(json!({ "order_id": 1 })),
        status: Set(JobStatus::Failed),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    job_execution::ActiveModel {
        job_id: Set(inserted.id),
        result: Set(JobResult::Failed),
        started_at: Set(now),
        finished_at: Set(now),
        execution_time_ms: Set(240),
        failure_reason: Set(Some("PoolTimedOut".into())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let res = t.server.get("/dev/jobs").await;
    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body[0]["type"], "charge_pending_orders");
    assert_eq!(body[0]["status"], "failed");
    assert_eq!(body[0]["executions"][0]["result"], "failed");
    assert_eq!(body[0]["executions"][0]["execution_time_ms"], 240);
    assert_eq!(body[0]["executions"][0]["failure_reason"], "PoolTimedOut");
}

#[tokio::test]
async fn retry_job_requeues_as_pending() {
    let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
    let inserted = job::ActiveModel {
        r#type: Set("charge_pending_orders".to_string()),
        arguments: Set(json!({})),
        status: Set(JobStatus::Failed),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let res = t
        .server
        .post(&format!("/dev/jobs/{}/retry", inserted.id))
        .await;
    assert_eq!(res.status_code(), 204);

    let reloaded = job::Entity::find_by_id(inserted.id)
        .one(&t.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.status, JobStatus::Pending);
    assert!(reloaded.next_execution_at.is_none());

    let missing = t
        .server
        .post(&format!("/dev/jobs/{}/retry", Uuid::new_v4()))
        .await;
    assert_eq!(missing.status_code(), 404);
}
