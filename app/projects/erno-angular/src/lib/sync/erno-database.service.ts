import { Injectable } from '@angular/core';
import Dexie, { Table } from 'dexie';

export interface SyncMeta {
  entity: string;
  lastSyncSeq: number;
}

@Injectable()
export class ErnoDatabaseService extends Dexie {
  syncMeta!: Table<SyncMeta, string>;

  constructor() {
    super('erno');
    this.version(1).stores({
      syncMeta: 'entity',
    });
  }

  async getLastSyncSeq(entity: string): Promise<number> {
    return (await this.syncMeta.get(entity))?.lastSyncSeq ?? 0;
  }

  async setLastSyncSeq(entity: string, seq: number): Promise<void> {
    await this.syncMeta.put({ entity, lastSyncSeq: seq });
  }

  /**
   * Wipe all locally cached sync state (sync cursors). Used on logout and
   * account deletion so nothing leaks to the next user on a shared device.
   * Apps with their own IndexedDB stores should clear those too.
   */
  async clear(): Promise<void> {
    await Promise.all(this.tables.map((table) => table.clear()));
  }
}
