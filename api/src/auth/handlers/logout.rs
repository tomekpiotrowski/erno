use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use sea_orm::{sea_query::Expr, ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use serde::Deserialize;

use crate::{
    app::App,
    auth::current_user::CurrentUser,
    database::models::{user, user_token, user_token_type::UserTokenType},
    token::hash_token,
};

#[derive(Debug, Deserialize, Default)]
pub struct LogoutRequest {
    pub refresh_token: Option<String>,
}

/// End the current sign-in by bumping `token_version` and revoking refresh tokens.
///
/// When a refresh token is provided, every refresh token sharing its `family_id`
/// is deleted in the same transaction so a recently replaced predecessor cannot
/// outlive the logout of its successor, while other devices keep their families.
pub async fn logout<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    current_user: CurrentUser,
    body: Option<Json<LogoutRequest>>,
) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let refresh_token = body.and_then(|b| b.0.refresh_token);

    let Ok(txn) = app.db.begin().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    // Update `users` first so any concurrent `refresh` (which locks `users`
    // `FOR SHARE` first) finishes before we delete tokens or waits and sees them gone.
    if user::Entity::update_many()
        .col_expr(
            user::Column::TokenVersion,
            Expr::col(user::Column::TokenVersion).add(1),
        )
        .filter(user::Column::Id.eq(current_user.id))
        .exec(&txn)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if let Some(raw_token) = refresh_token {
        let token_hash = hash_token(&raw_token);
        let token_row = match user_token::Entity::find()
            .filter(user_token::Column::UserId.eq(current_user.id))
            .filter(user_token::Column::TokenType.eq(UserTokenType::RefreshToken))
            .filter(user_token::Column::TokenHash.eq(token_hash))
            .one(&txn)
            .await
        {
            Ok(row) => row,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };

        if let Some(row) = token_row {
            let delete_result = if let Some(family_id) = row.family_id {
                user_token::Entity::delete_many()
                    .filter(user_token::Column::UserId.eq(current_user.id))
                    .filter(user_token::Column::TokenType.eq(UserTokenType::RefreshToken))
                    .filter(user_token::Column::FamilyId.eq(family_id))
                    .exec(&txn)
                    .await
            } else {
                user_token::Entity::delete_by_id(row.id).exec(&txn).await
            };

            if delete_result.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    } else if user_token::Entity::delete_many()
        .filter(user_token::Column::UserId.eq(current_user.id))
        .filter(user_token::Column::TokenType.eq(UserTokenType::RefreshToken))
        .exec(&txn)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if txn.commit().await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    app.websocket_connections
        .disconnect_user(current_user.id)
        .await;
    StatusCode::NO_CONTENT.into_response()
}
