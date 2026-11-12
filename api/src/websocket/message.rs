use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Request {
    Version,
    /// Attach an active share to this connection. The raw link token is sent
    /// here — post-connect, over the socket — rather than in the upgrade URL,
    /// so it never lands in access logs or browser history.
    SubscribeShare {
        token: String,
    },
    /// Detach a share from this connection (e.g. the shared view was closed).
    UnsubscribeShare {
        share_id: Uuid,
    },
    /// A request for the application's own handler
    /// ([`BootConfig::on_websocket_request`](crate::boot::BootConfig::on_websocket_request)).
    ///
    /// On the wire this is one JSON object: `"type": "application"` plus the
    /// application's own keys. The handler receives the object without
    /// `type`, so applications route on a key of their own (for example `name`).
    Application(Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Response {
    Version {
        version: String,
    },
    Ok,
    Error {
        error: String,
    },
    /// Successful `SubscribeShare`: the connection now receives push events
    /// covered by this share. `share_id` is the handle for `UnsubscribeShare`.
    ShareSubscribed {
        share_id: Uuid,
        entity_type: String,
        entity_id: Uuid,
    },
    /// The application handler's answer: a JSON object, sent with
    /// `"type": "application"` added to its own keys.
    Application(Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Broadcast {
    /// A share was granted to this connection's user while connected; the
    /// connection already receives push events for it — no reconnect needed.
    ShareGranted {
        share_id: Uuid,
        entity_type: String,
        entity_id: Uuid,
    },
    /// A share held by this connection was revoked; the client should drop
    /// any locally held data for it.
    ShareRevoked { share_id: Uuid },
    /// A broadcast of the application's own, or a sync change event (which
    /// carries an `entity_type` key). A JSON object, sent with
    /// `"type": "application"` added to its own keys.
    Application(Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Message {
    Request { request: Request, id: String },
    Response { response: Response, id: String },
    Broadcast { broadcast: Broadcast },
    Error { message: String },
}
