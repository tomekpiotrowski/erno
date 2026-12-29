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
async fn test_verify_email_with_valid_token_returns_jwt() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    let u = user::ActiveModel {
        email: Set("verify_valid@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    user_token::ActiveModel {
        user_id: Set(u.id),
        token_type: Set(UserTokenType::EmailVerification),
        token_hash: Set(hash_token("valid_token_for_verify")),
        expires_at: Set(Utc::now() + TimeDelta::hours(24)),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/email/verify")
        .json(&json!({ "token": "valid_token_for_verify" }))
        .await;
    assert_eq!(response.status_code(), 200);
    let body: serde_json::Value = response.json();
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
}

#[tokio::test]
async fn test_verify_email_with_invalid_token_returns_422() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let response = t
        .server
        .post("/api/auth/email/verify")
        .json(&json!({ "token": "bad_token" }))
        .await;
    assert_eq!(response.status_code(), 422);
}
