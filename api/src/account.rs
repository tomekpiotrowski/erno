//! Account deletion — framework-owned data wipe plus an app extension seam.
//!
//! Docs: docs/src/content/docs/api/authentication.md

#[cfg(feature = "stripe")]
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
#[cfg(feature = "stripe")]
use sea_orm::{ColumnTrait, QueryFilter};
use sea_orm::{DatabaseTransaction, DbErr, EntityTrait};
use uuid::Uuid;

#[cfg(feature = "stripe")]
use crate::billing::{
    jobs::{cancel_stripe_subscription_job, delete_stripe_customer_job},
    models::{stripe_subscription, subscription_status::SubscriptionStatus},
};
use crate::{
    database::models::user, job_queue::JobQueue, metrics::business,
    storage::delete_record_attachments_job,
};

/// Hook for deleting app-owned, per-user data during account deletion.
///
/// Register an implementation via
/// [`BootConfig::on_delete_user`](crate::boot::BootConfig::on_delete_user). Apps
/// that prefer SQL-level cleanup can instead give their per-user tables an
/// `ON DELETE CASCADE` foreign key to `users` and skip this hook — both work.
///
/// **Files:** a cascade removes your rows but *not* file attachments or stored
/// blobs (`file_attachments` has no FK to your tables). Enqueue
/// [`DeleteRecordAttachmentsJob`](crate::storage::delete_record_attachments_job)
/// for each of your record ids via the provided `job_queue` — enqueues inside
/// `txn`, so they are atomic with the deletion.
#[async_trait]
pub trait UserDataDeleter: Send + Sync + 'static {
    /// Delete every row your app owns for `user_id`. Runs inside the deletion
    /// transaction, before the framework removes the `users` row; returning
    /// `Err` aborts and rolls back the whole deletion.
    async fn delete_user_data(
        &self,
        txn: &DatabaseTransaction,
        job_queue: &JobQueue,
        user_id: Uuid,
    ) -> Result<(), DbErr>;
}

/// Hard-delete everything Erno owns for `user_id` inside `txn`, then enqueue the
/// external-cleanup jobs (Stripe cancellation + customer deletion + file
/// removal). The caller is responsible for committing `txn`.
///
/// Deleting the `users` row cascades to `user_tokens` and the stripe/trial/gift
/// subscription tables. Files (`file_attachments` with `record_type = "user"`)
/// have no user foreign key, so they are removed asynchronously by
/// [`DeleteRecordAttachmentsJob`](crate::storage::delete_record_attachments_job::DeleteRecordAttachmentsJob)
/// keyed on `record_type = "user"` and `record_id = user_id`.
pub async fn purge_user_account(
    txn: &DatabaseTransaction,
    job_queue: &JobQueue,
    deleter: Option<&Arc<dyn UserDataDeleter>>,
    user_id: Uuid,
) -> Result<(), DbErr> {
    // Capture the Stripe ids before the cascade removes the rows: *every*
    // active/past-due subscription must be cancelled (a user can have several
    // rows — one per checkout) and every customer object deleted, or a deleted
    // user keeps getting billed / retains PII at Stripe.
    #[cfg(feature = "stripe")]
    let subscriptions = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::UserId.eq(user_id))
        .all(txn)
        .await?;

    // App-owned data first, so a failure aborts before we touch framework data.
    if let Some(deleter) = deleter {
        deleter.delete_user_data(txn, job_queue, user_id).await?;
    }

    business::record_user_deleted();

    // Framework-owned data: cascades to user_tokens + subscription tables.
    user::Entity::delete_by_id(user_id).exec(txn).await?;

    // External cleanup is enqueued in the same transaction so it is atomic with
    // the delete, and runs asynchronously with retries.
    #[cfg(feature = "stripe")]
    enqueue_stripe_cleanup(txn, job_queue, &subscriptions).await?;
    job_queue
        .enqueue_by_name(
            txn,
            delete_record_attachments_job::JOB_NAME,
            serde_json::json!({ "record_type": "user", "record_id": user_id }),
        )
        .await?;
    // The user's error reports live in the monitoring deployment, across a
    // network boundary. Enqueued unconditionally: the handler no-ops when no
    // collector is configured, and the job row is then a durable record that
    // erasure was attempted.
    job_queue
        .enqueue_by_name(
            txn,
            crate::error_reporting::anonymize_user_job::JOB_NAME,
            serde_json::json!({ "user_id": user_id }),
        )
        .await?;

    Ok(())
}

/// Cancel every live Stripe subscription of a deleted user and delete their
/// Stripe customer objects, as jobs in the deleting transaction.
#[cfg(feature = "stripe")]
async fn enqueue_stripe_cleanup(
    txn: &DatabaseTransaction,
    job_queue: &JobQueue,
    subscriptions: &[stripe_subscription::Model],
) -> Result<(), DbErr> {
    let mut customer_ids = HashSet::new();
    for subscription in subscriptions {
        if matches!(
            subscription.status,
            SubscriptionStatus::Active | SubscriptionStatus::PastDue
        ) {
            job_queue
                .enqueue_by_name(
                    txn,
                    cancel_stripe_subscription_job::JOB_NAME,
                    serde_json::json!({
                        "stripe_subscription_id": subscription.stripe_subscription_id
                    }),
                )
                .await?;
        }
        customer_ids.insert(&subscription.stripe_customer_id);
    }
    for customer_id in customer_ids {
        job_queue
            .enqueue_by_name(
                txn,
                delete_stripe_customer_job::JOB_NAME,
                serde_json::json!({ "stripe_customer_id": customer_id }),
            )
            .await?;
    }
    Ok(())
}
