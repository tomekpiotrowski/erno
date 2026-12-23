use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter,
    QueryOrder as _, QuerySelect as _, TransactionTrait,
};
use sqlx::postgres::PgListener;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio::{spawn, sync::broadcast, task::JoinHandle, time::sleep};
use tracing::{debug, error, info, warn};

use crate::{
    app::App,
    config::{CleanupConfig, JobRetryDefaults, JobsConfig, WorkerQueueConfig, WorkersConfig},
    database::models::{
        email_message,
        job::{self, Entity as JobEntity},
        job_execution,
        job_result::JobResult as JobResultEnum,
        job_status::JobStatus,
        user_token,
    },
    jobs::{
        advisory_lock::{self, lock_keys},
        scheduler::Scheduler,
        worker::worker,
    },
};

use super::{
    job_registry::{JobRegistry, JobRetryOverrides},
    scheduled_job::ScheduledJob,
};

/// Verify that all job types have at least one worker pool configured to handle them.
///
/// Jobs of an uncovered type would sit in the queue forever, so a missing pool
/// is almost certainly a configuration mistake — typically after a framework
/// upgrade added new built-in jobs. This panics at boot so the mistake is
/// caught immediately in dev/staging rather than surfacing as silently-stuck
/// jobs in production. Note the supervisor runs in a detached task: the panic
/// kills the job system while the API stays up, so treat a boot-time crash of
/// job processing as a config error to fix, not to deploy around.
///
/// # Panics
/// Panics if any registered job type lacks worker pool coverage.
fn verify_job_types_have_workers<ExtraConfig>(
    workers_config: &WorkersConfig,
    job_registry: &JobRegistry<ExtraConfig>,
) -> Vec<&'static str>
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    // Built-in job types with no pool of their own, handed to the default pool.
    let mut fallback: Vec<&'static str> = Vec::new();

    // Collect all job types that have worker pools configured
    let mut covered_job_types: HashSet<&str> = HashSet::new();

    for queue_config in workers_config.workers.values() {
        for job_type_str in &queue_config.jobs {
            covered_job_types.insert(job_type_str.as_str());
        }
    }

    let builtin = crate::boot::builtin_job_names();
    for job_type in job_registry.job_names() {
        if covered_job_types.contains(*job_type) {
            continue;
        }
        // A framework upgrade that adds a built-in job type must not panic
        // every existing deployment at boot: the app author never wrote that
        // config and could not have opted in. Fall back to the default pool and
        // say so. An *app's* own unlisted job type is a real mistake — someone
        // registered a job and forgot the worker — so that still panics.
        assert!(
            builtin.contains(*job_type),
            "No worker pool configured to handle job type '{job_type}'. Please add a worker pool for this job type."
        );
        tracing::warn!(
            "Built-in job type '{job_type}' is in no worker pool; it will run on the default \
             pool. Add it to a [jobs.workers.*] list to choose its concurrency."
        );
        fallback.push(*job_type);
    }
    fallback
}

pub async fn job_supervisor<ExtraConfig>(
    jobs_config: JobsConfig,
    app: App<ExtraConfig>,
    job_registry: JobRegistry<ExtraConfig>,
    job_schedule: Vec<ScheduledJob>,
    mut shutdown: crate::shutdown::Shutdown,
) where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    // Verify that all registered job types have corresponding worker pools.
    // Built-in types missing from the config are adopted rather than fatal, so
    // a framework upgrade cannot stop an existing deployment from booting.
    let mut workers = jobs_config.workers.clone();
    let fallback = verify_job_types_have_workers(&workers, &job_registry);
    adopt_into_default_pool(&mut workers, fallback);

    // One shared PostgreSQL LISTEN connection feeds wakeups to all workers
    // instead of opening a dedicated database connection per worker instance.
    let (wakeup_tx, _) = broadcast::channel::<()>(64);
    let mut handles: Vec<JoinHandle<()>> = Vec::new();
    handles.push(spawn_job_notify_listener(
        app.db.clone(),
        wakeup_tx.clone(),
        shutdown.clone(),
    ));

    // Start all worker pools
    handles.extend(start_worker_pools(
        &workers,
        &app,
        &job_registry,
        &wakeup_tx,
        &shutdown,
    ));

    // Start the scheduler, recovery, and cleanup singletons (all shutdown-aware)
    handles.push(start_scheduler(&app.db, job_schedule, shutdown.clone()));
    handles.push(start_recovery_task(
        &workers,
        jobs_config.defaults,
        job_registry.all_retry_overrides(),
        &app.db,
        shutdown.clone(),
    ));
    handles.push(start_cleanup_task(
        &jobs_config.cleanup,
        app.config.email_log_retention_days,
        &app.db,
        shutdown.clone(),
    ));

    // Wait for shutdown, then join every worker and singleton task cleanly.
    shutdown.recv().await;
    drop(wakeup_tx);
    info!("🧹 Job supervisor stopping; waiting for in-flight jobs to finish");
    for handle in handles {
        let _ = handle.await;
    }
}

