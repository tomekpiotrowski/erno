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
    password::hash_password,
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

    let password_hash = match hash_password(&body.password) {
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
        .filter(user::Column::Email.eq(&body.email))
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
        email: Set(body.email.clone()),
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

    crate::admin_events::emit_ok(
        &app.db,
        crate::admin_events::USER_REGISTERED,
        Some(created_user.id),
        crate::admin_events::empty_payload(),
    )
    .await;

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

#[cfg(test)]
mod tests {
    use axum::Router;
    use serde_json::json;

    use crate::{
        app::App,
        database::migrations::Migrator,
        tests::setup_test::{setup_test, test_boot},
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
    async fn test_register_creates_user_and_enqueues_email() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

        let response = t
            .server
            .post("/api/auth/register")
            .json(&json!({ "email": "user@example.com", "password": "password123" }))
            .await;

        assert_eq!(response.status_code(), 201);
        assert_eq!(t.enqueued_jobs_of_type("send_verification_email").len(), 1);

        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let events = crate::database::models::admin_event::Entity::find()
            .filter(crate::database::models::admin_event::Column::Name.eq("user.registered"))
            .all(&t.db)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn test_register_duplicate_unverified_email_resends_verification() {
        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

        t.server
            .post("/api/auth/register")
            .json(&json!({ "email": "dup@example.com", "password": "password123" }))
            .await;

        t.clear_scheduled_jobs();

        let response = t
            .server
            .post("/api/auth/register")
            .json(&json!({ "email": "dup@example.com", "password": "password123" }))
            .await;

        assert_eq!(response.status_code(), 201);
        assert_eq!(t.enqueued_jobs_of_type("send_verification_email").len(), 1);
        assert_eq!(
            t.enqueued_jobs_of_type("send_already_registered_email")
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn test_register_duplicate_verified_email_sends_notification() {
        use chrono::Utc;
        use sea_orm::{ActiveModelTrait, Set};

        use crate::{database::models::user, password::hash_password};

        let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

        user::ActiveModel {
            email: Set("verified@example.com".to_string()),
            password_hash: Set(Some(hash_password("password123").unwrap())),
            email_verified_at: Set(Some(Utc::now().naive_utc())),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();

        let response = t
            .server
            .post("/api/auth/register")
            .json(&json!({ "email": "verified@example.com", "password": "password123" }))
            .await;

        assert_eq!(response.status_code(), 201);
        assert_eq!(
            t.enqueued_jobs_of_type("send_already_registered_email")
                .len(),
            1
        );
        assert_eq!(t.enqueued_jobs_of_type("send_verification_email").len(), 0);
    }

    mod closed_registration {
        use axum::Router;
        use axum_test::TestServer;
        use sea_orm::{EntityTrait, PaginatorTrait};
        use serde_json::{json, Value};

        use crate::app::App;
        use crate::config::Registration;
        use crate::database::migrations::Migrator;
        use crate::database::models::user::Entity as User;
        use crate::router::router;
        use crate::tests::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

        fn empty_router(_app: App) -> Router {
            Router::new()
        }

        /// A server whose configuration has registration closed, on the test's transaction.
        async fn closed() -> (TestUtils, TestServer) {
            let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
            let mut app = test.app();
            app.config.auth.registration = Registration::Closed;
            let server = TestServer::new(router(app, empty_router)).expect("test server");
            (test, server)
        }

        #[tokio::test]
        async fn register_is_refused_and_creates_nothing() {
            let (test, server) = closed().await;
            let before = User::find().count(&test.db).await.unwrap();

            let response = server
                .post("/api/auth/register")
                .json(&json!({ "email": "user@example.com", "password": "password123" }))
                .await;

            assert_eq!(response.status_code(), 403);
            assert_eq!(
                response.json::<Value>(),
                json!({ "message": "Registration is closed" })
            );
            assert_eq!(User::find().count(&test.db).await.unwrap(), before);
            assert!(test.enqueued_jobs().is_empty());
        }

        /// The refusal does not reveal whether an address already has an account.
        #[tokio::test]
        async fn register_is_refused_the_same_way_for_an_existing_account() {
            let (test, server) = closed().await;
            verified_user(&test.db, "member@example.com", "password123").await;

            let response = server
                .post("/api/auth/register")
                .json(&json!({ "email": "member@example.com", "password": "password123" }))
                .await;

            assert_eq!(response.status_code(), 403);
            assert!(test.enqueued_jobs().is_empty());
        }

        #[tokio::test]
        async fn existing_accounts_still_sign_in() {
            let (test, server) = closed().await;
            verified_user(&test.db, "member@example.com", "password123").await;

            let response = server
                .post("/api/auth/login")
                .json(&json!({ "email": "member@example.com", "password": "password123" }))
                .await;

            assert_eq!(response.status_code(), 200);
        }
    }
}
