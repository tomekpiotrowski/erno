import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie from 'dexie';
import { ErnoDatabaseService, NewOutboxEntry } from './erno-database.service';

// Dexie reads IndexedDB from the global scope when its module loads. The test
// bundler can load Dexie from a shared chunk before 'fake-indexeddb/auto' has
// set those globals, which left Dexie without IndexedDB in some runs.
Dexie.dependencies.indexedDB = indexedDB;
Dexie.dependencies.IDBKeyRange = IDBKeyRange;

function entry(overrides: Partial<NewOutboxEntry> = {}): NewOutboxEntry {
  return {
    userId: 'user-1',
    kind: 'solves.create',
    method: 'POST',
    path: '/api/solves',
    body: { id: 's1' },
    rowIds: ['s1'],
    status: 'pending',
    reported: false,
    createdAt: 1000,
    attempts: 0,
    lastStatus: null,
    lastError: null,
    responseBody: null,
    ...overrides,
  };
}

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

  it('declares the one schema at version 3', async () => {
    db = new ErnoDatabaseService();
    await db.open();

    expect(db.verno).toBe(3);
    expect(db.outbox.schema.primKey.auto).toBe(true);
    expect(db.outbox.schema.indexes.map(index => index.name).sort()).toEqual(['rowIds', 'userId']);
    expect(db.outbox.schema.idxByName['rowIds'].multi).toBe(true);
    expect(db.outboxHeld.schema.primKey.keyPath).toBe('id');
  });

  it('upgrades a version 1 database in place, keeping syncMeta rows', async () => {
    const legacy = new Dexie('erno');
    legacy.version(1).stores({ syncMeta: 'entity' });
    await legacy.open();
    await legacy.table('syncMeta').put({ entity: 'solves', lastSyncSeq: 42 });
    legacy.close();

    db = new ErnoDatabaseService();
    await db.open();

    expect(await db.getLastSyncSeq('solves')).toBe(42);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.outboxHeld.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBeNull();
  });

  it('upgrades a version 2 database in place, keeping entries and making rowIds searchable', async () => {
    const legacy = new Dexie('erno');
    legacy.version(2).stores({
      syncMeta: 'entity',
      outbox: '++id, userId, status, [userId+status], [entity+entityId]',
      meta: 'key',
    });
    await legacy.open();
    await legacy.table('syncMeta').put({ entity: 'solves', lastSyncSeq: 7 });
    await legacy.table('meta').put({ key: 'ownerUserId', value: 'user-1' });
    await legacy.table('outbox').add(entry({ rowIds: ['s1', 's2'] }));
    legacy.close();

    db = new ErnoDatabaseService();
    await db.open();

    expect(db.verno).toBe(3);
    expect(await db.getLastSyncSeq('solves')).toBe(7);
    expect(await db.getOwnerUserId()).toBe('user-1');
    expect(await db.outbox.count()).toBe(1);
    expect(await db.outbox.where('rowIds').equals('s2').count()).toBe(1);
    expect(await db.outbox.where('userId').equals('user-1').count()).toBe(1);
    expect(await db.outboxHeld.count()).toBe(0);
  });

  it('tracks and clears the local data owner user ID', async () => {
    db = new ErnoDatabaseService();
    expect(await db.getOwnerUserId()).toBeNull();

    await db.setOwnerUserId('user-1');
    expect(await db.getOwnerUserId()).toBe('user-1');

    await db.clearOwnerUserId();
    expect(await db.getOwnerUserId()).toBeNull();
  });

  it('clearData clears syncMeta, outbox and held rows while preserving owner metadata', async () => {
    db = new ErnoDatabaseService();
    await db.setLastSyncSeq('solves', 9);
    await db.setOwnerUserId('user-1');
    await db.outbox.add(entry());
    await db.outboxHeld.put({ id: 's1', entity: 'solves', sync_seq: 3, data: { id: 's1' } });

    await db.clearData();

    expect(await db.getLastSyncSeq('solves')).toBe(0);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.outboxHeld.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBe('user-1');
  });

  it('clear wipes all tables including owner metadata', async () => {
    db = new ErnoDatabaseService();
    await db.setLastSyncSeq('solves', 9);
    await db.setOwnerUserId('user-1');
    await db.outbox.add(entry());
    await db.outboxHeld.put({ id: 's1', entity: 'solves', sync_seq: 3, data: null });

    await db.clear();

    expect(await db.getLastSyncSeq('solves')).toBe(0);
    expect(await db.outbox.count()).toBe(0);
    expect(await db.outboxHeld.count()).toBe(0);
    expect(await db.getOwnerUserId()).toBeNull();
  });
});
