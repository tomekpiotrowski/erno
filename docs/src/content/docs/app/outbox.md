---
title: Outbox
description: ErnoOutboxService — durable outgoing change queue for offline-capable apps
sidebar:
  order: 4
---

`ErnoOutboxService` stores unsent application writes in IndexedDB (`ErnoDatabaseService.outbox`) and delivers them one at a time, in order, despite going offline, server errors, or rate limits. Permanently refused writes are never silently dropped — they stay in the queue so the user can inspect, retry, or discard them.

## Setup

Register handlers for each kind of change before calling `start()`, matching `ErnoSyncService`:

```typescript
import { ErnoOutboxService } from 'erno-angular';

constructor(private outbox: ErnoOutboxService) {}

async ngOnInit() {
  this.outbox.register('todos.create', {
    onSent: async (_entry, serverRow) => {
      await this.localStore.put(serverRow);
    },
    onDiscarded: async entry => {
      if (entry.entityId) await this.localStore.delete(entry.entityId);
    },
  });

  this.outbox.register('todos.delete', {
    acceptStatuses: [404],
    onDiscarded: async entry => {
      // Restore the local row from `entry.meta` or re-fetch from the server.
    },
  });

  await this.outbox.start();
}
```

Automatic sending is gated on `start()`, so a page reload never sends an entry before its `onSent` handler is registered.

## Enqueueing changes

```typescript
await this.outbox.enqueue({
  kind: 'todos.create',
  method: 'POST',
  path: '/api/todos',
  body: { id: todo.id, title: todo.title },
  entity: 'todos',
  entityId: todo.id,
  meta: { label: todo.title },
});
```

`enqueue()` writes the entry to IndexedDB tagged with the signed-in user's ID **before** its promise resolves. Calling `enqueue()` while signed out throws an error.

Optional fields:

- `body` — JSON payload for `POST`, `PUT`, or `PATCH`.
- `entity` and `entityId` — when set, `ErnoSyncService` skips incoming delta rows and live pushes for that row while the change is waiting or refused.
- `meta` — optional app-defined JSON stored with the entry (useful for display labels or a previous row snapshot in `onDiscarded`).

## API

| Member | Description |
|--------|-------------|
| `register(kind, handlers)` | Registers `{ onSent?, onDiscarded?, acceptStatuses? }` for a change kind. Call before `start()`. |
| `start()` | Hydrates queued entries from IndexedDB and begins sending. Idempotent. |
| `enqueue(input)` | Persists a new entry for the signed-in user and triggers sending once started. |
| `pending$` | Observable of waiting `OutboxEntry[]` for the signed-in user, oldest first. |
| `rejected$` | Observable of permanently refused `OutboxEntry[]` for the signed-in user, oldest first. |
| `status$` | Observable of `'idle' \| 'sending' \| 'waiting' \| 'offline' \| 'paused'`. |
| `hasPending(entity, entityId)` | Synchronous boolean — `true` while `(entity, entityId)` has a waiting or refused change. |
| `retry(id)` | Moves a refused entry back to pending, clears its error state, and resumes sending. |
| `discard(id)` | Awaits `onDiscarded(entry)` and then deletes the entry. |
| `ready()` | Resolves once the signed-in user's persisted entries have been loaded from IndexedDB. |
| `isStarted` | Whether `start()` has run. |

## How responses are handled

Requests go through Angular's `HttpClient` (and therefore `ernoHttpInterceptor` for Bearer auth and 401 token refresh). Expired access tokens are refreshed proactively before each send.

| Response | Behaviour |
|----------|-----------|
| **2xx**, or status in `acceptStatuses` | Calls and awaits `onSent(entry, responseBody)`, deletes the entry, and sends the next change. |
| **429 Too Many Requests** | Keeps the entry pending, switches `status$` to `'waiting'`, and waits for `Retry-After` (seconds or HTTP date; falls back to jittered exponential backoff when absent). |
| **Network error (`0`), 408, or 5xx** | Never marks the entry refused. Keeps it at the front of the queue, switches `status$` to `'offline'` (when disconnected) or `'waiting'`, and retries with jittered exponential backoff (1 s base, 30 s cap). |
| **401 Unauthorized** (after refresh) | If refresh failed fatally (`401`), `ErnoAuthService` clears the session and wipes the queue; otherwise pauses sending (`status$: 'paused'`) until the next sign-in without marking the entry refused. |
| **Any other 4xx** | Marks the entry `'rejected'`, stores `lastStatus`, `lastError`, and `responseBody`, keeps it in `rejected$`, and continues sending the next change. |

## Request pacing

Configure the shared per-minute request budget through `ErnoConfig.outbox`:

```typescript
provideErno({
  baseUrl: 'http://localhost:3000',
  wsUrl: 'ws://localhost:3000/ws',
  outbox: {
    maxRequestsPerMinute: 60, // default
  },
})
```

The default cap is **60 requests per rolling 60-second window**, safely below Erno's default 100/minute server rate limit. `ErnoSyncService` delta pulls record their timestamps into the same budget without being delayed themselves, so the outbox automatically yields when pulls are active.

## Sync protection and sign-out

- **Last write to reach the server wins**: while a row has a waiting or refused entry in the outbox, `ErnoSyncService` skips incoming delta rows and realtime push events for that `(entity, id)` while still advancing the sync cursor. Once the queued write succeeds, `onSent` writes the server's row.
- **Sign-out wipes the outbox**: every sign-out (`logout()`, `deleteAccount()`, or a fatal token refresh error) wipes `ErnoDatabaseService.outbox` alongside app-registered wipe hooks. See [Authentication](/app/authentication/#local-data-wipe-on-sign-out).

## See also

- [Sync](/app/sync/) — incoming delta pulls and realtime push events
- [Authentication](/app/authentication/) — sign-out wipe hooks
- [Devtools](/app/devtools/) — inspecting pending and refused changes on the Outbox tab
