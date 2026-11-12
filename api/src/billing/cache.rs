use sea_orm::{ActiveValue::Set, DatabaseConnection, DbErr, EntityTrait};
use uuid::Uuid;

use crate::database::models::user;

/// Record on the user row which subscription currently applies to them.
///
/// Reading "is this user subscribed, and to what" happens on almost every
/// request; the three columns on `users` answer it without joining the
/// Stripe, gift and trial tables. Every place that grants, changes or ends a
/// subscription calls this to keep the columns in step. `None` for all three
/// clears them.
pub async fn update_user_subscription_cache(
    db: &DatabaseConnection,
    user_id: Uuid,
    subscription_id: Option<Uuid>,
    subscription_type: Option<String>,
    subscription_plan: Option<String>,
) -> Result<(), DbErr> {
    let active_user = user::ActiveModel {
        id: Set(user_id),
        subscription_id: Set(subscription_id),
        subscription_type: Set(subscription_type),
        subscription_plan: Set(subscription_plan),
        ..Default::default()
    };

    user::Entity::update(active_user).exec(db).await?;
    Ok(())
}
