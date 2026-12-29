use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use sea_orm::TransactionTrait;

use crate::{account::purge_user_account, app::App, auth::current_user::CurrentUser, password};

/// Header carrying the user's current password for confirmation. A header
/// (not a JSON body) because some proxies/CDNs strip bodies on DELETE.
pub const CONFIRM_PASSWORD_HEADER: &str = "x-confirm-password";

/// `DELETE /api/account` — permanently delete the authenticated user and all of
/// their data.
///
/// Requires the current password in the `X-Confirm-Password` header.
/// Framework-owned data (the user row plus cascading `user_tokens` and
/// subscription rows) is deleted synchronously; Stripe subscriptions, the
/// Stripe customer, and uploaded files are cleaned up by retryable background
/// jobs. Any registered [`UserDataDeleter`](crate::account::UserDataDeleter)
/// runs in the same transaction.
pub async fn delete_account<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    current_user: CurrentUser,
    headers: HeaderMap,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    // Password accounts must re-confirm with the current password. OAuth-only
    // accounts (null password_hash) may delete with a valid access token alone.
    if let Some(password_hash) = current_user.user.password_hash.as_deref() {
        let Some(password) = headers
            .get(CONFIRM_PASSWORD_HEADER)
            .and_then(|v| v.to_str().ok())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Missing {CONFIRM_PASSWORD_HEADER} header")
                })),
            )
                .into_response();
        };

        match password::verify_password_async(password.to_string(), password_hash.to_string()).await
        {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "Incorrect password" })),
                )
                    .into_response()
            }
            Err(e) => {
                tracing::error!("Account deletion: password verification failed: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    let user_id = current_user.user.id;

    let txn = match app.db.begin().await {
        Ok(txn) => txn,
        Err(e) => {
            tracing::error!("Account deletion: failed to begin transaction: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if let Err(e) = purge_user_account(
        &txn,
        &app.job_queue,
        app.user_data_deleter.as_ref(),
        user_id,
    )
    .await
    {
        tracing::error!("Account deletion: purge failed for user {user_id}: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if let Err(e) = txn.commit().await {
        tracing::error!("Account deletion: commit failed for user {user_id}: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    // Close any live WebSocket connections so the deleted user's sockets don't
    // linger receiving sync pushes.
    app.websocket_connections.disconnect_user(user_id).await;

    StatusCode::NO_CONTENT.into_response()
}
