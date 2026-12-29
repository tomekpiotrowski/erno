use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;
use validator::Validate;

use crate::{
    api::validated_json::ValidatedJson,
    app::App,
    auth::handlers::issue_token_pair,
    database::models::user,
    password::{verify_dummy_password_async, verify_password_async},
};

#[derive(Debug, Deserialize, Validate)]
pub struct LoginRequest {
    #[validate(email)]
    pub email: String,
    pub password: String,
}

pub async fn login<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    ValidatedJson(body): ValidatedJson<LoginRequest>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let email = body.email.trim().to_lowercase();
    let user = user::Entity::find()
        .filter(user::Column::Email.eq(&email))
        .one(&app.db)
        .await;

    let user = match user {
        Ok(Some(u)) => u,
        Ok(None) => {
            verify_dummy_password_async(body.password).await;
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "invalid_credentials" })),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let Some(password_hash) = user.password_hash.clone() else {
        // OAuth-only account — same response and timing as wrong password.
        verify_dummy_password_async(body.password).await;
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid_credentials" })),
        )
            .into_response();
    };

    match verify_password_async(body.password, password_hash).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "invalid_credentials" })),
            )
                .into_response()
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }

    if user.email_verified_at.is_none() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "email_not_verified" })),
        )
            .into_response();
    }

    match issue_token_pair(&app, &user).await {
        Ok(pair) => (StatusCode::OK, Json(pair)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
