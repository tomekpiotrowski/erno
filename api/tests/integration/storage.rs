use axum::Router;
use bytes::Bytes;
use erno_test_utils::{no_fixtures, setup_test, test_boot};
use sea_orm::EntityTrait;
use uuid::Uuid;

use erno::storage::{file, file_attachment, FileStorage};
use erno::{app::App, database::migrations::Migrator};

fn no_router(_app: App) -> Router {
    Router::new()
}

#[tokio::test]
async fn test_store_creates_file_record() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let storage = FileStorage::mock();

    let file = storage
        .store(
            &t.db,
            "hello.txt",
            Some("text/plain"),
            Bytes::from("hello world"),
        )
        .await
        .unwrap();

    assert_eq!(file.filename, "hello.txt");
    assert_eq!(file.content_type.as_deref(), Some("text/plain"));
    assert_eq!(file.byte_size, 11);
    assert!(!file.checksum.is_empty());

    let stored = file::Entity::find_by_id(file.id).one(&t.db).await.unwrap();
    assert!(stored.is_some());
}

#[tokio::test]
async fn test_attach_creates_attachment_record() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let storage = FileStorage::mock();

    let file = storage
        .store(
            &t.db,
            "photo.jpg",
            Some("image/jpeg"),
            Bytes::from("fake image"),
        )
        .await
        .unwrap();

    let record_id = Uuid::new_v4();
    let attachment = storage
        .attach(&t.db, file.id, "avatar", "user", record_id)
        .await
        .unwrap();

    assert_eq!(attachment.name, "avatar");
    assert_eq!(attachment.record_type, "user");
    assert_eq!(attachment.record_id, record_id);
    assert_eq!(attachment.file_id, file.id);
}

#[tokio::test]
async fn test_detach_removes_attachment_and_orphaned_file() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let storage = FileStorage::mock();

    let file = storage
        .store(
            &t.db,
            "doc.pdf",
            Some("application/pdf"),
            Bytes::from("pdf content"),
        )
        .await
        .unwrap();
    let file_id = file.id;
    let record_id = Uuid::new_v4();

    storage
        .attach(&t.db, file_id, "document", "post", record_id)
        .await
        .unwrap();
    storage
        .detach(&t.db, "document", "post", record_id)
        .await
        .unwrap();

    let remaining_attachment = file_attachment::Entity::find().one(&t.db).await.unwrap();
    assert!(remaining_attachment.is_none());

    let remaining_file = file::Entity::find_by_id(file_id).one(&t.db).await.unwrap();
    assert!(remaining_file.is_none(), "orphaned file should be deleted");
}

#[tokio::test]
async fn test_detach_keeps_file_when_other_attachments_exist() {
    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let storage = FileStorage::mock();

    let file = storage
        .store(
            &t.db,
            "shared.png",
            Some("image/png"),
            Bytes::from("image data"),
        )
        .await
        .unwrap();
    let file_id = file.id;

    let record_a = Uuid::new_v4();
    let record_b = Uuid::new_v4();
    storage
        .attach(&t.db, file_id, "thumbnail", "post", record_a)
        .await
        .unwrap();
    storage
        .attach(&t.db, file_id, "thumbnail", "post", record_b)
        .await
        .unwrap();

    storage
        .detach(&t.db, "thumbnail", "post", record_a)
        .await
        .unwrap();

    let remaining_file = file::Entity::find_by_id(file_id).one(&t.db).await.unwrap();
    assert!(
        remaining_file.is_some(),
        "file should be kept while other attachments exist"
    );
}

#[tokio::test]
async fn test_detach_all_for_record_removes_every_attachment() {
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};

    let t = setup_test::<Migrator, _>(test_boot(no_router), no_fixtures).await;
    let storage = FileStorage::mock();
    let user_id = Uuid::new_v4();

    // Two differently-named attachments on the same user record.
    let avatar = storage
        .store(&t.db, "avatar.png", Some("image/png"), Bytes::from("a"))
        .await
        .unwrap();
    let doc = storage
        .store(&t.db, "doc.pdf", Some("application/pdf"), Bytes::from("d"))
        .await
        .unwrap();
    storage
        .attach(&t.db, avatar.id, "avatar", "user", user_id)
        .await
        .unwrap();
    storage
        .attach(&t.db, doc.id, "document", "user", user_id)
        .await
        .unwrap();

    storage
        .detach_all_for_record(&t.db, "user", user_id)
        .await
        .unwrap();

    // All attachments for the user and both orphaned files are gone.
    assert_eq!(
        file_attachment::Entity::find()
            .filter(file_attachment::Column::RecordId.eq(user_id))
            .count(&t.db)
            .await
            .unwrap(),
        0
    );
    assert!(file::Entity::find_by_id(avatar.id)
        .one(&t.db)
        .await
        .unwrap()
        .is_none());
    assert!(file::Entity::find_by_id(doc.id)
        .one(&t.db)
        .await
        .unwrap()
        .is_none());
}

/// Asking for S3 from a build without it must stop the boot with the
/// reason, not fall back to another backend and scatter files.
#[cfg(not(feature = "s3"))]
#[test]
#[should_panic(expected = "needs the erno crate built with its `s3` feature")]
fn s3_backend_without_the_s3_feature_refuses_to_start() {
    use erno::config::{StorageBackend, StorageConfig};

    FileStorage::from_config(&StorageConfig {
        backend: StorageBackend::S3,
        local_path: None,
        s3: None,
    });
}

#[test]
fn local_backend_needs_no_feature() {
    use erno::config::{StorageBackend, StorageConfig};

    let storage = FileStorage::from_config(&StorageConfig {
        backend: StorageBackend::Local,
        local_path: Some("./storage".to_string()),
        s3: None,
    });

    assert!(matches!(storage, FileStorage::Local(_)));
}
