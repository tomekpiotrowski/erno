use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Deserialize;

use crate::{
    app::App,
    auth::handlers::issue_token_pair,
    database::models::{user, user_token, user_token_type::UserTokenType},
    token::hash_token,
};

#[derive(Debug, Deserialize)]
pub struct VerifyEmailRequest {
    pub token: String,
}

pub async fn verify_email<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Json(body): Json<VerifyEmailRequest>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let token_hash = hash_token(&body.token);
    let now = Utc::now();

    let token_row = user_token::Entity::find()
        .filter(user_token::Column::TokenHash.eq(&token_hash))
        .filter(user_token::Column::TokenType.eq(UserTokenType::EmailVerification))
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

    // Atomically claim all email-verification tokens for this user. If rows_affected == 0
    // a concurrent request already consumed them — treat as expired/invalid.
    let delete_result = user_token::Entity::delete_many()
        .filter(user_token::Column::UserId.eq(user_id))
        .filter(user_token::Column::TokenType.eq(UserTokenType::EmailVerification))
        .exec(&app.db)
        .await;

    match delete_result {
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

    let user_update = user::ActiveModel {
        id: Set(user_id),
        email_verified_at: Set(Some(now)),
        ..Default::default()
    };
    if user_update.update(&app.db).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    crate::metrics::business::record_user_verified();

    // Re-fetch the user to get the current token_version for the JWT.
    let verified_user = match user::Entity::find_by_id(user_id).one(&app.db).await {
        Ok(Some(u)) => u,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    match issue_token_pair(&app, &verified_user).await {
        Ok(pair) => (StatusCode::OK, Json(pair)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
