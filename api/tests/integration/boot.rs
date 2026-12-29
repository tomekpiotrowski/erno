use std::sync::{Arc, Mutex};

use axum::Router;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

use erno::app::App;
use erno::database::migrations::Migrator;
use erno::database::models::user::{Column, Entity as User};
use erno::environment::Environment;
use erno_test_utils::{no_fixtures, setup_test, test_boot, verified_user};

fn empty_router(_app: App) -> Router {
    Router::new()
}

#[tokio::test]
async fn runs_once_with_the_app_before_serving() {
    let seen: Arc<Mutex<Vec<Environment>>> = Arc::default();
    let record = seen.clone();
    let boot = test_boot(empty_router).on_start(move |app: App| {
        let record = record.clone();
        async move {
            // The database is usable from the hook.
            verified_user(&app.db, "started@example.com", "password123").await;
            record.lock().unwrap().push(app.environment);
            Ok(())
        }
    });

    let test = setup_test::<Migrator, _>(boot, no_fixtures).await;

    assert_eq!(*seen.lock().unwrap(), vec![Environment::Test]);
    let started = User::find()
        .filter(Column::Email.eq("started@example.com"))
        .count(&test.db)
        .await
        .unwrap();
    assert_eq!(started, 1);
}

#[tokio::test]
#[should_panic(expected = "device bus unreachable")]
async fn an_error_refuses_the_boot() {
    let boot = test_boot(empty_router)
        .on_start(|_app: App| async { Err("device bus unreachable".to_string()) });

    setup_test::<Migrator, _>(boot, no_fixtures).await;
}

#[tokio::test]
async fn boots_without_a_hook() {
    let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;

    assert_eq!(test.server.get("/liveness").await.status_code(), 200);
}
