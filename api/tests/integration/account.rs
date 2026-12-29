use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, DatabaseTransaction, DbErr, EntityTrait, Set, TransactionTrait};
use uuid::Uuid;

use erno::account::{purge_user_account, UserDataDeleter};
#[cfg(feature = "stripe")]
use erno::billing::{
    jobs::{cancel_stripe_subscription_job, delete_stripe_customer_job},
    models::{stripe_subscription, subscription_status::SubscriptionStatus},
};
use erno::database::migrations::Migrator;
use erno::database::models::user;
use erno::job_queue::JobQueue;
use erno::password::hash_password;
use erno::storage::delete_record_attachments_job;
use erno_test_utils::{no_fixtures, setup_test, test_boot};

fn no_router(_app: erno::app::App) -> axum::Router {
    axum::Router::new()
}
async fn create_user(db: &sea_orm::DatabaseConnection, email: &str) -> user::Model {
    user::ActiveModel {
        email: Set(email.to_string()),
        password_hash: Set(Some(hash_password("password123").unwrap())),
        email_verified_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

#[cfg(feature = "stripe")]
async fn insert_subscription(
    db: &sea_orm::DatabaseConnection,
    user_id: Uuid,
    customer_id: &str,
    subscription_id: &str,
    status: SubscriptionStatus,
) {
    let now = Utc::now();
    stripe_subscription::ActiveModel {
        id: Set(Uuid::new_v4()),
        user_id: Set(user_id),
        stripe_customer_id: Set(customer_id.to_string()),
        stripe_subscription_id: Set(subscription_id.to_string()),
        plan: Set("pro".to_string()),
        status: Set(status),
        current_period_start: Set(now),
        current_period_end: Set(now),
        cancel_at_period_end: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .unwrap();
}

struct RecordingDeleter(Arc<AtomicUsize>);
#[async_trait]
impl UserDataDeleter for RecordingDeleter {
    async fn delete_user_data(
        &self,
        _txn: &DatabaseTransaction,
        _job_queue: &JobQueue,
        _user_id: Uuid,
    ) -> Result<(), DbErr> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct FailingDeleter;
#[async_trait]
impl UserDataDeleter for FailingDeleter {
    async fn delete_user_data(
        &self,
        _txn: &DatabaseTransaction,
        _job_queue: &JobQueue,
        _user_id: Uuid,
    ) -> Result<(), DbErr> {
        Err(DbErr::Custom("boom".to_string()))
    }
}

/// Writes a row (a `files` row, as a stand-in for app-owned data) and then
/// fails — used to prove the partial write is rolled back.
struct WriteThenFailDeleter;
#[async_trait]
impl UserDataDeleter for WriteThenFailDeleter {
    async fn delete_user_data(
        &self,
        txn: &DatabaseTransaction,
        _job_queue: &JobQueue,
        user_id: Uuid,
    ) -> Result<(), DbErr> {
        use erno::storage::models::file;
        let now = Utc::now();
        file::ActiveModel {
            id: Set(user_id), // reuse user_id so the test can find it
            key: Set(format!("partial/{user_id}")),
            filename: Set("partial".to_string()),
            content_type: Set(None),
            byte_size: Set(0),
            checksum: Set("x".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(txn)
        .await?;
        Err(DbErr::Custom("boom after write".to_string()))
    }
}

#[tokio::test]
async fn purge_invokes_deleter_and_deletes_user() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let u = create_user(&t.db, "purge_ok@example.com").await;

    let calls = Arc::new(AtomicUsize::new(0));
    let deleter: Arc<dyn UserDataDeleter> = Arc::new(RecordingDeleter(calls.clone()));
    let queue = JobQueue::mock();

    let txn = t.db.begin().await.unwrap();
    purge_user_account(&txn, &queue, Some(&deleter), u.id)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1, "deleter invoked");
    assert!(user::Entity::find_by_id(u.id)
        .one(&t.db)
        .await
        .unwrap()
        .is_none());
    let file_jobs = queue
        .enqueued_jobs_of_type(delete_record_attachments_job::JOB_NAME)
        .unwrap();
    assert_eq!(file_jobs.len(), 1);
    assert_eq!(file_jobs[0].arguments["record_type"], "user");
    assert_eq!(
        file_jobs[0].arguments["record_id"].as_str(),
        Some(u.id.to_string().as_str())
    );
    // The user's error reports live in a different deployment, so erasure
    // there is a queued cross-service call rather than part of this
    // transaction. Enqueued unconditionally: whether a collector is
    // configured is the handler's business, and the row is the record that
    // erasure was attempted.
    let anonymize = queue
        .enqueued_jobs_of_type(erno::error_reporting::anonymize_user_job::JOB_NAME)
        .unwrap();
    assert_eq!(anonymize.len(), 1);
    assert_eq!(
        anonymize[0]
            .arguments
            .get("user_id")
            .and_then(|v| v.as_str()),
        Some(u.id.to_string().as_str()),
    );
}

#[tokio::test]
async fn purge_aborts_when_deleter_errs() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let u = create_user(&t.db, "purge_abort@example.com").await;

    let deleter: Arc<dyn UserDataDeleter> = Arc::new(FailingDeleter);
    let queue = JobQueue::mock();

    let txn = t.db.begin().await.unwrap();
    let result = purge_user_account(&txn, &queue, Some(&deleter), u.id).await;
    assert!(result.is_err());
    // The deleter aborts before any write, so the user delete never runs.
    // (In production the handler drops the txn here, rolling back; the test
    // harness's outer transaction can't nest a rollback, so we commit and
    // verify nothing was deleted — the same invariant.)
    txn.commit().await.unwrap();

    // User survives and nothing was enqueued.
    assert!(user::Entity::find_by_id(u.id)
        .one(&t.db)
        .await
        .unwrap()
        .is_some());
    assert!(queue.enqueued_jobs().unwrap().is_empty());
}

#[cfg(feature = "stripe")]
#[tokio::test]
async fn purge_enqueues_stripe_cancel_when_subscription_exists() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let u = create_user(&t.db, "purge_stripe@example.com").await;

    insert_subscription(
        &t.db,
        u.id,
        "cus_123",
        "sub_123",
        SubscriptionStatus::Active,
    )
    .await;

    let queue = JobQueue::mock();
    let txn = t.db.begin().await.unwrap();
    purge_user_account(&txn, &queue, None, u.id).await.unwrap();
    txn.commit().await.unwrap();

    let cancel_jobs = queue
        .enqueued_jobs_of_type(cancel_stripe_subscription_job::JOB_NAME)
        .unwrap();
    assert_eq!(cancel_jobs.len(), 1);
    assert_eq!(
        cancel_jobs[0].arguments["stripe_subscription_id"],
        "sub_123"
    );

    // The customer object is deleted too.
    let customer_jobs = queue
        .enqueued_jobs_of_type(delete_stripe_customer_job::JOB_NAME)
        .unwrap();
    assert_eq!(customer_jobs.len(), 1);
    assert_eq!(customer_jobs[0].arguments["stripe_customer_id"], "cus_123");
}

#[cfg(feature = "stripe")]
#[tokio::test]
async fn purge_cancels_every_active_subscription_not_just_the_newest() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let u = create_user(&t.db, "purge_multi@example.com").await;

    // Two live subscriptions (one per checkout) plus an already-canceled
    // row, spread across two customer objects.
    insert_subscription(&t.db, u.id, "cus_1", "sub_old", SubscriptionStatus::Active).await;
    insert_subscription(&t.db, u.id, "cus_2", "sub_new", SubscriptionStatus::PastDue).await;
    insert_subscription(
        &t.db,
        u.id,
        "cus_2",
        "sub_dead",
        SubscriptionStatus::Canceled,
    )
    .await;

    let queue = JobQueue::mock();
    let txn = t.db.begin().await.unwrap();
    purge_user_account(&txn, &queue, None, u.id).await.unwrap();
    txn.commit().await.unwrap();

    // Both live subscriptions get a cancel job; the canceled one doesn't.
    let cancel_jobs = queue
        .enqueued_jobs_of_type(cancel_stripe_subscription_job::JOB_NAME)
        .unwrap();
    let cancelled: Vec<&str> = cancel_jobs
        .iter()
        .filter_map(|j| j.arguments["stripe_subscription_id"].as_str())
        .collect();
    assert_eq!(cancelled.len(), 2);
    assert!(cancelled.contains(&"sub_old"));
    assert!(cancelled.contains(&"sub_new"));

    // Both customer objects get a delete job, once each.
    let customer_jobs = queue
        .enqueued_jobs_of_type(delete_stripe_customer_job::JOB_NAME)
        .unwrap();
    let customers: Vec<&str> = customer_jobs
        .iter()
        .filter_map(|j| j.arguments["stripe_customer_id"].as_str())
        .collect();
    assert_eq!(customers.len(), 2);
    assert!(customers.contains(&"cus_1"));
    assert!(customers.contains(&"cus_2"));
}

#[tokio::test]
async fn purge_rolls_back_partial_deleter_writes_on_error() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let u = create_user(&t.db, "purge_rollback@example.com").await;

    let deleter: Arc<dyn UserDataDeleter> = Arc::new(WriteThenFailDeleter);
    let queue = JobQueue::mock();

    // The test harness already runs inside a manually-BEGINed transaction,
    // so the first begin() is a no-op BEGIN and the *nested* begin() is a
    // real savepoint — which can be rolled back, letting us verify the
    // partial write is undone, not just that we returned early.
    let txn = t.db.begin().await.unwrap();
    let sp = txn.begin().await.unwrap();
    let result = purge_user_account(&sp, &queue, Some(&deleter), u.id).await;
    assert!(result.is_err());
    sp.rollback().await.unwrap();

    // Assert through the still-open transaction: the pool has a single
    // connection, so `t.db` can't be queried until `txn` is done.
    // The deleter's row must be gone, the user must survive, nothing enqueued.
    assert!(erno::storage::models::file::Entity::find_by_id(u.id)
        .one(&txn)
        .await
        .unwrap()
        .is_none());
    assert!(user::Entity::find_by_id(u.id)
        .one(&txn)
        .await
        .unwrap()
        .is_some());
    assert!(queue.enqueued_jobs().unwrap().is_empty());
}
