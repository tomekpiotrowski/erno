use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::{Deserialize, Serialize};
use validator::Validate;

use crate::{
    api::validated_json::ValidatedJson,
    app::App,
    config::Registration,
    database::models::user,
    jobs::{
        send_already_registered_email_job::{
            SendAlreadyRegisteredEmailArgs, SendAlreadyRegisteredEmailJob,
        },
        send_verification_email_job::{SendVerificationEmailArgs, SendVerificationEmailJob},
    },
    password::hash_password_async,
    token::generate_secure_token,
};

#[derive(Debug, Deserialize, Validate)]
pub struct RegisterRequest {
    #[validate(email)]
    pub email: String,
    #[validate(length(min = 8))]
    pub password: String,
}

#[derive(Serialize)]
struct RegisterResponse {
    message: &'static str,
}

pub async fn register<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    ValidatedJson(body): ValidatedJson<RegisterRequest>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    if app.config.auth.registration == Registration::Closed {
        return (
            StatusCode::FORBIDDEN,
            Json(RegisterResponse {
                message: "Registration is closed",
            }),
        )
            .into_response();
    }

    let email = body.email.trim().to_lowercase();
    let password_hash = match hash_password_async(body.password).await {
        Ok(h) => h,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    // Check for existing account before insert: a unique violation aborts the PostgreSQL
    // transaction, making any follow-up SELECT impossible on the same connection.
    let already_registered_response = (
        StatusCode::CREATED,
        Json(RegisterResponse {
            message: "Check your email to verify your account",
        }),
    );
    if let Ok(Some(existing)) = user::Entity::find()
        .filter(user::Column::Email.eq(&email))
        .one(&app.db)
        .await
    {
        if existing.email_verified_at.is_none() {
            let raw_token = generate_secure_token(64);
            let args = SendVerificationEmailArgs {
                user_id: existing.id,
                email: existing.email,
                raw_token,
            };
            let _ = app
                .run_job::<SendVerificationEmailJob<ExtraConfig>>(args)
                .await;
        } else {
            let args = SendAlreadyRegisteredEmailArgs {
                email: existing.email,
            };
            let _ = app
                .run_job::<SendAlreadyRegisteredEmailJob<ExtraConfig>>(args)
                .await;
        }
        return already_registered_response.into_response();
    }

    let new_user = user::ActiveModel {
        email: Set(email),
        password_hash: Set(Some(password_hash)),
        ..Default::default()
    };

    let created_user = match new_user.insert(&app.db).await {
        Ok(u) => u,
        Err(e) => {
            if crate::api::unique_constraint::is_unique_violation(&e) {
                // Concurrent registration race: another request inserted between our
                // check and our insert. Return success without email — acceptable edge case.
                return already_registered_response.into_response();
            }
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    crate::metrics::business::record_user_registered();

    let raw_token = generate_secure_token(64);
    let args = SendVerificationEmailArgs {
        user_id: created_user.id,
        email: created_user.email.clone(),
        raw_token,
    };

    if app
        .run_job::<SendVerificationEmailJob<ExtraConfig>>(args)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    (
        StatusCode::CREATED,
        Json(RegisterResponse {
            message: "Check your email to verify your account",
        }),
    )
        .into_response()
}
