//! Subsystem health snapshot wire types for Erno applications.
//!
//! These are the signals a generic monitoring tool cannot produce, because they
//! require knowing how Erno works: that jobs move through a `pending →
//! running → completed` lifecycle, that a `running` row older than its timeout
//! means a worker died, that `sync_push_queue` backing up means clients are
//! about to see stale data.

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

/// A point-in-time reading of one application instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    /// Identifies the reporting process. Several instances report separately.
    pub instance: String,
    /// Application version.
    pub release: Option<String>,
    /// Deployment environment.
    pub environment: String,
    /// When the reading was taken, UTC.
    pub reported_at: NaiveDateTime,
    /// Background job queue.
    pub jobs: JobHealth,
    /// Offline sync fan-out.
    pub sync: SyncHealth,
    /// Connection pool.
    pub database: DatabaseHealth,
    /// Live push connections.
    pub websocket: WebSocketHealth,
}

/// Background job queue health.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobHealth {
    /// Waiting to run for the first time.
    pub pending: i64,
    /// Waiting to be retried after a transient failure.
    pub pending_retry: i64,
    /// Currently claimed by a worker.
    pub running: i64,
    /// Permanently failed in the last hour.
    pub failed_last_hour: i64,
    /// Age of the oldest waiting job.
    pub oldest_pending_age_seconds: Option<i64>,
    /// Claimed but not updated for longer than the configured timeout.
    pub stuck_running: i64,
}

/// Sync fan-out health.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncHealth {
    /// Rows waiting to be pushed to connected clients.
    pub push_queue_depth: i64,
    /// Age of the oldest unpushed row.
    pub oldest_push_age_seconds: Option<i64>,
}

/// Connection pool health.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DatabaseHealth {
    /// Connections currently open.
    pub pool_size: u32,
    /// Connections currently idle.
    pub pool_idle: u32,
}

/// Live connection health.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebSocketHealth {
    /// Users with at least one open socket.
    pub connections: i64,
}
