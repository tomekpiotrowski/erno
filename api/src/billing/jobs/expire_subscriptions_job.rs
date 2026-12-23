use chrono::Utc;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde::{Deserialize, Serialize};

use crate::{
    app::App,
    jobs::{Job, JobError},
};

pub struct ExpireSubscriptionsJob<ExtraConfig = ()>(std::marker::PhantomData<ExtraConfig>);

#[derive(Debug, Serialize, Deserialize)]
pub struct ExpireSubscriptionsArgs {}

impl<ExtraConfig: Clone + Send + Sync + 'static> Job<ExtraConfig>
    for ExpireSubscriptionsJob<ExtraConfig>
{
    type Arguments = ExpireSubscriptionsArgs;

    fn name() -> &'static str {
        "expire_subscriptions"
    }

    async fn execute(app: &App<ExtraConfig>, _args: Self::Arguments) -> Result<(), JobError> {
        expire_trial_and_gift_subscriptions(&app.db)
            .await
            .map_err(|e| JobError::TryAgainLater(e.to_string()))
    }
}

pub(crate) async fn expire_trial_and_gift_subscriptions(
    db: &DatabaseConnection,
) -> Result<(), sea_orm::DbErr> {
    let now = Utc::now().naive_utc();

    // Clear cached trial subscriptions whose window has elapsed, in a single set-based update.
    db.execute(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE users u \
         SET subscription_id = NULL, subscription_type = NULL, subscription_plan = NULL \
         FROM trial_subscriptions t \
         WHERE u.subscription_id = t.id \
           AND u.subscription_type = 'trial' \
           AND t.active_until < $1",
        vec![now.into()],
    ))
    .await?;

    // Clear cached gift subscriptions whose window has elapsed, in a single set-based update.
    db.execute(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE users u \
         SET subscription_id = NULL, subscription_type = NULL, subscription_plan = NULL \
         FROM gift_subscriptions g \
         WHERE u.subscription_id = g.id \
           AND u.subscription_type = 'gift' \
           AND g.active_until < $1",
        vec![now.into()],
    ))
    .await?;

    Ok(())
}
