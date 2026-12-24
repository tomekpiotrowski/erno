---
title: Sync
description: ErnoSyncService and ErnoDatabaseService — offline-first delta sync
sidebar:
  order: 3
---

`ErnoSyncService` keeps a local Dexie (IndexedDB) store in sync with the Erno backend. It applies realtime push events as they arrive and pulls deltas to catch up after being offline. `ErnoDatabaseService` is the underlying Dexie wrapper it writes through.

## Usage

Register a handler per entity, then start syncing:

```typescript
import { ErnoSyncService } from 'erno-angular';

constructor(private sync: ErnoSyncService) {}

async ngOnInit() {
  // Path is the app-mounted sync_delta route (under /api after Erno nests the app router).
  this.sync.register('todos', '/api/todos/sync', async item => {
    // item: { entity, id, sync_seq, deleted, data }
    await this.applyToLocalStore(item);
  });

  await this.sync.start();
  this.sync.status$.subscribe(status => console.log('sync', status));
}
```

| Member | Description |
|--------|-------------|
| `register(entity, deltaPath, handler)` | Registers a handler for one entity. `deltaPath` is the absolute path of the delta endpoint (e.g. `/api/todos/sync`). Call before `start()`. |
| `start()` | Connects realtime, subscribes to push events, and runs the initial pull. Idempotent — calling it more than once is a no-op. |
| `pullDelta()` | Fetches and applies the delta for every registered entity (`GET {deltaPath}?since=N` → `{ items, next_since }`). Concurrent calls share a single in-flight request. |
| `status$` | Observable of sync status: `idle` \| `syncing` \| `synced` \| `offline` \| `error`. |
| `lastError` / `lastError$` | Message from the most recent failed pull (`null` after a successful one). |
| `entities()` | Snapshot of each registration: `{ entity, deltaPath, lastSyncSeq, lastPullAt, lastError }`. |
| `resetCursor(entity)` | Waits for any in-flight pull, writes `lastSyncSeq = 0` for that entity, then calls `pullDelta()`. |
| `isStarted` | Whether `start()` has run. |

## Background and foreground

When the app returns to the foreground (see [`ErnoAppStateService`](/app/realtime/#app-state)), `ErnoSyncService` automatically calls `pullDelta()` to pick up anything that changed while the app was suspended and the WebSocket was closed. The realtime socket itself is reconnected by [`ErnoRealtimeService`](/app/realtime/).

`pullDelta()` is guarded against overlap within the same session, so a resume that lands during an in-flight pull reuses the existing request rather than issuing a second one.

## Sign-out and account switching

When the signed-in user signs out (in this tab or another) or switches accounts, `ErnoSyncService` cancels any in-flight delta pull right away and stops applying rows or updating `lastSyncSeq`. Realtime push events that arrive once signed out are ignored as well. If someone signs in while an older pull is still finishing a handler call, `pullDelta()` waits for the cancelled pull to wind down and then runs a fresh pull for the new session rather than returning the old promise. Routine token renewals for the same user do not interrupt an in-flight pull.

## Protecting unsent local changes

Every pulled row and owned push event goes through `ErnoOutboxService`. While an outbox entry (waiting or refused) names the row in its `rowIds`, the server doesn't know the latest local change yet, so the outbox **holds the row back** instead of applying it: it keeps the newest held version by `sync_seq`, and hands it to your handler once no entry names the row. A deletion is applied at once, even while entries wait. The sync cursor still advances to `next_since`, because the held version is stored. Your handler still decides whether a newer local version wins. When the outbox lives in your app's database, the handler runs inside a transaction of that database and may only use it. See [Outbox](/app/outbox/#held-server-rows).

Delta pulls also count toward the shared per-minute request budget configured on `ErnoConfig.outbox`. See [Outbox](/app/outbox/).

## See also

- [Outbox](/app/outbox/) — durable queue of outgoing changes
- [Sync (API)](/api/sync/) — migrations, `Syncable`, soft delete
- [Sync an entity end-to-end](/guides/sync-an-entity/) — full walkthrough
