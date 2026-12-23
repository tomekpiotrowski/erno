use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use serde::Deserialize;
use validator::Validate;

use crate::{
    api::validated_json::ValidatedJson,
    app::App,
    auth::handlers::issue_token_pair_with_conn,
    database::models::{user, user_token, user_token_type::UserTokenType},
    jobs::send_password_reset_email_job::{SendPasswordResetEmailArgs, SendPasswordResetEmailJob},
    password::hash_password_async,
    token::{generate_secure_token, hash_token},
};

#[derive(Debug, Deserialize)]
pub struct PasswordResetRequestBody {
    pub email: String,
}

pub async fn password_reset_request<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Json(body): Json<PasswordResetRequestBody>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let ok = (
        StatusCode::OK,
        Json(serde_json::json!({
            "message": "If that address is registered, a reset link is on its way"
        })),
    )
        .into_response();

    let email = body.email.trim().to_lowercase();
    let user = user::Entity::find()
        .filter(user::Column::Email.eq(&email))
        .one(&app.db)
        .await;

    let user = match user {
        Ok(Some(u)) => u,
        _ => return ok,
    };

    let raw_token = generate_secure_token(64);
    let args = SendPasswordResetEmailArgs {
        user_id: user.id,
        email: user.email,
        raw_token,
    };
    let _ = app
        .run_job::<SendPasswordResetEmailJob<ExtraConfig>>(args)
        .await;

    ok
}

#[derive(Debug, Deserialize, Validate)]
pub struct PasswordResetConfirmBody {
    pub token: String,
    #[validate(length(min = 8))]
    pub new_password: String,
}

pub async fn password_reset_confirm<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    ValidatedJson(body): ValidatedJson<PasswordResetConfirmBody>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let token_hash = hash_token(&body.token);
    let now = Utc::now().naive_utc();

    let token_row = user_token::Entity::find()
        .filter(user_token::Column::TokenHash.eq(&token_hash))
        .filter(user_token::Column::TokenType.eq(UserTokenType::PasswordReset))
        .filter(user_token::Column::ExpiresAt.gt(now))
        .one(&app.db)
        .await;

    let token_row = match token_row {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "error": "invalid_or_expired_token" })),
            )
                .into_response()
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let user_id = token_row.user_id;

    // Hash the new password BEFORE starting the transaction or consuming the
    // reset token so Argon2 CPU work never holds a DB transaction open and a
    // hashing failure leaves the reset link intact.
    let new_hash = match hash_password_async(body.new_password).await {
        Ok(h) => h,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let Ok(txn) = app.db.begin().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    // Atomically consume this specific reset token inside the transaction. If
    // a concurrent request already consumed it, rollback and return 422.
    match user_token::Entity::delete_by_id(token_row.id)
        .exec(&txn)
        .await
    {
        Ok(r) if r.rows_affected == 0 => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "error": "invalid_or_expired_token" })),
            )
                .into_response()
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Ok(_) => {}
    }

    // Remove any other outstanding password-reset tokens for this user.
    if user_token::Entity::delete_many()
        .filter(user_token::Column::UserId.eq(user_id))
        .filter(user_token::Column::TokenType.eq(UserTokenType::PasswordReset))
        .exec(&txn)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let existing_user = match user::Entity::find_by_id(user_id).one(&txn).await {
        Ok(Some(u)) => u,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let mut user_update = user::ActiveModel {
        id: Set(user_id),
        password_hash: Set(Some(new_hash)),
        ..Default::default()
    };
    if existing_user.email_verified_at.is_none() {
        user_update.email_verified_at = Set(Some(now));
    }
    if user_update.update(&txn).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Revoke all existing refresh tokens so stolen sessions cannot mint new JWTs.
    if user_token::Entity::delete_many()
        .filter(user_token::Column::UserId.eq(user_id))
        .filter(user_token::Column::TokenType.eq(UserTokenType::RefreshToken))
        .exec(&txn)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Invalidate all outstanding access JWTs by bumping the token version.
    if user::Entity::update_many()
        .col_expr(
            user::Column::TokenVersion,
            Expr::col(user::Column::TokenVersion).add(1),
        )
        .filter(user::Column::Id.eq(user_id))
        .exec(&txn)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Re-fetch the user inside the transaction to read the bumped token_version.
    let updated_user = match user::Entity::find_by_id(user_id).one(&txn).await {
        Ok(Some(u)) => u,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let pair = match issue_token_pair_with_conn(&app, &txn, &updated_user).await {
        Ok(pair) => pair,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if txn.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Close active WebSockets only once the password reset has durably committed.
    app.websocket_connections.disconnect_user(user_id).await;

    (StatusCode::OK, Json(pair)).into_response()
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, Set};
    use serde_json::json;

    use crate::{
        app::App,
        database::{
            migrations::Migrator,
            models::{user, user_token, user_token_type::UserTokenType},
        },
        password::hash_password,
        tests::setup_test::{setup_test, test_boot},
        token::hash_token,
    };

    fn test_router(_app: App) -> Router {
        Router::new()
    }
    fn no_fixtures(
        db: &sea_orm::DatabaseConnection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = db;
        })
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
            email_verified_at: Set(Some(Utc::now().naive_utc())),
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
            email_verified_at: Set(Some(Utc::now().naive_utc())),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();

        user_token::ActiveModel {
            user_id: Set(u.id),
            token_type: Set(UserTokenType::PasswordReset),
            token_hash: Set(hash_token("valid_reset_token")),
            expires_at: Set((Utc::now() + chrono::Duration::hours(24)).naive_utc()),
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
}
