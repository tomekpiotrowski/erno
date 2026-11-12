/// Check a permission on a policy, giving [`Forbidden`](crate::policy::Forbidden) when it is denied.
///
/// Handlers repeat the same "may this caller do that" check before every
/// action; this keeps it to one line that cannot be forgotten half-way
/// (the result must be used).
///
/// The macro evaluates to `Result<(), Forbidden>`, so follow it with `?` in a
/// handler whose error type is `Forbidden`, a `StatusCode`, or anything else
/// that converts from `Forbidden`.
///
/// # Usage
///
/// ```rust,ignore
/// use erno::auth::prelude::*;
///
/// authorize!(policy, read, &entity)?;
/// authorize!(policy, create)?;
/// authorize!(policy, update, &entity)?;
/// authorize!(policy, delete, &entity)?;
/// ```
#[macro_export]
macro_rules! authorize {
    ($policy:expr, read, $entity:expr) => {
        $crate::policy::Forbidden::unless($policy.can_read($entity))
    };
    ($policy:expr, create) => {
        $crate::policy::Forbidden::unless($policy.can_create())
    };
    ($policy:expr, update, $entity:expr) => {
        $crate::policy::Forbidden::unless($policy.can_update($entity))
    };
    ($policy:expr, delete, $entity:expr) => {
        $crate::policy::Forbidden::unless($policy.can_delete($entity))
    };
}

/// Check that a policy allows showing an entity in a given view.
///
/// Evaluates to `Result<(), Forbidden>` like [`authorize!`](crate::authorize).
///
/// # Usage
///
/// ```rust,ignore
/// use erno::auth::prelude::*;
///
/// authorize_view!(policy, &entity, view)?;
/// ```
#[macro_export]
macro_rules! authorize_view {
    ($policy:expr, $entity:expr, $view:expr) => {
        $crate::policy::Forbidden::unless($policy.can_view($entity, $view.name()))
    };
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use chrono::Utc;
    use lets_expect::lets_expect;
    use sea_orm::Select;
    use uuid::Uuid;

    use crate::api::view_param::ViewEnum;
    use crate::database::models::user::{Entity, Model};
    use crate::policy::{Forbidden, Policy};

    /// Grants exactly the listed permissions, so each macro arm is seen to
    /// consult its own method and no other.
    #[derive(Clone, Copy, Default)]
    struct Grants {
        read: bool,
        create: bool,
        update: bool,
        delete: bool,
        detailed_view: bool,
    }

    impl Policy<Entity> for Grants {
        fn can_read(&self, _user: &Model) -> bool {
            self.read
        }

        fn readable(&self, query: Select<Entity>) -> Select<Entity> {
            query
        }

        fn can_create(&self) -> bool {
            self.create
        }

        fn can_update(&self, _user: &Model) -> bool {
            self.update
        }

        fn can_delete(&self, _user: &Model) -> bool {
            self.delete
        }

        fn can_view(&self, _user: &Model, view_name: &str) -> bool {
            view_name == "detailed" && self.detailed_view
        }
    }

    #[derive(Clone, Copy)]
    enum View {
        Summary,
        Detailed,
    }

    impl ViewEnum for View {
        fn from_name(name: &str) -> Option<Self> {
            match name {
                "summary" => Some(Self::Summary),
                "detailed" => Some(Self::Detailed),
                _ => None,
            }
        }

        fn name(&self) -> &str {
            match self {
                Self::Summary => "summary",
                Self::Detailed => "detailed",
            }
        }

        fn default_view() -> Self {
            Self::Summary
        }
    }

    fn with(permission: &str, granted: bool, mut grants: Grants) -> Grants {
        match permission {
            "read" => grants.read = granted,
            "create" => grants.create = granted,
            "update" => grants.update = granted,
            "delete" => grants.delete = granted,
            "detailed_view" => grants.detailed_view = granted,
            other => panic!("unknown permission {other}"),
        }
        grants
    }

    /// Only the named permission is granted.
    fn only(permission: &str) -> Grants {
        with(permission, true, Grants::default())
    }

    /// Everything is granted except the named permission.
    fn all_but(permission: &str) -> Grants {
        let everything = Grants {
            read: true,
            create: true,
            update: true,
            delete: true,
            detailed_view: true,
        };
        with(permission, false, everything)
    }

    fn someone() -> Model {
        let now = Utc::now().naive_utc();
        Model {
            id: Uuid::new_v4(),
            email: "someone@example.com".to_string(),
            password_hash: None,
            email_verified_at: None,
            token_version: 0,
            subscription_id: None,
            subscription_type: None,
            subscription_plan: None,
            last_active_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn read(grants: Grants) -> Result<(), Forbidden> {
        authorize!(grants, read, &someone())
    }

    fn create(grants: Grants) -> Result<(), Forbidden> {
        authorize!(grants, create)
    }

    fn update(grants: Grants) -> Result<(), Forbidden> {
        authorize!(grants, update, &someone())
    }

    fn delete(grants: Grants) -> Result<(), Forbidden> {
        authorize!(grants, delete, &someone())
    }

    fn view(grants: Grants, view: View) -> Result<(), Forbidden> {
        authorize_view!(grants, &someone(), view)
    }

    /// A handler in the shape the documentation shows: `?` straight after the macro.
    fn handler_returning_status(grants: Grants) -> Result<(), StatusCode> {
        authorize!(grants, create)?;
        Ok(())
    }

    lets_expect! {
        expect(read(grants)) {
            when(grants = only("read")) as granted { to be_ok }
            when(grants = all_but("read")) as denied { to be_err }
        }

        expect(create(grants)) {
            when(grants = only("create")) as granted { to be_ok }
            when(grants = all_but("create")) as denied { to be_err }
        }

        expect(update(grants)) {
            when(grants = only("update")) as granted { to be_ok }
            when(grants = all_but("update")) as denied { to be_err }
        }

        expect(delete(grants)) {
            when(grants = only("delete")) as granted { to be_ok }
            when(grants = all_but("delete")) as denied { to be_err }
        }

        expect(view(grants, shown)) {
            when(grants = only("detailed_view")) as granted {
                when(shown = View::Detailed) as for_the_granted_view { to be_ok }
                when(shown = View::Summary) as for_another_view { to be_err }
            }
            when(grants = all_but("detailed_view"), shown = View::Detailed) as denied { to be_err }
        }

        expect(handler_returning_status(grants)) {
            when(grants = only("create")) as granted { to equal(Ok(())) }
            when(grants = Grants::default()) as denied { to equal(Err(StatusCode::FORBIDDEN)) }
        }

        expect(Forbidden.into_response().status()) {
            to equal(StatusCode::FORBIDDEN)
        }
    }
}
