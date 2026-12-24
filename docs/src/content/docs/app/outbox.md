---
title: Outbox
description: ErnoOutboxService — durable outgoing change queue for offline-capable apps
sidebar:
  order: 4
---

`ErnoOutboxService` keeps unsent application writes in IndexedDB and sends them one at a time, oldest first, through going offline, server errors and rate limits. Writes the server refuses are never silently dropped: they stay so the user can inspect, retry or discard them.

The database is the source of truth. Every step reads the next entry from IndexedDB, so several open tabs are safe (only one sends at a time), and entries can be saved in the same transaction as the app's own rows.

## Setup

Register handlers for each kind of change before calling `start()`, matching `ErnoSyncService`:

```typescript
import { ErnoOutboxService } from 'erno-angular';

constructor(private outbox: ErnoOutboxService) {}

async ngOnInit() {
  this.outbox.register('todos.create', {
    onSent: async (_entry, serverRow) => {
      await this.db.todos.put(serverRow);
    },
    onDiscarded: async entry => {
      await this.db.todos.delete(entry.rowIds[0]);
    },
  });

  this.outbox.register('todos.delete', {
    acceptStatuses: [404],
  });

  await this.outbox.start();
}
```

Automatic sending starts with `start()`, so a page reload never sends an entry before its handlers are registered.

## Saving entries together with the app's rows

IndexedDB can't run one transaction across two databases. To save a row and its outbox entry together (so a crash leaves both or neither), keep the outbox in **your app's** Dexie database. Add Erno's two tables to your schema and hand them in:

```typescript
import { ERNO_OUTBOX_TABLES, provideErno, provideErnoOutboxStorage } from 'erno-angular';

export class AppDatabase extends Dexie {
  todos!: Table<Todo, string>;
  ernoOutbox!: Table<OutboxEntry, number, NewOutboxEntry>;
  ernoOutboxHeld!: Table<OutboxHeldRow, string>;

  constructor() {
    super('my-app');
    this.version(1).stores({ todos: 'id', ...ERNO_OUTBOX_TABLES });
  }
}

providers: [
  provideErno({ baseUrl, wsUrl }),
  provideErnoOutboxStorage(() => {
    const db = inject(AppDatabase);
    return { entries: db.ernoOutbox, held: db.ernoOutboxHeld };
  }),
]
```

Then enqueue inside your transaction:

```typescript
await this.db.transaction('rw', this.db.todos, this.db.ernoOutbox, async () => {
  await this.db.todos.put(todo);
  await this.outbox.enqueue({
    kind: 'todos.create',
    method: 'POST',
    path: '/api/todos',
    body: todo,
    rowIds: [todo.id],
  });
});
```

- `enqueue()` joins the open transaction, so a transaction that fails leaves no entry.
- Sending starts only after the transaction commits.
- Calling `enqueue()` in a transaction that doesn't include the entries table fails, as Dexie does for any table outside a transaction.

**Transaction rule.** In this mode, Erno runs these steps in one transaction over every table of your database:

- finishing an entry: `onSent`, removing the entry, releasing held rows
- discarding an entry: `onDiscarded`, removing it, releasing held rows
- applying a pulled or pushed row: holding it back, or calling your sync handler

So `onSent`, `onDiscarded` and sync handlers **may only use that database**: no HTTP requests, no other database, no timers. Anything else ends the transaction early and the step fails: a failed `onSent` sends the entry again after a wait, and a failed `discard()` throws to its caller and keeps the entry.

Dexie keeps track of a transaction across `await`. In an app that loads zone.js without the Angular CLI's zone.js polyfill setup, it loses track, and these transactions don't hold. Erno apps are zoneless, so this only matters for apps that add zone.js themselves.

Without `provideErnoOutboxStorage`, entries live in Erno's own database (`ErnoDatabaseService.outbox` and `outboxHeld`). The steps then run without a transaction, in an order that recovers from a stop between them: an entry is sent again, and held rows are released at the next start.

## Enqueueing changes

```typescript
await this.outbox.enqueue({
  kind: 'todos.create',
  method: 'POST',
  path: '/api/todos',
  body: { id: todo.id, title: todo.title },
  rowIds: [todo.id],
  meta: { label: todo.title },
});
```

