use axum::Router;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use serde_json::json;

use erno::{app::App, database::migrations::Migrator};

fn test_router(_app: App) -> Router {
    Router::new()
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

    use erno::{database::models::user, password::hash_password};

    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;

    user::ActiveModel {
        email: Set("verified@example.com".to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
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

    use erno::app::App;
    use erno::config::Registration;
    use erno::database::migrations::Migrator;
    use erno::database::models::user::Entity as User;
    use erno::router::router;
    use erno_test_utils::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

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
