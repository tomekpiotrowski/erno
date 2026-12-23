//! Subsystem health snapshot wire types for Erno applications.
//!
//! These are the signals a generic monitoring tool cannot produce, because they
//! require knowing how Erno works: that jobs move through a `pending →
//! running → completed` lifecycle, that a `running` row older than its timeout
//! means a worker died, that `sync_push_queue` backing up means clients are
//! about to see stale data.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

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
    #[serde(deserialize_with = "utc_with_or_without_zone")]
    pub reported_at: DateTime<Utc>,
    /// Background job queue.
    pub jobs: JobHealth,
    /// Offline sync fan-out.
    pub sync: SyncHealth,
    /// Connection pool.
    pub database: DatabaseHealth,
    /// Live push connections.
    pub websocket: WebSocketHealth,
}

/// Read a time with a zone, or a zoneless one as UTC.
///
/// Applications on Erno 0.5 or older send `reported_at` without a zone. One
/// collector watches every application, and they upgrade one at a time, so it
/// must keep reading both.
fn utc_with_or_without_zone<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&text)
        .map(|time| time.with_timezone(&Utc))
        .or_else(|_| text.parse::<NaiveDateTime>().map(|time| time.and_utc()))
        .map_err(serde::de::Error::custom)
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

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use lets_expect::lets_expect;
    use serde_json::{json, Value};

    use super::HealthSnapshot;

    fn snapshot(reported_at: &str) -> Value {
        json!({
            "instance": "web-1",
            "release": null,
            "environment": "production",
            "reported_at": reported_at,
            "jobs": {"pending": 0, "pending_retry": 0, "running": 0, "failed_last_hour": 0, "oldest_pending_age_seconds": null, "stuck_running": 0},
            "sync": {"push_queue_depth": 0, "oldest_push_age_seconds": null},
            "database": {"pool_size": 1, "pool_idle": 1},
            "websocket": {"connections": 0}
        })
    }

    fn reported_at(text: &str) -> Option<DateTime<Utc>> {
        serde_json::from_value::<HealthSnapshot>(snapshot(text))
            .ok()
            .map(|s| s.reported_at)
    }

    fn utc(text: &str) -> Option<DateTime<Utc>> {
        Some(text.parse().unwrap())
    }

    lets_expect! {
        expect(reported_at(text)) {
            when(text = "2026-12-23T20:03:18.5Z") as utc { to equal(utc("2026-12-23T20:03:18.5Z")) }
            when(text = "2026-12-23T21:03:18.5+01:00") as another_zone { to equal(utc("2026-12-23T20:03:18.5Z")) }
            when(text = "2026-12-23T20:03:18.5") as no_zone_from_an_older_erno { to equal(utc("2026-12-23T20:03:18.5Z")) }
            when(text = "yesterday") as not_a_time { to be_none }
        }
    }
}