fn spawn_job_notify_listener(
    db: DatabaseConnection,
    wakeup_tx: broadcast::Sender<()>,
    mut shutdown: crate::shutdown::Shutdown,
) -> JoinHandle<()> {
    spawn(async move {
        loop {
            if shutdown.is_shutting_down() {
                return;
            }
            let pool = db.get_postgres_connection_pool();
            let mut listener = match PgListener::connect_with(pool).await {
                Ok(l) => l,
                Err(e) => {
                    warn!("Job notify listener failed to connect: {e}; retrying in 5s");
                    tokio::select! {
                        () = sleep(Duration::from_secs(5)) => continue,
                        () = shutdown.recv() => return,
                    }
                }
            };
            if let Err(e) = listener.listen("job_new").await {
                warn!("Job notify listener failed to LISTEN: {e}; retrying in 5s");
                tokio::select! {
                    () = sleep(Duration::from_secs(5)) => continue,
                    () = shutdown.recv() => return,
                }
            }
            // Wake workers once on (re)connect in case notifications arrived while disconnected.
            let _ = wakeup_tx.send(());
            loop {
                tokio::select! {
                    () = shutdown.recv() => return,
                    res = listener.recv() => match res {
                        Ok(_) => {
                            let _ = wakeup_tx.send(());
                        }
                        Err(e) => {
                            warn!("Job notify listener disconnected: {e}; reconnecting");
                            break;
                        }
                    }
                }
            }
        }
    })
}

/// Start all worker pools based on configuration
/// Give unlisted built-in job types a pool to run on.
///
/// Warning about them without this would be worse than the panic it replaces:
/// the deployment would boot, and those jobs would pile up unprocessed with
/// only a log line to say why.
fn adopt_into_default_pool(config: &mut WorkersConfig, fallback: Vec<&'static str>) {
    if fallback.is_empty() {
        return;
    }
    // Prefer a pool actually named `default`; otherwise any pool is better than
    // none, and a config with no pools at all gets one.
    let pool = if config.workers.contains_key("default") {
        config.workers.get_mut("default")
    } else {
        config.workers.values_mut().next()
    };
    match pool {
        Some(pool) => pool
            .jobs
            .extend(fallback.into_iter().map(ToString::to_string)),
        None => {
            config.workers.insert(
                "default".to_string(),
                WorkerQueueConfig {
                    jobs: fallback.into_iter().map(ToString::to_string).collect(),
                    count: 1,
                    // Unset means "inherit jobs.defaults", which is what a pool
                    // nobody configured should do.
                    job_timeout: None,
                    max_retries: None,
                    base_retry_delay_seconds: None,
                    retry_backoff_multiplier: None,
                },
            );
        }
    }
}

fn start_worker_pools<ExtraConfig>(
    config: &WorkersConfig,
    app: &App<ExtraConfig>,
    job_registry: &JobRegistry<ExtraConfig>,
    wakeup_tx: &broadcast::Sender<()>,
    shutdown: &crate::shutdown::Shutdown,
) -> Vec<JoinHandle<()>>
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    info!("🚀 Starting job workers");
    let mut handles = Vec::new();

    for (worker_name, worker_config) in &config.workers {
        info!(
            "⚡ Pool '{}': {} workers for jobs {:?}",
            worker_name, worker_config.count, worker_config.jobs
        );

        handles.extend(start_worker_pool(
            worker_name,
            worker_config,
            app,
            job_registry,
            wakeup_tx,
            shutdown,
        ));
    }

    handles
}

