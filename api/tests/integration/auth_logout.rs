use axum::Router;
use chrono::{TimeDelta, Utc};
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;

use erno::{
    app::App,
    auth::jwt::generate_token,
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
async fn test_logout_invalidates_token() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    let u = user::ActiveModel {
        email: Set("logout@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let token = generate_token(&t.config, u.id, u.token_version).unwrap();

    let response = t
        .server
        .post("/api/auth/logout")
        .add_header("Authorization", format!("Bearer {token}"))
        .await;
    assert_eq!(response.status_code(), 204);

    let response = t
        .server
        .post("/api/auth/logout")
        .add_header("Authorization", format!("Bearer {token}"))
        .await;
    assert_eq!(response.status_code(), 401);
}

#[tokio::test]
async fn test_logout_deletes_refresh_token() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    let u = user::ActiveModel {
        email: Set("logout_refresh@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    user_token::ActiveModel {
        user_id: Set(u.id),
        token_type: Set(UserTokenType::RefreshToken),
        token_hash: Set(hash_token("my_refresh_token")),
        expires_at: Set(Utc::now() + TimeDelta::days(30)),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let token = generate_token(&t.config, u.id, u.token_version).unwrap();
    let response = t
        .server
        .post("/api/auth/logout")
        .add_header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "refresh_token": "my_refresh_token" }))
        .await;
    assert_eq!(response.status_code(), 204);

    // Refresh token should now be gone
    let response = t
        .server
        .post("/api/auth/refresh")
        .json(&json!({ "refresh_token": "my_refresh_token" }))
        .await;
    assert_eq!(response.status_code(), 401);
}

#[tokio::test]
async fn test_logout_requires_auth() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let response = t.server.post("/api/auth/logout").await;
    assert_eq!(response.status_code(), 401);
}

#[tokio::test]
async fn test_password_reset_invalidates_previous_token() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    let u = user::ActiveModel {
        email: Set("reset_invalidates@example.com".to_string()),
        password_hash: Set(Some(hash_password("old_password").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let old_token = generate_token(&t.config, u.id, u.token_version).unwrap();

    let login_response = t
        .server
        .post("/api/auth/login")
        .json(&json!({ "email": "reset_invalidates@example.com", "password": "old_password" }))
        .await;
    assert_eq!(login_response.status_code(), 200);

    use erno::{
        database::models::{user_token, user_token_type::UserTokenType},
        token::hash_token,
    };
    user_token::ActiveModel {
        user_id: Set(u.id),
        token_type: Set(UserTokenType::PasswordReset),
        token_hash: Set(hash_token("reset_token_abc")),
        expires_at: Set(Utc::now() + TimeDelta::hours(1)),
        ..Default::default()
    }
    .insert(&t.db)
    .await
    .unwrap();

    let reset_response = t
        .server
        .post("/api/auth/password-reset/confirm")
        .json(&json!({ "token": "reset_token_abc", "new_password": "new_password123" }))
        .await;
    assert_eq!(reset_response.status_code(), 200);

    let response = t
        .server
        .post("/api/auth/logout")
        .add_header("Authorization", format!("Bearer {old_token}"))
        .await;
    assert_eq!(response.status_code(), 401);
}
