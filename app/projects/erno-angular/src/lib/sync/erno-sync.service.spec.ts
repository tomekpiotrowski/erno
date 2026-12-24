import type { Mock } from 'vitest';
import { TestBed } from '@angular/core/testing';
import { BehaviorSubject, Subject, of, throwError } from 'rxjs';
import { HttpClient, HttpErrorResponse, provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { ERNO_CONFIG } from '../erno.config';
import { AuthUser, ErnoAuthService } from '../auth/erno-auth.service';
import { ErnoDatabaseService } from './erno-database.service';
import { ErnoOutboxService, OutboxIncomingRow, OutboxRowApplier } from './erno-outbox.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';
import { ErnoRealtimeService, SyncPushEvent } from '../realtime/erno-realtime.service';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';
import { ErnoSyncService } from './erno-sync.service';

function jwtWithExp(exp: number): string {
  const payload = btoa(JSON.stringify({ exp }))
    .replace(/=+$/, '')
    .replace(/\+/g, '-')
    .replace(/\//g, '_');
  return `eyJhbGciOiJub25lIn0.${payload}.sig`;
}

/** Drains the microtask queue so async pull side effects (the HTTP request) run. */
const flush = () => new Promise<void>((resolve) => setTimeout(resolve));

const DELTA_PATH = '/api/todos/sync';
const DELTA_URL = `http://api${DELTA_PATH}`;

describe('ErnoSyncService', () => {
  let service: ErnoSyncService;
  let appState: ErnoAppStateService;
  let network: ErnoNetworkService;
  let http: HttpTestingController;
  let realtimeEvents: Subject<SyncPushEvent>;
  let realtimeConnected: Subject<boolean>;
  let connectSpy: Mock;
  let dbStub: {
    getLastSyncSeq: Mock;
    setLastSyncSeq: Mock;
  };
  let authStub: {
    accessToken: string | null;
    refreshToken: string | null;
    refresh: Mock;
  };
  let outboxStub: {
    receive: Mock;
    setRowApplier: Mock;
    releaseHeld: Mock;
  };
  /** Row IDs the outbox stub holds back instead of applying. */
  let heldIds: Set<string>;
  /** What the sync service handed the outbox stub to apply released rows. */
  let rowApplier: OutboxRowApplier;
  let budgetStub: {
    record: Mock;
  };

  beforeEach(() => {
    realtimeEvents = new Subject<SyncPushEvent>();
    realtimeConnected = new Subject<boolean>();
    connectSpy = vi.fn().mockName('connect');
    const realtimeStub = {
      events$: realtimeEvents.asObservable(),
      connected$: realtimeConnected.asObservable(),
      connect: connectSpy,
    };
    dbStub = {
      getLastSyncSeq: vi.fn().mockName('getLastSyncSeq').mockResolvedValue(0),
      setLastSyncSeq: vi.fn().mockName('setLastSyncSeq').mockResolvedValue(undefined),
    };
    authStub = {
      accessToken: 'tok',
      refreshToken: 'refresh',
      refresh: vi.fn().mockName('refresh').mockReturnValue(of({ access_token: 'tok' })),
    };
    heldIds = new Set();
    outboxStub = {
      receive: vi
        .fn()
        .mockName('receive')
        .mockImplementation(async (row: OutboxIncomingRow, apply: () => Promise<void>) => {
          if (!row.deleted && heldIds.has(row.id)) return;
          await apply();
        }),
      setRowApplier: vi
        .fn()
        .mockName('setRowApplier')
        .mockImplementation((apply: OutboxRowApplier) => {
          rowApplier = apply;
        }),
      releaseHeld: vi.fn().mockName('releaseHeld').mockResolvedValue(undefined),
    };
    budgetStub = {
      record: vi.fn().mockName('record'),
    };

    TestBed.configureTestingModule({
      providers: [
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
        { provide: ErnoDatabaseService, useValue: dbStub },
        { provide: ErnoRealtimeService, useValue: realtimeStub },
        { provide: ErnoAuthService, useValue: authStub },
        { provide: ErnoOutboxService, useValue: outboxStub },
        { provide: ErnoRequestBudgetService, useValue: budgetStub },
        ErnoAppStateService,
        ErnoNetworkService,
        ErnoSyncService,
      ],
    });
    appState = TestBed.inject(ErnoAppStateService);
    network = TestBed.inject(ErnoNetworkService);
    http = TestBed.inject(HttpTestingController);
    service = TestBed.inject(ErnoSyncService);
  });

  afterEach(() => http.verify());

  function registerTodo(
    handler: (item: SyncPushEvent) => Promise<void> = () => Promise.resolve(),
  ): void {
    service.register('todos', DELTA_PATH, handler);
  }

  function emptyDelta() {
    return { items: [], next_since: 0 };
  }

  it('does not pull on resume before start()', async () => {
    appState.notifyStateChange('background');
    appState.notifyStateChange('active');
    await flush();

    http.expectNone(DELTA_URL);
  });

  it('connects and pulls a delta on start()', async () => {
    registerTodo();
    const started = service.start();
    await flush();

    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    expect(connectSpy).toHaveBeenCalledTimes(1);
  });

  it('only starts once when start() is called twice', async () => {
    registerTodo();

    const first = service.start();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await first;

    await service.start();
    await flush();

    expect(connectSpy).toHaveBeenCalledTimes(1);
    http.expectNone(DELTA_URL);
  });

  it('refreshes an expired access token before pulling', async () => {
    authStub.accessToken = jwtWithExp(Date.now() / 1000 - 60);
    registerTodo();

    const pull = service.pullDelta();
    await flush();
    expect(authStub.refresh).toHaveBeenCalled();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await pull;
  });

  it('pulls a delta on foreground resume after start()', async () => {
    registerTodo();
    const started = service.start();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    appState.notifyStateChange('background');
    appState.notifyStateChange('active');
    await flush();

    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
  });

  it('shares a single in-flight pull across concurrent callers', async () => {
    registerTodo();

    const a = service.pullDelta();
    const b = service.pullDelta();
    expect(a).toBe(b);

    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await a;
  });

  it('applies delta rows and advances the cursor to next_since', async () => {
    const applied: string[] = [];
    registerTodo(async (item) => {
      applied.push(item.id);
    });

    const pull = service.pullDelta();
    await flush();
    http
      .expectOne((r) => r.url === DELTA_URL)
      .flush({
        items: [
          { id: 'a', sync_seq: 1, deleted_at: null, title: 'one' },
          { id: 'b', sync_seq: 2, deleted_at: '2026-01-01T00:00:00', title: 'gone' },
        ],
        next_since: 2,
      });
    await pull;

    expect(applied).toEqual(['a', 'b']);
    expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 2);
  });

  it('skips pull while offline and sets status offline', async () => {
    registerTodo();
    network.notifyStatusChange(false);

    await service.pullDelta();
    await flush();

    http.expectNone(DELTA_URL);
    let status = '';
    service.status$.subscribe((s) => (status = s));
    expect(status).toBe('offline');
  });

  it('pulls a delta when connectivity returns after start()', async () => {
    registerTodo();
    const started = service.start();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    network.notifyStatusChange(false);
    network.notifyStatusChange(true);
    await flush();

    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
  });

  it('pulls a delta when the socket reconnects after a silent drop', async () => {
    registerTodo();
    const started = service.start();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    // No app-state or network event — only the socket coming back.
    realtimeConnected.next(true);
    await flush();

    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
  });

  it('does not pull on reconnect before start()', async () => {
    registerTodo();
    realtimeConnected.next(true);
    await flush();

    http.expectNone((r) => r.url === DELTA_URL);
  });

  it('lists registered entities with their lastSyncSeq', async () => {
    dbStub.getLastSyncSeq.mockResolvedValue(7);
    registerTodo();

    expect(await service.entities()).toEqual([
      { entity: 'todos', deltaPath: DELTA_PATH, lastSyncSeq: 7, lastPullAt: null, lastError: null },
    ]);
  });

  it('records the last pull error instead of swallowing it', async () => {
    registerTodo();
    const pull = service.pullDelta();
    await flush();
    http
      .expectOne((r) => r.url === DELTA_URL)
      .flush({ message: 'nope' }, { status: 500, statusText: 'Server Error' });
    await pull;

    let status = '';
    service.status$.subscribe((s) => (status = s));
    expect(status).toBe('error');
    expect(service.lastError).toMatch(/todos/);
    const [info] = await service.entities();
    expect(info.lastError).toMatch(/500/);
  });

  it('resetCursor writes seq 0 and pulls', async () => {
    registerTodo();
    const reset = service.resetCursor('todos');
    await flush();

    expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 0);
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await reset;
  });

  it('resetCursor waits for an in-flight pull before zeroing the cursor', async () => {
    registerTodo();
    dbStub.getLastSyncSeq.mockResolvedValue(3);
    dbStub.setLastSyncSeq.mockImplementation(async (_entity: string, seq: number) => {
      dbStub.getLastSyncSeq.mockResolvedValue(seq);
    });

    const pull = service.pullDelta();
    await flush();
    const inFlight = http.expectOne((r) => r.url === DELTA_URL);

    const reset = service.resetCursor('todos');
    await flush();
    expect(dbStub.setLastSyncSeq).not.toHaveBeenCalledWith('todos', 0);

    inFlight.flush({ items: [], next_since: 9 });
    await pull;
    await flush();

    expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 9);
    expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 0);
    const second = http.expectOne((r) => r.url === DELTA_URL);
    expect(second.request.params.get('since')).toBe('0');
    second.flush(emptyDelta());
    await reset;
  });

  it('applies owned pushes without advancing lastSyncSeq and skips share-only pushes', async () => {
    const applied: string[] = [];
    registerTodo(async (item) => {
      applied.push(item.id);
    });

    const started = service.start();
    await flush();
    http.expectOne((r) => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    dbStub.setLastSyncSeq.mockClear();

    // Owned push with a gap on the global clock: applies without mutating cursor or re-pulling.
    realtimeEvents.next({
      entity: 'todos',
      id: 'owned-1',
      sync_seq: 42,
      deleted: false,
      data: { id: 'owned-1' },
      owned: true,
      share_ids: [],
    });
    // Share-only push: must not enter the private IndexedDB handler.
    realtimeEvents.next({
      entity: 'todos',
      id: 'shared-1',
      sync_seq: 43,
      deleted: false,
      data: { id: 'shared-1' },
      owned: false,
      share_ids: ['share-a'],
    });
    await flush();

    expect(applied).toEqual(['owned-1']);
    expect(dbStub.setLastSyncSeq).not.toHaveBeenCalled();
    http.expectNone(DELTA_URL);
  });

  it('hands delta rows to the outbox, which holds some back, and still advances the cursor', async () => {
    const applied: string[] = [];
    heldIds.add('pending-1');
    registerTodo(async item => {
      applied.push(item.id);
    });

    const pull = service.pullDelta();
    await flush();
    http
      .expectOne(r => r.url === DELTA_URL)
      .flush({
        items: [
          { id: 'pending-1', sync_seq: 1, deleted_at: null, title: 'server version' },
          { id: 'clean-2', sync_seq: 2, deleted_at: null, title: 'clean version' },
          { id: 'gone-3', sync_seq: 3, deleted_at: '2026-01-01T00:00:00Z' },
        ],
        next_since: 3,
      });
    await pull;

    expect(applied).toEqual(['clean-2', 'gone-3']);
    expect(outboxStub.receive.mock.calls.map(([row]) => row)).toEqual([
      {
        entity: 'todos',
        id: 'pending-1',
        sync_seq: 1,
        deleted: false,
        data: { id: 'pending-1', sync_seq: 1, deleted_at: null, title: 'server version' },
      },
      {
        entity: 'todos',
        id: 'clean-2',
        sync_seq: 2,
        deleted: false,
        data: { id: 'clean-2', sync_seq: 2, deleted_at: null, title: 'clean version' },
      },
      {
        entity: 'todos',
        id: 'gone-3',
        sync_seq: 3,
        deleted: true,
        data: { id: 'gone-3', sync_seq: 3, deleted_at: '2026-01-01T00:00:00Z' },
      },
    ]);
    expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 3);
    expect(budgetStub.record).toHaveBeenCalledTimes(1);
  });

  it('hands realtime push events to the outbox, which holds some back', async () => {
    const applied: string[] = [];
    heldIds.add('pending-1');
    registerTodo(async item => {
      applied.push(item.id);
    });

    const started = service.start();
    await flush();
    http.expectOne(r => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    realtimeEvents.next({
      entity: 'todos',
      id: 'pending-1',
      sync_seq: 10,
      deleted: false,
      data: { id: 'pending-1' },
      owned: true,
    });
    realtimeEvents.next({
      entity: 'todos',
      id: 'clean-2',
      sync_seq: 11,
      deleted: false,
      data: { id: 'clean-2' },
      owned: true,
    });
    await flush();

    expect(applied).toEqual(['clean-2']);
    expect(outboxStub.receive).toHaveBeenCalledTimes(2);
  });

  it('applies rows the outbox releases through the registered handler', async () => {
    const applied: SyncPushEvent[] = [];
    registerTodo(async item => {
      applied.push(item as SyncPushEvent);
    });

    expect(outboxStub.setRowApplier).toHaveBeenCalledTimes(1);
    await expect(
      rowApplier({ id: 'held-1', entity: 'todos', sync_seq: 9, data: { id: 'held-1' } }),
    ).resolves.toBe(true);
    expect(applied).toEqual([
      { entity: 'todos', id: 'held-1', sync_seq: 9, deleted: false, data: { id: 'held-1' } },
    ]);
  });

  it('leaves a released row with the outbox when its entity has no handler', async () => {
    await expect(
      rowApplier({ id: 'held-1', entity: 'unknown', sync_seq: 9, data: {} }),
    ).resolves.toBe(false);
  });

  it('releases rows held from an earlier run before the first pull', async () => {
    registerTodo();
    let pulled = false;
    outboxStub.releaseHeld.mockImplementation(async () => {
      expect(pulled).toBe(false);
    });

    const started = service.start();
    await flush();
    pulled = true;
    http.expectOne(r => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    expect(outboxStub.releaseHeld).toHaveBeenCalledTimes(1);
  });

  it('still pulls when releasing held rows fails', async () => {
    registerTodo();
    outboxStub.releaseHeld.mockRejectedValue(new Error('disk full'));

    const started = service.start();
    await flush();
    http.expectOne(r => r.url === DELTA_URL).flush(emptyDelta());
    await started;

    expect(outboxStub.releaseHeld).toHaveBeenCalledTimes(1);
  });

  describe('sign-out and account switching', () => {
    const USER_1: AuthUser = { id: 'user-1', email: 'u1@example.com' };
    const USER_2: AuthUser = { id: 'user-2', email: 'u2@example.com' };

    let currentUser$: BehaviorSubject<AuthUser | null>;
    let sessionAuthStub: {
      accessToken: string | null;
      refreshToken: string | null;
      currentUser$: BehaviorSubject<AuthUser | null>;
      currentUser: () => AuthUser | null;
      refresh: Mock;
      setUser: (user: AuthUser | null) => void;
    };
    let sessionSync: ErnoSyncService;

    beforeEach(() => {
      TestBed.resetTestingModule();
      currentUser$ = new BehaviorSubject<AuthUser | null>(USER_1);
      sessionAuthStub = {
        accessToken: 'tok-u1',
        refreshToken: 'ref-u1',
        currentUser$,
        currentUser: () => currentUser$.value,
        refresh: vi.fn().mockName('refresh').mockReturnValue(of({ access_token: 'tok-u1' })),
        setUser: (user: AuthUser | null) => {
          sessionAuthStub.accessToken = user ? `tok-${user.id}` : null;
          sessionAuthStub.refreshToken = user ? `ref-${user.id}` : null;
          currentUser$.next(user);
        },
      };
      realtimeEvents = new Subject<SyncPushEvent>();
      realtimeConnected = new Subject<boolean>();
      connectSpy = vi.fn().mockName('connect');
      dbStub = {
        getLastSyncSeq: vi.fn().mockName('getLastSyncSeq').mockResolvedValue(0),
        setLastSyncSeq: vi.fn().mockName('setLastSyncSeq').mockResolvedValue(undefined),
      };
      outboxStub = {
        receive: vi
          .fn()
          .mockName('receive')
          .mockImplementation(async (_row: OutboxIncomingRow, apply: () => Promise<void>) => {
            await apply();
          }),
        setRowApplier: vi.fn().mockName('setRowApplier'),
        releaseHeld: vi.fn().mockName('releaseHeld').mockResolvedValue(undefined),
      };
      budgetStub = { record: vi.fn().mockName('record') };

      TestBed.configureTestingModule({
        providers: [
          provideHttpClient(),
          provideHttpClientTesting(),
          { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
          { provide: ErnoDatabaseService, useValue: dbStub },
          {
            provide: ErnoRealtimeService,
            useValue: {
              events$: realtimeEvents.asObservable(),
              connected$: realtimeConnected.asObservable(),
              connect: connectSpy,
            },
          },
          { provide: ErnoAuthService, useValue: sessionAuthStub },
          { provide: ErnoOutboxService, useValue: outboxStub },
          { provide: ErnoRequestBudgetService, useValue: budgetStub },
          ErnoAppStateService,
          ErnoNetworkService,
          ErnoSyncService,
        ],
      });
      http = TestBed.inject(HttpTestingController);
      sessionSync = TestBed.inject(ErnoSyncService);
    });

    it('cancels an in-flight pull on sign-out without applying rows or writing lastSyncSeq', async () => {
      const applied: string[] = [];
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
      });

      const pull = sessionSync.pullDelta();
      await flush();
      const req = http.expectOne(r => r.url === DELTA_URL);

      sessionAuthStub.setUser(null);
      await pull;

      expect(req.cancelled).toBe(true);
      expect(applied).toEqual([]);
      expect(dbStub.setLastSyncSeq).not.toHaveBeenCalled();

      let status = '';
      sessionSync.status$.subscribe(s => (status = s));
      expect(status).toBe('idle');
    });

    it('stops remaining rows and skips setLastSyncSeq when sign-out happens while a handler is awaiting', async () => {
      const applied: string[] = [];
      let finishRow1!: () => void;
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
        if (item.id === 'row-1') {
          await new Promise<void>(resolve => (finishRow1 = resolve));
        }
      });

      const pull = sessionSync.pullDelta();
      await flush();
      http
        .expectOne(r => r.url === DELTA_URL)
        .flush({
          items: [
            { id: 'row-1', sync_seq: 1, deleted_at: null },
            { id: 'row-2', sync_seq: 2, deleted_at: null },
          ],
          next_since: 2,
        });
      await flush();

      expect(applied).toEqual(['row-1']);
      sessionAuthStub.setUser(null);
      finishRow1();
      await pull;

      expect(applied).toEqual(['row-1']);
      expect(dbStub.setLastSyncSeq).not.toHaveBeenCalled();
    });

    it('runs a fresh pull for a new sign-in that happens while an old pull is winding down', async () => {
      const applied: string[] = [];
      let finishOldHandler!: () => void;
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
        if (item.id === 'u1-row') {
          await new Promise<void>(resolve => (finishOldHandler = resolve));
        }
      });

      const oldPull = sessionSync.pullDelta();
      await flush();
      http
        .expectOne(r => r.url === DELTA_URL)
        .flush({
          items: [
            { id: 'u1-row', sync_seq: 5, deleted_at: null },
            { id: 'u1-skipped', sync_seq: 6, deleted_at: null },
          ],
          next_since: 6,
        });
      await flush();

      // User 1 signs out and user 2 signs in while u1-row's handler is still running.
      sessionAuthStub.setUser(null);
      sessionAuthStub.setUser(USER_2);

      const newPull = sessionSync.pullDelta();
      expect(newPull).not.toBe(oldPull);
      await flush();

      // The new pull waits for the old handler to settle before issuing its own GET.
      http.expectNone(DELTA_URL);

      finishOldHandler();
      await oldPull;
      await flush();

      // Old pull never wrote user 1's cursor; new pull starts cleanly from 0 for user 2.
      expect(dbStub.setLastSyncSeq).not.toHaveBeenCalledWith('todos', 6);
      const u2Req = http.expectOne(r => r.url === DELTA_URL);
      expect(u2Req.request.params.get('since')).toBe('0');
      u2Req.flush({
        items: [{ id: 'u2-row', sync_seq: 1, deleted_at: null }],
        next_since: 1,
      });
      await newPull;

      expect(applied).toEqual(['u1-row', 'u2-row']);
      expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 1);
    });

    it('does not issue a delta GET when pre-pull token refresh fails fatally and signs out', async () => {
      sessionAuthStub.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      sessionAuthStub.refresh.mockImplementation(() => {
        sessionAuthStub.setUser(null);
        return throwError(() => new HttpErrorResponse({ status: 401 }));
      });
      sessionSync.register('todos', DELTA_PATH, async () => undefined);

      await sessionSync.pullDelta();
      await flush();

      http.expectNone(DELTA_URL);
    });

    it('does not interrupt an in-flight pull when currentUser$ re-emits the same user on token renewal', async () => {
      const applied: string[] = [];
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
      });

      const pull = sessionSync.pullDelta();
      await flush();
      const req = http.expectOne(r => r.url === DELTA_URL);

      // Token refresh emits a fresh object for the same user ID.
      currentUser$.next({ id: 'user-1', email: 'u1@example.com' });
      expect(req.cancelled).toBe(false);

      req.flush({
        items: [{ id: 'kept', sync_seq: 3, deleted_at: null }],
        next_since: 3,
      });
      await pull;

      expect(applied).toEqual(['kept']);
      expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 3);
    });

    it('ignores realtime pushes and pullDelta calls while signed out', async () => {
      const applied: string[] = [];
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
      });

      const started = sessionSync.start();
      await flush();
      http.expectOne(r => r.url === DELTA_URL).flush(emptyDelta());
      await started;

      sessionAuthStub.setUser(null);

      await sessionSync.pullDelta();
      http.expectNone(DELTA_URL);

      realtimeEvents.next({
        entity: 'todos',
        id: 'late-push',
        sync_seq: 99,
        deleted: false,
        data: { id: 'late-push' },
        owned: true,
      });
      await flush();

      expect(applied).toEqual([]);
    });

    it('unblocks a new sign-in pull immediately when the previous session hung on pre-pull refresh', async () => {
      const applied: string[] = [];
      const stalledRefresh = new Subject<{ access_token: string }>();
      sessionAuthStub.accessToken = jwtWithExp(Date.now() / 1000 - 60);
      sessionAuthStub.refresh.mockReturnValueOnce(stalledRefresh.asObservable());
      sessionSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
      });

      const oldPull = sessionSync.pullDelta();
      await flush();
      expect(sessionAuthStub.refresh).toHaveBeenCalledTimes(1);

      // User 1 signs out while refresh is stalled, and user 2 signs in.
      sessionAuthStub.setUser(null);
      sessionAuthStub.setUser(USER_2);

      const newPull = sessionSync.pullDelta();
      await oldPull;
      await flush();

      // User 2's pull proceeds immediately without waiting on stalledRefresh.
      const u2Req = http.expectOne(r => r.url === DELTA_URL);
      u2Req.flush({
        items: [{ id: 'u2-fresh', sync_seq: 1, deleted_at: null }],
        next_since: 1,
      });
      await newPull;

      expect(applied).toEqual(['u2-fresh']);
      expect(dbStub.setLastSyncSeq).toHaveBeenCalledWith('todos', 1);
    });

    it('does not apply a held row once signed out', async () => {
      const applied: string[] = [];
      let capturedApplier!: OutboxRowApplier;
      outboxStub.setRowApplier.mockImplementation((fn: OutboxRowApplier) => {
        capturedApplier = fn;
      });
      // Re-create service so setRowApplier captures the callback.
      const freshSync = TestBed.runInInjectionContext(
        () =>
          new ErnoSyncService(
            { baseUrl: 'http://api', wsUrl: 'ws://api/ws' },
            TestBed.inject(HttpClient),
            dbStub as unknown as ErnoDatabaseService,
            TestBed.inject(ErnoRealtimeService),
            TestBed.inject(ErnoAppStateService),
            TestBed.inject(ErnoNetworkService),
            sessionAuthStub as unknown as ErnoAuthService,
            outboxStub as unknown as ErnoOutboxService,
            budgetStub as unknown as ErnoRequestBudgetService,
          ),
      );
      freshSync.register('todos', DELTA_PATH, async item => {
        applied.push(item.id);
      });

      sessionAuthStub.setUser(null);
      await expect(
        capturedApplier({ id: 'held-after-signout', entity: 'todos', sync_seq: 9, data: {} }),
      ).resolves.toBe(false);
      expect(applied).toEqual([]);
      freshSync.ngOnDestroy();
    });
  });
});
