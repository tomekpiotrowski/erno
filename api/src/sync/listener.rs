use std::error::Error;
use std::sync::Arc;

use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{json, to_string};
use sqlx::postgres::PgListener;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::database::models::sync_push_queue::{self, Entity as SyncPushQueue};
use crate::sync::registry::SyncRegistry;
use crate::websocket::connections::Connections;
use crate::websocket::message::{Broadcast, Message};

/// Start the sync push listener. Wakes on NOTIFY from the `sync_push_queue`
/// trigger, evaluates which connections may read each changed entity via the
/// `SyncRegistry` (each connection's `Principal` carries its user and any
/// active shares), fans out targeted WebSocket messages, then deletes
/// processed rows from the queue.
pub async fn start_sync_listener(
    db: DatabaseConnection,
    connections: Connections,
    registry: Arc<SyncRegistry>,
) {
    loop {
        if let Err(e) = listen_loop(&db, &connections, &registry).await {
            error!("Sync listener error: {}, restarting in 5s...", e);
        } else {
            warn!("Sync listener exited normally, restarting...");
        }
        sleep(Duration::from_secs(5)).await;
    }
}

async fn listen_loop(
    db: &DatabaseConnection,
    connections: &Connections,
    registry: &SyncRegistry,
) -> Result<(), Box<dyn Error>> {
    let sqlx_pool = db.get_postgres_connection_pool();

    let mut listener = PgListener::connect_with(sqlx_pool).await?;
    listener.listen("sync_new_event").await?;

    info!("Sync listener started");

    // Rows left in the queue by a previous crash are processed straight away.
    // This gives at-least-once delivery (duplicate events on a crash mid-batch)
    // rather than silent loss.
    drain_queue(db, connections, registry).await?;

    loop {
        listener.recv().await?;
        drain_queue(db, connections, registry).await?;
    }
}

