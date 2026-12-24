import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie from 'dexie';
import { ErnoDatabaseService } from './erno-database.service';

// Dexie reads IndexedDB from the global scope when its module loads. The test
// bundler can load Dexie from a shared chunk before 'fake-indexeddb/auto' has
// set those globals, which left Dexie without IndexedDB in some runs.
Dexie.dependencies.indexedDB = indexedDB;
Dexie.dependencies.IDBKeyRange = IDBKeyRange;

describe('ErnoDatabaseService', () => {
  let db: ErnoDatabaseService | null = null;

  beforeEach(async () => {
    await Dexie.delete('erno');
  });

  afterEach(async () => {
    db?.close();
    db = null;
    await Dexie.delete('erno');
  });

  it('upgrades from version 1 to version 2 while keeping syncMeta rows', async () => {
    const legacy = new Dexie('erno');
    legacy.version(1).stores({ syncMeta: 'entity' });
    await legacy.open();
    await legacy.table('syncMeta').put({ entity: 'solves', lastSyncSeq: 42 });
    legacy.close();

    db = new ErnoDatabaseService();
    await db.open();

    expect(await db.getLastSyncSeq('solves')).toBe(42);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBeNull();
  });

  it('tracks and clears the local data owner user ID', async () => {
    db = new ErnoDatabaseService();
    expect(await db.getOwnerUserId()).toBeNull();

    await db.setOwnerUserId('user-1');
    expect(await db.getOwnerUserId()).toBe('user-1');

    await db.clearOwnerUserId();
    expect(await db.getOwnerUserId()).toBeNull();
  });

  it('clearData clears syncMeta and outbox while preserving owner metadata', async () => {
    db = new ErnoDatabaseService();
    await db.setLastSyncSeq('solves', 9);
    await db.setOwnerUserId('user-1');
    await db.outbox.add({
      userId: 'user-1',
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      body: { id: 's1' },
      entity: 'solves',
      entityId: 's1',
      status: 'pending',
      createdAt: 1000,
      attempts: 0,
      lastStatus: null,
      lastError: null,
      responseBody: null,
    });

    await db.clearData();

    expect(await db.getLastSyncSeq('solves')).toBe(0);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBe('user-1');
  });

  it('clear wipes all tables including owner metadata', async () => {
    db = new ErnoDatabaseService();
    await db.setLastSyncSeq('solves', 9);
    await db.setOwnerUserId('user-1');
    await db.outbox.add({
      userId: 'user-1',
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      status: 'pending',
      createdAt: 1000,
      attempts: 0,
      lastStatus: null,
      lastError: null,
      responseBody: null,
    });

    await db.clear();

    expect(await db.getLastSyncSeq('solves')).toBe(0);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBeNull();
  });
});
