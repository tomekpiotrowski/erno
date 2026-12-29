use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;

use crate::{
    app::App,
    database::models::user,
    jobs::send_verification_email_job::{SendVerificationEmailArgs, SendVerificationEmailJob},
    token::generate_secure_token,
};

#[derive(Debug, Deserialize)]
pub struct ResendVerificationRequest {
    pub email: String,
}

pub async fn resend_verification<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Json(body): Json<ResendVerificationRequest>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let ok = (
        StatusCode::OK,
        Json(serde_json::json!({
            "message": "If that address is registered and unverified, a new email is on its way"
        })),
    )
        .into_response();

    let email = body.email.trim().to_lowercase();
    let user = user::Entity::find()
        .filter(user::Column::Email.eq(&email))
        .one(&app.db)
        .await;

    let user = match user {
        Ok(Some(u)) if u.email_verified_at.is_none() => u,
        _ => return ok,
    };

    let raw_token = generate_secure_token(64);
    let args = SendVerificationEmailArgs {
        user_id: user.id,
        email: user.email,
        raw_token,
    };
    let _ = app
        .run_job::<SendVerificationEmailJob<ExtraConfig>>(args)
        .await;

    ok
}
