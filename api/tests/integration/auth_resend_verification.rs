use axum::Router;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;

use erno::{
    app::App,
    database::{migrations::Migrator, models::user},
    password::hash_password,
};

fn test_router(_app: App) -> Router {
    Router::new()
}
#[tokio::test]
async fn test_resend_always_returns_200() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let response = t
        .server
        .post("/api/auth/email/resend-verification")
        .json(&json!({ "email": "nobody@example.com" }))
        .await;
    assert_eq!(response.status_code(), 200);
}

#[tokio::test]
async fn test_resend_for_unverified_user_enqueues_job() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    user::ActiveModel {
        email: Set("resend_unverified@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/email/resend-verification")
        .json(&json!({ "email": "resend_unverified@example.com" }))
        .await;
    assert_eq!(response.status_code(), 200);
    assert_eq!(t.enqueued_jobs_of_type("send_verification_email").len(), 1);
}
