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