/// Start a single worker pool with multiple worker instances
fn start_worker_pool<ExtraConfig>(
    worker_name: &str,
    worker_config: &WorkerQueueConfig,
    app: &App<ExtraConfig>,
    job_registry: &JobRegistry<ExtraConfig>,
    wakeup_tx: &broadcast::Sender<()>,
    shutdown: &crate::shutdown::Shutdown,
) -> Vec<JoinHandle<()>>
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let mut handles = Vec::new();
    for worker_id in 0..worker_config.count {
        let worker_instance_name = format!("{worker_name}-{worker_id}");
        let worker_config_clone = worker_config.clone();
        let app_clone = app.clone();
        let job_registry_clone = job_registry.clone();
        let wakeup_tx_clone = wakeup_tx.clone();
        let worker_shutdown = shutdown.clone();

        handles.push(spawn(async move {
            run_worker_with_restart(
                &worker_instance_name,
                &worker_config_clone,
                app_clone,
                job_registry_clone,
                wakeup_tx_clone,
                worker_shutdown,
            )
            .await;
        }));
    }
    handles
}

/// Run a worker with automatic restart on crash
async fn run_worker_with_restart<ExtraConfig>(
    worker_instance_name: &str,
    worker_config: &WorkerQueueConfig,
    app: App<ExtraConfig>,
    job_registry: JobRegistry<ExtraConfig>,
    wakeup_tx: broadcast::Sender<()>,
    mut shutdown: crate::shutdown::Shutdown,
) where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let mut restart_count = 0;
    loop {
        if shutdown.is_shutting_down() {
            return;
        }
        debug!(
            "Starting worker '{}' for job types: {:?} (restart #{})",
            worker_instance_name, worker_config.jobs, restart_count
        );

        let worker_app = app.clone();
        match worker(
            worker_instance_name,
            worker_config,
            worker_app,
            &job_registry,
            wakeup_tx.subscribe(),
            &shutdown,
        )
        .await
        {
            Ok(()) if shutdown.is_shutting_down() => return,
            Ok(()) => {}
            Err(e) => {
                error!(
                    "💥 Worker '{}' crashed (restart #{}) - error: {}",
                    worker_instance_name, restart_count, e
                );
            }
        }

        restart_count += 1;

        tokio::select! {
            () = sleep(Duration::from_secs(10)) => {}
            () = shutdown.recv() => return,
        }
    }
}

/// Start the job scheduler
fn start_scheduler(
    db: &DatabaseConnection,
    job_schedule: Vec<ScheduledJob>,
    shutdown: crate::shutdown::Shutdown,
) -> JoinHandle<()> {
    let scheduler_db = db.clone();
    let job_schedule_for_spawn = job_schedule.clone();

    spawn(async move {
        let job_schedule_inner = job_schedule_for_spawn;
        advisory_lock::run_singleton_until_shutdown(
            scheduler_db,
            lock_keys::SCHEDULER,
            "scheduler",
            shutdown,
            move |db| {
                let job_schedule_clone = job_schedule_inner.clone();
                async move {
                    info!("📅 Starting job scheduler");
                    let mut scheduler = Scheduler::new(db, job_schedule_clone);
                    scheduler.run().await;
                }
            },
        )
        .await;
    })
}

/// Start the stuck job recovery task
fn start_recovery_task(
    config: &WorkersConfig,
    defaults: JobRetryDefaults,
    job_overrides: HashMap<String, JobRetryOverrides>,
    db: &DatabaseConnection,
    shutdown: crate::shutdown::Shutdown,
) -> JoinHandle<()> {
    let recovery_config = config.clone();
    let recovery_db = db.clone();
    spawn(async move {
        advisory_lock::run_singleton_until_shutdown(
            recovery_db,
            lock_keys::RECOVERY,
            "stuck job recovery",
            shutdown,
            move |db| {
                info!("🏥 Starting stuck job recovery");
                let config = recovery_config.clone();
                let overrides = job_overrides.clone();
                async move {
                    run_recovery_loop(&config, defaults, &overrides, &db).await;
                }
            },
        )
        .await;
    })
}

/// Keep the supervisor running indefinitely
async fn run_recovery_loop(
    config: &WorkersConfig,
    defaults: JobRetryDefaults,
    job_overrides: &HashMap<String, JobRetryOverrides>,
    db: &DatabaseConnection,
) {
    loop {
        match recover_stuck_jobs(config, defaults, job_overrides, db).await {
            Ok(recovered_count) => {
                if recovered_count > 0 {
                    info!("🏥 Recovered {} stuck jobs", recovered_count);
                }
            }
            Err(e) => {
                error!("❌ Failed to recover stuck jobs: {}", e);
                break; // Break inner loop on error to trigger restart
            }
        }

        // Check for stuck jobs every 5 minutes
        sleep(Duration::from_secs(300)).await;
    }
}

