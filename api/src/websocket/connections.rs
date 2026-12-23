use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::share::principal::{ActiveShare, Principal};
use crate::websocket::message::{Broadcast, Message as WsMessage, Request, Response};

pub type ConnectionId = Uuid;
pub type UserId = Uuid;
pub type ConnectionSender = mpsc::Sender<String>;

/// Bounded per-connection outbound queue capacity. Slow or stalled clients that
/// fill this buffer are dropped rather than exhausting server memory.
const OUTBOUND_QUEUE_CAPACITY: usize = 256;
/// Periodic WebSocket Ping interval to detect dead clients.
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// Answers one connection's `application` requests.
///
/// Built per connection by the WebSocket upgrade handler from the
/// application's [`WebSocketRequestHandler`](crate::app::WebSocketRequestHandler),
/// with the `App` already captured. Receives the connection's current
/// principal and the request body; `Ok` becomes an `application` response,
/// `Err` an `error` response.
pub type ApplicationRequestHandler =
    Arc<dyn Fn(Principal, Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

/// Validates a raw share link token (sent via the `subscribe-share` control
/// message) and resolves it to an active share. Constructed by the WebSocket
/// upgrade handler, which captures the database connection.
pub type ShareTokenValidator =
    Arc<dyn Fn(String) -> BoxFuture<'static, Option<ActiveShare>> + Send + Sync>;

struct ConnectionEntry {
    principal: Principal,
    sender: ConnectionSender,
}

#[derive(Clone)]
pub struct Connections {
    // Each connection carries the Principal it authenticated as. The principal
    // is mutated live on share grant/revoke/subscribe so push filtering always
    // reflects current access without reconnecting.
    connections: Arc<Mutex<HashMap<ConnectionId, ConnectionEntry>>>,
}

impl Default for Connections {
    fn default() -> Self {
        Self::new()
    }
}

impl Connections {
    #[must_use]
    pub fn new() -> Self {
        Self {
            connections: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Send an `application` broadcast to all connections of one user.
    ///
    /// `payload` must be a JSON object and must not carry an `entity_type`
    /// key: that key marks a sync change event on the client.
    pub async fn broadcast_to_user(&self, user_id: UserId, payload: Value) {
        if let Some(msg) = application_broadcast(payload) {
            self.send_to_user(user_id, msg).await;
        }
    }

    /// Send an `application` broadcast to all connections of authenticated users.
    ///
    /// Same payload rules as [`Self::broadcast_to_user`].
    pub async fn broadcast_to_all(&self, payload: Value) {
        if let Some(msg) = application_broadcast(payload) {
            self.send_to_all(msg).await;
        }
    }

    /// The principal a connection currently holds, or `None` once it has closed.
    async fn principal_of(&self, connection_id: ConnectionId) -> Option<Principal> {
        let connections = self.connections.lock().await;
        connections
            .get(&connection_id)
            .map(|entry| entry.principal.clone())
    }

    /// Send a message to all connections for a specific user
    pub async fn send_to_user(&self, user_id: UserId, message: String) {
        let connections = self.connections.lock().await;
        for (connection_id, entry) in connections.iter() {
            if entry.principal.user.as_ref().map(|u| u.id) == Some(user_id) {
                if let Err(e) = entry.sender.try_send(message.clone()) {
                    warn!(
                        "Dropping message to user {} connection {}: {:?}",
                        user_id, connection_id, e
                    );
                }
            }
        }
    }

    /// Send a message to all connections of authenticated users.
    ///
    /// Anonymous connections (share-link viewers) are excluded: app-wide
    /// broadcasts are addressed to users, and a share token only scopes
    /// access to the shared entities.
    pub async fn send_to_all(&self, message: String) {
        let connections = self.connections.lock().await;
        for (connection_id, entry) in connections.iter() {
            if entry.principal.user.is_none() {
                continue;
            }
            if let Err(e) = entry.sender.try_send(message.clone()) {
                warn!("Dropping message to connection {}: {:?}", connection_id, e);
            }
        }
    }

    /// Get the IDs of all currently connected (authenticated) users.
    pub async fn connected_user_ids(&self) -> Vec<Uuid> {
        let connections = self.connections.lock().await;
        let ids: HashSet<Uuid> = connections
            .values()
            .filter_map(|e| e.principal.user.as_ref().map(|u| u.id))
            .collect();
        ids.into_iter().collect()
    }

    /// Get count of connected (authenticated) users
    pub async fn user_count(&self) -> usize {
        self.connected_user_ids().await.len()
    }

    /// Get total count of connections (including anonymous ones)
    pub async fn connection_count(&self) -> usize {
        self.connections.lock().await.len()
    }

    /// Snapshot of all connections with their current principals.
    ///
    /// Used by the sync push listener to evaluate, per change event, which
    /// connections may read the changed entity. Principals carry pre-resolved
    /// shares, so the per-event evaluation stays in-memory.
    pub async fn snapshot(&self) -> Vec<(ConnectionId, Principal, ConnectionSender)> {
        let connections = self.connections.lock().await;
        connections
            .iter()
            .map(|(id, entry)| (*id, entry.principal.clone(), entry.sender.clone()))
            .collect()
    }

    /// Forcibly close a single WebSocket connection — e.g. when its bounded
    /// outbound queue overflows, so the client reconnects and catches up via
    /// delta sync instead of silently missing live pushes.
    pub async fn disconnect_connection(&self, connection_id: ConnectionId) {
        let mut connections = self.connections.lock().await;
        if connections.remove(&connection_id).is_some() {
            warn!(
                "Disconnecting slow/closed WebSocket connection {}",
                connection_id
            );
        }
    }

    /// Forcibly close all of a user's WebSocket connections — e.g. on account
    /// deletion, so a deleted user's live sockets don't linger. Dropping the
    /// per-connection senders ends each connection's outgoing task, which
    /// closes the socket.
    pub async fn disconnect_user(&self, user_id: UserId) {
        let mut connections = self.connections.lock().await;
        let ids: Vec<ConnectionId> = connections
            .iter()
            .filter(|(_, entry)| entry.principal.user.as_ref().map(|u| u.id) == Some(user_id))
            .map(|(id, _)| *id)
            .collect();
        let count = ids.len();
        for id in &ids {
            connections.remove(id);
        }
        drop(connections);
        if count > 0 {
            info!(
                "Disconnecting {} WebSocket connection(s) for user {}",
                count, user_id
            );
        }
    }

    /// Close every active WebSocket connection (used during graceful shutdown so
    /// open sockets do not hold the HTTP server open until SIGKILL).
    pub async fn disconnect_all(&self) {
        let mut connections = self.connections.lock().await;
        let count = connections.len();
        connections.clear();
        drop(connections);
        if count > 0 {
            info!("Disconnecting {count} WebSocket connection(s) for shutdown");
        }
    }

    /// Register a connection. Used by the socket pump and by tests.
    pub(crate) async fn register_connection(
        &self,
        principal: Principal,
        sender: ConnectionSender,
    ) -> ConnectionId {
        let connection_id = Uuid::new_v4();
        let mut connections = self.connections.lock().await;
        connections.insert(connection_id, ConnectionEntry { principal, sender });
        connection_id
    }

    pub(crate) async fn unregister_connection(&self, connection_id: ConnectionId) {
        self.connections.lock().await.remove(&connection_id);
    }

    /// Attach an active share to a single connection (`subscribe-share`).
    pub async fn subscribe_share(&self, connection_id: ConnectionId, share: ActiveShare) {
        let mut connections = self.connections.lock().await;
        if let Some(entry) = connections.get_mut(&connection_id) {
            if !entry.principal.has_share(share.id) {
                entry.principal.shares.push(share);
            }
        }
    }

    /// Detach a share from a single connection (`unsubscribe-share`).
    pub async fn unsubscribe_share(&self, connection_id: ConnectionId, share_id: Uuid) {
        let mut connections = self.connections.lock().await;
        if let Some(entry) = connections.get_mut(&connection_id) {
            entry.principal.shares.retain(|s| s.id != share_id);
        }
    }

    /// Server-initiated fan-in: attach a freshly granted share to every live
    /// connection of `user_id` and notify them with a `share-granted`
    /// broadcast. The recipient starts receiving push events for the shared
    /// entity without reconnecting.
    pub async fn add_share_to_user(&self, user_id: UserId, share: ActiveShare) -> usize {
        let notification = share_granted_message(&share);
        let mut connections = self.connections.lock().await;
        let mut updated = 0;
        for entry in connections.values_mut() {
            if entry.principal.user.as_ref().map(|u| u.id) != Some(user_id) {
                continue;
            }
            if !entry.principal.has_share(share.id) {
                entry.principal.shares.push(share.clone());
            }
            let _ = entry.sender.try_send(notification.clone());
            updated += 1;
        }
        updated
    }

    /// Revoke fan-out: strip `share_id` from every connection holding it and
    /// notify those connections with a `share-revoked` broadcast.
    pub async fn remove_share_everywhere(&self, share_id: Uuid) {
        self.remove_share(share_id, None).await;
    }

    /// Single-grant revoke fan-out: strip `share_id` from `user_id`'s
    /// connections only (the link token and other grants stay live).
    pub async fn remove_share_from_user(&self, share_id: Uuid, user_id: UserId) {
        self.remove_share(share_id, Some(user_id)).await;
    }

    async fn remove_share(&self, share_id: Uuid, only_user: Option<UserId>) {
        let notification = share_revoked_message(share_id);
        let mut connections = self.connections.lock().await;
        for entry in connections.values_mut() {
            if let Some(user_id) = only_user {
                if entry.principal.user.as_ref().map(|u| u.id) != Some(user_id) {
                    continue;
                }
            }
            if entry.principal.has_share(share_id) {
                entry.principal.shares.retain(|s| s.id != share_id);
                let _ = entry.sender.try_send(notification.clone());
            }
        }
    }

    pub async fn handle_socket(
        &self,
        principal: Principal,
        socket: WebSocket,
        share_validator: Option<ShareTokenValidator>,
        application_handler: Option<ApplicationRequestHandler>,
    ) {
        let user_label = principal
            .user
            .as_ref()
            .map_or_else(|| "anonymous".to_string(), |u| u.id.to_string());

        let (mut sender, mut receiver) = socket.split();
        let (tx, mut rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);

        let connection_id = self.register_connection(principal, tx).await;
        info!(
            "🔌 New WebSocket connection: {} for principal: {}",
            connection_id, user_label
        );

        // Handle outgoing messages and periodic Ping heartbeats
        let mut outgoing_task = tokio::spawn(async move {
            let mut ping_interval = tokio::time::interval(WS_HEARTBEAT_INTERVAL);
            ping_interval.tick().await;
            loop {
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(text) => {
                            if let Err(e) = sender.send(Message::Text(text.into())).await {
                                error!("Failed to send WebSocket message: {:?}", e);
                                break;
                            }
                        }
                        None => {
                            let _ = sender.send(Message::Close(None)).await;
                            break;
                        }
                    },
                    _ = ping_interval.tick() => {
                        if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        // Handle incoming messages
        let self_clone = self.clone();
        let mut incoming_task = tokio::spawn(async move {
            // Sliding-window message rate limiter: max 20 messages per second per connection.
            // Exceeding this disconnects the client to prevent message-flood DDoS.
            const MAX_MSGS_PER_WINDOW: usize = 20;
            const RATE_WINDOW: Duration = Duration::from_secs(1);
            let mut msg_timestamps: VecDeque<Instant> = VecDeque::new();

            while let Some(msg) = receiver.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        // Enforce per-connection message rate limit
                        let now = Instant::now();
                        msg_timestamps.retain(|&t| now.saturating_duration_since(t) < RATE_WINDOW);
                        if msg_timestamps.len() >= MAX_MSGS_PER_WINDOW {
                            warn!(
                                connection_id = %connection_id,
                                "WebSocket message rate limit exceeded, closing connection"
                            );
                            break;
                        }
                        msg_timestamps.push_back(now);

                        if let Ok(WsMessage::Request { request, id }) =
                            serde_json::from_str::<WsMessage>(&text)
                        {
                            let response = self_clone
                                .handle_request(
                                    connection_id,
                                    request,
                                    &application_handler,
                                    &share_validator,
                                )
                                .await;
                            let response_msg = WsMessage::Response {
                                response,
                                id: id.clone(),
                            };

                            match serde_json::to_string(&response_msg) {
                                Ok(serialized) => {
                                    self_clone
                                        .send_to_connection(connection_id, serialized)
                                        .await;
                                }
                                Err(e) => {
                                    error!(
                                        connection_id = %connection_id,
                                        "Failed to serialize WebSocket response: {e}"
                                    );
                                    let fallback = WsMessage::Response {
                                        response: Response::Error {
                                            error: "Response serialization failed".to_string(),
                                        },
                                        id,
                                    };
                                    if let Ok(serialized) = serde_json::to_string(&fallback) {
                                        self_clone
                                            .send_to_connection(connection_id, serialized)
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Err(e) => {
                        error!("WebSocket error: {:?}", e);
                        break;
                    }
                    _ => {}
                }
            }
        });

        // Wait for either task to complete and abort the other so half-open tasks never leak.
        tokio::select! {
            _ = &mut outgoing_task => {
                incoming_task.abort();
            },
            _ = &mut incoming_task => {
                outgoing_task.abort();
            },
        }

        self.unregister_connection(connection_id).await;
        info!(
            "🔌 WebSocket connection closed: {} for principal: {}",
            connection_id, user_label
        );
    }

    async fn send_to_connection(&self, connection_id: ConnectionId, message: String) {
        let connections = self.connections.lock().await;
        if let Some(entry) = connections.get(&connection_id) {
            let _ = entry.sender.try_send(message);
        }
    }

    async fn handle_request(
        &self,
        connection_id: ConnectionId,
        request: Request,
        application_handler: &Option<ApplicationRequestHandler>,
        share_validator: &Option<ShareTokenValidator>,
    ) -> Response {
        match request {
            Request::Version => Response::Version {
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            Request::SubscribeShare { token } => {
                let Some(validator) = share_validator else {
                    return Response::Error {
                        error: "Share subscriptions not supported".to_string(),
                    };
                };
                match validator(token).await {
                    Some(share) => {
                        let response = Response::ShareSubscribed {
                            share_id: share.id,
                            entity_type: share.entity_type.clone(),
                            entity_id: share.entity_id,
                        };
                        self.subscribe_share(connection_id, share).await;
                        response
                    }
                    None => Response::Error {
                        error: "Invalid share token".to_string(),
                    },
                }
            }
            Request::UnsubscribeShare { share_id } => {
                self.unsubscribe_share(connection_id, share_id).await;
                Response::Ok
            }
            Request::Application(value) => {
                let Some(handler) = application_handler else {
                    return Response::Error {
                        error: "Application requests not supported".to_string(),
                    };
                };
                // The principal is read now, not at connect time: shares come
                // and go while a connection is open.
                let Some(principal) = self.principal_of(connection_id).await else {
                    return Response::Error {
                        error: "Connection closed".to_string(),
                    };
                };
                match handler(principal, value).await {
                    Ok(value) => Response::Application(value),
                    Err(error) => Response::Error { error },
                }
            }
        }
    }
}

fn application_broadcast(payload: Value) -> Option<String> {
    match serde_json::to_string(&WsMessage::Broadcast {
        broadcast: Broadcast::Application(payload),
    }) {
        Ok(s) => Some(s),
        Err(e) => {
            error!(
                "Failed to serialize application broadcast (payload must be a JSON object): {e}"
            );
            None
        }
    }
}

fn share_granted_message(share: &ActiveShare) -> String {
    serde_json::to_string(&WsMessage::Broadcast {
        broadcast: Broadcast::ShareGranted {
            share_id: share.id,
            entity_type: share.entity_type.clone(),
            entity_id: share.entity_id,
        },
    })
    .expect("share-granted broadcast serializes")
}

fn share_revoked_message(share_id: Uuid) -> String {
    serde_json::to_string(&WsMessage::Broadcast {
        broadcast: Broadcast::ShareRevoked { share_id },
    })
    .expect("share-revoked broadcast serializes")
}

#[cfg(test)]
mod application_tests {
    use std::sync::Arc;

    use axum::Router;
    use serde_json::{from_str, json, to_value, Value};
    use tokio::sync::mpsc::{channel, Receiver};

    use super::{ApplicationRequestHandler, ConnectionId, Connections};
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::database::models::user;
    use crate::share::principal::Principal;
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user, TestUtils};
    use crate::websocket::message::{Message, Request, Response};

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    /// Echoes the request back with the asking user's e-mail, or refuses.
    fn echo() -> ApplicationRequestHandler {
        Arc::new(|principal: Principal, request: Value| {
            Box::pin(async move {
                if request["name"] == "refuse" {
                    return Err("refused".to_string());
                }
                let asked_by = principal.user.map(|user| user.email);
                Ok(json!({ "echo": request, "asked_by": asked_by }))
            })
        })
    }

    struct Connected {
        // Holds the test transaction open.
        _test: TestUtils,
        connections: Connections,
        user: user::Model,
        connection: ConnectionId,
        receiver: Receiver<String>,
    }

    async fn connected() -> Connected {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let user = verified_user(&test.db, "asker@example.com", "password123").await;
        let connections = test.websocket_connections.clone();
        let (sender, receiver) = channel(64);
        let connection = connections
            .register_connection(Principal::from_user_model(user.clone()), sender)
            .await;
        Connected {
            _test: test,
            connections,
            user,
            connection,
            receiver,
        }
    }

    fn application_request(body: Value) -> Request {
        Request::Application(body)
    }

    fn received(receiver: &mut Receiver<String>) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            messages.push(from_str(&message).expect("message is JSON"));
        }
        messages
    }

    #[tokio::test]
    async fn answers_with_the_handlers_value_and_the_current_principal() {
        let connected = connected().await;

        let response = connected
            .connections
            .handle_request(
                connected.connection,
                application_request(json!({ "name": "ping", "n": 1 })),
                &Some(echo()),
                &None,
            )
            .await;

        assert_eq!(
            to_value(response).unwrap(),
            json!({
                "type": "application",
                "echo": { "name": "ping", "n": 1 },
                "asked_by": "asker@example.com",
            })
        );
    }

    #[tokio::test]
    async fn a_handler_error_becomes_an_error_response() {
        let connected = connected().await;

        let response = connected
            .connections
            .handle_request(
                connected.connection,
                application_request(json!({ "name": "refuse" })),
                &Some(echo()),
                &None,
            )
            .await;

        assert_eq!(
            to_value(response).unwrap(),
            json!({ "type": "error", "error": "refused" })
        );
    }

    #[tokio::test]
    async fn without_a_handler_application_requests_are_refused() {
        let connected = connected().await;

        let response = connected
            .connections
            .handle_request(
                connected.connection,
                application_request(json!({ "name": "ping" })),
                &None,
                &None,
            )
            .await;

        assert_eq!(
            to_value(response).unwrap(),
            json!({ "type": "error", "error": "Application requests not supported" })
        );
    }

    #[tokio::test]
    async fn a_closed_connection_is_refused_without_calling_the_handler() {
        let connected = connected().await;
        connected
            .connections
            .unregister_connection(connected.connection)
            .await;

        let response = connected
            .connections
            .handle_request(
                connected.connection,
                application_request(json!({ "name": "ping" })),
                &Some(echo()),
                &None,
            )
            .await;

        assert_eq!(
            to_value(response).unwrap(),
            json!({ "type": "error", "error": "Connection closed" })
        );
    }

    #[tokio::test]
    async fn built_in_requests_do_not_reach_the_handler() {
        let connected = connected().await;

        let response = connected
            .connections
            .handle_request(connected.connection, Request::Version, &Some(echo()), &None)
            .await;

        assert!(matches!(response, Response::Version { .. }));
    }

    /// What the browser sends, and what the handler is given from it.
    #[test]
    fn an_application_request_arrives_without_the_envelope_type() {
        let message: Message = from_str(
            r#"{"type":"request","id":"7","request":{"type":"application","name":"ping","n":1}}"#,
        )
        .unwrap();

        let Message::Request {
            request: Request::Application(body),
            id,
        } = message
        else {
            panic!("not an application request");
        };
        assert_eq!(id, "7");
        assert_eq!(body, json!({ "name": "ping", "n": 1 }));
    }

    #[tokio::test]
    async fn broadcast_to_user_reaches_only_that_users_connections() {
        let mut connected = connected().await;
        let other = verified_user(&connected._test.db, "other@example.com", "password123").await;
        let (other_sender, mut other_receiver) = channel(64);
        connected
            .connections
            .register_connection(Principal::from_user_model(other), other_sender)
            .await;

        connected
            .connections
            .broadcast_to_user(
                connected.user.id,
                json!({ "name": "mode", "mode": "night" }),
            )
            .await;

        assert_eq!(
            received(&mut connected.receiver),
            vec![json!({
                "type": "broadcast",
                "broadcast": { "type": "application", "name": "mode", "mode": "night" },
            })]
        );
        assert!(received(&mut other_receiver).is_empty());
    }

    #[tokio::test]
    async fn broadcast_to_all_skips_anonymous_connections() {
        let mut connected = connected().await;
        let (anonymous_sender, mut anonymous_receiver) = channel(64);
        connected
            .connections
            .register_connection(Principal::default(), anonymous_sender)
            .await;

        connected
            .connections
            .broadcast_to_all(json!({ "name": "tick" }))
            .await;

        assert_eq!(received(&mut connected.receiver).len(), 1);
        assert!(received(&mut anonymous_receiver).is_empty());
    }
}
