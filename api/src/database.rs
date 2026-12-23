use sea_orm::{ConnectOptions, DatabaseConnection, DbErr};
use sea_orm_migration::MigratorTrait;
use tokio::sync::oneshot;
use tracing::debug;

use crate::config::DatabaseConfig;

pub mod migrations;
/// SeaORM models for Erno-owned tables (users, jobs, sync queue, …).
///
/// Apps implementing `FromUser` need `user::Model` from here.
pub mod models;

pub async fn setup_database<AppMigrator: MigratorTrait>(
    db_config: &DatabaseConfig,
) -> (DatabaseConnection, oneshot::Receiver<Result<(), DbErr>>) {
    let connection = setup_database_connection(db_config).await;
    let migrations_connection = connection.clone();

    let (sender, receiver) = oneshot::channel();

    tokio::spawn(async move {
        let migration_result = AppMigrator::up(&migrations_connection, None).await;
        let _ = sender.send(migration_result);
    });

    (connection, receiver)
}

pub async fn setup_database_connection(db_config: &DatabaseConfig) -> DatabaseConnection {
    let mut options = ConnectOptions::new(db_config.url.clone());

    options
        .sqlx_logging(false)
        .max_connections(db_config.pool_size)
        .connect_timeout(std::time::Duration::from_secs(10))
        .acquire_timeout(std::time::Duration::from_secs(10))
        .idle_timeout(std::time::Duration::from_secs(300));

    debug!("Connecting to database");

    sea_orm::Database::connect(options)
        .await
        .expect("Failed to connect to the database")
}
