use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde_json::{json, to_string};
use sqlx::postgres::PgListener;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{interval, sleep, Duration};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::database::models::sync_push_queue::{self, Entity as SyncPushQueue};
use crate::share::principal::Principal;
use crate::shutdown::Shutdown;
use crate::sync::registry::SyncRegistry;
use crate::websocket::connections::{ConnectionId, Connections};
use crate::websocket::message::{Broadcast, Message};

const SYNC_DRAIN_BATCH_LIMIT: u64 = 500;
/// How long rows stay in `sync_push_queue` so every replica can fan them out
/// before periodic retention cleanup prunes them.
const QUEUE_RETENTION_SECS: i64 = 120;
/// Keep seen IDs longer than `QUEUE_RETENTION_SECS` so a row is pruned from
/// PostgreSQL before a replica forgets it has already fanned it out.
const SEEN_RETENTION: Duration = Duration::from_secs(300);
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// Per-replica fanout cursor tracking which `sync_push_queue` rows this
/// process has already delivered to its local WebSocket connections.
///
/// Rows are NOT deleted immediately by `drain_queue` so multiple API replicas
/// all observe every queued change. Retention cleanup deletes expired rows
/// after `QUEUE_RETENTION_SECS`.
#[derive(Default)]
pub(crate) struct SyncCursor {
    seen: HashMap<Uuid, Instant>,
}

impl SyncCursor {
    fn prune_expired(&mut self) {
        let now = Instant::now();
        self.seen
            .retain(|_, seen_at| now.saturating_duration_since(*seen_at) < SEEN_RETENTION);
    }

    async fn seed_existing(&mut self, db: &DatabaseConnection) -> Result<(), DbErr> {
        let now = Instant::now();
        let existing = SyncPushQueue::find()
            .order_by_asc(sync_push_queue::Column::SyncSeq)
            .all(db)
            .await?;
        for row in existing {
            self.seen.insert(row.id, now);
        }
        Ok(())
    }
}

/// Start the sync push listener. Wakes on NOTIFY from the `sync_push_queue`
/// trigger, evaluates which local connections may read each changed entity via
/// the `SyncRegistry` (each connection's `Principal` carries its user and any
/// active shares), and fans out targeted WebSocket messages without deleting
/// rows out from under other API replicas.
pub async fn start_sync_listener(
    db: DatabaseConnection,
    connections: Connections,
    registry: Arc<SyncRegistry>,
    mut shutdown: Shutdown,
) {
    let mut cursor = SyncCursor::default();
    if let Err(e) = cursor.seed_existing(&db).await {
        warn!("Sync listener could not seed initial cursor: {e}");
    }

    loop {
        if shutdown.is_shutting_down() {
            return;
        }
        match listen_loop(&db, &connections, &registry, &mut cursor, &mut shutdown).await {
            Ok(()) if shutdown.is_shutting_down() => return,
            Ok(()) => warn!("Sync listener exited normally, restarting..."),
            Err(e) => error!("Sync listener error: {}, restarting in 5s...", e),
        }
        tokio::select! {
            () = sleep(Duration::from_secs(5)) => {}
            () = shutdown.recv() => return,
        }
    }
}

async fn listen_loop(
    db: &DatabaseConnection,
    connections: &Connections,
    registry: &SyncRegistry,
    cursor: &mut SyncCursor,
    shutdown: &mut Shutdown,
) -> Result<(), Box<dyn Error>> {
    let sqlx_pool = db.get_postgres_connection_pool();

    let mut listener = PgListener::connect_with(sqlx_pool).await?;
    listener.listen("sync_new_event").await?;

    info!("Sync listener started");

    while drain_queue(db, connections, registry, cursor).await? >= SYNC_DRAIN_BATCH_LIMIT as usize {
    }

    let mut prune_tick = interval(PRUNE_INTERVAL);
    prune_tick.tick().await;

    loop {
        tokio::select! {
            () = shutdown.recv() => return Ok(()),
            _ = prune_tick.tick() => {
                if let Err(e) = prune_expired_queue_rows(db).await {
                    warn!("Failed to prune expired sync_push_queue rows: {e}");
                }
                cursor.prune_expired();
            }
            res = listener.recv() => {
                res?;
                while drain_queue(db, connections, registry, cursor).await? >= SYNC_DRAIN_BATCH_LIMIT as usize {}
            }
        }
    }
}

