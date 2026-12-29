use axum::Router;
use serde_json::json;

use erno::app::App;
use erno::commands::users::{create_user, CreateUserError};
use erno::database::migrations::Migrator;
use erno_test_utils::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

fn empty_router(_app: App) -> Router {
    Router::new()
}

async fn test() -> TestUtils {
    setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await
}

async fn sign_in(test: &TestUtils, email: &str, password: &str) -> u16 {
    test.server
        .post("/api/auth/login")
        .json(&json!({ "email": email, "password": password }))
        .await
        .status_code()
        .as_u16()
}

#[tokio::test]
async fn the_created_account_signs_in_with_the_given_password() {
    let test = test().await;

    let created = create_user(&test.db, "member@example.com", Some("password123".into()))
        .await
        .unwrap();

    assert_eq!(created.user.email, "member@example.com");
    assert!(created.user.email_verified_at.is_some());
    assert!(created.generated_password.is_none());
    assert_eq!(
        sign_in(&test, "member@example.com", "password123").await,
        200
    );
    assert!(test.enqueued_jobs().is_empty());
}

#[tokio::test]
async fn without_a_password_one_is_generated_and_works() {
    let test = test().await;

    let created = create_user(&test.db, "member@example.com", None)
        .await
        .unwrap();

    let password = created.generated_password.expect("a generated password");
    assert_eq!(password.len(), 24);
    assert_eq!(sign_in(&test, "member@example.com", &password).await, 200);
}

#[tokio::test]
async fn surrounding_spaces_in_the_address_are_dropped() {
    let test = test().await;

    let created = create_user(&test.db, "  member@example.com ", None)
        .await
        .unwrap();

    assert_eq!(created.user.email, "member@example.com");
}

#[tokio::test]
async fn refuses_something_that_is_not_an_address() {
    let test = test().await;

    let refused = create_user(&test.db, "not-an-address", None).await;

    assert!(
        matches!(refused, Err(CreateUserError::InvalidEmail(address)) if address == "not-an-address")
    );
}

#[tokio::test]
async fn refuses_a_short_password() {
    let test = test().await;

    let refused = create_user(&test.db, "member@example.com", Some("1234567".into())).await;

    assert!(matches!(refused, Err(CreateUserError::PasswordTooShort)));
}

#[tokio::test]
async fn accepts_a_password_of_exactly_the_minimum_length() {
    let test = test().await;

    let created = create_user(&test.db, "member@example.com", Some("12345678".into())).await;

    assert!(created.is_ok());
}

#[tokio::test]
async fn refuses_an_address_that_already_has_an_account() {
    let test = test().await;
    verified_user(&test.db, "member@example.com", "password123").await;

    let refused = create_user(
        &test.db,
        "member@example.com",
        Some("another-password".into()),
    )
    .await;

    assert!(
        matches!(refused, Err(CreateUserError::AlreadyExists(address)) if address == "member@example.com")
    );
    // The existing password is untouched.
    assert_eq!(
        sign_in(&test, "member@example.com", "password123").await,
        200
    );
}