/// Finds and recovers jobs that have been running longer than 2x their resolved timeout
async fn recover_stuck_jobs(
    config: &WorkersConfig,
    defaults: JobRetryDefaults,
    job_overrides: &HashMap<String, JobRetryOverrides>,
    db: &DatabaseConnection,
) -> Result<usize, DbErr> {
    let mut total_recovered = 0;

    for (pool_name, worker_config) in &config.workers {
        let recovered_count =
            recover_stuck_jobs_for_pool(pool_name, worker_config, defaults, job_overrides, db)
                .await?;
        total_recovered += recovered_count;
    }

    Ok(total_recovered)
}

async fn recover_stuck_jobs_for_pool(
    pool_name: &str,
    worker_config: &WorkerQueueConfig,
    defaults: JobRetryDefaults,
    job_overrides: &HashMap<String, JobRetryOverrides>,
    db: &DatabaseConnection,
) -> Result<usize, DbErr> {
    let now = chrono::Utc::now().naive_utc();
    let pool_timeout = worker_config.job_timeout.unwrap_or(defaults.job_timeout);
    let pool_max_retries = worker_config.max_retries.unwrap_or(defaults.max_retries);

    // Fetch running jobs in this pool and check each against its OWN resolved
    // timeout (job override -> pool override -> app default) so long-running
    // jobs with a custom `Job::timeout_seconds()` are never recovered early.
    let running_jobs = JobEntity::find()
        .filter(job::Column::Status.eq(JobStatus::Running))
        .filter(job::Column::Type.is_in(&worker_config.jobs))
        .all(db)
        .await?;

    let mut recovered_count = 0;
    for candidate in running_jobs {
        let overrides = job_overrides
            .get(&candidate.r#type)
            .copied()
            .unwrap_or_default();
        let effective_timeout = overrides.job_timeout.unwrap_or(pool_timeout);
        let stuck_threshold_seconds = effective_timeout.saturating_mul(2);
        let cutoff_time = now - chrono::Duration::seconds(stuck_threshold_seconds.into());
        if candidate.updated_at > cutoff_time {
            continue;
        }
        let max_retries = overrides.max_retries.unwrap_or(pool_max_retries);
        if recover_individual_stuck_job(
            candidate,
            pool_name,
            stuck_threshold_seconds,
            max_retries,
            db,
        )
        .await?
        {
            recovered_count += 1;
        }
    }

    Ok(recovered_count)
}

async fn recover_individual_stuck_job(
    stuck_job: job::Model,
    pool_name: &str,
    stuck_threshold_seconds: u32,
    max_retries: i32,
    db: &DatabaseConnection,
) -> Result<bool, DbErr> {
    let running_duration = chrono::Utc::now()
        .naive_utc()
        .signed_duration_since(stuck_job.updated_at);
    let now = chrono::Utc::now().naive_utc();
    let next_retry = stuck_job.retry_count.saturating_add(1);
    let next_status = if next_retry > max_retries {
        JobStatus::Failed
    } else {
        JobStatus::PendingRetry
    };

    let txn = db.begin().await?;

    // Guard with WHERE status = 'running' so a job that finished concurrently
    // is never overwritten back to PendingRetry.
    let updated = JobEntity::update_many()
        .col_expr(job::Column::Status, Expr::value(next_status))
        .col_expr(job::Column::RetryCount, Expr::value(next_retry))
        .col_expr(job::Column::UpdatedAt, Expr::value(now))
        .filter(job::Column::Id.eq(stuck_job.id))
        .filter(job::Column::Status.eq(JobStatus::Running))
        .exec(&txn)
        .await?;

    if updated.rows_affected == 0 {
        txn.commit().await?;
        return Ok(false);
    }

    warn!(
        "🏥 Recovering stuck job {}({}) in pool '{}' - running for {}s (threshold: {}s, attempt {})",
        stuck_job.id,
        stuck_job.r#type,
        pool_name,
        running_duration.num_seconds(),
        stuck_threshold_seconds,
        next_retry
    );

    let execution_time_ms = running_duration.num_milliseconds();
    let job_execution_active_model = job_execution::ActiveModel {
        id: sea_orm::Set(uuid::Uuid::new_v4()),
        job_id: sea_orm::Set(stuck_job.id),
        result: sea_orm::Set(JobResultEnum::TimedOut),
        started_at: sea_orm::Set(stuck_job.updated_at),
        finished_at: sea_orm::Set(now),
        execution_time_ms: sea_orm::Set(execution_time_ms),
        failure_reason: sea_orm::Set(Some(format!(
            "Job recovered after running for {}s (exceeded threshold of {}s)",
            running_duration.num_seconds(),
            stuck_threshold_seconds
        ))),
        created_at: sea_orm::Set(now),
    };

    job_execution_active_model.insert(&txn).await?;
    txn.commit().await?;

    Ok(true)
}

/// Start the job cleanup task
fn start_cleanup_task(
    config: &CleanupConfig,
    email_log_retention_days: u64,
    db: &DatabaseConnection,
    shutdown: crate::shutdown::Shutdown,
) -> JoinHandle<()> {
    let cleanup_config = config.clone();
    let cleanup_db = db.clone();

    spawn(async move {
        advisory_lock::run_singleton_until_shutdown(
            cleanup_db,
            lock_keys::CLEANUP,
            "job cleanup",
            shutdown,
            move |db| {
                let config = cleanup_config.clone();
                async move {
                    info!("🧹 Starting job cleanup task");
                    run_cleanup_loop(&config, email_log_retention_days, &db).await;
                }
            },
        )
        .await;
    })
}

async fn run_cleanup_loop(
    config: &CleanupConfig,
    email_log_retention_days: u64,
    db: &DatabaseConnection,
) {
    loop {
        if let Err(e) = cleanup_old_jobs(config, db).await {
            error!("🧹 Failed to clean up old jobs: {}", e);
        }
        if let Err(e) = cleanup_old_emails(email_log_retention_days, db).await {
            error!("🧹 Failed to clean up email_messages: {e}");
        }
        if let Err(e) = cleanup_expired_user_tokens(db).await {
            error!("🧹 Failed to clean up expired user_tokens: {e}");
        }
        if let Err(e) =
            crate::billing::jobs::expire_subscriptions_job::expire_trial_and_gift_subscriptions(db)
                .await
        {
            error!("🧹 Failed to expire trial and gift subscriptions: {e}");
        }
        if let Err(e) = crate::sync::listener::prune_expired_queue_rows(db).await {
            error!("🧹 Failed to prune expired sync_push_queue rows: {e}");
        }

        // Wait for the configured interval between cleanup runs
        sleep(Duration::from_secs(config.interval_seconds)).await;
    }
}

async fn cleanup_expired_user_tokens(db: &DatabaseConnection) -> Result<(), DbErr> {
    let now = chrono::Utc::now().naive_utc();
    user_token::Entity::delete_many()
        .filter(user_token::Column::ExpiresAt.lt(now))
        .exec(db)
        .await?;
    Ok(())
}

async fn cleanup_old_emails(retention_days: u64, db: &DatabaseConnection) -> Result<(), DbErr> {
    let days = i64::try_from(retention_days).unwrap_or(30).max(1);
    let cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(days);
    email_message::Entity::delete_many()
        .filter(email_message::Column::CreatedAt.lt(cutoff))
        .exec(db)
        .await?;
    Ok(())
}

/// Clean up old completed and failed jobs along with their executions
async fn cleanup_old_jobs(config: &CleanupConfig, db: &DatabaseConnection) -> Result<(), DbErr> {
    let now = chrono::Utc::now().naive_utc();

    // Calculate cutoff times
    let completed_cutoff = now
        - chrono::Duration::seconds(
            config
                .completed_retention_seconds
                .try_into()
                .unwrap_or(7200),
        );
    let failed_cutoff = now
        - chrono::Duration::seconds(
            config
                .failed_retention_seconds
                .try_into()
                .unwrap_or(172_800),
        );

    // Clean up completed jobs
    cleanup_jobs_by_status(
        db,
        &[JobStatus::Completed],
        completed_cutoff,
        config.batch_size,
    )
    .await?;

    // Clean up failed jobs (including timed out jobs)
    cleanup_jobs_by_status(db, &[JobStatus::Failed], failed_cutoff, config.batch_size).await?;

    Ok(())
}

/// Clean up jobs with specific statuses older than the cutoff time
async fn cleanup_jobs_by_status(
    db: &DatabaseConnection,
    statuses: &[JobStatus],
    cutoff_time: chrono::NaiveDateTime,
    batch_size: usize,
) -> Result<(), DbErr> {
    loop {
        // Find a batch of old jobs to delete
        let old_jobs = JobEntity::find()
            .filter(job::Column::Status.is_in(statuses.iter().copied()))
            .filter(job::Column::CreatedAt.lte(cutoff_time))
            .order_by_asc(job::Column::CreatedAt)
            .limit(batch_size as u64)
            .all(db)
            .await?;

        if old_jobs.is_empty() {
            break; // No more jobs to clean up
        }

        let job_ids: Vec<uuid::Uuid> = old_jobs.iter().map(|job| job.id).collect();
        let batch_count = job_ids.len();

        // Delete the jobs
        JobEntity::delete_many()
            .filter(job::Column::Id.is_in(job_ids))
            .exec(db)
            .await?;

        debug!("🧹 Deleted batch of {} old jobs", batch_count);

        // Small delay between batches to avoid overwhelming the database
        sleep(Duration::from_millis(100)).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        jobs::{Job, JobError},
    };
    use std::collections::HashMap;

    /// An app's own job type — not something the framework registers.
    struct AppJob;
    impl Job<()> for AppJob {
        type Arguments = ();
        fn name() -> &'static str {
            "an_app_job"
        }
        async fn execute(_: &App<()>, _: Self::Arguments) -> Result<(), JobError> {
            Ok(())
        }
    }

    fn workers(jobs: &[&str]) -> WorkersConfig {
        let mut map = HashMap::new();
        map.insert(
            "default".to_string(),
            WorkerQueueConfig {
                jobs: jobs.iter().map(ToString::to_string).collect(),
                count: 1,
                job_timeout: None,
                max_retries: None,
                base_retry_delay_seconds: None,
                retry_backoff_multiplier: None,
            },
        );
        WorkersConfig { workers: map }
    }

    #[test]
    fn a_builtin_job_type_missing_from_the_config_is_adopted_rather_than_fatal() {
        // The case that matters: a framework upgrade adds a built-in job type,
        // and every existing deployment's config predates it. Panicking there
        // would stop them booting for something the app author never wrote.
        let mut registry = JobRegistry::<()>::new();
        crate::boot::register_builtin_jobs(&mut registry);

        let mut config = workers(&[]);
        let fallback = verify_job_types_have_workers(&config, &registry);
        assert!(!fallback.is_empty());

        adopt_into_default_pool(&mut config, fallback);
        let adopted = &config.workers["default"].jobs;
        // Every built-in ends up somewhere it will actually be processed —
        // warning about them without this would be worse than the panic, since
        // the jobs would pile up silently.
        for name in crate::boot::builtin_job_names() {
            assert!(adopted.iter().any(|j| j == name), "{name} was not adopted");
        }
    }

    #[test]
    fn an_apps_own_unlisted_job_type_still_panics() {
        // This is the bug the check exists for: someone registered a job and
        // forgot the worker pool, so it would never run.
        let mut registry = JobRegistry::<()>::new();
        crate::boot::register_builtin_jobs(&mut registry);
        registry.register_job::<AppJob>();

        let covered: Vec<&str> = crate::boot::builtin_job_names().into_iter().collect();
        let config = workers(&covered);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            verify_job_types_have_workers(&config, &registry)
        }));
        assert!(result.is_err(), "an unlisted app job type must panic");
    }

    #[test]
    fn a_fully_configured_deployment_adopts_nothing() {
        let mut registry = JobRegistry::<()>::new();
        crate::boot::register_builtin_jobs(&mut registry);
        let covered: Vec<&str> = crate::boot::builtin_job_names().into_iter().collect();
        assert!(verify_job_types_have_workers(&workers(&covered), &registry).is_empty());
    }

    #[test]
    fn adoption_creates_a_pool_when_the_config_declares_none() {
        let mut config = WorkersConfig {
            workers: HashMap::new(),
        };
        adopt_into_default_pool(&mut config, vec!["some_builtin"]);
        assert_eq!(config.workers["default"].jobs, vec!["some_builtin"]);
        // A pool with zero workers would adopt the job and never run it.
        assert!(config.workers["default"].count >= 1);
    }
}