/// Delete `sync_push_queue` rows older than the multi-replica retention window.
/// Idempotent across replicas.
pub(crate) async fn prune_expired_queue_rows(db: &DatabaseConnection) -> Result<u64, DbErr> {
    let cutoff = Utc::now().naive_utc() - chrono::Duration::seconds(QUEUE_RETENTION_SECS);
    let res = SyncPushQueue::delete_many()
        .filter(sync_push_queue::Column::CreatedAt.lt(cutoff))
        .exec(db)
        .await?;
    Ok(res.rows_affected)
}

/// Push every unseen queued change to the local connections allowed to read it.
///
/// Tracks delivered row IDs in `cursor` rather than deleting rows immediately
/// so multiple API replicas all fan out every change to their own WebSockets,
/// and so late-committing rows with a lower `sync_seq` are never skipped.
///
/// Each pushed message carries `"owned"` (whether the signed-in user owns read
/// access independently of shares) and `"share_ids"` (which active shares on
/// that connection matched), so clients route private sync updates and shared
/// views cleanly without cross-contamination.
///
/// If a connection's bounded outbound queue is full, that slow connection is
/// disconnected so the client reconnects and catches up via delta sync rather
/// than silently staying stale.
async fn drain_queue(
    db: &DatabaseConnection,
    connections: &Connections,
    registry: &SyncRegistry,
    cursor: &mut SyncCursor,
) -> Result<usize, DbErr> {
    cursor.prune_expired();

    let mut query = SyncPushQueue::find().order_by_asc(sync_push_queue::Column::SyncSeq);
    if !cursor.seen.is_empty() {
        let seen_ids: Vec<Uuid> = cursor.seen.keys().copied().collect();
        query = query.filter(sync_push_queue::Column::Id.is_not_in(seen_ids));
    }
    let events = query.limit(SYNC_DRAIN_BATCH_LIMIT).all(db).await?;

    if events.is_empty() {
        return Ok(0);
    }

    debug!("Sync listener draining {} queued events", events.len());

    let conns = connections.snapshot().await;
    let now = Instant::now();
    let mut disconnect_ids: HashSet<ConnectionId> = HashSet::new();

    for event in &events {
        cursor.seen.insert(event.id, now);
        let seq = event.sync_seq;

        // Evaluate ownership vs active shares per connection so private sync
        // and shared views never cross-contaminate on the client.
        for (connection_id, principal, sender) in &conns {
            if disconnect_ids.contains(connection_id) {
                continue;
            }
            let owned = principal
                .user
                .as_ref()
                .is_some_and(|u| registry.can_user_read(&event.entity_type, &event.snapshot, u));
            let share_ids: Vec<Uuid> = principal
                .shares
                .iter()
                .filter(|share| {
                    let share_only = Principal {
                        user: None,
                        shares: vec![(*share).clone()],
                    };
                    registry.can_principal_read(&event.entity_type, &event.snapshot, &share_only)
                })
                .map(|share| share.id)
                .collect();

            if !owned && share_ids.is_empty() {
                continue;
            }

            let payload = json!({
                "entity_type": event.entity_type,
                "entity_id":   event.entity_id,
                "sync_seq":    event.sync_seq,
                "operation":   event.operation,
                "snapshot":    event.snapshot,
                "owned":       owned,
                "share_ids":   share_ids,
            });
            let msg = Message::Broadcast {
                broadcast: Broadcast::Application(payload),
            };
            let Ok(serialized) = to_string(&msg) else {
                error!("Failed to serialize sync event seq={}", seq);
                continue;
            };

            debug!(
                "Pushing sync event seq={} to connection {} (owned={}, shares={})",
                seq,
                connection_id,
                owned,
                share_ids.len()
            );

            match sender.try_send(serialized) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    warn!(
                        "Sync outbound queue full for connection {} at seq={}; disconnecting so client catches up via delta",
                        connection_id, seq
                    );
                    disconnect_ids.insert(*connection_id);
                }
                Err(TrySendError::Closed(_)) => {
                    disconnect_ids.insert(*connection_id);
                }
            }
        }
    }

    drop(conns);
    for id in disconnect_ids {
        connections.disconnect_connection(id).await;
    }

    Ok(events.len())
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Select, Set};
    use serde_json::{from_str, json, Value};
    use tokio::sync::mpsc::{channel, Receiver};
    use uuid::Uuid;

    use super::{drain_queue, prune_expired_queue_rows, SyncCursor};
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
    use crate::websocket::connections::Connections;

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
        queue_note_at(db, owner, sync_seq, Utc::now().naive_utc()).await;
    }

    async fn queue_note_at(
        db: &DatabaseConnection,
        owner: Uuid,
        sync_seq: i64,
        created_at: chrono::NaiveDateTime,
    ) {
        let id = Uuid::new_v4();
        ActiveModel {
            id: Set(Uuid::new_v4()),
            entity_type: Set("notes".to_string()),
            entity_id: Set(id),
            sync_seq: Set(sync_seq),
            operation: Set("insert".to_string()),
            snapshot: Set(json!({ "id": id, "user_id": owner, "sync_seq": sync_seq })),
            created_at: Set(created_at),
        }
        .insert(db)
        .await
        .expect("queue a note change");
    }

    /// Sequence numbers of the changes pushed to a connection so far.
    fn pushed(receiver: &mut Receiver<String>) -> Vec<i64> {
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
        owner_receiver: Receiver<String>,
        stranger_receiver: Receiver<String>,
        cursor: SyncCursor,
    }

    async fn listening() -> Listening {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let owner = verified_user(&test.db, "owner@example.com", "password123").await;
        let stranger = verified_user(&test.db, "stranger@example.com", "password123").await;
        let (owner_sender, owner_receiver) = channel(64);
        let (stranger_sender, stranger_receiver) = channel(64);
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
            cursor: SyncCursor::default(),
        }
    }

    impl Listening {
        async fn drain(&mut self) -> usize {
            drain_queue(
                &self.test.db,
                &self.test.websocket_connections,
                &self.registry,
                &mut self.cursor,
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
    async fn pushes_queued_changes_in_sequence_order_and_dedupes_per_replica() {
        let mut listening = listening().await;
        queue_note(&listening.test.db, listening.owner.id, 12).await;
        queue_note(&listening.test.db, listening.owner.id, 11).await;

        assert_eq!(listening.drain().await, 2);
        assert_eq!(pushed(&mut listening.owner_receiver), vec![11, 12]);

        // Draining a second time on the same replica does not re-send.
        assert_eq!(listening.drain().await, 0);
        assert!(pushed(&mut listening.owner_receiver).is_empty());
    }

    #[tokio::test]
    async fn two_replicas_both_receive_every_queued_change() {
        let mut replica_a = listening().await;

        // Second API replica with its own WebSocket registry and cursor.
        let replica_b_conns = Connections::new();
        let (b_sender, mut b_receiver) = channel(64);
        replica_b_conns
            .register_connection(
                Principal::from_user_model(replica_a.owner.clone()),
                b_sender,
            )
            .await;
        let mut replica_b_cursor = SyncCursor::default();

        queue_note(&replica_a.test.db, replica_a.owner.id, 42).await;

        // Replica A drains first — must not delete the row out from under B.
        assert_eq!(replica_a.drain().await, 1);
        assert_eq!(pushed(&mut replica_a.owner_receiver), vec![42]);

        // Replica B drains after A and still receives seq 42.
        let count_b = drain_queue(
            &replica_a.test.db,
            &replica_b_conns,
            &replica_a.registry,
            &mut replica_b_cursor,
        )
        .await
        .unwrap();
        assert_eq!(count_b, 1);
        assert_eq!(pushed(&mut b_receiver), vec![42]);
    }

    #[tokio::test]
    async fn slow_consumer_with_full_queue_is_disconnected() {
        let mut listening = listening().await;
        // Register a connection with capacity 1 and fill it.
        let (slow_tx, _slow_rx) = channel(1);
        let slow_id = listening
            .test
            .websocket_connections
            .register_connection(Principal::from_user_model(listening.owner.clone()), slow_tx)
            .await;

        queue_note(&listening.test.db, listening.owner.id, 1).await;
        queue_note(&listening.test.db, listening.owner.id, 2).await;
        listening.drain().await;

        // The slow connection was removed so its client reconnects and catches up.
        let remaining = listening.test.websocket_connections.snapshot().await;
        assert!(remaining.iter().all(|(id, _, _)| *id != slow_id));
    }

    #[tokio::test]
    async fn prune_expired_removes_only_rows_past_retention() {
        let listening = listening().await;
        let old = Utc::now().naive_utc() - chrono::Duration::seconds(300);
        let fresh = Utc::now().naive_utc();
        queue_note_at(&listening.test.db, listening.owner.id, 1, old).await;
        queue_note_at(&listening.test.db, listening.owner.id, 2, fresh).await;

        let pruned = prune_expired_queue_rows(&listening.test.db).await.unwrap();
        assert_eq!(pruned, 1);
        let left = SyncPushQueue::find()
            .count(&listening.test.db)
            .await
            .unwrap();
        assert_eq!(left, 1);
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
