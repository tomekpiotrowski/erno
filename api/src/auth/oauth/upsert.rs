use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};

use crate::{
    app::App,
    config::Registration,
    database::models::{oauth_identity, user},
};

/// Error text of [`upsert_oauth_user`] when the profile matches no account and
/// registration is closed.
pub const REGISTRATION_CLOSED: &str = "registration is closed";

use super::providers::{OauthProfile, OauthProvider};

/// Find or create a user for the OAuth profile, and ensure an oauth_identities row.
pub async fn upsert_oauth_user<ExtraConfig>(
    app: &App<ExtraConfig>,
    provider: OauthProvider,
    profile: &OauthProfile,
) -> Result<user::Model, String>
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let provider_s = provider.as_str().to_string();

    // 1. Existing identity by (provider, subject)
    if let Some(identity) = oauth_identity::Entity::find()
        .filter(oauth_identity::Column::Provider.eq(&provider_s))
        .filter(oauth_identity::Column::ProviderSubject.eq(&profile.subject))
        .one(&app.db)
        .await
        .map_err(|e| e.to_string())?
    {
        let u = user::Entity::find_by_id(identity.user_id)
            .one(&app.db)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "oauth identity user missing".to_string())?;
        return Ok(u);
    }

    let email = profile.email.to_lowercase();
    if email.is_empty() {
        return Err("provider did not return an email".into());
    }
    // Only auto-link / create when the provider asserts a verified email.
    if !profile.email_verified {
        return Err("provider email not verified".into());
    }

    // Refused before the transaction opens: nothing has been written yet.
    if app.config.auth.registration == Registration::Closed {
        let known = user::Entity::find()
            .filter(user::Column::Email.eq(&email))
            .one(&app.db)
            .await
            .map_err(|e| e.to_string())?;
        if known.is_none() {
            return Err(REGISTRATION_CLOSED.to_string());
        }
    }

    let txn = app.db.begin().await.map_err(|e| e.to_string())?;

    // 2. Link to existing user by email.
    let existing = user::Entity::find()
        .filter(user::Column::Email.eq(&email))
        .one(&txn)
        .await
        .map_err(|e| e.to_string())?;

    let (user_row, created) = if let Some(u) = existing {
        if u.email_verified_at.is_none() {
            let mut am: user::ActiveModel = u.into();
            am.email_verified_at = Set(Some(Utc::now().naive_utc()));
            (am.update(&txn).await.map_err(|e| e.to_string())?, false)
        } else {
            (u, false)
        }
    } else {
        // 3. Create OAuth-only user (no password).
        (
            user::ActiveModel {
                email: Set(email.clone()),
                password_hash: Set(None),
                email_verified_at: Set(Some(Utc::now().naive_utc())),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(|e| e.to_string())?,
            true,
        )
    };

    oauth_identity::ActiveModel {
        user_id: Set(user_row.id),
        provider: Set(provider_s),
        provider_subject: Set(profile.subject.clone()),
        email: Set(Some(email)),
        ..Default::default()
    }
    .insert(&txn)
    .await
    .map_err(|e| e.to_string())?;

    if created {
        crate::admin_events::emit(
            &txn,
            crate::admin_events::USER_REGISTERED,
            Some(user_row.id),
            serde_json::json!({ "provider": provider.as_str() }),
        )
        .await
        .map_err(|e| e.to_string())?;
        crate::admin_events::emit(
            &txn,
            crate::admin_events::USER_VERIFIED,
            Some(user_row.id),
            serde_json::json!({ "provider": provider.as_str() }),
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    txn.commit().await.map_err(|e| e.to_string())?;
    Ok(user_row)
}

#[cfg(test)]
mod tests {
    //! Only the paths that return before `upsert_oauth_user` opens its own
    //! transaction are covered here. The test harness holds each test inside
    //! one open transaction on a single connection; a commit from the code
    //! under test would commit the test's data for good.

    use axum::Router;
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};

    use super::{upsert_oauth_user, REGISTRATION_CLOSED};
    use crate::app::App;
    use crate::auth::oauth::providers::{OauthProfile, OauthProvider};
    use crate::config::Registration;
    use crate::database::migrations::Migrator;
    use crate::database::models::oauth_identity::ActiveModel as OauthIdentity;
    use crate::database::models::user::{Column, Entity as User};
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    fn profile(email: &str, email_verified: bool) -> OauthProfile {
        OauthProfile {
            subject: format!("subject-of-{email}"),
            email: email.to_string(),
            email_verified,
        }
    }

    async fn closed() -> (TestUtils, App) {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let mut app = test.app();
        app.config.auth.registration = Registration::Closed;
        (test, app)
    }

    async fn users_with(test: &TestUtils, email: &str) -> u64 {
        User::find()
            .filter(Column::Email.eq(email))
            .count(&test.db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn closed_registration_refuses_a_new_profile_and_creates_nothing() {
        let (test, app) = closed().await;

        let refused = upsert_oauth_user(
            &app,
            OauthProvider::Google,
            &profile("new@example.com", true),
        )
        .await;

        assert_eq!(refused.unwrap_err(), REGISTRATION_CLOSED);
        assert_eq!(users_with(&test, "new@example.com").await, 0);
    }

    /// The address is compared the way accounts store it: lower case.
    #[tokio::test]
    async fn closed_registration_refuses_a_new_profile_whatever_its_letter_case() {
        let (test, app) = closed().await;

        let refused = upsert_oauth_user(
            &app,
            OauthProvider::Google,
            &profile("New@Example.com", true),
        )
        .await;

        assert_eq!(refused.unwrap_err(), REGISTRATION_CLOSED);
        assert_eq!(users_with(&test, "new@example.com").await, 0);
    }

    /// An unverified address is refused for its own reason, open or closed.
    #[tokio::test]
    async fn an_unverified_profile_is_refused_before_registration_is_considered() {
        let (_test, app) = closed().await;

        let refused = upsert_oauth_user(
            &app,
            OauthProvider::Google,
            &profile("new@example.com", false),
        )
        .await;

        assert_eq!(refused.unwrap_err(), "provider email not verified");
    }

    #[tokio::test]
    async fn closed_registration_still_signs_in_a_linked_identity() {
        let (test, app) = closed().await;
        let member = verified_user(&test.db, "member@example.com", "password123").await;
        let linked = profile("member@example.com", true);
        OauthIdentity {
            user_id: Set(member.id),
            provider: Set(OauthProvider::Google.as_str().to_string()),
            provider_subject: Set(linked.subject.clone()),
            email: Set(Some(linked.email.clone())),
            ..Default::default()
        }
        .insert(&test.db)
        .await
        .unwrap();

        let user = upsert_oauth_user(&app, OauthProvider::Google, &linked)
            .await
            .unwrap();

        assert_eq!(user.id, member.id);
    }
}
