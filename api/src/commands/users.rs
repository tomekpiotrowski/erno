use std::process;

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, Set,
};
use thiserror::Error;
use validator::ValidateEmail;

use crate::{
    cli::UsersAction,
    config::Config,
    database::{models::user, setup_database_connection},
    metrics::business,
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
    let email = email.trim().to_lowercase();
    if !email.validate_email() {
        return Err(CreateUserError::InvalidEmail(email));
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
        .filter(user::Column::Email.eq(&email))
        .one(db)
        .await?;
    if existing.is_some() {
        return Err(CreateUserError::AlreadyExists(email));
    }

    let user = user::ActiveModel {
        email: Set(email),
        password_hash: Set(Some(password_hash)),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(db)
    .await?;
    business::record_user_registered();
    business::record_user_verified();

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
