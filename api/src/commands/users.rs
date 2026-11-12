use std::process;

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, Set,
};
use serde_json::json;
use thiserror::Error;
use validator::ValidateEmail;

use crate::{
    admin_events::{emit_ok, USER_REGISTERED, USER_VERIFIED},
    cli::UsersAction,
    config::Config,
    database::{models::user, setup_database_connection},
    password::hash_password,
    token::generate_secure_token,
};

const MINIMUM_PASSWORD_LENGTH: usize = 8;
const GENERATED_PASSWORD_LENGTH: usize = 24;

/// Why [`create_user`] made no account.
#[derive(Debug, Error)]
pub enum CreateUserError {
    #[error("'{0}' is not an e-mail address")]
    InvalidEmail(String),
    #[error("The password must have at least {MINIMUM_PASSWORD_LENGTH} characters")]
    PasswordTooShort,
    #[error("An account for '{0}' already exists")]
    AlreadyExists(String),
    #[error("The password could not be hashed")]
    Hash,
    #[error("Database error: {0}")]
    Database(#[from] DbErr),
}

/// An account made by [`create_user`].
#[derive(Debug)]
pub struct CreatedUser {
    pub user: user::Model,
    /// The password that was generated because none was given. Shown once; it
    /// is stored only as a hash.
    pub generated_password: Option<String>,
}

/// Create an account that can sign in straight away.
///
/// With registration closed nobody can sign up, so the operator makes the
/// accounts. This is also the way to make the first account of a deployment.
///
/// The e-mail address counts as verified: the operator vouches for it and no
/// verification message is sent. Without a password one is generated.
pub async fn create_user(
    db: &DatabaseConnection,
    email: &str,
    password: Option<String>,
) -> Result<CreatedUser, CreateUserError> {
    let email = email.trim();
    if !email.validate_email() {
        return Err(CreateUserError::InvalidEmail(email.to_string()));
    }

    let generated_password = match &password {
        Some(_) => None,
        None => Some(generate_secure_token(GENERATED_PASSWORD_LENGTH)),
    };
    let password = password
        .or_else(|| generated_password.clone())
        .unwrap_or_default();
    if password.chars().count() < MINIMUM_PASSWORD_LENGTH {
        return Err(CreateUserError::PasswordTooShort);
    }
    let password_hash = hash_password(&password).map_err(|_| CreateUserError::Hash)?;

    // Checked before the insert: a unique violation would abort the transaction.
    let existing = user::Entity::find()
        .filter(user::Column::Email.eq(email))
        .one(db)
        .await?;
    if existing.is_some() {
        return Err(CreateUserError::AlreadyExists(email.to_string()));
    }

    let user = user::ActiveModel {
        email: Set(email.to_string()),
        password_hash: Set(Some(password_hash)),
        email_verified_at: Set(Some(Utc::now().naive_utc())),
        ..Default::default()
    }
    .insert(db)
    .await?;
    // Like the register endpoint: the account stands even if recording the
    // event fails; that failure is logged.
    let by_operator = json!({ "by": "operator" });
    emit_ok(db, USER_REGISTERED, Some(user.id), by_operator.clone()).await;
    emit_ok(db, USER_VERIFIED, Some(user.id), by_operator).await;

    Ok(CreatedUser {
        user,
        generated_password,
    })
}

pub async fn handle_users_command<ExtraConfig>(config: &Config<ExtraConfig>, action: UsersAction)
where
    ExtraConfig: Clone,
{
    let db = setup_database_connection(&config.database).await;

    match action {
        UsersAction::Create { email, password } => match create_user(&db, &email, password).await {
            Ok(created) => {
                println!("✅ Created account {}", created.user.email);
                if let Some(password) = created.generated_password {
                    println!("   Password (shown only now): {password}");
                }
            }
            Err(e) => {
                eprintln!("❌ {e}");
                process::exit(1);
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serde_json::json;

    use super::{create_user, CreateUserError};
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::database::models::admin_event;
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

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
    async fn records_the_account_as_registered_and_verified_by_the_operator() {
        let test = test().await;

        let created = create_user(&test.db, "member@example.com", None)
            .await
            .unwrap();

        let mut events: Vec<(String, serde_json::Value)> = admin_event::Entity::find()
            .filter(admin_event::Column::UserId.eq(created.user.id))
            .all(&test.db)
            .await
            .unwrap()
            .into_iter()
            .map(|event| (event.name, event.payload))
            .collect();
        events.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            events,
            vec![
                ("user.registered".to_string(), json!({ "by": "operator" })),
                ("user.verified".to_string(), json!({ "by": "operator" })),
            ]
        );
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
}
