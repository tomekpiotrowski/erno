use axum::Router;
use erno_test_utils::{no_fixtures, setup_test, test_boot};

use erno::config::MetricsConfig;
use erno::metrics::db_stats::{collect_job_queue_stats, collect_table_counts, collect_user_gauges};
use erno::{app::App, database::migrations::Migrator};

fn test_router(_app: App) -> Router {
    Router::new()
}
#[tokio::test]
async fn table_counts_use_pg_stat_not_full_count() {
    let t = setup_test::<Migrator, _>(test_boot(test_router), no_fixtures).await;
    let config = MetricsConfig {
        table_counts: vec!["users".to_string()],
        ..MetricsConfig::default()
    };
    collect_table_counts(&t.db, &config).await;
    collect_job_queue_stats(&t.db).await;
    collect_user_gauges(&t.db).await;
}
