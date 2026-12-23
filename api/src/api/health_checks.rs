use axum::{extract::State, http::StatusCode, response::IntoResponse};
use axum_macros::debug_handler;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

#[debug_handler]
pub async fn ok() -> &'static str {
    "OK"
}

/// Readiness probe that verifies PostgreSQL is reachable.
pub async fn readiness(State(db): State<DatabaseConnection>) -> impl IntoResponse {
    let stmt = Statement::from_string(db.get_database_backend(), "SELECT 1");
    match db.query_one(stmt).await {
        Ok(_) => (StatusCode::OK, "OK"),
        Err(e) => {
            tracing::warn!("Readiness check failed: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, "Database unavailable")
        }
    }
}
