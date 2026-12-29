use axum::Router;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use erno::database::models::email_message;
use erno::emails::send_html_email;
use erno::{
    app::App,
    database::migrations::Migrator,
    jobs::send_verification_email_job::{SendVerificationEmailArgs, SendVerificationEmailJob},
};

fn test_router(_app: App) -> Router {
    Router::new()
}
#[tokio::test]
async fn send_html_email_inserts_sent_outbox_row() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let app = erno::app::App {
        shutdown: erno::shutdown::Shutdown::never(),
        config: t.config.clone(),
        environment: t.environment,
        db: t.db.clone(),
        mailer: t.mailer.clone(),
        job_queue: t.job_queue.clone(),
        sync_registry: std::sync::Arc::new(erno::sync::registry::SyncRegistry::new()),
        rate_limit_state: erno::rate_limiting::RateLimitState::new(t.config.rate_limiting.clone()),
        websocket_connections: erno::websocket::connections::Connections::new(),
        storage: erno::storage::FileStorage::mock(),
        prometheus_handle: erno::metrics::setup_metrics(),
        metrics_collectors: std::sync::Arc::new(
            erno::metrics::collector::CollectorRegistry::default(),
        ),
        job_failure_handler: None,
        user_data_deleter: None,
        error_reporter: erno::error_reporting::reporter::ErrorReporter::disabled(),
        skip_default_cors: false,
        websocket_request_handler: None,
        web_app: None,
    };

    send_html_email(&app, "outbox@example.com", "Hello", "<p>Hi</p>".into())
        .await
        .unwrap();

    let rows = email_message::Entity::find()
        .filter(email_message::Column::To.eq("outbox@example.com"))
        .all(&t.db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "sent");
    assert_eq!(rows[0].subject, "Hello");
    assert!(rows[0].sent_at.is_some());
    assert!(rows[0].error.is_none());
}

#[tokio::test]
async fn verification_job_records_template_and_user() {
    use sea_orm::{ActiveModelTrait, Set};

    use erno::{database::models::user, password::hash_password};

    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let u = user::ActiveModel {
        email: Set("verify-outbox@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    t.execute_job::<SendVerificationEmailJob>(SendVerificationEmailArgs {
        user_id: u.id,
        email: u.email.clone(),
        raw_token: "token".to_string(),
    })
    .await
    .unwrap();

    let row = email_message::Entity::find()
        .filter(email_message::Column::To.eq("verify-outbox@example.com"))
        .one(&t.db)
        .await
        .unwrap()
        .expect("outbox row");
    assert_eq!(row.template.as_deref(), Some("verification"));
    assert_eq!(row.user_id, Some(u.id));
    assert_eq!(row.status, "sent");
}
