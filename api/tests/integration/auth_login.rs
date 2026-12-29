use axum::Router;
use chrono::Utc;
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
async fn test_login_with_valid_credentials_returns_token() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    user::ActiveModel {
        email: Set("verified@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/login")
        .json(&json!({ "email": "verified@example.com", "password": "password123" }))
        .await;
    assert_eq!(response.status_code(), 200);
    let body: serde_json::Value = response.json();
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
}

#[tokio::test]
async fn test_login_with_wrong_password_returns_401() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    user::ActiveModel {
        email: Set("verified2@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let response = t
        .server
        .post("/api/auth/login")
        .json(&json!({ "email": "verified2@example.com", "password": "wrong" }))
        .await;
    assert_eq!(response.status_code(), 401);
}

#[tokio::test]
async fn test_login_unverified_user_returns_403() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    t.server
        .post("/api/auth/register")
        .json(&json!({ "email": "unverified@example.com", "password": "password123" }))
        .await;

    let response = t
        .server
        .post("/api/auth/login")
        .json(&json!({ "email": "unverified@example.com", "password": "password123" }))
        .await;
    assert_eq!(response.status_code(), 403);
}