`enqueue()` saves the entry tagged with the signed-in user's ID before its promise resolves. It throws while signed out, and when the entry has neither `method` and `path` nor a registered `send` for its kind.

Optional fields:

- `method`, `path`, `body`: the built-in request. Not needed when the kind registers its own `send`.
- `rowIds`: every row the server changes because of this entry. A move that empties and deletes a group names both rows. While an entry names a row, the sync service holds server versions of it back (see below).
- `waitsOn`: the rows whose earlier refused or waiting entries this one waits for, and that it holds up in turn. Defaults to all of `rowIds`. Leave out rows an entry names only so their server versions are held, such as the items a split moves: a refused create of one of them then doesn't stop the split.
- `meta`: app-defined JSON stored with the entry, for display labels or a snapshot for `onDiscarded`.

## Custom send

A kind can replace the built-in request with its own `send`, which returns the server's answer and may make several requests:

```typescript
this.outbox.register('groups.split', {
  send: entry => {
    const { groupId, moved, into } = entry.body as SplitBody;
    // Leave out items whose create was refused.
    return from(this.outbox.entriesNaming(moved)).pipe(
      map(entries => {
        const refused = entries
          .filter(e => e.kind === 'items.create' && e.status === 'rejected')
          .flatMap(e => e.rowIds);
        return moved.filter(id => !refused.includes(id));
      }),
      switchMap(kept => this.splitAt(groupId, kept, into)), // HttpClient observables
    );
  },
  onSent: async (_entry, group) => {
    await this.db.groups.put(group);
  },
});

await this.outbox.enqueue({
  kind: 'groups.split',
  body: { groupId, moved, into },
  rowIds: [into.id, ...moved], // hold server versions of the moved items too
  waitsOn: [into.id],          // but don't wait behind their refused creates
});
```

`send` may return an observable or a promise. Prefer an observable built from `HttpClient` requests: when `answerTimeoutMs` runs out, unsubscribing cancels its requests, while a promise keeps running and its late requests may reach the server after the entry was sent again. What `send` returns counts as a 2xx answer (an observable that completes without a value answers `null`). What it throws goes through the same answer handling as the built-in request, below. `entriesNaming(rowIds)` returns the signed-in user's entries naming any of the rows, oldest first.

## Answer handling

Requests go through Angular's `HttpClient`, and therefore `ernoHttpInterceptor` for the access token and renewing the sign-in after a 401. An expired access token is renewed before each send. Right before sending, the outbox checks that the entry's user is still signed in.

| Answer | Behaviour |
|--------|-----------|
| **2xx**, a value returned by `send`, or a status in `acceptStatuses` | Awaits `onSent(entry, answer)`, removes the entry, releases its held rows, and sends the next one. |
| **429 Too Many Requests** | Keeps the entry, switches `status$` to `'waiting'`, and waits for `Retry-After` (seconds or HTTP date; jittered exponential backoff when absent). |
| **Network error (`0`), 408, 5xx, no answer within `answerTimeoutMs`, or any error that isn't an HTTP answer** | Never refuses the entry. Keeps it first in line, switches `status$` to `'offline'` (when disconnected) or `'waiting'`, and tries again with jittered exponential backoff (1 s, doubling up to 30 s). A new entry, the network returning, or the app coming back to the front tries again at once. |
| **Error from `/api/auth/…`** (renewing the sign-in failed) | Says nothing about the change. A fatal renewal error has already signed the user out and wiped the outbox; any other one counts as "try later". |
| **401 Unauthorized** (after renewing) | Pauses sending (`status$: 'paused'`) until the next sign-in, without refusing the entry. |
| **Any other 4xx** | Refuses the entry: marks it `'rejected'`, stores `lastStatus`, `lastError` and `responseBody`, and keeps it in `rejected$`. Sending goes on with entries that don't name its rows. |

### A refusal blocks only its own rows

A refused entry keeps every later entry that waits on one of its rows waiting, because a later change to a row must never overtake an earlier one. Entries for other rows go on. A waiting entry held up this way holds up later entries waiting on any of **its** rows too. "Its rows" here means `waitsOn`, or all of `rowIds` when `waitsOn` is absent. Entries without rows never wait for others.

### Trying refused entries again

`start()` moves every refused entry back to waiting, so each is tried once more at the next app start (a fix may have reached the server meanwhile). Turn this off with `outbox.retryRefusedAtStart: false`. `retry(id)` does the same for one entry.

