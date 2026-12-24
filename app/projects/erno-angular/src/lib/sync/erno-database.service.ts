import { Injectable } from '@angular/core';
import Dexie, { Table } from 'dexie';

export interface SyncMeta {
  entity: string;
  lastSyncSeq: number;
}

export type OutboxEntryStatus = 'pending' | 'rejected';

export type OutboxHttpMethod = 'POST' | 'PUT' | 'PATCH' | 'DELETE';

/**
 * One persisted outgoing change waiting to reach the server, or kept after the
 * server permanently refused it.
 *
 * Lives in Erno's database by default, or in a table of the app's own database
 * handed in with `provideErnoOutboxStorage`, so it can be saved in one
 * transaction with the rows it changes.
 */
export interface OutboxEntry {
  /** Given by the database. Lower was enqueued earlier, and is sent earlier. */
  id: number;
  userId: string;
  kind: string;
  /** Used by the built-in request. Kinds with their own `send` may leave it out. */
  method?: OutboxHttpMethod;
  /** Used by the built-in request. Kinds with their own `send` may leave it out. */
  path?: string;
  body?: unknown;
  /**
   * Every row the server changes because of this entry.
   *
   * While an entry names a row, pulled and pushed versions of it are held back,
   * and a refusal keeps later entries naming it waiting.
   */
  rowIds: string[];
  /**
   * The rows whose earlier refused or waiting entries this one waits for, and
   * that it holds up in turn. When absent, all of `rowIds`.
   */
  waitsOn?: string[];
  meta?: unknown;
  status: OutboxEntryStatus;
  /** `refused$` has emitted this entry. Survives a retry, so a second refusal is silent. */
  reported: boolean;
  createdAt: number;
  attempts: number;
  lastStatus: number | null;
  lastError: string | null;
  responseBody: unknown;
}

/** Shape accepted by `add()` before Dexie assigns the auto-increment `id`. */
export type NewOutboxEntry = Omit<OutboxEntry, 'id'>;

/**
 * The newest server version of a row that arrived while an outbox entry named it.
 *
 * Passed to the sync handler once no entry names the row any more. Deletions are
 * never held: they are applied at once.
 */
export interface OutboxHeldRow {
  id: string;
  entity: string;
  sync_seq: number;
  data: unknown;
}

/**
 * Table definitions to add to an app's own Dexie schema when the outbox should
 * live there (see `provideErnoOutboxStorage`).
 *
 * `this.version(n).stores({ ...appTables, ...ERNO_OUTBOX_TABLES })`
 */
export const ERNO_OUTBOX_TABLES = {
  ernoOutbox: '++id, userId, *rowIds',
  ernoOutboxHeld: 'id',
} as const;

/** Internal key-value metadata stored in Erno's IndexedDB database. */
export interface ErnoMetaRecord {
  key: string;
  value: string;
}

const OWNER_USER_ID_KEY = 'ownerUserId';

/**
 * Local Dexie database holding Erno's sync cursors, outgoing change queue, and
 * local data ownership metadata.
 *
 * Keeping sync positions and outbox entries in one database ensures a sign-out
 * wipe clears both together, and storing `ownerUserId` lets sign-in detect an
 * interrupted wipe from a previous account on a shared device.
 */
@Injectable()
export class ErnoDatabaseService extends Dexie {
  syncMeta!: Table<SyncMeta, string>;
  outbox!: Table<OutboxEntry, number, NewOutboxEntry>;
  /** Server rows held back while an outbox entry names them. */
  outboxHeld!: Table<OutboxHeldRow, string>;
  meta!: Table<ErnoMetaRecord, string>;

  constructor() {
    super('erno');
    // The one schema. Erno is before 1.0, so older versions are not kept: Dexie
    // upgrades an older database in place, dropping indexes this one no longer has.
    this.version(3).stores({
      syncMeta: 'entity',
      outbox: ERNO_OUTBOX_TABLES.ernoOutbox,
      outboxHeld: ERNO_OUTBOX_TABLES.ernoOutboxHeld,
      meta: 'key',
    });
  }

  async getLastSyncSeq(entity: string): Promise<number> {
    return (await this.syncMeta.get(entity))?.lastSyncSeq ?? 0;
  }

  async setLastSyncSeq(entity: string, seq: number): Promise<void> {
    await this.syncMeta.put({ entity, lastSyncSeq: seq });
  }

  /** Return the user ID that owns the current local sync data, or null for guest/clean state. */
  async getOwnerUserId(): Promise<string | null> {
    return (await this.meta.get(OWNER_USER_ID_KEY))?.value ?? null;
  }

  /** Record which account owns the local sync positions and queued changes. */
  async setOwnerUserId(userId: string): Promise<void> {
    await this.meta.put({ key: OWNER_USER_ID_KEY, value: userId });
  }

  /** Clear the recorded account owner once all local data has been wiped cleanly. */
  async clearOwnerUserId(): Promise<void> {
    await this.meta.delete(OWNER_USER_ID_KEY);
  }

  /**
   * Wipe sync cursors, queued outgoing changes and held rows while keeping `meta` intact.
   *
   * `ErnoAuthService` calls this alongside app-registered wipe hooks and only
   * clears `ownerUserId` once every hook finishes cleanly, so an interrupted
   * wipe is detected and re-run if another account signs in later.
   */
  async clearData(): Promise<void> {
    await Promise.all([this.syncMeta.clear(), this.outbox.clear(), this.outboxHeld.clear()]);
  }

  /**
   * Wipe all locally cached Erno state (sync cursors, outbox, and metadata).
   * Used on explicit wipe actions and as a fallback when wiping on sign-out.
   */
  async clear(): Promise<void> {
    await Promise.all(this.tables.map(table => table.clear()));
  }
}