/// Push every queued change to the connections allowed to read it, then empty the queue.
///
/// The whole queue is read on every wake, with no "last sequence seen" mark.
/// Sequence numbers are handed out when a row is written, but rows become
/// visible when their transaction commits, so a lower number can appear after
/// a higher one was already pushed. A mark would skip that row until restart.
/// Processed rows are deleted, so reading everything never repeats work.
///
/// Returns the number of queue rows processed.
async fn drain_queue(
    db: &DatabaseConnection,
    connections: &Connections,
    registry: &SyncRegistry,
) -> Result<usize, DbErr> {
    let events = SyncPushQueue::find()
        .order_by_asc(sync_push_queue::Column::SyncSeq)
        .all(db)
        .await?;

    if events.is_empty() {
        return Ok(0);
    }

    debug!("Sync listener draining {} queued events", events.len());

    // Snapshot connections once per batch. Each entry carries its
    // Principal (user + pre-resolved active shares), so the per-event
    // policy evaluation below is entirely in-memory.
    let conns = connections.snapshot().await;

    let mut processed_ids: Vec<Uuid> = Vec::with_capacity(events.len());

    for event in &events {
        let seq = event.sync_seq;
        processed_ids.push(event.id);

        let payload = json!({
            "entity_type": event.entity_type,
            "entity_id":   event.entity_id,
            "sync_seq":    event.sync_seq,
            "operation":   event.operation,
            "snapshot":    event.snapshot,
        });

        let msg = Message::Broadcast {
            broadcast: Broadcast::Application(payload),
        };

        let Ok(serialized) = to_string(&msg) else {
            error!("Failed to serialize sync event seq={}", seq);
            continue;
        };

        // Send only to connections whose principal's policy permits
        // reading this entity (ownership or an active share).
        for (connection_id, principal, sender) in &conns {
            if registry.can_principal_read(&event.entity_type, &event.snapshot, principal) {
                debug!(
                    "Pushing sync event seq={} to connection {} (policy allowed)",
                    seq, connection_id
                );
                let _ = sender.send(serialized.clone());
            }
        }
    }

    // Delete processed rows — the queue is transient; delta sync uses entity tables directly.
    let processed = processed_ids.len();
    SyncPushQueue::delete_many()
        .filter(sync_push_queue::Column::Id.is_in(processed_ids))
        .exec(db)
        .await?;

    Ok(processed)
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Select, Set};
    use serde_json::{from_str, json, Value};
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
    use uuid::Uuid;

    use super::drain_queue;
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::database::models::sync_push_queue::{ActiveModel, Entity as SyncPushQueue};
    use crate::database::models::user;
    use crate::policy::Policy;
    use crate::share::principal::Principal;
    use crate::sync::from_user::FromUser;
    use crate::sync::registry::SyncRegistry;
    use crate::sync::syncable::Syncable;
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};

    /// A synced record that exists only as queue snapshots; no table is needed
    /// because the listener reads snapshots, never the record's own table.
    mod note {
        use sea_orm::entity::prelude::*;
        use serde::{Deserialize, Serialize};

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
        #[sea_orm(table_name = "notes")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: Uuid,
            pub user_id: Uuid,
            pub sync_seq: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub struct NotePolicy {
        user_id: Uuid,
    }

    impl FromUser for NotePolicy {
        fn from_user(user: &user::Model) -> Self {
            Self { user_id: user.id }
        }
    }

    impl Policy<note::Entity> for NotePolicy {
        fn can_read(&self, note: &note::Model) -> bool {
            note.user_id == self.user_id
        }

        fn readable(&self, query: Select<note::Entity>) -> Select<note::Entity> {
            query
        }
    }

    impl Syncable for note::Entity {
        type Policy = NotePolicy;

        fn entity_type() -> &'static str {
            "notes"
        }

        fn sync_seq_column() -> note::Column {
            note::Column::SyncSeq
        }

        fn sync_seq(model: &note::Model) -> i64 {
            model.sync_seq
        }
    }

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    async fn queue_note(db: &DatabaseConnection, owner: Uuid, sync_seq: i64) {
        let id = Uuid::new_v4();
        ActiveModel {
            id: Set(Uuid::new_v4()),
            entity_type: Set("notes".to_string()),
            entity_id: Set(id),
            sync_seq: Set(sync_seq),
            operation: Set("insert".to_string()),
            snapshot: Set(json!({ "id": id, "user_id": owner, "sync_seq": sync_seq })),
            created_at: Set(Utc::now().naive_utc()),
        }
        .insert(db)
        .await
        .expect("queue a note change");
    }

    /// Sequence numbers of the changes pushed to a connection so far.
    fn pushed(receiver: &mut UnboundedReceiver<String>) -> Vec<i64> {
        let mut sequences = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            let message: Value = from_str(&message).expect("pushed message is JSON");
            sequences.push(message["broadcast"]["sync_seq"].as_i64().expect("sync_seq"));
        }
        sequences
    }

    struct Listening {
        test: TestUtils,
        registry: SyncRegistry,
        owner: user::Model,
        owner_receiver: UnboundedReceiver<String>,
        stranger_receiver: UnboundedReceiver<String>,
    }

    async fn listening() -> Listening {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let owner = verified_user(&test.db, "owner@example.com", "password123").await;
        let stranger = verified_user(&test.db, "stranger@example.com", "password123").await;
        let (owner_sender, owner_receiver) = unbounded_channel();
        let (stranger_sender, stranger_receiver) = unbounded_channel();
        test.websocket_connections
            .register_connection(Principal::from_user_model(owner.clone()), owner_sender)
            .await;
        test.websocket_connections
            .register_connection(Principal::from_user_model(stranger), stranger_sender)
            .await;
        Listening {
            test,
            registry: SyncRegistry::new().register::<note::Entity>(),
            owner,
            owner_receiver,
            stranger_receiver,
        }
    }

    impl Listening {
        async fn drain(&self) -> usize {
            drain_queue(
                &self.test.db,
                &self.test.websocket_connections,
                &self.registry,
            )
            .await
            .expect("drain the queue")
        }
    }

    #[tokio::test]
    async fn empty_queue_pushes_nothing() {
        let mut listening = listening().await;

        assert_eq!(listening.drain().await, 0);
        assert!(pushed(&mut listening.owner_receiver).is_empty());
    }

    #[tokio::test]
    async fn pushes_queued_changes_in_sequence_order_and_empties_the_queue() {
        let mut listening = listening().await;
        queue_note(&listening.test.db, listening.owner.id, 12).await;
        queue_note(&listening.test.db, listening.owner.id, 11).await;

        assert_eq!(listening.drain().await, 2);

        assert_eq!(pushed(&mut listening.owner_receiver), vec![11, 12]);
        let left = SyncPushQueue::find()
            .count(&listening.test.db)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn pushes_only_to_connections_allowed_to_read() {
        let mut listening = listening().await;
        queue_note(&listening.test.db, listening.owner.id, 1).await;

        listening.drain().await;

        assert_eq!(pushed(&mut listening.owner_receiver), vec![1]);
        assert!(pushed(&mut listening.stranger_receiver).is_empty());
    }

    #[tokio::test]
    async fn unregistered_record_types_are_dropped_without_a_push() {
        let mut listening = listening().await;
        listening.registry = SyncRegistry::new();
        queue_note(&listening.test.db, listening.owner.id, 1).await;

        assert_eq!(listening.drain().await, 1);
        assert!(pushed(&mut listening.owner_receiver).is_empty());
    }

    /// A transaction that took its number early but committed late shows up
    /// with a lower number than one already pushed.
    #[tokio::test]
    async fn pushes_a_change_that_appears_late_with_a_lower_sequence() {
        let mut listening = listening().await;
        queue_note(&listening.test.db, listening.owner.id, 20).await;
        listening.drain().await;
        assert_eq!(pushed(&mut listening.owner_receiver), vec![20]);

        queue_note(&listening.test.db, listening.owner.id, 19).await;

        assert_eq!(listening.drain().await, 1);
        assert_eq!(pushed(&mut listening.owner_receiver), vec![19]);
    }
}
