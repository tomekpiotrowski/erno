---
title: WebSocket
description: WebSocket connection management with per-principal channels
sidebar:
  order: 7
---

> **Source**: `api/src/websocket/`

Erno's WebSocket layer manages connections — each authenticated as a [`Principal`](../share) (an optional user plus any active shares) — and exposes a simple API for broadcasting messages.

## Connection management

`Connections` tracks multiple WebSocket connections, each identified by a unique `ConnectionId` and carrying the `Principal` it authenticated as. A single user can have several live connections (e.g. multiple tabs/devices); a connection can also be anonymous (an unauthenticated share-link visitor).

`boot()` creates the connection store and puts it on `App` as `app.websocket_connections`.

## The `/ws` route

`boot()` mounts `/ws` automatically (via `authenticated_ws_handler`) — you don't nest it yourself.

Clients connect with a Bearer token as the `token` query parameter or in the `Authorization` header:

- A **valid** token resolves the connection's `Principal` to that user plus their active share grants; an **invalid** token is rejected with 401.
- **No token** connects anonymously — an empty principal that receives nothing until it attaches a share via the `subscribe-share` control message (see [Sharing](../share)). This is how anonymous share-link visitors connect.

## Sending messages

```rust
// Send to all connections of a specific user
app.websocket_connections.send_to_user(user_id, message_json).await;

// Send to all connections of authenticated users (anonymous/share-link
// connections are excluded — see `send_to_all` docs)
app.websocket_connections.send_to_all(message_json).await;
```

Messages are JSON strings. Structure them however your frontend expects.

To send a broadcast of your own in Erno's envelope, so that `erno-angular` delivers it on `applicationBroadcasts$`, pass a JSON object instead:

```rust
app.websocket_connections
    .broadcast_to_user(user_id, json!({ "name": "mode", "mode": "night" }))
    .await;
app.websocket_connections
    .broadcast_to_all(json!({ "name": "tick" }))
    .await;
```

The object must not carry an `entity_type` key; that key marks a sync change event.

## Requests from the browser

Register a handler for requests your frontend sends over the open socket:

```rust
BootConfig::new(app_info, router, job_registry(), job_schedule())
    .on_websocket_request(|app: App, principal: Principal, request: Value| async move {
        let user = principal.user.ok_or("Sign in first")?;
        match request["name"].as_str() {
            Some("set-mode") => set_mode(&app, &user, &request).await,
            _ => Err("Unknown request".to_string()),
        }
    })
```

The handler receives the `App`, the asking connection's current `Principal` (an anonymous share-link visitor has no user) and the request body. `Ok(value)` is sent back as an `application` response, `Err(text)` as an `error` response. Requests of one connection are handled one at a time, in the order they were sent. Without a handler, `application` requests are answered with an error.

In the browser, `ErnoRealtimeService.applicationRequest(body)` returns an observable that emits the answer once:

```ts
this.realtime.applicationRequest({ name: 'set-mode', mode: 'night' }).subscribe();
```

On the wire the body's keys sit beside `"type": "application"`, so a body cannot use `type` itself; route on a key of your own such as `name`.

## Message format

Erno defines a request/response/broadcast envelope (`api/src/websocket/message.rs`):

```json
// Client → Server
{ "type": "request", "id": "1", "request": { "type": "version" } }

// Server → Client
{ "type": "response", "id": "1", "response": { "type": "version", "version": "..." } }
```

Built-in request types include `version` and the share-related `subscribe-share` / `unsubscribe-share` (see [Sharing](../share)). Register a handler with `on_websocket_request` (above) to answer the `application` request variant for your own message types; broadcasts include `share-granted` / `share-revoked` alongside your own `application` broadcasts.

## Sync integration

WebSocket connections are the transport layer for Erno's sync system, which pushes database change events to connected clients in real time. Delivery is evaluated per connection against its `Principal`, so shared entities are pushed to share holders the same way owned entities are pushed to their owner. See the sync module for details.
