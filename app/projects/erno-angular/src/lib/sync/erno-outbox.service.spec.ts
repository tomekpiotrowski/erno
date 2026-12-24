import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie, { Table } from 'dexie';
import { WritableSignal, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import {
  HttpClient,
  HttpErrorResponse,
  HttpHeaders,
  provideHttpClient,
  withInterceptors,
} from '@angular/common/http';
import {
  HttpTestingController,
  TestRequest,
  provideHttpClientTesting,
} from '@angular/common/http/testing';
import { BehaviorSubject, EMPTY, Observable, firstValueFrom, of, throwError } from 'rxjs';
import { ERNO_CONFIG, ErnoConfig, ErnoOutboxConfig } from '../erno.config';
import { AuthUser, ErnoAuthService } from '../auth/erno-auth.service';
import { ernoHttpInterceptor } from '../http/erno-http.interceptor';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';
import {
  ERNO_OUTBOX_TABLES,
  ErnoDatabaseService,
  NewOutboxEntry,
  OutboxEntry,
  OutboxHeldRow,
} from './erno-database.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';
import {
  ErnoOutboxService,
  ErnoOutboxStorage,
  OutboxEnqueueInput,
  OutboxIncomingRow,
  OutboxKindHandlers,
  OutboxStatus,
  parseRetryAfterMs,
  provideErnoOutboxStorage,
} from './erno-outbox.service';

// Dexie reads IndexedDB from the global scope when its module loads. The test
// bundler can load Dexie from a shared chunk before 'fake-indexeddb/auto' has
// set those globals, which left Dexie without IndexedDB in some runs.
Dexie.dependencies.indexedDB = indexedDB;
Dexie.dependencies.IDBKeyRange = IDBKeyRange;

function jwtWithExp(exp: number): string {
  const payload = btoa(JSON.stringify({ exp }))
    .replace(/=+$/, '')
    .replace(/\+/g, '-')
    .replace(/\//g, '_');
  return `eyJhbGciOiJub25lIn0.${payload}.sig`;
}

const realSetTimeout = globalThis.setTimeout.bind(globalThis);

/**
 * Flush fake-indexeddb callbacks, queued microtasks and timers already due,
 * without moving the fake clock.
 *
 * Dexie tells `liveQuery` subscribers about a commit from a zero-delay
 * `setTimeout`, which fake timers would otherwise never run.
 */
async function flushAsync(turns = 16): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await new Promise<void>(resolve => realSetTimeout(resolve, 0));
    if (vi.isFakeTimers()) vi.advanceTimersByTime(0);
  }
}

const APP_DB_NAME = 'erno-outbox-spec-app';

interface Todo {
  id: string;
  title: string;
}

/** An app's own database holding its rows and, in shared mode, the outbox tables. */
class AppDb extends Dexie {
  todos!: Table<Todo, string>;
  ernoOutbox!: Table<OutboxEntry, number, NewOutboxEntry>;
  ernoOutboxHeld!: Table<OutboxHeldRow, string>;

  constructor(name = APP_DB_NAME) {
    super(name);
    this.version(1).stores({ todos: 'id', ...ERNO_OUTBOX_TABLES });
  }
}

type StorageMode = 'default' | 'shared';

interface AuthStub {
  currentUser$: BehaviorSubject<AuthUser | null>;
  currentUser: WritableSignal<AuthUser | null>;
  accessToken: string | null;
  refreshToken: string | null;
  refresh: ReturnType<typeof vi.fn>;
  wipeHooks: Set<() => Promise<void>>;
  registerLocalDataWipe: (fn: () => Promise<void>) => () => void;
  setUser: (user: AuthUser | null) => void;
  triggerWipe: () => Promise<void>;
}

const U1: AuthUser = { id: 'u1', email: 'u1@example.com' };
const U2: AuthUser = { id: 'u2', email: 'u2@example.com' };

/** Replaces `navigator.locks` for one test. Returns a function restoring it. */
function replaceLocks(value: unknown): () => void {
  const own = Object.getOwnPropertyDescriptor(navigator, 'locks');
  Object.defineProperty(navigator, 'locks', { value, configurable: true, writable: true });
  return () => {
    if (own) Object.defineProperty(navigator, 'locks', own);
    else delete (navigator as unknown as Record<string, unknown>)['locks'];
  };
}

interface LocksFake {
  request: (name: string, callback: () => Promise<unknown>) => Promise<unknown>;
  names: Set<string>;
  maxHolders: number;
}

/** A minimal Web Locks stand-in: exclusive, first come first served, per name. */
function createLocksFake(): LocksFake {
  const tails = new Map<string, Promise<unknown>>();
  let holders = 0;
  const fake: LocksFake = {
    names: new Set(),
    maxHolders: 0,
    request(name, callback) {
      fake.names.add(name);
      const run = async () => {
        holders++;
        fake.maxHolders = Math.max(fake.maxHolders, holders);
        try {
          return await callback();
        } finally {
          holders--;
        }
      };
      const result = (tails.get(name) ?? Promise.resolve()).then(run);
      tails.set(
        name,
        result.catch(() => undefined),
      );
      return result;
    },
  };
  return fake;
}

describe('parseRetryAfterMs', () => {
  it('parses integer seconds', () => {
    expect(parseRetryAfterMs('12')).toBe(12_000);
    expect(parseRetryAfterMs(' 0 ')).toBe(0);
  });

  it('parses HTTP date strings relative to now', () => {
    const now = Date.UTC(2026, 0, 1, 12, 0, 0);
    const future = new Date(now + 15_000).toUTCString();
    const past = new Date(now - 5_000).toUTCString();
    expect(parseRetryAfterMs(future, now)).toBe(15_000);
    expect(parseRetryAfterMs(past, now)).toBe(0);
  });

  it('returns null for missing or invalid values', () => {
    expect(parseRetryAfterMs(null)).toBeNull();
    expect(parseRetryAfterMs(undefined)).toBeNull();
    expect(parseRetryAfterMs('')).toBeNull();
    expect(parseRetryAfterMs('-5')).toBeNull();
    expect(parseRetryAfterMs('1.5')).toBeNull();
    expect(parseRetryAfterMs('not-a-date')).toBeNull();
  });
});

