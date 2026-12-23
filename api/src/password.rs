use std::sync::OnceLock;

use argon2::{
    password_hash::{
        rand_core::OsRng,
        Error::{self, Password},
        PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
    },
    Argon2,
};

static DUMMY_HASH: OnceLock<String> = OnceLock::new();

/// Generates a cryptographically secure salt and hashes the password using Argon2.
pub fn hash_password(password: &str) -> Result<String, Error> {
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();

    let password_hash = argon2
        .hash_password(password.as_bytes(), &salt)?
        .to_string();

    Ok(password_hash)
}

/// Verifies a password against a stored PHC hash string.
pub fn verify_password(password: &str, hash: &str) -> Result<bool, Error> {
    let argon2 = Argon2::default();

    let parsed_hash = PasswordHash::new(hash)?;

    match argon2.verify_password(password.as_bytes(), &parsed_hash) {
        Ok(()) => Ok(true),
        Err(Password) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Async wrapper that offloads CPU-heavy Argon2 hashing onto Tokio's blocking pool.
pub async fn hash_password_async(password: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || hash_password(&password).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// Async wrapper that offloads CPU-heavy Argon2 verification onto Tokio's blocking pool.
pub async fn verify_password_async(password: String, hash: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        verify_password(&password, &hash).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Run a dummy Argon2 verification on the blocking pool so non-existent or
/// passwordless accounts take the same time as wrong-password logins.
pub async fn verify_dummy_password_async(password: String) {
    let dummy = DUMMY_HASH
        .get_or_init(|| {
            hash_password("erno-dummy-timing-equalizer")
                .expect("failed to generate dummy argon2 hash")
        })
        .clone();
    let _ = verify_password_async(password, dummy).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_password_hashing_and_verification() {
        let password = "test_password_123";

        let hash = hash_password(password).expect("Failed to hash password");

        assert!(verify_password(password, &hash).expect("Failed to verify password"));
        assert!(!verify_password("wrong_password", &hash).expect("Failed to verify password"));
    }

    #[test]
    fn test_different_salts_produce_different_hashes() {
        let password = "same_password";

        let hash1 = hash_password(password).expect("Failed to hash password");
        let hash2 = hash_password(password).expect("Failed to hash password");

        assert_ne!(hash1, hash2);

        assert!(verify_password(password, &hash1).expect("Failed to verify password"));
        assert!(verify_password(password, &hash2).expect("Failed to verify password"));
    }
}
