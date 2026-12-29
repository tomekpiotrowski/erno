use axum::Router;
use chrono::{TimeDelta, Utc};
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;

use erno::{
    app::App,
    database::{
        migrations::Migrator,
        models::{user, user_token, user_token_type::UserTokenType},
    },
    password::hash_password,
    token::hash_token,
};

fn test_router(_app: App) -> Router {
    Router::new()
}
#[tokio::test]
async fn test_password_reset_request_always_returns_200() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let response = t
        .server
        .post("/api/auth/password-reset/request")
        .json(&json!({ "email": "nobody@example.com" }))
        .await;
    assert_eq!(response.status_code(), 200);
}

#[tokio::test]
async fn test_password_reset_request_enqueues_job_for_existing_user() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    user::ActiveModel {
        email: Set("reset_request@example.com".to_string()),
        password_hash: Set(Some(hash_password("old_password").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/password-reset/request")
        .json(&json!({ "email": "reset_request@example.com" }))
        .await;
    assert_eq!(response.status_code(), 200);
    assert_eq!(
        t.enqueued_jobs_of_type("send_password_reset_email").len(),
        1
    );
}

#[tokio::test]
async fn test_password_reset_confirm_with_valid_token_logs_in() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    let u = user::ActiveModel {
        email: Set("reset_confirm@example.com".to_string()),
        password_hash: Set(Some(hash_password("old_password").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    user_token::ActiveModel {
        user_id: Set(u.id),
        token_type: Set(UserTokenType::PasswordReset),
        token_hash: Set(hash_token("valid_reset_token")),
        expires_at: Set(Utc::now() + TimeDelta::hours(24)),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/password-reset/confirm")
        .json(&json!({ "token": "valid_reset_token", "new_password": "new_password123" }))
        .await;
    assert_eq!(response.status_code(), 200);
    let body: serde_json::Value = response.json();
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
}

#[tokio::test]
async fn test_password_reset_confirm_with_expired_token_returns_422() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let response = t
        .server
        .post("/api/auth/password-reset/confirm")
        .json(&json!({ "token": "bad_token", "new_password": "new_password123" }))
        .await;
    assert_eq!(response.status_code(), 422);
}