describe('ErnoOutboxService', () => {
  let service: ErnoOutboxService;
  let db: ErnoDatabaseService;
  let appDb: AppDb | null;
  let storageMode: StorageMode;
  let config: ErnoConfig;
  let budget: ErnoRequestBudgetService;
  let network: ErnoNetworkService;
  let appState: ErnoAppStateService;
  let http: HttpTestingController;
  let httpClient: HttpClient;
  let auth: AuthStub;
  let latestPending: OutboxEntry[];
  let latestRejected: OutboxEntry[];
  let latestStatus: OutboxStatus;
  let statuses: OutboxStatus[];
  let savedCount: number;
  let refusedIds: number[];
  let cleanups: (() => void | Promise<void>)[];

  function createAuthStub(initialUser: AuthUser | null): AuthStub {
    const currentUser$ = new BehaviorSubject<AuthUser | null>(initialUser);
    const currentUser = signal<AuthUser | null>(initialUser);
    const wipeHooks = new Set<() => Promise<void>>();
    return {
      currentUser$,
      currentUser,
      accessToken: 'live-access',
      refreshToken: 'live-refresh',
      refresh: vi.fn().mockName('refresh').mockReturnValue(
        of({ access_token: 'fresh-access', refresh_token: 'fresh-refresh', user: initialUser ?? U1 }),
      ),
      wipeHooks,
      registerLocalDataWipe: (fn: () => Promise<void>) => {
        wipeHooks.add(fn);
        return () => wipeHooks.delete(fn);
      },
      setUser: (user: AuthUser | null) => {
        currentUser.set(user);
        currentUser$.next(user);
      },
      // What `ErnoAuthService` does on sign-out: Erno's data, then app hooks.
      triggerWipe: async () => {
        await db.clearData();
        for (const hook of wipeHooks) {
          await hook();
        }
        await db.clearOwnerUserId();
      },
    };
  }

  /**
   * Builds the app as a page load would. `reuse` keeps the databases (a reload);
   * otherwise new database objects are opened on the same names.
   */
  function setup(options?: {
    initialUser?: AuthUser | null;
    outboxConfig?: ErnoOutboxConfig;
    storage?: StorageMode;
    reuse?: boolean;
    storageFactory?: () => ErnoOutboxStorage;
  }): void {
    TestBed.resetTestingModule();
    storageMode = options?.storage ?? storageMode ?? 'default';
    if (!options?.reuse) {
      db = new ErnoDatabaseService();
      appDb = storageMode === 'shared' ? new AppDb() : null;
    }
    auth = createAuthStub(options?.initialUser === undefined ? U1 : options.initialUser);
    config = {
      baseUrl: 'http://api',
      wsUrl: 'ws://api/ws',
      ...(options?.outboxConfig ? { outbox: options.outboxConfig } : {}),
    };

    const sharedDb = appDb;
    TestBed.configureTestingModule({
      providers: [
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: ERNO_CONFIG, useValue: config },
        { provide: ErnoDatabaseService, useValue: db },
        { provide: ErnoAuthService, useValue: auth },
        ErnoAppStateService,
        ErnoNetworkService,
        ErnoRequestBudgetService,
        ErnoOutboxService,
        ...(options?.storageFactory
          ? [provideErnoOutboxStorage(options.storageFactory)]
          : sharedDb
            ? [
                provideErnoOutboxStorage(() => ({
                  entries: sharedDb.ernoOutbox,
                  held: sharedDb.ernoOutboxHeld,
                })),
              ]
            : []),
      ],
    });

    http = TestBed.inject(HttpTestingController);
    httpClient = TestBed.inject(HttpClient);
    network = TestBed.inject(ErnoNetworkService);
    appState = TestBed.inject(ErnoAppStateService);
    budget = TestBed.inject(ErnoRequestBudgetService);
    service = TestBed.inject(ErnoOutboxService);

    latestPending = [];
    latestRejected = [];
    latestStatus = 'idle';
    statuses = [];
    savedCount = 0;
    refusedIds = [];
    service.pending$.subscribe(v => (latestPending = v));
    service.rejected$.subscribe(v => (latestRejected = v));
    service.status$.subscribe(v => {
      latestStatus = v;
      statuses.push(v);
    });
    service.saved$.subscribe(() => savedCount++);
    service.refused$.subscribe(entry => refusedIds.push(entry.id));
  }

  /** The entries table of the current storage mode. */
  function entries(): Table<OutboxEntry, number, NewOutboxEntry> {
    return appDb ? appDb.ernoOutbox : db.outbox;
  }

  /** The held rows table of the current storage mode. */
  function held(): Table<OutboxHeldRow, string> {
    return appDb ? appDb.ernoOutboxHeld : db.outboxHeld;
  }

  /** A second tab: a service built on new database objects with the same names. */
  function openTab(): ErnoOutboxService {
    const tabDb = new ErnoDatabaseService();
    const tabAppDb = appDb ? new AppDb() : null;
    const tab = new ErnoOutboxService(
      config,
      httpClient,
      tabDb,
      auth as unknown as ErnoAuthService,
      network,
      appState,
      budget,
      tabAppDb ? { entries: tabAppDb.ernoOutbox, held: tabAppDb.ernoOutboxHeld } : null,
    );
    cleanups.push(() => {
      tab.ngOnDestroy();
      tabDb.close();
      tabAppDb?.close();
    });
    return tab;
  }

  function save(path: string, rowIds: string[] = [], extra: Partial<OutboxEnqueueInput> = {}) {
    return service.enqueue({
      kind: 'todos.save',
      method: 'POST',
      path,
      body: { path },
      rowIds,
      ...extra,
    });
  }

  const url = (path: string) => `http://api${path}`;

  function incoming(id: string, syncSeq: number, deleted = false): OutboxIncomingRow {
    return { entity: 'todos', id, sync_seq: syncSeq, deleted, data: { id, syncSeq } };
  }

  /** Records rows the outbox releases to the sync handlers. */
  function recordReleases(accept: (row: OutboxHeldRow) => boolean = () => true): OutboxHeldRow[] {
    const released: OutboxHeldRow[] = [];
    service.setRowApplier(async row => {
      released.push(row);
      return accept(row);
    });
    return released;
  }

  beforeEach(async () => {
    vi.useFakeTimers({
      toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'Date'],
    });
    vi.spyOn(Math, 'random').mockReturnValue(0.5); // deterministic midpoint of ±20% jitter
    cleanups = [];
    storageMode = 'default';
    appDb = null;
    await Dexie.delete('erno');
    await Dexie.delete(APP_DB_NAME);
    setup({ storage: 'default' });
  });

  afterEach(async () => {
    http.verify();
    for (const cleanup of cleanups.reverse()) await cleanup();
    TestBed.resetTestingModule();
    // Dexie keeps one module-wide "notification scheduled" flag for its
    // zero-delay `setTimeout`. A fake timer dropped by `useRealTimers()` would
    // leave it set, and `liveQuery` would never update again in later tests.
    await flushAsync();
    db.close();
    appDb?.close();
    await Dexie.delete('erno');
    await Dexie.delete(APP_DB_NAME);
    await flushAsync();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  describe.each<StorageMode>(['default', 'shared'])('with the outbox in the %s database', mode => {
    beforeEach(() => {
      if (mode === 'shared') {
        db.close();
        setup({ storage: 'shared' });
      }
    });

    it('persists on enqueue before start() and sends only after start()', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent });

      const entry = await save('/api/todos', ['t1', 't1', 't2'], { meta: { label: 'Todo 1' } });

      expect(entry.id).toBeGreaterThan(0);
      expect(entry).toMatchObject({
        userId: 'u1',
        kind: 'todos.save',
        rowIds: ['t1', 't2'],
        meta: { label: 'Todo 1' },
        status: 'pending',
        reported: false,
        attempts: 0,
      });
      expect(await entries().count()).toBe(1);
      await flushAsync();
      expect(latestPending.map(e => e.id)).toEqual([entry.id]);
      http.expectNone(url('/api/todos'));

      await service.start();
      await flushAsync();

      const req = http.expectOne(url('/api/todos'));
      expect(req.request.method).toBe('POST');
      expect(req.request.body).toEqual({ path: '/api/todos' });
      expect(latestStatus).toBe('sending');
      req.flush({ id: 't1', sync_seq: 7 });
      await flushAsync();

      expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id }), {
        id: 't1',
        sync_seq: 7,
      });
      expect(await entries().count()).toBe(0);
      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('idle');
      expect(savedCount).toBe(1);
    });

    it('sends one at a time, oldest first', async () => {
      await save('/api/todos/1', ['t1']);
      await save('/api/todos/2', ['t2']);
      await save('/api/todos/3', ['t1']);
      await service.start();
      await flushAsync();

      for (const n of [1, 2, 3]) {
        const req = http.expectOne(url(`/api/todos/${n}`));
        http.expectNone(r => r.url !== url(`/api/todos/${n}`));
        req.flush({ ok: n });
        await flushAsync();
      }

      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('idle');
    });

    it('marks other 4xx refused, keeps status and body, and goes on with other rows', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent });
      await save('/api/todos/bad', ['bad']);
      await save('/api/todos/good', ['good']);
      await service.start();
      await flushAsync();

      http
        .expectOne(url('/api/todos/bad'))
        .flush(
          { code: 'invalid_title', message: 'Title must not be empty' },
          { status: 422, statusText: 'Unprocessable Entity' },
        );
      await flushAsync();

      http.expectOne(url('/api/todos/good')).flush({ id: 'good', sync_seq: 10 });
      await flushAsync();

      expect(onSent).toHaveBeenCalledTimes(1);
      expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ rowIds: ['good'] }), {
        id: 'good',
        sync_seq: 10,
      });
      expect(latestPending).toEqual([]);
      expect(latestRejected).toHaveLength(1);
      expect(latestRejected[0]).toMatchObject({
        rowIds: ['bad'],
        status: 'rejected',
        reported: true,
        attempts: 1,
        lastStatus: 422,
        lastError: 'Title must not be empty',
        responseBody: { code: 'invalid_title', message: 'Title must not be empty' },
      });
      expect(refusedIds).toEqual([latestRejected[0].id]);
      expect(latestStatus).toBe('idle');
    });

    it('holds a row named by an entry and releases it after the entry is sent', async () => {
      const released = recordReleases();
      const apply = vi.fn().mockResolvedValue(undefined);
      await save('/api/todos/t1', ['t1']);

      await service.receive(incoming('t1', 5), apply);
      expect(apply).not.toHaveBeenCalled();
      expect(await held().get('t1')).toMatchObject({ id: 't1', entity: 'todos', sync_seq: 5 });

      await service.start();
      await flushAsync();
      http.expectOne(url('/api/todos/t1')).flush({ ok: true });
      await flushAsync();

      expect(released.map(r => [r.id, r.sync_seq])).toEqual([['t1', 5]]);
      expect(await held().count()).toBe(0);
    });

    it('applies a row no entry names directly, dropping any held version', async () => {
      const released = recordReleases();
      await held().put({ id: 't1', entity: 'todos', sync_seq: 1, data: null });
      const apply = vi.fn().mockResolvedValue(undefined);

      await service.receive(incoming('t1', 2), apply);

      expect(apply).toHaveBeenCalledTimes(1);
      expect(await held().count()).toBe(0);
      expect(released).toEqual([]);
    });

    it('clears entries and held rows when local data is wiped', async () => {
      await save('/api/todos/t1', ['t1']);
      await service.receive(incoming('t1', 3), vi.fn());
      expect(await entries().count()).toBe(1);
      expect(await held().count()).toBe(1);

      auth.setUser(null);
      await auth.triggerWipe();
      await flushAsync();

      expect(await entries().count()).toBe(0);
      expect(await held().count()).toBe(0);
      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('paused');
    });

    it('ignores incoming rows once the user is signed out', async () => {
      const apply = vi.fn().mockResolvedValue(undefined);
      auth.setUser(null);

      await service.receive(incoming('t1', 4), apply);

      expect(apply).not.toHaveBeenCalled();
      expect(await held().count()).toBe(0);
    });

    it('survives a reload with waiting and refused entries intact', async () => {
      setup({ reuse: true, outboxConfig: { retryRefusedAtStart: false } });
      await save('/api/todos/bad', ['bad']);
      await save('/api/todos/waiting', ['waiting']);
      await service.start();
      await flushAsync();

      http
        .expectOne(url('/api/todos/bad'))
        .flush({ message: 'bad' }, { status: 400, statusText: 'Bad Request' });
      await flushAsync();
      const second = http.expectOne(url('/api/todos/waiting'));
      network.notifyStatusChange(false);
      second.error(new ProgressEvent('error'));
      await flushAsync();
      expect(latestStatus).toBe('offline');

      // Reload: a new service on the same database.
      setup({ reuse: true, outboxConfig: { retryRefusedAtStart: false } });
      await flushAsync();

      expect(latestPending.map(e => e.rowIds)).toEqual([['waiting']]);
      expect(latestPending[0].attempts).toBe(1);
      expect(latestRejected.map(e => e.rowIds)).toEqual([['bad']]);
      http.expectNone(url('/api/todos/waiting'));

      await service.start();
      await flushAsync();
      http.expectOne(url('/api/todos/waiting')).flush({ ok: true });
      await flushAsync();

      expect(latestPending).toEqual([]);
      expect(latestRejected).toHaveLength(1);
    });

    describe('two tabs on one database', () => {
      it('sends each entry exactly once, never two requests at a time', async () => {
        const locks = createLocksFake();
        cleanups.push(replaceLocks(locks));
        const other = openTab();
        await service.start();
        await other.start();

        await save('/api/todos/1', ['t1']);
        await flushAsync();
        // `expectOne` fails unless exactly one request is open, and takes it out of the open list.
        const first = http.expectOne(() => true);
        expect(first.request.url).toBe(url('/api/todos/1'));

        // The other tab enqueues while the first tab's request is in flight.
        await other.enqueue({ kind: 'todos.save', method: 'POST', path: '/api/todos/2' });
        await flushAsync();
        http.expectNone(() => true);

        first.flush({ ok: 1 });
        await flushAsync();
        const second = http.expectOne(() => true);
        expect(second.request.url).toBe(url('/api/todos/2'));
        second.flush({ ok: 2 });
        await flushAsync();

        http.expectNone(() => true);
        expect(await entries().count()).toBe(0);
        expect(locks.maxHolders).toBe(1);
        expect([...locks.names]).toEqual([
          `${mode === 'shared' ? APP_DB_NAME : 'erno'}-erno-outbox`,
        ]);
      });

      it('shows changes made by another tab in pending$ and rejected$', async () => {
        const other = openTab();
        await other.enqueue({ kind: 'todos.save', method: 'POST', path: '/api/todos/1' });
        await flushAsync();
        expect(latestPending.map(e => e.path)).toEqual(['/api/todos/1']);

        await other.start();
        await flushAsync();
        http
          .expectOne(url('/api/todos/1'))
          .flush({ message: 'no' }, { status: 409, statusText: 'Conflict' });
        await flushAsync();

        expect(latestPending).toEqual([]);
        expect(latestRejected.map(e => e.path)).toEqual(['/api/todos/1']);
      });
    });
  });

  describe('with the outbox in the app database', () => {
    let shared: AppDb;

    beforeEach(() => {
      db.close();
      setup({ storage: 'shared' });
      shared = appDb!;
    });

    it('keeps neither row nor entry, and sends nothing, when the app transaction fails', async () => {
      await service.start();
      await expect(
        shared.transaction('rw', shared.todos, shared.ernoOutbox, async () => {
          await shared.todos.put({ id: 't1', title: 'Buy milk' });
          await save('/api/todos/t1', ['t1']);
          throw new Error('app failed');
        }),
      ).rejects.toThrow('app failed');
      await flushAsync();

      http.expectNone(() => true);
      expect(await shared.todos.count()).toBe(0);
      expect(await shared.ernoOutbox.count()).toBe(0);
      expect(latestStatus).toBe('idle');
    });

    it('saves the entry with the app transaction and sends only after it commits', async () => {
      await service.start();

      // Control: outside a transaction, this many database steps are plenty
      // for the request to go out.
      await save('/api/todos/t0', ['t0']);
      for (let i = 0; i < 30; i++) await shared.todos.get('t0');
      http.expectOne(url('/api/todos/t0')).flush({ ok: true });
      await flushAsync();

      let requestsWhileOpen = -1;
      await shared.transaction('rw', shared.todos, shared.ernoOutbox, async () => {
        await shared.todos.put({ id: 't1', title: 'Buy milk' });
        await save('/api/todos/t1', ['t1']);
        for (let i = 0; i < 30; i++) await shared.todos.get('t1');
        requestsWhileOpen = http.match(() => true).length;
      });
      expect(requestsWhileOpen).toBe(0);
      await flushAsync();

      http.expectOne(url('/api/todos/t1')).flush({ ok: true });
      await flushAsync();
      expect(await shared.todos.count()).toBe(1);
      expect(await shared.ernoOutbox.count()).toBe(0);
    });

    it('fails loudly when the app transaction does not include the outbox table', async () => {
      await expect(
        shared.transaction('rw', shared.todos, async () => {
          await save('/api/todos/t1', ['t1']);
        }),
      ).rejects.toThrow();
      expect(await shared.ernoOutbox.count()).toBe(0);
    });

    it('runs onSent in one transaction over the whole app database', async () => {
      let transactionTables: string[] = [];
      service.register('todos.save', {
        onSent: async (_entry, answer) => {
          transactionTables = [...(Dexie.currentTransaction?.storeNames ?? [])].sort();
          expect(Dexie.currentTransaction?.db).toBe(shared);
          await shared.todos.put(answer as Todo);
        },
      });
      await service.start();
      await save('/api/todos/t1', ['t1']);
      await flushAsync();
      http.expectOne(url('/api/todos/t1')).flush({ id: 't1', title: 'From server' });
      await flushAsync();

      expect(transactionTables).toEqual(['ernoOutbox', 'ernoOutboxHeld', 'todos']);
      expect(await shared.todos.get('t1')).toEqual({ id: 't1', title: 'From server' });
      expect(await shared.ernoOutbox.count()).toBe(0);
    });

    it('rolls back the row written by a failing onSent and keeps the entry', async () => {
      let fail = true;
      service.register('todos.save', {
        onSent: async (_entry, answer) => {
          await shared.todos.put(answer as Todo);
          if (fail) throw new Error('onSent failed');
        },
      });
      await service.start();
      await save('/api/todos/t1', ['t1']);
      await flushAsync();
      http.expectOne(url('/api/todos/t1')).flush({ id: 't1', title: 'From server' });
      await flushAsync();

      expect(await shared.todos.count()).toBe(0);
      const kept = await shared.ernoOutbox.toArray();
      expect(kept).toHaveLength(1);
      expect(kept[0]).toMatchObject({ status: 'pending', attempts: 1, lastError: 'onSent failed' });
      expect(latestStatus).toBe('waiting');
      expect(savedCount).toBe(0);

      fail = false;
      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/api/todos/t1')).flush({ id: 't1', title: 'From server' });
      await flushAsync();
      expect(await shared.todos.count()).toBe(1);
      expect(await shared.ernoOutbox.count()).toBe(0);
    });

    it('releases held rows inside the finishing transaction', async () => {
      const inTransaction: boolean[] = [];
      service.setRowApplier(async row => {
        inTransaction.push(Dexie.currentTransaction?.db === shared);
        await shared.todos.put({ id: row.id, title: 'held' });
        return true;
      });
      await save('/api/todos/t1', ['t1']);
      await service.receive(incoming('t1', 4), vi.fn());
      await service.start();
      await flushAsync();
      http.expectOne(url('/api/todos/t1')).flush({ ok: true });
      await flushAsync();

      expect(inTransaction).toEqual([true]);
      expect(await shared.todos.get('t1')).toEqual({ id: 't1', title: 'held' });
      expect(await shared.ernoOutboxHeld.count()).toBe(0);
    });

    it('discards in one transaction: a failing onDiscarded rolls back its writes and keeps the entry', async () => {
      let fail = true;
      service.register('todos.save', {
        onDiscarded: async () => {
          await shared.todos.put({ id: 't1', title: 'reverted' });
          if (fail) throw new Error('discard failed');
        },
      });
      service.setRowApplier(async () => true);
      const entry = await save('/api/todos/t1', ['t1']);
      await service.receive(incoming('t1', 4), vi.fn());

      await expect(service.discard(entry.id)).rejects.toThrow('discard failed');
      expect(await shared.ernoOutbox.count()).toBe(1);
      expect(await shared.ernoOutboxHeld.count()).toBe(1);
      expect(await shared.todos.count()).toBe(0);

      fail = false;
      await service.discard(entry.id);
      expect(await shared.ernoOutbox.count()).toBe(0);
      expect(await shared.ernoOutboxHeld.count()).toBe(0);
      expect(await shared.todos.get('t1')).toEqual({ id: 't1', title: 'reverted' });
    });

    it('keeps a row held when its handler refuses it, and still discards the entry', async () => {
      service.register('todos.save', {
        onDiscarded: async () => {
          await shared.todos.put({ id: 't1', title: 'reverted' });
        },
      });
      service.setRowApplier(async () => {
        throw new Error('apply failed');
      });
      const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined);
      const entry = await save('/api/todos/t1', ['t1']);
      await service.receive(incoming('t1', 4), vi.fn());

      await service.discard(entry.id);
      expect(await shared.ernoOutbox.count()).toBe(0);
      expect(await shared.ernoOutboxHeld.count()).toBe(1);
      expect(await shared.todos.get('t1')).toEqual({ id: 't1', title: 'reverted' });
      expect(errors).toHaveBeenCalled();
    });

    it('receives a row inside one transaction over the app database', async () => {
      let tables: string[] = [];
      await service.receive(incoming('t1', 1), async () => {
        tables = [...(Dexie.currentTransaction?.storeNames ?? [])].sort();
        await shared.todos.put({ id: 't1', title: 'pulled' });
      });
      expect(tables).toEqual(['ernoOutbox', 'ernoOutboxHeld', 'todos']);
      expect(await shared.todos.count()).toBe(1);
    });

    it('joins the transaction already open on the app database', async () => {
      await shared.transaction('rw', shared.todos, shared.ernoOutbox, shared.ernoOutboxHeld, async () => {
        const outer = Dexie.currentTransaction;
        await service.receive(incoming('t1', 1), async () => {
          expect(Dexie.currentTransaction).toBe(outer);
        });
        expect(await service.entriesNaming(['t1'])).toEqual([]);
      });
    });

    it('throws when entries and held rows are tables of two databases', () => {
      const other = new AppDb('erno-outbox-spec-other');
      cleanups.push(async () => {
        other.close();
        await Dexie.delete('erno-outbox-spec-other');
      });
      expect(() =>
        setup({
          reuse: true,
          storageFactory: () => ({ entries: shared.ernoOutbox, held: other.ernoOutboxHeld }),
        }),
      ).toThrow(/one database/);
    });
  });

  describe('answers', () => {
    type SendMode = 'built-in request' | 'custom send returning a Promise' | 'custom send returning an Observable';
    const sendModes: SendMode[] = [
      'built-in request',
      'custom send returning a Promise',
      'custom send returning an Observable',
    ];

    describe.each(sendModes)('through the %s', sendMode => {
      const custom = sendMode !== 'built-in request';
      /** Where a request for `path` goes in this mode. */
      const target = (path: string) => (custom ? `http://api/custom${path}` : url(path));

      function registerSave(handlers: OutboxKindHandlers = {}): void {
        if (!custom) {
          service.register('todos.save', handlers);
          return;
        }
        service.register('todos.save', {
          ...handlers,
          send: entry => {
            const request = httpClient.post(target(entry.path!), entry.body);
            return sendMode === 'custom send returning a Promise' ? firstValueFrom(request) : request;
          },
        });
      }

      async function startWith(paths: string[], handlers: OutboxKindHandlers = {}) {
        registerSave(handlers);
        await service.start();
        const saved = [];
        for (const path of paths) saved.push(await save(path, [path]));
        await flushAsync();
        return saved;
      }

      it('counts a 2xx as sent and hands the answer to onSent', async () => {
        const onSent = vi.fn().mockResolvedValue(undefined);
        const [entry] = await startWith(['/api/todos/1'], { onSent });
        http.expectOne(target('/api/todos/1')).flush({ id: 't1', sync_seq: 3 });
        await flushAsync();

        expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id }), {
          id: 't1',
          sync_seq: 3,
        });
        expect(await db.outbox.count()).toBe(0);
        expect(latestStatus).toBe('idle');
        expect(savedCount).toBe(1);
      });

      it('counts a status in acceptStatuses as sent', async () => {
        const onSent = vi.fn().mockResolvedValue(undefined);
        await startWith(['/api/todos/1'], { onSent, acceptStatuses: [404] });
        http
          .expectOne(target('/api/todos/1'))
          .flush({ message: 'already gone' }, { status: 404, statusText: 'Not Found' });
        await flushAsync();

        expect(onSent).toHaveBeenCalledWith(expect.anything(), { message: 'already gone' });
        expect(await db.outbox.count()).toBe(0);
        expect(latestRejected).toEqual([]);
        expect(refusedIds).toEqual([]);
        expect(savedCount).toBe(1);
        expect(latestStatus).toBe('idle');
      });

      it('waits for a numeric Retry-After on 429, then sends again', async () => {
        await startWith(['/api/todos/1']);
        http.expectOne(target('/api/todos/1')).flush('rate limited', {
          status: 429,
          statusText: 'Too Many Requests',
          headers: new HttpHeaders({ 'Retry-After': '12' }),
        });
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        expect(latestPending).toHaveLength(1);
        expect(latestPending[0]).toMatchObject({ attempts: 1, lastStatus: 429 });
        expect(latestRejected).toEqual([]);

        await vi.advanceTimersByTimeAsync(11_999);
        http.expectNone(target('/api/todos/1'));
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: true });
        await flushAsync();

        expect(latestPending).toEqual([]);
        expect(latestStatus).toBe('idle');
      });

      it('waits for an HTTP-date Retry-After on 429', async () => {
        vi.setSystemTime(new Date('2026-01-01T12:00:00Z'));
        await startWith(['/api/todos/1']);
        http.expectOne(target('/api/todos/1')).flush('rate limited', {
          status: 429,
          statusText: 'Too Many Requests',
          headers: new HttpHeaders({ 'Retry-After': 'Thu, 01 Jan 2026 12:00:08 GMT' }),
        });
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        await vi.advanceTimersByTimeAsync(7_999);
        http.expectNone(target('/api/todos/1'));
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: true });
        await flushAsync();
        expect(latestPending).toEqual([]);
      });

      it('falls back to backoff when 429 has no Retry-After', async () => {
        await startWith(['/api/todos/1']);
        http
          .expectOne(target('/api/todos/1'))
          .flush('rate limited', { status: 429, statusText: 'Too Many Requests' });
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        await vi.advanceTimersByTimeAsync(999);
        http.expectNone(target('/api/todos/1'));
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: true });
        await flushAsync();
        expect(latestPending).toEqual([]);
      });

      it.each([
        { label: 'a network error (0)', fail: (req: TestRequest) => req.error(new ProgressEvent('error')), status: null },
        { label: '408', fail: (req: TestRequest) => req.flush('t', { status: 408, statusText: 'Request Timeout' }), status: 408 },
        { label: '500', fail: (req: TestRequest) => req.flush('boom', { status: 500, statusText: 'Server Error' }), status: 500 },
        { label: '503', fail: (req: TestRequest) => req.flush('down', { status: 503, statusText: 'Unavailable' }), status: 503 },
      ])('keeps the entry after $label, stops sending, and backs off', async ({ fail, status }) => {
        const onSent = vi.fn().mockResolvedValue(undefined);
        await startWith(['/api/todos/1', '/api/todos/2'], { onSent });

        fail(http.expectOne(target('/api/todos/1')));
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        expect(latestPending).toHaveLength(2);
        expect(latestPending[0]).toMatchObject({ attempts: 1, lastStatus: status });
        expect(latestRejected).toEqual([]);
        http.expectNone(target('/api/todos/2'));
        expect(onSent).not.toHaveBeenCalled();
        expect(savedCount).toBe(0);

        await vi.advanceTimersByTimeAsync(1_000);
        await flushAsync();
        fail(http.expectOne(target('/api/todos/1')));
        await flushAsync();

        await vi.advanceTimersByTimeAsync(1_999);
        http.expectNone(target('/api/todos/1'));
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: 1 });
        await flushAsync();
        http.expectOne(target('/api/todos/2')).flush({ ok: 2 });
        await flushAsync();

        expect(onSent).toHaveBeenCalledTimes(2);
        expect(latestPending).toEqual([]);
        expect(latestStatus).toBe('idle');
        expect(savedCount).toBe(1);
      });

      it('gives up on an answer after answerTimeoutMs and sends again', async () => {
        setup({ outboxConfig: { answerTimeoutMs: 5_000 } });
        await startWith(['/api/todos/1']);
        const first = http.expectOne(target('/api/todos/1'));

        await vi.advanceTimersByTimeAsync(4_999);
        expect(latestStatus).toBe('sending');
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        expect(latestPending[0]).toMatchObject({ attempts: 1, lastStatus: null });
        if (sendMode !== 'custom send returning a Promise') {
          expect(first.cancelled).toBe(true);
        } else {
          // A Promise cannot be cancelled; its late answer is ignored.
          first.flush({ late: true });
          await flushAsync();
          expect(latestPending).toHaveLength(1);
        }

        await vi.advanceTimersByTimeAsync(1_000);
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: true });
        await flushAsync();
        expect(latestPending).toEqual([]);
      });

      it('pauses on 401 until the same person signs in again, without refusing', async () => {
        await startWith(['/api/todos/1']);
        http
          .expectOne(target('/api/todos/1'))
          .flush('unauthorized', { status: 401, statusText: 'Unauthorized' });
        await flushAsync();

        expect(latestStatus).toBe('paused');
        expect(latestPending).toHaveLength(1);
        expect(latestRejected).toEqual([]);

        await vi.advanceTimersByTimeAsync(60_000);
        await flushAsync();
        http.expectNone(target('/api/todos/1'));

        auth.setUser({ ...U1 });
        await flushAsync();
        http.expectOne(target('/api/todos/1')).flush({ ok: true });
        await flushAsync();

        expect(latestPending).toEqual([]);
        expect(latestStatus).toBe('idle');
      });

      it.each([400, 403, 404, 409, 422])(
        'refuses on %i and goes on with the next entry',
        async status => {
          const onSent = vi.fn().mockResolvedValue(undefined);
          const [bad] = await startWith(['/api/todos/1', '/api/todos/2'], { onSent });
          http
            .expectOne(target('/api/todos/1'))
            .flush({ message: `refused ${status}` }, { status, statusText: 'Refused' });
          await flushAsync();
          http.expectOne(target('/api/todos/2')).flush({ ok: true });
          await flushAsync();

          expect(onSent).toHaveBeenCalledTimes(1);
          expect(latestRejected).toHaveLength(1);
          expect(latestRejected[0]).toMatchObject({
            id: bad.id,
            status: 'rejected',
            lastStatus: status,
            lastError: `refused ${status}`,
          });
          expect(refusedIds).toEqual([bad.id]);
          expect(latestPending).toEqual([]);
          expect(latestStatus).toBe('idle');
        },
      );
    });

    describe('through a custom send', () => {
      it('counts a returned value as sent, without any request', async () => {
        const onSent = vi.fn().mockResolvedValue(undefined);
        const send = vi.fn().mockResolvedValue({ computed: true });
        service.register('todos.local', { send, onSent });
        await service.start();
        const entry = await service.enqueue({ kind: 'todos.local', rowIds: ['t1'], body: { a: 1 } });
        await flushAsync();

        expect(send).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id, body: { a: 1 } }));
        expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id }), {
          computed: true,
        });
        expect(entry.method).toBeUndefined();
        expect(entry.path).toBeUndefined();
        expect(await db.outbox.count()).toBe(0);
      });

      it('may make several requests; a failing later request keeps the entry', async () => {
        const onSent = vi.fn().mockResolvedValue(undefined);
        service.register('todos.split', {
          send: async () => {
            await firstValueFrom(httpClient.post('http://api/api/split/a', {}));
            return firstValueFrom(httpClient.post('http://api/api/split/b', {}));
          },
          onSent,
        });
        await service.start();
        await service.enqueue({ kind: 'todos.split', rowIds: ['t1'] });
        await flushAsync();

        http.expectOne('http://api/api/split/a').flush({ a: true });
        await flushAsync();
        http
          .expectOne('http://api/api/split/b')
          .flush('down', { status: 503, statusText: 'Unavailable' });
        await flushAsync();
        expect(latestStatus).toBe('waiting');
        expect(latestPending[0]).toMatchObject({ lastStatus: 503 });

        await vi.advanceTimersByTimeAsync(1_000);
        await flushAsync();
        http.expectOne('http://api/api/split/a').flush({ a: true });
        await flushAsync();
        http.expectOne('http://api/api/split/b').flush({ b: true });
        await flushAsync();

        expect(onSent).toHaveBeenCalledWith(expect.anything(), { b: true });
        expect(latestPending).toEqual([]);
      });

      it('keeps the entry and backs off when send throws a non-HTTP error', async () => {
        const send = vi
          .fn()
          .mockRejectedValueOnce(new Error('cannot build body'))
          .mockResolvedValueOnce({ ok: true });
        service.register('todos.local', { send });
        await service.start();
        await service.enqueue({ kind: 'todos.local', rowIds: ['t1'] });
        await flushAsync();

        expect(latestStatus).toBe('waiting');
        expect(latestPending[0]).toMatchObject({
          status: 'pending',
          attempts: 1,
          lastStatus: null,
          lastError: 'cannot build body',
        });
        expect(latestRejected).toEqual([]);

        await vi.advanceTimersByTimeAsync(999);
        expect(send).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
        expect(send).toHaveBeenCalledTimes(2);
        expect(latestPending).toEqual([]);
      });

      it('keeps the entry when send throws synchronously', async () => {
        service.register('todos.local', {
          send: () => {
            throw new Error('sync failure');
          },
        });
        await service.start();
        await service.enqueue({ kind: 'todos.local' });
        await flushAsync();
        expect(latestStatus).toBe('waiting');
        expect(latestPending[0]).toMatchObject({ lastError: 'sync failure' });
      });

      it('gives up on a send that never answers and calls it again', async () => {
        setup({ outboxConfig: { answerTimeoutMs: 2_000 } });
        const send = vi
          .fn()
          .mockReturnValueOnce(new Promise(() => undefined))
          .mockResolvedValueOnce({ ok: true });
        service.register('todos.local', { send });
        await service.start();
        await service.enqueue({ kind: 'todos.local' });
        await flushAsync();

        await vi.advanceTimersByTimeAsync(2_000);
        await flushAsync();
        expect(latestStatus).toBe('waiting');
        await vi.advanceTimersByTimeAsync(1_000);
        await flushAsync();
        expect(send).toHaveBeenCalledTimes(2);
        expect(latestPending).toEqual([]);
      });

      it('pauses without refusing on a fatal sign-in renewal error (401 from /api/auth/)', async () => {
        const onSent = vi.fn();
        const send = vi.fn().mockRejectedValue(
          new HttpErrorResponse({ status: 401, statusText: 'Unauthorized', url: 'http://api/api/auth/refresh' }),
        );
        service.register('todos.local', { send, onSent, acceptStatuses: [401] });
        await service.start();
        await service.enqueue({ kind: 'todos.local' });
        await flushAsync();

        expect(latestStatus).toBe('paused');
        expect(latestPending).toHaveLength(1);
        expect(latestRejected).toEqual([]);
        expect(onSent).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(60_000);
        expect(send).toHaveBeenCalledTimes(1);
      });

      it.each([404, 400, 503, 0])(
        'tries later on a non-fatal sign-in renewal error (%i from /api/auth/), never refusing or accepting',
        async status => {
          const onSent = vi.fn();
          const send = vi
            .fn()
            .mockRejectedValueOnce(
              new HttpErrorResponse({ status, statusText: 'x', url: 'http://api/api/auth/refresh' }),
            )
            .mockResolvedValueOnce({ ok: true });
          service.register('todos.local', { send, onSent, acceptStatuses: [404] });
          await service.start();
          await service.enqueue({ kind: 'todos.local' });
          await flushAsync();

          expect(latestStatus).toBe('waiting');
          expect(latestRejected).toEqual([]);
          expect(onSent).not.toHaveBeenCalled();
          expect(latestPending).toHaveLength(1);

          await vi.advanceTimersByTimeAsync(1_000);
          await flushAsync();
          expect(onSent).toHaveBeenCalledWith(expect.anything(), { ok: true });
          expect(latestPending).toEqual([]);
        },
      );
    });

    it('refuses enqueue of an entry with neither method and path nor a registered send', async () => {
      await expect(service.enqueue({ kind: 'todos.save' })).rejects.toThrow(/method and path/);
      await expect(
        service.enqueue({ kind: 'todos.save', method: 'POST' }),
      ).rejects.toThrow(/method and path/);
      await expect(
        service.enqueue({ kind: 'todos.save', path: '/api/todos' }),
      ).rejects.toThrow(/method and path/);
      // Handlers without a send do not count.
      service.register('todos.save', { onSent: vi.fn() });
      await expect(service.enqueue({ kind: 'todos.save' })).rejects.toThrow(/method and path/);
      expect(await db.outbox.count()).toBe(0);
    });

    it('backs off 1 s, doubling up to 30 s', async () => {
      await service.start();
      await save('/api/todos/1');
      await flushAsync();

      for (const delay of [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]) {
        http.expectOne(url('/api/todos/1')).flush('down', { status: 503, statusText: 'Unavailable' });
        await flushAsync();
        await vi.advanceTimersByTimeAsync(delay - 1);
        http.expectNone(url('/api/todos/1'));
        await vi.advanceTimersByTimeAsync(1);
        await flushAsync();
      }
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('jitters the backoff by up to 20%', async () => {
      vi.mocked(Math.random).mockReturnValue(0);
      await service.start();
      await save('/api/todos/1');
      await flushAsync();

      http.expectOne(url('/api/todos/1')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      await vi.advanceTimersByTimeAsync(799);
      http.expectNone(url('/api/todos/1'));
      await vi.advanceTimersByTimeAsync(1);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
    });

    it('resets the backoff after a success', async () => {
      await service.start();
      await save('/api/todos/1');
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();

      await save('/api/todos/2');
      await flushAsync();
      http.expectOne(url('/api/todos/2')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      // Back to the first delay, not the second.
      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/api/todos/2')).flush({ ok: true });
      await flushAsync();
    });
  });

  describe('order', () => {
    it('keeps order across a transient failure', async () => {
      await save('/api/todos/1');
      await save('/api/todos/2');
      await service.start();
      await flushAsync();

      http
        .expectOne(url('/api/todos/1'))
        .flush('unavailable', { status: 503, statusText: 'Service Unavailable' });
      await flushAsync();
      http.expectNone(url('/api/todos/2'));

      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/api/todos/2')).flush({ ok: true });
      await flushAsync();

      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('idle');
    });

    it('awaits onSent before removing the entry', async () => {
      let finishOnSent!: () => void;
      service.register('todos.save', {
        onSent: () => new Promise<void>(resolve => (finishOnSent = resolve)),
      });
      await service.start();
      await save('/api/todos/1', ['t1']);
      await flushAsync();

      http.expectOne(url('/api/todos/1')).flush({ id: 't1' });
      await flushAsync();
      expect(await db.outbox.count()).toBe(1);

      finishOnSent();
      await flushAsync();
      expect(await db.outbox.count()).toBe(0);
    });

    it('sends an entry enqueued just as the request before it completes', async () => {
      await service.start();
      await save('/api/todos/1', ['t1']);
      await flushAsync();

      const first = http.expectOne(url('/api/todos/1'));
      const enqueued = save('/api/todos/2', ['t2']);
      first.flush({ id: 't1' });
      await enqueued;
      await flushAsync();

      http.expectOne(url('/api/todos/2')).flush({ id: 't2' });
      await flushAsync();
      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('idle');
    });

    it('notices an entry stored just as a run that found nothing finishes', async () => {
      const locks = createLocksFake();
      cleanups.push(replaceLocks(locks));
      await service.start();
      await flushAsync();

      for (let moment = 0; moment < 10; moment++) {
        // Stored without enqueue, so nothing asks to send it.
        await db.outbox.add({
          userId: 'u1',
          kind: 'todos.save',
          method: 'POST',
          path: `/api/todos/${moment}`,
          rowIds: [],
          status: 'pending',
          reported: false,
          createdAt: Date.now(),
          attempts: 0,
          lastStatus: null,
          lastError: null,
          responseBody: null,
        });
        // This run finds nothing: the lock is granted without running it.
        const request = vi.spyOn(locks, 'request').mockResolvedValueOnce(undefined);
        appState.notifyStateChange('background');
        appState.notifyStateChange('active');
        for (let i = 0; i < moment; i++) await Promise.resolve();
        request.mockRestore();
        appState.notifyStateChange('background');
        appState.notifyStateChange('active');
        await flushAsync();

        http.expectOne(url(`/api/todos/${moment}`)).flush({ ok: true });
        await flushAsync();
      }
      expect(await db.outbox.count()).toBe(0);
    });
  });

  describe('trying again', () => {
    async function failFirstAttempt(): Promise<void> {
      await service.start();
      await save('/api/todos/1', ['t1']);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).error(new ProgressEvent('error'));
      await flushAsync();
      expect(latestStatus).toBe('waiting');
    }

    it('when the network comes back', async () => {
      await failFirstAttempt();
      network.notifyStatusChange(false);
      await flushAsync();
      expect(latestStatus).toBe('offline');
      http.expectNone(() => true);

      network.notifyStatusChange(true);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      expect(latestStatus).toBe('idle');
    });

    it('when the app comes back to the front after the wait has passed', async () => {
      await failFirstAttempt();
      appState.notifyStateChange('background');
      // Timers do not run in the background; only the clock moves on.
      vi.setSystemTime(Date.now() + 5_000);
      appState.notifyStateChange('active');
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('when the same person signs in again after a 401', async () => {
      await service.start();
      await save('/api/todos/1');
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush('no', { status: 401, statusText: 'Unauthorized' });
      await flushAsync();
      expect(latestStatus).toBe('paused');

      auth.setUser(null);
      auth.setUser({ ...U1 });
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('when the app starts', async () => {
      await failFirstAttempt();
      setup({ reuse: true });
      await service.start();
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('when a new entry is enqueued, oldest first', async () => {
      await failFirstAttempt();
      await save('/api/todos/2', ['t2']);
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/api/todos/2')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('does not send forever when a renewed sign-in is refused too', async () => {
      await service.start();
      await save('/api/todos/1');
      await flushAsync();

      // Renewing the sign-in announces the same person, then the server still says 401.
      const req = http.expectOne(url('/api/todos/1'));
      auth.setUser({ ...U1 });
      req.flush('no', { status: 401, statusText: 'Unauthorized' });
      await flushAsync();
      auth.setUser({ ...U1 });
      await flushAsync();
      const again = http.expectOne(url('/api/todos/1'));
      auth.setUser({ ...U1 });
      again.flush('no', { status: 401, statusText: 'Unauthorized' });
      await flushAsync();
      await vi.advanceTimersByTimeAsync(120_000);
      await flushAsync();

      http.expectNone(() => true);
      expect(latestStatus).toBe('paused');
    });

    it('not on a renewed sign-in while nothing is paused', async () => {
      await service.start();
      await save('/api/todos/1');
      await flushAsync();
      http.expectOne(url('/api/todos/1')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();

      auth.setUser({ ...U1 });
      await flushAsync();
      http.expectNone(() => true);
      expect(latestStatus).toBe('waiting');
    });
  });

  describe('refusals', () => {
    async function refuse(path: string, status = 400): Promise<void> {
      http.expectOne(url(path)).flush({ message: 'no' }, { status, statusText: 'Refused' });
      await flushAsync();
    }

    it('block only later entries naming their rows, passed on through waiting entries', async () => {
      const a = await save('/a', ['x']);
      await save('/b', ['x', 'y']);
      await save('/c', ['y']);
      await save('/d', ['z']);
      await save('/e');
      await service.start();
      await flushAsync();

      await refuse('/a');
      http.expectOne(url('/d')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/e')).flush({ ok: true });
      await flushAsync();
      http.expectNone(() => true);

      expect(latestPending.map(e => e.path)).toEqual(['/b', '/c']);
      expect(latestRejected.map(e => e.path)).toEqual(['/a']);
      expect(latestStatus).toBe('idle');

      await service.retry(a.id);
      await flushAsync();
      for (const path of ['/a', '/b', '/c']) {
        http.expectOne(url(path)).flush({ ok: true });
        await flushAsync();
      }
      expect(latestPending).toEqual([]);
      expect(latestRejected).toEqual([]);
    });

    it('block only through the rows an entry waits on, when it says which', async () => {
      // A split moves item s into group g2, naming s so its server versions are
      // held, but waits only on g2: a refused create of s must not stop it.
      await save('/create-s', ['s']);
      await save('/split', ['g2', 's'], { waitsOn: ['g2'] });
      await save('/rename-g2', ['g2']);
      await save('/edit-s', ['s']);
      await service.start();
      await flushAsync();

      await refuse('/create-s');
      http.expectOne(url('/split')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/rename-g2')).flush({ ok: true });
      await flushAsync();
      http.expectNone(() => true);

      expect(latestPending.map(e => e.path)).toEqual(['/edit-s']);
      expect(latestRejected.map(e => e.path)).toEqual(['/create-s']);
    });

    it('hold up later entries through the rows a refused entry waits on', async () => {
      await save('/split', ['g2', 's'], { waitsOn: ['g2'] });
      await save('/rename-g2', ['g2']);
      await save('/edit-s', ['s']);
      await service.start();
      await flushAsync();

      await refuse('/split');
      http.expectOne(url('/edit-s')).flush({ ok: true });
      await flushAsync();
      http.expectNone(() => true);
      expect(latestPending.map(e => e.path)).toEqual(['/rename-g2']);
    });

    it('store waitsOn without repeats, and leave it out when not given', async () => {
      const a = await save('/a', ['x', 'y'], { waitsOn: ['x', 'x'] });
      const b = await save('/b', ['x']);
      expect((await entries().get(a.id))?.waitsOn).toEqual(['x']);
      expect((await entries().get(b.id))?.waitsOn).toBeUndefined();
    });

    it('do not bring back an entry discarded while its refusal was being recorded', async () => {
      const refusedEvents: OutboxEntry[] = [];
      service.refused$.subscribe(e => refusedEvents.push(e));
      await service.start();
      const entry = await save('/a', ['x']);
      await flushAsync();
      // The entry disappears (a discard in another tab, or a wipe) just as the refusal arrives.
      const req = http.expectOne(url('/a'));
      await entries().delete(entry.id);
      req.flush({ message: 'no' }, { status: 400, statusText: 'Refused' });
      await flushAsync();

      expect(await entries().count()).toBe(0);
      expect(refusedEvents).toEqual([]);
    });

    it('never block through entries without rows', async () => {
      await save('/a');
      await save('/b');
      await service.start();
      await flushAsync();
      await refuse('/a');
      http.expectOne(url('/b')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('stop blocking once the refused entry is discarded', async () => {
      const onDiscarded = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onDiscarded });
      const a = await save('/a', ['x']);
      await save('/b', ['x']);
      await service.start();
      await flushAsync();
      await refuse('/a');
      http.expectNone(() => true);

      await service.discard(a.id);
      await flushAsync();
      expect(onDiscarded).toHaveBeenCalledWith(expect.objectContaining({ id: a.id }));
      http.expectOne(url('/b')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
      expect(latestRejected).toEqual([]);
    });

    it('are retried by retry(id) and delivered', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent });
      await service.start();
      const entry = await save('/a', ['x']);
      await flushAsync();
      await refuse('/a', 409);
      expect(latestRejected).toHaveLength(1);

      await service.retry(entry.id);
      await flushAsync();
      expect(latestRejected).toEqual([]);
      expect(latestPending[0]).toMatchObject({ attempts: 0, lastStatus: null, reported: true });
      http.expectOne(url('/a')).flush({ id: 'x' });
      await flushAsync();
      expect(onSent).toHaveBeenCalledTimes(1);
      expect(latestPending).toEqual([]);
    });

    it('retry(id) ignores waiting entries and other people', async () => {
      await service.start();
      network.notifyStatusChange(false);
      const entry = await save('/a', ['x']);
      await service.retry(entry.id);
      await service.retry(9_999);
      await flushAsync();
      expect(latestPending).toHaveLength(1);
      expect(latestStatus).toBe('offline');
    });

    it('awaits onDiscarded before deleting, and keeps the entry if it throws', async () => {
      let shouldFail = true;
      const onDiscarded = vi.fn().mockImplementation(async () => {
        if (shouldFail) throw new Error('disk full');
      });
      service.register('todos.save', { onDiscarded });
      await service.start();
      const entry = await save('/a', ['x'], { meta: { previous: null } });
      await flushAsync();
      await refuse('/a');

      await expect(service.discard(entry.id)).rejects.toThrow('disk full');
      expect(await db.outbox.count()).toBe(1);

      shouldFail = false;
      await service.discard(entry.id);
      await flushAsync();
      expect(onDiscarded).toHaveBeenCalledWith(
        expect.objectContaining({ id: entry.id, meta: { previous: null } }),
      );
      expect(await db.outbox.count()).toBe(0);
      expect(latestRejected).toEqual([]);
    });

    it('discarding a backed-off head entry sends the next at once', async () => {
      await service.start();
      const head = await save('/fail');
      await save('/next');
      await flushAsync();
      http.expectOne(url('/fail')).flush('err', { status: 500, statusText: 'Server Error' });
      await flushAsync();
      expect(latestStatus).toBe('waiting');

      await service.discard(head.id);
      await flushAsync();
      http.expectOne(url('/next')).flush({ ok: true });
      await flushAsync();
      expect(latestStatus).toBe('idle');
    });

    it('discards an entry on its way only once its answer is in, so a sent entry stays sent', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      const onDiscarded = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent, onDiscarded });
      await service.start();
      const entry = await save('/a', ['x']);
      await flushAsync();
      const inFlight = http.expectOne(url('/a'));

      let discarded = false;
      const discarding = service.discard(entry.id).then(() => (discarded = true));
      await flushAsync();
      expect(discarded).toBe(false);
      inFlight.flush({ ok: true });
      await discarding;
      await flushAsync();

      expect(onSent).toHaveBeenCalledTimes(1);
      expect(onDiscarded).not.toHaveBeenCalled();
      expect(savedCount).toBe(1);
      expect(await db.outbox.count()).toBe(0);
      expect(latestStatus).toBe('idle');
    });

    it('discards an entry on its way once its answer says to try later', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      const onDiscarded = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent, onDiscarded });
      await service.start();
      const entry = await save('/a', ['x']);
      await flushAsync();
      const inFlight = http.expectOne(url('/a'));

      const discarding = service.discard(entry.id);
      await flushAsync();
      inFlight.flush('down', { status: 503, statusText: 'Service Unavailable' });
      await discarding;
      await flushAsync();

      expect(onSent).not.toHaveBeenCalled();
      expect(onDiscarded).toHaveBeenCalledTimes(1);
      expect(await db.outbox.count()).toBe(0);
      http.expectNone(url('/a'));
    });

    it('calls onDiscarded once for concurrent discards', async () => {
      const finishDiscards: (() => void)[] = [];
      const onDiscarded = vi
        .fn()
        .mockImplementation(() => new Promise<void>(resolve => finishDiscards.push(resolve)));
      service.register('todos.save', { onDiscarded });
      const entry = await save('/a', ['x']);

      const d1 = service.discard(entry.id);
      const d2 = service.discard(entry.id);
      await flushAsync();
      for (const finish of finishDiscards) finish();
      await Promise.all([d1, d2]);

      expect(onDiscarded).toHaveBeenCalledTimes(1);
      expect(await db.outbox.count()).toBe(0);
    });

    it('calls onSent once and onDiscarded never for concurrent discards of an entry on its way', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      const onDiscarded = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent, onDiscarded });
      await service.start();
      const entry = await save('/a', ['x']);
      await flushAsync();
      const inFlight = http.expectOne(url('/a'));

      const d1 = service.discard(entry.id);
      const d2 = service.discard(entry.id);
      await flushAsync();
      inFlight.flush({ ok: true });
      await Promise.all([d1, d2]);
      await flushAsync();

      expect({
        onSent: onSent.mock.calls.length,
        onDiscarded: onDiscarded.mock.calls.length,
      }).toEqual({ onSent: 1, onDiscarded: 0 });
    });

    it(
      'does not send an entry while it is being discarded',
      async () => {
        let finishDiscard!: () => void;
        service.register('todos.save', {
          onDiscarded: () => new Promise<void>(resolve => (finishDiscard = resolve)),
        });
        await service.start();
        await save('/1');
        const second = await save('/2');
        await save('/3');
        await flushAsync();

        const first = http.expectOne(url('/1'));
        const discarding = service.discard(second.id);
        await flushAsync();
        first.flush({ ok: true });
        await flushAsync();
        try {
          http.expectNone(url('/2'));
        } finally {
          finishDiscard();
          await discarding;
          await flushAsync();
          for (const req of http.match(() => true)) req.flush({ ok: true });
          await flushAsync();
          for (const req of http.match(() => true)) req.flush({ ok: true });
          await flushAsync();
        }
      },
    );

    it('sends the entries behind one discarded while another was in flight', async () => {
      await service.start();
      await save('/1');
      const second = await save('/2');
      await save('/3');
      await flushAsync();

      const first = http.expectOne(url('/1'));
      await service.discard(second.id);
      first.flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/3')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });
  });

  describe('events', () => {
    it('saved$ emits once per run in which something was sent', async () => {
      await save('/1');
      await save('/2');
      await save('/3');
      await service.start();
      await flushAsync();
      http.expectOne(url('/1')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/2')).flush({ ok: true });
      await flushAsync();
      expect(savedCount).toBe(0);
      http.expectOne(url('/3')).flush({ ok: true });
      await flushAsync();
      expect(savedCount).toBe(1);

      // A run that sends nothing.
      await save('/4');
      await flushAsync();
      http.expectOne(url('/4')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      expect(savedCount).toBe(1);

      // A run that sends one and then has to wait.
      await save('/5');
      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/4')).flush({ ok: true });
      await flushAsync();
      http.expectOne(url('/5')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      expect(savedCount).toBe(2);

      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/5')).flush({ ok: true });
      await flushAsync();
      expect(savedCount).toBe(3);
    });

    it('saved$ stays quiet when a run only refuses', async () => {
      await save('/1');
      await service.start();
      await flushAsync();
      http.expectOne(url('/1')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      expect(savedCount).toBe(0);
      expect(refusedIds).toHaveLength(1);
    });

    it('refused$ emits each entry once, also after a retry at start and a manual retry', async () => {
      const a = await save('/a', ['x']);
      const b = await save('/b', ['y']);
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      http.expectOne(url('/b')).flush({ message: 'no' }, { status: 422, statusText: 'Bad' });
      await flushAsync();
      expect(refusedIds).toEqual([a.id, b.id]);

      // App start: both are tried once more and refused again, silently.
      setup({ reuse: true });
      await service.start();
      await flushAsync();
      expect(latestRejected).toEqual([]);
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      http.expectOne(url('/b')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      expect(refusedIds).toEqual([]);
      expect(latestRejected).toHaveLength(2);

      await service.retry(a.id);
      await flushAsync();
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      expect(refusedIds).toEqual([]);
      expect(latestRejected.every(e => e.reported)).toBe(true);
    });

    it('retries refused entries at start by default', async () => {
      await save('/a', ['x']);
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();

      setup({ reuse: true });
      await flushAsync();
      expect(latestRejected).toHaveLength(1);
      await service.start();
      await flushAsync();
      expect(latestRejected).toEqual([]);
      expect(latestPending[0]).toMatchObject({ status: 'pending', attempts: 0, lastStatus: null, reported: true });
      http.expectOne(url('/a')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('keeps refused entries refused at start when retryRefusedAtStart is false', async () => {
      await save('/a', ['x']);
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();

      setup({ reuse: true, outboxConfig: { retryRefusedAtStart: false } });
      await service.start();
      await flushAsync();
      http.expectNone(() => true);
      expect(latestRejected).toHaveLength(1);
      expect(latestRejected[0]).toMatchObject({ status: 'rejected', lastStatus: 400 });
    });

    it('status$ goes through idle, sending, waiting, offline and paused', async () => {
      await service.start();
      await flushAsync();
      expect(latestStatus).toBe('idle');

      await save('/1');
      await flushAsync();
      expect(latestStatus).toBe('sending');
      http.expectOne(url('/1')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();
      expect(latestStatus).toBe('waiting');

      network.notifyStatusChange(false);
      await flushAsync();
      expect(latestStatus).toBe('offline');

      auth.setUser(null);
      await flushAsync();
      expect(latestStatus).toBe('paused');

      network.notifyStatusChange(true);
      auth.setUser({ ...U1 });
      await flushAsync();
      http.expectOne(url('/1')).flush({ ok: true });
      await flushAsync();
      expect(latestStatus).toBe('idle');
      expect(new Set(statuses)).toEqual(new Set(['idle', 'sending', 'waiting', 'offline', 'paused']));
    });

    it('stays paused when the network goes offline after a 401 pause', async () => {
      await service.start();
      await save('/1');
      await flushAsync();
      http.expectOne(url('/1')).flush('no', { status: 401, statusText: 'Unauthorized' });
      await flushAsync();
      expect(latestStatus).toBe('paused');

      network.notifyStatusChange(false);
      await flushAsync();
      expect(latestStatus).toBe('paused');
    });
  });

  describe('held rows', () => {
    it('holds a row named by a refused entry', async () => {
      const apply = vi.fn().mockResolvedValue(undefined);
      await save('/a', ['x']);
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();

      await service.receive(incoming('x', 2), apply);
      expect(apply).not.toHaveBeenCalled();
      expect(await db.outboxHeld.get('x')).toMatchObject({ sync_seq: 2 });
    });

    it('keeps the newest version by sync_seq; an equal one replaces it', async () => {
      await save('/a', ['x']);
      const apply = vi.fn();
      await service.receive({ ...incoming('x', 5), data: 'five' }, apply);
      await service.receive({ ...incoming('x', 3), data: 'three' }, apply);
      expect(await db.outboxHeld.get('x')).toMatchObject({ sync_seq: 5, data: 'five' });
      await service.receive({ ...incoming('x', 5), data: 'five again' }, apply);
      expect(await db.outboxHeld.get('x')).toMatchObject({ sync_seq: 5, data: 'five again' });
      await service.receive({ ...incoming('x', 9), data: 'nine' }, apply);
      expect(await db.outboxHeld.get('x')).toMatchObject({ sync_seq: 9, data: 'nine' });
      expect(apply).not.toHaveBeenCalled();
    });

    it('is released only after the last entry naming it is sent', async () => {
      const released = recordReleases();
      await save('/a', ['x', 'y']);
      await save('/b', ['x']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.receive(incoming('y', 4), vi.fn());
      await service.start();
      await flushAsync();

      http.expectOne(url('/a')).flush({ ok: true });
      await flushAsync();
      expect(released.map(r => r.id)).toEqual(['y']);
      expect(await db.outboxHeld.get('x')).toBeDefined();

      http.expectOne(url('/b')).flush({ ok: true });
      await flushAsync();
      expect(released.map(r => r.id)).toEqual(['y', 'x']);
      expect(await db.outboxHeld.count()).toBe(0);
    });

    it('is not released while a refused entry still names it', async () => {
      const released = recordReleases();
      await save('/a', ['x']);
      await save('/b', ['x', 'y']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.start();
      await flushAsync();
      // /b waits behind the refused /a.
      http.expectOne(url('/a')).flush({ message: 'no' }, { status: 400, statusText: 'Bad' });
      await flushAsync();
      http.expectNone(() => true);
      expect(released).toEqual([]);
    });

    it('is released after an accepted status', async () => {
      const released = recordReleases();
      service.register('todos.save', { acceptStatuses: [404] });
      await save('/a', ['x']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush('gone', { status: 404, statusText: 'Not Found' });
      await flushAsync();
      expect(released.map(r => r.id)).toEqual(['x']);
      expect(await db.outboxHeld.count()).toBe(0);
    });

    it('is released after the entry naming it is discarded', async () => {
      const released = recordReleases();
      const entry = await save('/a', ['x']);
      await save('/b', ['y']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.receive(incoming('y', 4), vi.fn());

      await service.discard(entry.id);
      expect(released.map(r => r.id)).toEqual(['x']);
      expect(await db.outboxHeld.get('y')).toBeDefined();
    });

    it('stays held when the row applier does not take it', async () => {
      const released = recordReleases(() => false);
      await save('/a', ['x']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ ok: true });
      await flushAsync();
      expect(released.map(r => r.id)).toEqual(['x']);
      expect(await db.outboxHeld.get('x')).toBeDefined();
    });

    it('stays held when no row applier is set', async () => {
      await save('/a', ['x']);
      await service.receive(incoming('x', 4), vi.fn());
      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ ok: true });
      await flushAsync();
      expect(await db.outboxHeld.get('x')).toBeDefined();
    });

    it('releaseHeld() releases only rows no entry names', async () => {
      const released = recordReleases();
      await save('/a', ['x']);
      await db.outboxHeld.bulkPut([
        { id: 'x', entity: 'todos', sync_seq: 1, data: null },
        { id: 'orphan', entity: 'todos', sync_seq: 2, data: null },
      ]);

      await service.releaseHeld();
      expect(released.map(r => r.id)).toEqual(['orphan']);
      expect(await db.outboxHeld.toCollection().primaryKeys()).toEqual(['x']);
    });

    it('applies a deletion at once, drops the held version, and the answer does not undo it', async () => {
      const released = recordReleases();
      const apply = vi.fn().mockResolvedValue(undefined);
      await save('/a', ['x']);
      await service.receive(incoming('x', 4), vi.fn());

      await service.receive(incoming('x', 6, true), apply);
      expect(apply).toHaveBeenCalledTimes(1);
      expect(await db.outboxHeld.count()).toBe(0);

      await service.start();
      await flushAsync();
      http.expectOne(url('/a')).flush({ ok: true });
      await flushAsync();
      expect(released).toEqual([]);
    });
  });

  describe('a custom send without a value', () => {
    it('counts an observable that completes without a value as sent, with a null answer', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      service.register('todos.empty', { send: () => EMPTY, onSent });
      await service.start();
      await service.enqueue({ kind: 'todos.empty', rowIds: ['x'] });
      await flushAsync();
      expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ kind: 'todos.empty' }), null);
      expect(await entries().count()).toBe(0);
    });
  });

  describe('entriesNaming', () => {
    it('returns entries naming any of the rows, oldest first, each once', async () => {
      const a = await save('/a', ['x']);
      const b = await save('/b', ['y', 'x']);
      await save('/c', ['z']);
      const d = await save('/d', ['y']);

      const found = await service.entriesNaming(['y', 'x']);
      expect(found.map(e => e.id)).toEqual([a.id, b.id, d.id]);
      expect(await service.entriesNaming([])).toEqual([]);
      expect(await service.entriesNaming(['nothing'])).toEqual([]);
    });
  });

  describe('entriesNaming for another person', () => {
    it('leaves out entries of anyone but the person signed in', async () => {
      const mine = await save('/a', ['x']);
      const { id: _id, ...copy } = (await entries().get(mine.id))!;
      await entries().add({ ...copy, userId: 'u2' });
      expect((await service.entriesNaming(['x'])).map(e => e.id)).toEqual([mine.id]);
    });
  });

  describe('held rows without a transaction', () => {
    it('keeps a newer version held while an older one was being applied', async () => {
      const entry = await save('/a', ['x']);
      await service.receive(incoming('x', 5), vi.fn());
      let applying = true;
      const released: number[] = [];
      service.setRowApplier(async row => {
        released.push(row.sync_seq);
        if (applying) {
          applying = false;
          // The push of a newer version lands while the old one is applied.
          await held().put({ id: 'x', entity: 'todos', sync_seq: 7, data: {} });
        }
        return true;
      });

      await service.discard(entry.id);
      expect(released).toEqual([5]);
      expect((await held().get('x'))?.sync_seq).toBe(7);
      await service.releaseHeld();
      expect(released).toEqual([5, 7]);
      expect(await held().count()).toBe(0);
    });

    it('releases a row held just as the last entry naming it finished', async () => {
      const released = recordReleases();
      const entry = await save('/a', ['x']);
      // receive() counted the entry, then the entry finished before the row was stored.
      let finished = false;
      const realHeldPut = held().put.bind(held());
      vi.spyOn(held(), 'put').mockImplementation(((row: OutboxHeldRow) => {
        if (finished) return realHeldPut(row);
        finished = true;
        return entries()
          .delete(entry.id)
          .then(() => realHeldPut(row));
      }) as typeof realHeldPut);
      await service.receive(incoming('x', 5), vi.fn());

      expect(released.map(r => r.sync_seq)).toEqual([5]);
      expect(await held().count()).toBe(0);
    });
  });

  describe('people', () => {
    it('rejects enqueue while signed out', async () => {
      setup({ initialUser: null });
      expect(latestStatus).toBe('paused');
      await expect(save('/a')).rejects.toThrow(/signed out/i);
    });

    it('sends only the signed-in person\'s entries, the other\'s after they sign back in', async () => {
      network.notifyStatusChange(false);
      await service.start();
      await save('/mine');
      await flushAsync();
      auth.setUser(null);
      await flushAsync();
      expect(latestStatus).toBe('paused');

      auth.setUser(U2);
      await save('/theirs');
      await flushAsync();
      expect(latestPending.map(e => e.path)).toEqual(['/theirs']);

      network.notifyStatusChange(true);
      await flushAsync();
      http.expectOne(url('/theirs')).flush({ ok: true });
      await flushAsync();
      http.expectNone(() => true);
      expect(latestStatus).toBe('idle');

      auth.setUser(U1);
      await flushAsync();
      http.expectOne(url('/mine')).flush({ ok: true });
      await flushAsync();
      expect(await db.outbox.count()).toBe(0);
    });

    // `sendRun` checks the person before reading the next entry and not after,
    // so the run that was reading reports 'offline' over the sign-out's 'paused'.
    it('stays paused when signing out while offline just after enqueue', async () => {
      network.notifyStatusChange(false);
      await service.start();
      await save('/mine');
      auth.setUser(null);
      await flushAsync();
      expect(latestStatus).toBe('paused');
    });

    it('pauses on sign-out, also during a backoff wait', async () => {
      await service.start();
      await save('/a');
      await flushAsync();
      http.expectOne(url('/a')).flush('down', { status: 503, statusText: 'Unavailable' });
      await flushAsync();

      auth.setUser(null);
      await flushAsync();
      expect(latestStatus).toBe('paused');
      await vi.advanceTimersByTimeAsync(60_000);
      await flushAsync();
      http.expectNone(() => true);
      expect(latestPending).toEqual([]);
    });

    it('skips onSent when signed out and wiped while the request is in flight', async () => {
      const onSent = vi.fn().mockResolvedValue(undefined);
      service.register('todos.save', { onSent });
      await service.start();
      await save('/a', ['x']);
      await flushAsync();
      const inFlight = http.expectOne(url('/a'));

      auth.setUser(null);
      await auth.triggerWipe();
      await flushAsync();
      expect(latestPending).toEqual([]);
      expect(latestStatus).toBe('paused');

      inFlight.flush({ ok: true });
      await flushAsync();
      expect(onSent).not.toHaveBeenCalled();
      expect(await db.outbox.count()).toBe(0);
    });
  });

  describe('sign-in renewal before sending', () => {
    it('renews an expired token first, and handles transient and fatal failures', async () => {
      auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      await service.start();
      await save('/1');
      await flushAsync();
      expect(auth.refresh).toHaveBeenCalledTimes(1);
      http.expectOne(url('/1')).flush({ ok: true });
      await flushAsync();

      auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      auth.refresh.mockReturnValueOnce(
        throwError(() => new HttpErrorResponse({ status: 503, statusText: 'Service Unavailable' })),
      );
      await save('/2');
      await flushAsync();
      expect(latestStatus).toBe('waiting');
      expect(latestRejected).toEqual([]);

      await vi.advanceTimersByTimeAsync(1_000);
      await flushAsync();
      http.expectOne(url('/2')).flush({ ok: true });
      await flushAsync();

      auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      auth.refresh.mockImplementationOnce((): Observable<never> => {
        auth.setUser(null);
        void auth.triggerWipe();
        return throwError(() => new HttpErrorResponse({ status: 401, statusText: 'Unauthorized' }));
      });
      await save('/3');
      await flushAsync();
      expect(latestStatus).toBe('paused');
      expect(latestPending).toEqual([]);
    });

    it('renews when the access token is missing but a refresh token is stored', async () => {
      auth.accessToken = null;
      auth.refreshToken = 'stored-refresh';
      await service.start();
      await save('/1');
      await flushAsync();
      expect(auth.refresh).toHaveBeenCalledTimes(1);
      http.expectOne(url('/1')).flush({ ok: true });
      await flushAsync();
    });

    it('does not send when the person changed during renewal', async () => {
      auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      auth.refresh.mockImplementationOnce(() => {
        auth.setUser(U2);
        return of({ access_token: 'a', refresh_token: 'r', user: U2 });
      });
      await service.start();
      await save('/1');
      await flushAsync();
      http.expectNone(url('/1'));
      expect(await db.outbox.count()).toBe(1);
    });
  });

  describe('two tabs', () => {
    it('without navigator.locks a single tab still sends', async () => {
      cleanups.push(replaceLocks(undefined));
      expect(navigator.locks).toBeUndefined();
      await service.start();
      await save('/1');
      await flushAsync();
      http.expectOne(url('/1')).flush({ ok: true });
      await flushAsync();
      expect(latestPending).toEqual([]);
    });

    it('a tab started later sees what the first tab already sent', async () => {
      cleanups.push(replaceLocks(createLocksFake()));
      await service.start();
      await save('/1');
      await flushAsync();
      const first = http.expectOne(url('/1'));

      const other = openTab();
      await other.start();
      await flushAsync();
      http.expectNone(url('/1'));

      first.flush({ ok: true });
      await flushAsync();
      http.expectNone(() => true);
      expect(await db.outbox.count()).toBe(0);
    });
  });

  it('paces requests under the shared request budget', async () => {
    setup({ outboxConfig: { maxRequestsPerMinute: 2 } });
    // A sync pull already used 1 of the 2 slots at t = 0.
    budget.record(Date.now());

    await save('/1');
    await save('/2');
    await service.start();
    await flushAsync();

    http.expectOne(url('/1')).flush({ ok: true });
    await flushAsync();
    http.expectNone(url('/2'));
    expect(latestStatus).toBe('waiting');

    await vi.advanceTimersByTimeAsync(59_999);
    http.expectNone(url('/2'));
    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();
    http.expectOne(url('/2')).flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('keeps the entry and backs off when onSent throws', async () => {
    let failOnce = true;
    const onSent = vi.fn().mockImplementation(async () => {
      if (failOnce) {
        failOnce = false;
        throw new Error('local write failed');
      }
    });
    service.register('todos.save', { onSent });
    await service.start();
    await save('/a', ['x']);
    await flushAsync();
    http.expectOne(url('/a')).flush({ ok: true });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);

    await vi.advanceTimersByTimeAsync(1_000);
    await flushAsync();
    http.expectOne(url('/a')).flush({ ok: true });
    await flushAsync();
    expect(onSent).toHaveBeenCalledTimes(2);
    expect(latestPending).toEqual([]);
  });

  it('stops sending after ngOnDestroy', async () => {
    await service.start();
    await save('/a');
    await flushAsync();
    http.expectOne(url('/a')).flush('down', { status: 503, statusText: 'Unavailable' });
    await flushAsync();
    service.ngOnDestroy();
    expect(auth.wipeHooks.size).toBe(0);
    await vi.advanceTimersByTimeAsync(60_000);
    await flushAsync();
    http.expectNone(() => true);
  });
});

describe('ErnoOutboxService with ErnoAuthService and ernoHttpInterceptor', () => {
  let db: ErnoDatabaseService;
  let http: HttpTestingController;
  let outbox: ErnoOutboxService;
  let auth: ErnoAuthService;
  let latestStatus: OutboxStatus;
  let latestPending: OutboxEntry[];
  let latestRejected: OutboxEntry[];

  beforeEach(async () => {
    sessionStorage.clear();
    localStorage.clear();
    await Dexie.delete('erno');
    db = new ErnoDatabaseService();
    sessionStorage.setItem('erno_access_token', 'stale_access');
    localStorage.setItem('erno_refresh_token', 'stored_refresh');
    localStorage.setItem('erno_user', JSON.stringify({ id: 'u1', email: 'u1@example.com' }));

    TestBed.configureTestingModule({
      providers: [
        provideHttpClient(withInterceptors([ernoHttpInterceptor])),
        provideHttpClientTesting(),
        { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
        { provide: ErnoDatabaseService, useValue: db },
        ErnoAuthService,
        ErnoAppStateService,
        ErnoNetworkService,
        ErnoRequestBudgetService,
        ErnoOutboxService,
      ],
    });
    http = TestBed.inject(HttpTestingController);
    auth = TestBed.inject(ErnoAuthService);
    outbox = TestBed.inject(ErnoOutboxService);
    latestStatus = 'idle';
    latestPending = [];
    latestRejected = [];
    outbox.status$.subscribe(s => (latestStatus = s));
    outbox.pending$.subscribe(p => (latestPending = p));
    outbox.rejected$.subscribe(r => (latestRejected = r));
  });

  afterEach(async () => {
    http.verify();
    TestBed.resetTestingModule();
    db.close();
    await Dexie.delete('erno');
    sessionStorage.clear();
    localStorage.clear();
  });

  it('wipes the outbox and pauses when renewing the sign-in after a 401 fails fatally', async () => {
    const appWipe = vi.fn().mockResolvedValue(undefined);
    auth.registerLocalDataWipe(appWipe);

    await outbox.start();
    await outbox.enqueue({ kind: 'todos.save', method: 'POST', path: '/api/todos', rowIds: ['t1'] });
    await flushAsync();

    http.expectOne('http://api/api/todos').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http
      .expectOne('http://api/api/auth/refresh')
      .flush('revoked', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();

    expect(appWipe).toHaveBeenCalledTimes(1);
    expect(auth.currentUser()).toBeNull();
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('paused');
    expect(await db.outbox.count()).toBe(0);
  });

  it('pauses without wiping when the retried request still answers 401', async () => {
    const appWipe = vi.fn().mockResolvedValue(undefined);
    auth.registerLocalDataWipe(appWipe);

    await outbox.start();
    await outbox.enqueue({ kind: 'todos.save', method: 'POST', path: '/api/todos', rowIds: ['t1'] });
    await flushAsync();

    http.expectOne('http://api/api/todos').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http.expectOne('http://api/api/auth/refresh').flush({
      access_token: 'fresh_access',
      refresh_token: 'fresh_refresh',
      user: { id: 'u1', email: 'u1@example.com' },
    });
    await flushAsync();

    const retried = http.expectOne('http://api/api/todos');
    expect(retried.request.headers.get('Authorization')).toBe('Bearer fresh_access');
    retried.flush('still unauthorized', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();

    expect(appWipe).not.toHaveBeenCalled();
    expect(latestStatus).toBe('paused');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);
    // The renewal announced the same person before the 401, so nothing loops.
    await flushAsync();
    http.expectNone('http://api/api/todos');
  });

  it('treats a 404 from /api/auth/refresh as "try later", not as an accepted or refused answer', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    outbox.register('todos.delete', { onSent, acceptStatuses: [404] });

    await outbox.start();
    await outbox.enqueue({ kind: 'todos.delete', method: 'DELETE', path: '/api/todos/t1', rowIds: ['t1'] });
    await flushAsync();

    http.expectOne('http://api/api/todos/t1').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http.expectOne('http://api/api/auth/refresh').flush('booting', { status: 404, statusText: 'Not Found' });
    await flushAsync();

    expect(onSent).not.toHaveBeenCalled();
    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);
    expect(await db.outbox.count()).toBe(1);
  });
});