## Held server rows

While an entry (waiting or refused) names a row, the server doesn't know the latest local change. A pulled or pushed version of that row would overwrite it, and skipping the version would lose it for good, because the sync cursor moves past it.

So `ErnoSyncService` hands every server row to the outbox, which:

- applies a **deletion** at once, even while entries wait, and drops any held version
- **holds** a row an entry names: it keeps the newest version by `sync_seq` in the held table
- passes any other row to your sync handler, dropping any held version

When the last entry naming a row is sent, accepted or discarded, the held version goes to your sync handler. If the handler throws, the version stays held (writes it made before throwing are kept) and the entry still counts as sent; it's applied again when `ErnoSyncService` next starts. Your handler still decides whether a newer local version wins (for example by comparing `sync_seq`). Held rows no entry names any more are also released when `ErnoSyncService` starts.

## One tab at a time

Each run of sends happens inside `navigator.locks.request('<database name>-erno-outbox', …)`, so two open tabs never send at the same time. Where `navigator.locks` is missing, the lock is skipped.

## API

| Member | Description |
|--------|-------------|
| `register(kind, handlers)` | Registers `{ send?, onSent?, onDiscarded?, acceptStatuses? }` for a change kind. Call before `start()`. |
| `start()` | Tries refused entries again (unless turned off) and begins sending. Idempotent. |
| `enqueue(input)` | Saves a new entry for the signed-in user, in the open transaction if any, and sends it once started. |
| `entriesNaming(rowIds)` | Entries naming any of the rows, oldest first. Joins the open transaction. |
| `pending$` | Observable of waiting `OutboxEntry[]` for the signed-in user, oldest first. Updates across tabs. |
| `rejected$` | Observable of refused `OutboxEntry[]` for the signed-in user, oldest first. Updates across tabs. |
| `status$` | Observable of `'idle' \| 'sending' \| 'waiting' \| 'offline' \| 'paused'`. |
| `saved$` | Emits once after a run of entries has reached the server (for example to reload totals). |
| `refused$` | Emits each entry the first time the server refuses it, so the app can say so once and report it. A refusal after a retry stays silent (the entry's `reported` flag). |
| `retry(id)` | Moves a refused entry back to waiting and resumes sending. |
| `discard(id)` | Awaits `onDiscarded(entry)`, removes the entry, and releases its held rows. If `onDiscarded` throws, the entry stays. An entry this tab is sending is discarded only once its answer is in; if the server took it, it stays sent and `onDiscarded` isn't called. Call it outside a transaction. Another tab doesn't know about this tab's request, so discarding there can undo locally a change the server then takes. |
| `isStarted` | Whether `start()` has run. |

## Configuration

```typescript
provideErno({
  baseUrl: 'http://localhost:3000',
  wsUrl: 'ws://localhost:3000/ws',
  outbox: {
    maxRequestsPerMinute: 60,  // default
    answerTimeoutMs: 60_000,   // default
    retryRefusedAtStart: true, // default
  },
})
```

- `maxRequestsPerMinute`: the shared request budget, **60 requests per rolling 60-second window** by default, safely below Erno's default 100/minute server rate limit. `ErnoSyncService` delta pulls count towards it without being delayed themselves, so the outbox yields when pulls are active.
- `answerTimeoutMs`: how long one entry may wait for its answer, including every request of a custom `send`. A request without an answer would hold up every change after it, so it is given up and tried again later.
- `retryRefusedAtStart`: whether `start()` tries refused entries once more.

## Sign-out

Every sign-out (`logout()`, `deleteAccount()`, or a fatal error renewing the sign-in) wipes the outbox entries and held rows, wherever they live, alongside app-registered wipe hooks. A sign-out in another tab pauses this tab's outbox immediately without re-wiping local data, and incoming sync rows handed to `receive()` are ignored once signed out. Signing in to a different account when an earlier wipe was interrupted also wipes before completing sign-in. Only the signed-in user's entries are ever sent. See [Authentication](/app/authentication/#local-data-wipe-on-sign-out).

## See also

- [Sync](/app/sync/) — incoming delta pulls and realtime push events
- [Authentication](/app/authentication/) — sign-out wipe hooks
- [Devtools](/app/devtools/) — inspecting pending and refused changes on the Outbox tab
