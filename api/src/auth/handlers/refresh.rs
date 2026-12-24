use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{TimeDelta, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    app::App,
    auth::handlers::issue_token_pair_in_family,
    database::models::{user, user_token, user_token_type::UserTokenType},
    token::hash_token,
};

#[derive(Debug, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "invalid_or_expired_token" })),
    )
        .into_response()
}

/// Exchange a refresh token for a fresh access and refresh token pair.
///
/// Clients wipe local data on a 401 from this endpoint, so a lost reply or two
/// browser tabs renewing at once must not fail a healthy sign-in.
///
/// On first use, the token row is marked `replaced_at = now` and its expiry is
/// shortened to the configured grace window rather than deleted immediately.
/// Retries within that fixed window succeed and mint a working pair in the same
/// `family_id` without extending the window. Locking `users` (`FOR SHARE`) before
/// `user_tokens` (`FOR UPDATE`) matches the lock order of logout, password reset,
/// and account deletion so revocation never races with a grace-window renewal.
pub async fn refresh<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Json(body): Json<RefreshRequest>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let token_hash = hash_token(&body.refresh_token);
    let grace = i64::try_from(app.config.auth.refresh_grace_seconds)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .unwrap_or_else(|| TimeDelta::days(365));
    let initial_now = Utc::now();

    // Fast-path reject unknown, expired, or past-grace tokens before opening a
    // transaction (which also avoids unnecessary rollbacks on bad requests).
    let candidate = match user_token::Entity::find()
        .filter(user_token::Column::TokenHash.eq(&token_hash))
        .filter(user_token::Column::TokenType.eq(UserTokenType::RefreshToken))
        .one(&app.db)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => return unauthorized_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if candidate.expires_at <= initial_now
        || candidate
            .replaced_at
            .is_some_and(|replaced_at| initial_now >= replaced_at + grace)
    {
        return unauthorized_response();
    }

    let Ok(txn) = app.db.begin().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    // Lock the user row first (`FOR SHARE`) to match the lock order of logout,
    // password reset, and account deletion (which update or delete `users` first).
    let user = match user::Entity::find_by_id(candidate.user_id)
        .lock_shared()
        .one(&txn)
        .await
    {
        Ok(Some(u)) => u,
        Ok(None) => return unauthorized_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    // Exclusively lock the token row so concurrent renewals of the same token
    // serialize and re-read any committed `replaced_at` / `family_id` update.
    let token_row = match user_token::Entity::find_by_id(candidate.id)
        .lock_exclusive()
        .one(&txn)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => return unauthorized_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let now = Utc::now();
    if token_row.expires_at <= now {
        return unauthorized_response();
    }

    let family_id = match token_row.replaced_at {
        Some(replaced_at) => {
            if now >= replaced_at + grace {
                return unauthorized_response();
            }
            match token_row.family_id {
                Some(family_id) => family_id,
                None => {
                    let family_id = Uuid::new_v4();
                    let update = user_token::ActiveModel {
                        id: Set(token_row.id),
                        family_id: Set(Some(family_id)),
                        ..Default::default()
                    };
                    if update.update(&txn).await.is_err() {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    family_id
                }
            }
        }
        None => {
            let family_id = token_row.family_id.unwrap_or_else(Uuid::new_v4);
            let grace_end = now + grace;
            let next_expires_at = token_row.expires_at.min(grace_end);
            let update = user_token::ActiveModel {
                id: Set(token_row.id),
                replaced_at: Set(Some(now)),
                family_id: Set(Some(family_id)),
                expires_at: Set(next_expires_at),
                ..Default::default()
            };
            if update.update(&txn).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            family_id
        }
    };

    let pair = match issue_token_pair_in_family(&app, &txn, &user, family_id).await {
        Ok(pair) => pair,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if txn.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (StatusCode::OK, Json(pair)).into_response()
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin};

    use axum::Router;
    use axum_test::TestServer;
    use chrono::{DateTime, TimeDelta, Utc};
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, ConnectOptions, Database, DatabaseConnection, EntityTrait,
        QueryFilter, Set,
    };
    use serde_json::{json, Value};
    use uuid::Uuid;

    use crate::{
        app::App,
        auth::jwt::generate_token,
        database::{
            migrations::Migrator,
            models::{user, user_token, user_token_type::UserTokenType},
        },
        password::hash_password,
        router::router,
        tests::setup_test::{setup_test, test_boot},
        token::hash_token,
    };

    fn test_router(_app: App) -> Router {
        Router::new()
    }

    fn no_fixtures(db: &DatabaseConnection) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = db;
        })
    }

    async fn create_verified_user(
        db: &DatabaseConnection,
        email: &str,
        password: &str,
    ) -> user::Model {
        user::ActiveModel {
            email: Set(email.to_string()),
            password_hash: Set(Some(hash_password(password).unwrap())),
            email_verified_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    async fn insert_refresh_token(
        db: &DatabaseConnection,
        user_id: Uuid,
        raw: &str,
        expires_at: DateTime<Utc>,
    ) -> user_token::Model {
        user_token::ActiveModel {
            user_id: Set(user_id),
            token_type: Set(UserTokenType::RefreshToken),
            token_hash: Set(hash_token(raw)),
            expires_at: Set(expires_at),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_refresh_returns_new_token_pair() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "refresh@example.com", "password123").await;
        insert_refresh_token(
            &t.db,
            u.id,
            "valid_refresh_token",
            Utc::now() + TimeDelta::days(30),
        )
        .await;

        let response = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "valid_refresh_token" }))
            .await;
        assert_eq!(response.status_code(), 200);
        let body: Value = response.json();
        assert!(body["access_token"].is_string());
        assert!(body["refresh_token"].is_string());
        assert_ne!(
            body["refresh_token"].as_str().unwrap(),
            "valid_refresh_token"
        );
    }

    #[tokio::test]
    async fn test_refresh_allows_retry_within_grace_window_and_returns_working_pair() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "refresh_grace@example.com", "password123").await;
        insert_refresh_token(&t.db, u.id, "rotate_me", Utc::now() + TimeDelta::days(30)).await;

        let first = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "rotate_me" }))
            .await;
        assert_eq!(first.status_code(), 200);

        // Lost reply: retrying with the just-replaced token within the grace window succeeds.
        let second = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "rotate_me" }))
            .await;
        assert_eq!(second.status_code(), 200);
        let second_body: Value = second.json();
        let replacement = second_body["refresh_token"].as_str().unwrap().to_string();
        assert_ne!(replacement, "rotate_me");

        // The returned replacement token works for subsequent renewals.
        let third = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": replacement }))
            .await;
        assert_eq!(third.status_code(), 200);
    }

    #[tokio::test]
    async fn test_refresh_concurrent_requests_with_same_token_both_succeed() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "refresh_concurrent@example.com", "password123").await;
        insert_refresh_token(
            &t.db,
            u.id,
            "concurrent_token",
            Utc::now() + TimeDelta::days(30),
        )
        .await;

        let (a, b) = tokio::join!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": "concurrent_token" })),
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": "concurrent_token" })),
        );
        assert_eq!(a.status_code(), 200);
        assert_eq!(b.status_code(), 200);

        let a_body: Value = a.json();
        let b_body: Value = b.json();
        let a_refresh = a_body["refresh_token"].as_str().unwrap().to_string();
        let b_refresh = b_body["refresh_token"].as_str().unwrap().to_string();
        assert_ne!(a_refresh, b_refresh);

        // Both minted tokens work and share the same family.
        let a_row = user_token::Entity::find()
            .filter(user_token::Column::TokenHash.eq(hash_token(&a_refresh)))
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        let b_row = user_token::Entity::find()
            .filter(user_token::Column::TokenHash.eq(hash_token(&b_refresh)))
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(a_row.family_id.is_some());
        assert_eq!(a_row.family_id, b_row.family_id);

        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": a_refresh }))
                .await
                .status_code(),
            200
        );
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": b_refresh }))
                .await
                .status_code(),
            200
        );
    }

    #[tokio::test]
    async fn test_refresh_rejects_replaced_token_after_grace_window_without_extending_deadline() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u =
            create_verified_user(&t.db, "refresh_expired_grace@example.com", "password123").await;
        let row = insert_refresh_token(
            &t.db,
            u.id,
            "grace_bounded",
            Utc::now() + TimeDelta::days(30),
        )
        .await;

        let first = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "grace_bounded" }))
            .await;
        assert_eq!(first.status_code(), 200);
        let successor = first.json::<Value>()["refresh_token"]
            .as_str()
            .unwrap()
            .to_string();

        let after_first = user_token::Entity::find_by_id(row.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        let first_replaced_at = after_first.replaced_at.expect("replaced_at must be set");
        let first_expires_at = after_first.expires_at;

        // A retry inside the grace window must not extend replaced_at or expires_at.
        let retry = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "grace_bounded" }))
            .await;
        assert_eq!(retry.status_code(), 200);

        let after_retry = user_token::Entity::find_by_id(row.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_retry.replaced_at, Some(first_replaced_at));
        assert_eq!(after_retry.expires_at, first_expires_at);

        // Move replaced_at past the 60-second grace window (even with a future expires_at).
        user_token::ActiveModel {
            id: Set(row.id),
            replaced_at: Set(Some(Utc::now() - TimeDelta::seconds(61))),
            expires_at: Set(Utc::now() + TimeDelta::minutes(5)),
            ..Default::default()
        }
        .update(&t.db)
        .await
        .unwrap();

        let past_grace = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "grace_bounded" }))
            .await;
        assert_eq!(past_grace.status_code(), 401);

        // The healthy successor keeps working.
        let successor_res = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": successor }))
            .await;
        assert_eq!(successor_res.status_code(), 200);
    }

    #[tokio::test]
    async fn test_refresh_rejects_expired_unknown_and_non_refresh_tokens() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "refresh_invalid@example.com", "password123").await;

        // Unknown / made-up token.
        let unknown = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "nonexistent" }))
            .await;
        assert_eq!(unknown.status_code(), 401);

        // Expired refresh token.
        insert_refresh_token(
            &t.db,
            u.id,
            "expired_refresh",
            Utc::now() - TimeDelta::seconds(5),
        )
        .await;
        let expired = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "expired_refresh" }))
            .await;
        assert_eq!(expired.status_code(), 401);

        // Wrong token type (password reset token submitted as refresh token).
        user_token::ActiveModel {
            user_id: Set(u.id),
            token_type: Set(UserTokenType::PasswordReset),
            token_hash: Set(hash_token("reset_not_refresh")),
            expires_at: Set(Utc::now() + TimeDelta::hours(1)),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        let wrong_type = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "reset_not_refresh" }))
            .await;
        assert_eq!(wrong_type.status_code(), 401);
    }

    #[tokio::test]
    async fn test_logout_of_successor_revokes_replaced_predecessor_but_keeps_other_device() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        create_verified_user(&t.db, "logout_family@example.com", "password123").await;

        // Device A and Device B sign in separately (two distinct token families).
        let login_a: Value = t
            .server
            .post("/api/auth/login")
            .json(&json!({ "email": "logout_family@example.com", "password": "password123" }))
            .await
            .json();
        let login_b: Value = t
            .server
            .post("/api/auth/login")
            .json(&json!({ "email": "logout_family@example.com", "password": "password123" }))
            .await
            .json();

        let a_token_1 = login_a["refresh_token"].as_str().unwrap().to_string();
        let b_token_1 = login_b["refresh_token"].as_str().unwrap().to_string();

        // Device A rotates a_token_1 -> a_token_2 (a_token_1 is now inside its grace window).
        let rotated_a: Value = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": a_token_1 }))
            .await
            .json();
        let a_access_2 = rotated_a["access_token"].as_str().unwrap().to_string();
        let a_token_2 = rotated_a["refresh_token"].as_str().unwrap().to_string();

        // Device A logs out using its successor token a_token_2.
        let logout_res = t
            .server
            .post("/api/auth/logout")
            .add_header("Authorization", format!("Bearer {a_access_2}"))
            .json(&json!({ "refresh_token": a_token_2 }))
            .await;
        assert_eq!(logout_res.status_code(), 204);

        // Both a_token_2 AND its recently replaced predecessor a_token_1 must return 401.
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": a_token_2 }))
                .await
                .status_code(),
            401
        );
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": a_token_1 }))
                .await
                .status_code(),
            401
        );

        // Device B's independent session stays valid.
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": b_token_1 }))
                .await
                .status_code(),
            200
        );
    }

    #[tokio::test]
    async fn test_logout_without_refresh_token_revokes_replaced_and_active_tokens() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "logout_all@example.com", "password123").await;
        insert_refresh_token(&t.db, u.id, "legacy_r1", Utc::now() + TimeDelta::days(30)).await;

        let rotated: Value = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "legacy_r1" }))
            .await
            .json();
        let access = rotated["access_token"].as_str().unwrap().to_string();
        let r2 = rotated["refresh_token"].as_str().unwrap().to_string();

        let logout_res = t
            .server
            .post("/api/auth/logout")
            .add_header("Authorization", format!("Bearer {access}"))
            .await;
        assert_eq!(logout_res.status_code(), 204);

        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": r2 }))
                .await
                .status_code(),
            401
        );
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": "legacy_r1" }))
                .await
                .status_code(),
            401
        );
    }

    #[tokio::test]
    async fn test_password_reset_revokes_active_and_replaced_refresh_tokens() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "reset_grace@example.com", "old_password").await;

        let login: Value = t
            .server
            .post("/api/auth/login")
            .json(&json!({ "email": "reset_grace@example.com", "password": "old_password" }))
            .await
            .json();
        let r1 = login["refresh_token"].as_str().unwrap().to_string();

        let rotated: Value = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": r1 }))
            .await
            .json();
        let r2 = rotated["refresh_token"].as_str().unwrap().to_string();

        user_token::ActiveModel {
            user_id: Set(u.id),
            token_type: Set(UserTokenType::PasswordReset),
            token_hash: Set(hash_token("reset_tok")),
            expires_at: Set(Utc::now() + TimeDelta::hours(1)),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();

        let reset = t
            .server
            .post("/api/auth/password-reset/confirm")
            .json(&json!({ "token": "reset_tok", "new_password": "new_password123" }))
            .await;
        assert_eq!(reset.status_code(), 200);

        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": r1 }))
                .await
                .status_code(),
            401
        );
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": r2 }))
                .await
                .status_code(),
            401
        );
    }

    #[tokio::test]
    async fn test_account_deletion_revokes_active_and_replaced_refresh_tokens() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "delete_grace@example.com", "my-password").await;

        let login: Value = t
            .server
            .post("/api/auth/login")
            .json(&json!({ "email": "delete_grace@example.com", "password": "my-password" }))
            .await
            .json();
        let r1 = login["refresh_token"].as_str().unwrap().to_string();

        let rotated: Value = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": r1 }))
            .await
            .json();
        let r2 = rotated["refresh_token"].as_str().unwrap().to_string();

        let access = generate_token(&t.config, u.id, u.token_version).unwrap();
        let del = t
            .server
            .delete("/api/account")
            .add_header("Authorization", format!("Bearer {access}"))
            .add_header("X-Confirm-Password", "my-password")
            .await;
        assert_eq!(del.status_code(), 204);

        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": r1 }))
                .await
                .status_code(),
            401
        );
        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": r2 }))
                .await
                .status_code(),
            401
        );
    }

    #[tokio::test]
    async fn test_refresh_assigns_shared_family_to_pre_migration_token() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let u = create_verified_user(&t.db, "legacy_family@example.com", "password123").await;
        // Pre-migration refresh token has family_id = None.
        let legacy = insert_refresh_token(
            &t.db,
            u.id,
            "pre_migration_r1",
            Utc::now() + TimeDelta::days(30),
        )
        .await;
        assert!(legacy.family_id.is_none());

        let rotated: Value = t
            .server
            .post("/api/auth/refresh")
            .json(&json!({ "refresh_token": "pre_migration_r1" }))
            .await
            .json();
        let access = rotated["access_token"].as_str().unwrap().to_string();
        let r2 = rotated["refresh_token"].as_str().unwrap().to_string();

        // Logout with r2 must also revoke pre_migration_r1 because rotation linked them.
        let logout = t
            .server
            .post("/api/auth/logout")
            .add_header("Authorization", format!("Bearer {access}"))
            .json(&json!({ "refresh_token": r2 }))
            .await;
        assert_eq!(logout.status_code(), 204);

        assert_eq!(
            t.server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": "pre_migration_r1" }))
                .await
                .status_code(),
            401
        );
    }

    #[tokio::test]
    async fn test_refresh_real_concurrent_transactions_and_logout_race() {
        // Ensure the test database schema is initialized, then open a real
        // multi-connection pool so two requests execute overlapping Postgres
        // transactions and actually exercise FOR SHARE / FOR UPDATE locking.
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
        let mut options = ConnectOptions::new(t.config.database.url.clone());
        options.sqlx_logging(false);
        options.max_connections(4);
        options.min_connections(2);
        let pool = Database::connect(options).await.unwrap();

        let mut app = t.app().clone();
        app.db = pool.clone();
        let server = TestServer::new(router(app, test_router)).unwrap();

        let email = format!("real_concurrent_{}@example.com", Uuid::new_v4());
        let u = create_verified_user(&pool, &email, "password123").await;
        let raw_token = format!("real_concurrent_tok_{}", Uuid::new_v4());
        insert_refresh_token(&pool, u.id, &raw_token, Utc::now() + TimeDelta::days(30)).await;

        let (a, b) = tokio::join!(
            server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": raw_token })),
            server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": raw_token })),
        );
        assert_eq!(a.status_code(), 200);
        assert_eq!(b.status_code(), 200);

        let a_body: Value = a.json();
        let b_body: Value = b.json();
        let a_access = a_body["access_token"].as_str().unwrap().to_string();
        let a_refresh = a_body["refresh_token"].as_str().unwrap().to_string();
        let b_refresh = b_body["refresh_token"].as_str().unwrap().to_string();
        assert_ne!(a_refresh, b_refresh);

        // Now race logout (using successor `a_refresh`) against another refresh
        // (using the replaced predecessor `raw_token`) on separate DB connections.
        let (logout_res, race_refresh) = tokio::join!(
            server
                .post("/api/auth/logout")
                .add_header("Authorization", format!("Bearer {a_access}"))
                .json(&json!({ "refresh_token": a_refresh })),
            server
                .post("/api/auth/refresh")
                .json(&json!({ "refresh_token": raw_token })),
        );
        assert_eq!(logout_res.status_code(), 204);
        assert!(
            race_refresh.status_code() == 200 || race_refresh.status_code() == 401,
            "unexpected concurrent refresh status: {}",
            race_refresh.status_code()
        );

        // Regardless of which transaction won the lock first, after logout finishes
        // NO token in the family — including any token minted by `race_refresh` —
        // may remain valid.
        for dead in [raw_token.as_str(), a_refresh.as_str(), b_refresh.as_str()] {
            assert_eq!(
                server
                    .post("/api/auth/refresh")
                    .json(&json!({ "refresh_token": dead }))
                    .await
                    .status_code(),
                401
            );
        }
        if race_refresh.status_code() == 200 {
            let raced_token = race_refresh.json::<Value>()["refresh_token"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                server
                    .post("/api/auth/refresh")
                    .json(&json!({ "refresh_token": raced_token }))
                    .await
                    .status_code(),
                401
            );
        }

        // Clean up the committed test user (cascades to user_tokens).
        user::Entity::delete_by_id(u.id).exec(&pool).await.unwrap();
    }
}
