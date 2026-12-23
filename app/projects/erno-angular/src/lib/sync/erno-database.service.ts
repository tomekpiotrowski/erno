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
 */
export interface OutboxEntry {
  id: number;
  userId: string;
  kind: string;
  method: OutboxHttpMethod;
  path: string;
  body?: unknown;
  entity?: string;
  entityId?: string;
  meta?: unknown;
  status: OutboxEntryStatus;
  createdAt: number;
  attempts: number;
  lastStatus: number | null;
  lastError: string | null;
  responseBody: unknown;
}

/** Shape accepted by `outbox.add()` before Dexie assigns the auto-increment `id`. */
export type NewOutboxEntry = Omit<OutboxEntry, 'id'>;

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
  meta!: Table<ErnoMetaRecord, string>;

  constructor() {
    super('erno');
    this.version(1).stores({
      syncMeta: 'entity',
    });
    this.version(2).stores({
      syncMeta: 'entity',
      outbox: '++id, userId, status, [userId+status], [entity+entityId]',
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
   * Wipe sync cursors and queued outgoing changes while keeping `meta` intact.
   *
   * `ErnoAuthService` calls this alongside app-registered wipe hooks and only
   * clears `ownerUserId` once every hook finishes cleanly, so an interrupted
   * wipe is detected and re-run if another account signs in later.
   */
  async clearData(): Promise<void> {
    await Promise.all([this.syncMeta.clear(), this.outbox.clear()]);
  }

  /**
   * Wipe all locally cached Erno state (sync cursors, outbox, and metadata).
   * Used on explicit wipe actions and as a fallback when wiping on sign-out.
   */
  async clear(): Promise<void> {
    await Promise.all(this.tables.map(table => table.clear()));
  }
}
