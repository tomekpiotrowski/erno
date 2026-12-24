import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie from 'dexie';
import { WritableSignal, signal } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { HttpErrorResponse, HttpHeaders, provideHttpClient, withInterceptors } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { BehaviorSubject, Observable, of, throwError } from 'rxjs';
import { ERNO_CONFIG, ErnoOutboxConfig } from '../erno.config';
import { AuthUser, ErnoAuthService } from '../auth/erno-auth.service';
import { ernoHttpInterceptor } from '../http/erno-http.interceptor';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';
import { ErnoDatabaseService, OutboxEntry } from './erno-database.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';
import { ErnoOutboxService, OutboxStatus, parseRetryAfterMs } from './erno-outbox.service';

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

/** Flush fake-indexeddb callbacks and queued microtasks without advancing fake timers. */
async function flushAsync(turns = 16): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await new Promise<void>(resolve => realSetTimeout(resolve, 0));
  }
}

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
    expect(parseRetryAfterMs('')).toBeNull();
    expect(parseRetryAfterMs('-5')).toBeNull();
    expect(parseRetryAfterMs('not-a-date')).toBeNull();
  });
});

describe('ErnoOutboxService', () => {
  let service: ErnoOutboxService;
  let db: ErnoDatabaseService;
  let budget: ErnoRequestBudgetService;
  let network: ErnoNetworkService;
  let appState: ErnoAppStateService;
  let http: HttpTestingController;
  let auth: AuthStub;
  let latestPending: OutboxEntry[];
  let latestRejected: OutboxEntry[];
  let latestStatus: OutboxStatus;

  function createAuthStub(initialUser: AuthUser | null = { id: 'u1', email: 'u1@example.com' }): AuthStub {
    const currentUser$ = new BehaviorSubject<AuthUser | null>(initialUser);
    const currentUser = signal<AuthUser | null>(initialUser);
    const wipeHooks = new Set<() => Promise<void>>();
    const stub: AuthStub = {
      currentUser$,
      currentUser,
      accessToken: 'live-access',
      refreshToken: 'live-refresh',
      refresh: vi.fn().mockName('refresh').mockReturnValue(
        of({
          access_token: 'fresh-access',
          refresh_token: 'fresh-refresh',
          user: initialUser ?? { id: 'u1', email: 'u1@example.com' },
        }),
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
      triggerWipe: async () => {
        await db.clearData();
        for (const hook of wipeHooks) {
          await hook();
        }
        await db.clearOwnerUserId();
      },
    };
    return stub;
  }

  function setup(options?: {
    initialUser?: AuthUser | null;
    outboxConfig?: ErnoOutboxConfig;
    reuseDb?: ErnoDatabaseService;
  }): void {
    TestBed.resetTestingModule();
    db = options?.reuseDb ?? new ErnoDatabaseService();
    auth = createAuthStub(options?.initialUser === undefined ? { id: 'u1', email: 'u1@example.com' } : options.initialUser);

    TestBed.configureTestingModule({
      providers: [
        provideHttpClient(),
        provideHttpClientTesting(),
        {
          provide: ERNO_CONFIG,
          useValue: {
            baseUrl: 'http://api',
            wsUrl: 'ws://api/ws',
            ...(options?.outboxConfig ? { outbox: options.outboxConfig } : {}),
          },
        },
        { provide: ErnoDatabaseService, useValue: db },
        { provide: ErnoAuthService, useValue: auth },
        ErnoAppStateService,
        ErnoNetworkService,
        ErnoRequestBudgetService,
        ErnoOutboxService,
      ],
    });

    http = TestBed.inject(HttpTestingController);
    network = TestBed.inject(ErnoNetworkService);
    appState = TestBed.inject(ErnoAppStateService);
    budget = TestBed.inject(ErnoRequestBudgetService);
    service = TestBed.inject(ErnoOutboxService);

    latestPending = [];
    latestRejected = [];
    latestStatus = 'idle';
    service.pending$.subscribe(v => (latestPending = v));
    service.rejected$.subscribe(v => (latestRejected = v));
    service.status$.subscribe(v => (latestStatus = v));
  }

  beforeEach(async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] });
    vi.spyOn(Math, 'random').mockReturnValue(0.5); // deterministic midpoint of ±20% jitter
    await Dexie.delete('erno');
    setup();
  });

  afterEach(async () => {
    http.verify();
    TestBed.resetTestingModule();
    db.close();
    await Dexie.delete('erno');
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('rejects enqueue while signed out', async () => {
    setup({ initialUser: null });
    expect(latestStatus).toBe('paused');
    await expect(
      service.enqueue({
        kind: 'solves.create',
        method: 'POST',
        path: '/api/solves',
        body: { id: 's1' },
      }),
    ).rejects.toThrow(/signed out/i);
  });

  it('persists durably on enqueue before start() and drains only after start()', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    service.register('solves.create', { onSent });

    const entry = await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      body: { id: 's1' },
      entity: 'solves',
      entityId: 's1',
      meta: { label: 'Solve 1' },
    });

    expect(entry.id).toBeGreaterThan(0);
    expect(entry.userId).toBe('u1');
    expect(entry.meta).toEqual({ label: 'Solve 1' });
    expect(await db.outbox.count()).toBe(1);
    expect(latestPending).toHaveLength(1);
    expect(service.hasPending('solves', 's1')).toBe(true);
    http.expectNone('http://api/api/solves');

    await service.start();
    await flushAsync();

    const req = http.expectOne('http://api/api/solves');
    expect(req.request.method).toBe('POST');
    expect(req.request.body).toEqual({ id: 's1' });
    req.flush({ id: 's1', sync_seq: 7 });
    await flushAsync();

    expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id }), {
      id: 's1',
      sync_seq: 7,
    });
    expect(await db.outbox.count()).toBe(0);
    expect(latestPending).toEqual([]);
    expect(service.hasPending('solves', 's1')).toBe(false);
    expect(latestStatus).toBe('idle');
  });

  it('awaits onSent before removing the entry from IndexedDB', async () => {
    let finishOnSent!: () => void;
    service.register('solves.create', {
      onSent: () => new Promise<void>(resolve => { finishOnSent = resolve; }),
    });
    await service.start();
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ id: 's1' });
    await flushAsync();

    // Still persisted until onSent finishes.
    expect(await db.outbox.count()).toBe(1);
    expect(service.hasPending('solves', 's1')).toBe(true);

    finishOnSent();
    await flushAsync();

    expect(await db.outbox.count()).toBe(0);
    expect(service.hasPending('solves', 's1')).toBe(false);
  });

  it('treats statuses registered in acceptStatuses (such as 404 on delete) as sent', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    service.register('solves.delete', { onSent, acceptStatuses: [404] });
    await service.start();

    await service.enqueue({
      kind: 'solves.delete',
      method: 'DELETE',
      path: '/api/solves/s1',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http
      .expectOne('http://api/api/solves/s1')
      .flush({ message: 'already gone' }, { status: 404, statusText: 'Not Found' });
    await flushAsync();

    expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ kind: 'solves.delete' }), {
      message: 'already gone',
    });
    expect(await db.outbox.count()).toBe(0);
    expect(latestRejected).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('waits for numeric Retry-After on 429 and retries', async () => {
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush('rate limited', {
      status: 429,
      statusText: 'Too Many Requests',
      headers: new HttpHeaders({ 'Retry-After': '12' }),
    });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestPending[0].attempts).toBe(1);
    expect(latestRejected).toEqual([]);

    await vi.advanceTimersByTimeAsync(11_999);
    http.expectNone('http://api/api/solves');

    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('waits for HTTP-date Retry-After on 429', async () => {
    vi.setSystemTime(new Date('2026-01-01T12:00:00Z'));
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush('rate limited', {
      status: 429,
      statusText: 'Too Many Requests',
      headers: new HttpHeaders({ 'Retry-After': 'Thu, 01 Jan 2026 12:00:08 GMT' }),
    });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    await vi.advanceTimersByTimeAsync(7_999);
    http.expectNone('http://api/api/solves');

    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();
    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
  });

  it('falls back to exponential backoff when 429 omits Retry-After', async () => {
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    http
      .expectOne('http://api/api/solves')
      .flush('rate limited', { status: 429, statusText: 'Too Many Requests' });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    // Attempt 1 with Math.random() = 0.5 => exact base delay 1000ms.
    await vi.advanceTimersByTimeAsync(999);
    http.expectNone('http://api/api/solves');

    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();
    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
  });

  it.each([
    { label: 'network error (status 0)', fail: (req: ReturnType<HttpTestingController['expectOne']>) => req.error(new ProgressEvent('error')) },
    { label: '408 Request Timeout', fail: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('timeout', { status: 408, statusText: 'Request Timeout' }) },
    { label: '500 Internal Server Error', fail: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('boom', { status: 500, statusText: 'Internal Server Error' }) },
    { label: '503 Service Unavailable', fail: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('down', { status: 503, statusText: 'Service Unavailable' }) },
  ])('backs off with jitter and never marks refused on $label', async ({ fail }) => {
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    fail(http.expectOne('http://api/api/solves'));
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);

    // 1st retry at 1000ms (with random=0.5)
    await vi.advanceTimersByTimeAsync(1_000);
    await flushAsync();
    fail(http.expectOne('http://api/api/solves'));
    await flushAsync();

    // 2nd retry at 2000ms (exponential growth)
    await vi.advanceTimersByTimeAsync(1_999);
    http.expectNone('http://api/api/solves');
    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('pauses on 401 after refresh until the next sign-in and never marks refused', async () => {
    await service.start();
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http
      .expectOne('http://api/api/solves')
      .flush('unauthorized', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();

    expect(latestStatus).toBe('paused');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);

    // Advancing timers or online events does not spin while paused for auth.
    await vi.advanceTimersByTimeAsync(60_000);
    http.expectNone('http://api/api/solves');

    // Re-signing in unpauses and delivers the queued change.
    auth.setUser({ id: 'u1', email: 'u1@example.com' });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ id: 's1' });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('marks other 4xx responses refused, keeps status and body, and continues with the next entry', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    service.register('solves.create', { onSent });

    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      body: { id: 'bad' },
      entity: 'solves',
      entityId: 'bad',
    });
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      body: { id: 'good' },
      entity: 'solves',
      entityId: 'good',
    });

    await service.start();
    await flushAsync();

    const first = http.expectOne('http://api/api/solves');
    expect(first.request.body).toEqual({ id: 'bad' });
    first.flush(
      { code: 'invalid_time', message: 'Time must be positive' },
      { status: 422, statusText: 'Unprocessable Entity' },
    );
    await flushAsync();

    // Second entry immediately proceeds despite the first being refused.
    const second = http.expectOne('http://api/api/solves');
    expect(second.request.body).toEqual({ id: 'good' });
    second.flush({ id: 'good', sync_seq: 10 });
    await flushAsync();

    expect(onSent).toHaveBeenCalledTimes(1);
    expect(onSent).toHaveBeenCalledWith(expect.objectContaining({ entityId: 'good' }), {
      id: 'good',
      sync_seq: 10,
    });
    expect(latestPending).toEqual([]);
    expect(latestRejected).toHaveLength(1);
    expect(latestRejected[0]).toMatchObject({
      entityId: 'bad',
      status: 'rejected',
      lastStatus: 422,
      lastError: 'Time must be positive',
      responseBody: { code: 'invalid_time', message: 'Time must be positive' },
    });
    // Refused rows stay protected against server overwrites until retried or discarded.
    expect(service.hasPending('solves', 'bad')).toBe(true);
    expect(service.hasPending('solves', 'good')).toBe(false);
    expect(latestStatus).toBe('idle');
  });

  it('preserves strict ordering across a transient failure', async () => {
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/1' });
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/2' });

    await service.start();
    await flushAsync();

    // First fails transiently: second must NOT be sent yet.
    http
      .expectOne('http://api/api/solves/1')
      .flush('unavailable', { status: 503, statusText: 'Service Unavailable' });
    await flushAsync();
    http.expectNone('http://api/api/solves/2');

    // After backoff, first retries and succeeds, then second is sent.
    await vi.advanceTimersByTimeAsync(1_000);
    await flushAsync();
    http.expectOne('http://api/api/solves/1').flush({ ok: true });
    await flushAsync();

    http.expectOne('http://api/api/solves/2').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('survives a reload with pending and rejected entries intact in IndexedDB', async () => {
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/bad',
      entity: 'solves',
      entityId: 'bad',
    });
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/pending',
      entity: 'solves',
      entityId: 'pending',
    });

    await service.start();
    await flushAsync();

    // First entry refused; go offline before second completes.
    http
      .expectOne('http://api/api/solves/bad')
      .flush({ message: 'bad' }, { status: 400, statusText: 'Bad Request' });
    await flushAsync();

    const secondReq = http.expectOne('http://api/api/solves/pending');
    network.notifyStatusChange(false);
    secondReq.error(new ProgressEvent('error'));
    await flushAsync();

    expect(latestRejected).toHaveLength(1);
    expect(latestPending).toHaveLength(1);

    // Simulate page reload: build a brand new service against the same persisted DB.
    const persistedDb = db;
    setup({ reuseDb: persistedDb });
    await service.ready();

    expect(latestPending).toHaveLength(1);
    expect(latestPending[0].entityId).toBe('pending');
    expect(latestRejected).toHaveLength(1);
    expect(latestRejected[0].entityId).toBe('bad');
    expect(service.hasPending('solves', 'pending')).toBe(true);
    expect(service.hasPending('solves', 'bad')).toBe(true);

    // Nothing sends until start() is called.
    http.expectNone('http://api/api/solves/pending');

    await service.start();
    await flushAsync();

    http.expectOne('http://api/api/solves/pending').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestRejected).toHaveLength(1);
  });

  it('paces requests under the configured budget and shares slots with sync pulls', async () => {
    setup({ outboxConfig: { maxRequestsPerMinute: 2 } });
    // Simulate a sync pull already having used 1 of the 2 slots at t = 0.
    budget.record(Date.now());

    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/1' });
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/2' });

    await service.start();
    await flushAsync();

    // First entry uses slot 2 of 2 immediately.
    http.expectOne('http://api/api/solves/1').flush({ ok: true });
    await flushAsync();

    // Second entry must wait until the rolling 60-second window opens.
    http.expectNone('http://api/api/solves/2');
    expect(latestStatus).toBe('waiting');

    await vi.advanceTimersByTimeAsync(59_999);
    http.expectNone('http://api/api/solves/2');

    await vi.advanceTimersByTimeAsync(1);
    await flushAsync();

    http.expectOne('http://api/api/solves/2').flush({ ok: true });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('retries a refused entry and delivers it when retry(id) is called', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    service.register('solves.create', { onSent });
    await service.start();

    const entry = await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http
      .expectOne('http://api/api/solves')
      .flush({ message: 'conflict' }, { status: 409, statusText: 'Conflict' });
    await flushAsync();

    expect(latestRejected).toHaveLength(1);
    expect(latestPending).toEqual([]);

    await service.retry(entry.id);
    await flushAsync();

    expect(latestRejected).toEqual([]);
    http.expectOne('http://api/api/solves').flush({ id: 's1' });
    await flushAsync();

    expect(onSent).toHaveBeenCalledTimes(1);
    expect(latestPending).toEqual([]);
    expect(service.hasPending('solves', 's1')).toBe(false);
  });

  it('awaits onDiscarded before deleting an entry and keeps it if onDiscarded throws', async () => {
    let shouldFail = true;
    const onDiscarded = vi.fn().mockImplementation(async () => {
      if (shouldFail) throw new Error('disk full');
    });
    service.register('solves.create', { onDiscarded });
    await service.start();

    const entry = await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
      meta: { previous: null },
    });
    await flushAsync();

    http
      .expectOne('http://api/api/solves')
      .flush({ message: 'invalid' }, { status: 400, statusText: 'Bad Request' });
    await flushAsync();

    await expect(service.discard(entry.id)).rejects.toThrow('disk full');
    expect(await db.outbox.count()).toBe(1);
    expect(latestRejected).toHaveLength(1);
    expect(service.hasPending('solves', 's1')).toBe(true);

    shouldFail = false;
    await service.discard(entry.id);

    expect(onDiscarded).toHaveBeenCalledWith(expect.objectContaining({ id: entry.id, meta: { previous: null } }));
    expect(await db.outbox.count()).toBe(0);
    expect(latestRejected).toEqual([]);
    expect(service.hasPending('solves', 's1')).toBe(false);
  });

  it('refreshes an expired JWT before sending and handles fatal vs transient refresh failures', async () => {
    auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    expect(auth.refresh).toHaveBeenCalledTimes(1);
    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);

    // Non-fatal refresh failure (503): backs off without marking refused or wiping.
    auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
    auth.refresh.mockReturnValueOnce(
      throwError(() => new HttpErrorResponse({ status: 503, statusText: 'Service Unavailable' })),
    );
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/2' });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);

    // Retry succeeds after backoff.
    auth.refresh.mockReturnValueOnce(
      of({
        access_token: 'fresh-access',
        refresh_token: 'fresh-refresh',
        user: { id: 'u1', email: 'u1@example.com' },
      }),
    );
    await vi.advanceTimersByTimeAsync(1_000);
    await flushAsync();
    http.expectOne('http://api/api/solves/2').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);

    // Fatal 401 refresh failure: pauses and wipes.
    auth.accessToken = jwtWithExp(Date.now() / 1000 - 60);
    auth.refresh.mockImplementationOnce((): Observable<never> => {
      auth.setUser(null);
      void auth.triggerWipe();
      return throwError(() => new HttpErrorResponse({ status: 401, statusText: 'Unauthorized' }));
    });
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/3' });
    await flushAsync();

    expect(latestStatus).toBe('paused');
    expect(latestPending).toEqual([]);
  });

  it('pauses offline and resumes sending on online$ and resumed$', async () => {
    network.notifyStatusChange(false);
    await service.start();

    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/1' });
    await flushAsync();

    expect(latestStatus).toBe('offline');
    http.expectNone('http://api/api/solves/1');

    network.notifyStatusChange(true);
    await flushAsync();

    http.expectOne('http://api/api/solves/1').flush({ ok: true });
    await flushAsync();
    expect(latestStatus).toBe('idle');

    // Foreground resume also triggers draining when a wait has elapsed.
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/2' });
    await flushAsync();
    http
      .expectOne('http://api/api/solves/2')
      .flush('err', { status: 500, statusText: 'Server Error' });
    await flushAsync();

    appState.notifyStateChange('background');
    vi.setSystemTime(Date.now() + 5_000);
    appState.notifyStateChange('active');
    await flushAsync();

    http.expectOne('http://api/api/solves/2').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);
  });

  it('cancels timers, clears observables, and skips onSent if wiped while a request is in flight', async () => {
    const onSent = vi.fn().mockResolvedValue(undefined);
    service.register('solves.create', { onSent });
    await service.start();

    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/1',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    const inFlight = http.expectOne('http://api/api/solves/1');

    // Sign out + wipe while the request is still in flight.
    auth.setUser(null);
    await auth.triggerWipe();
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('paused');
    expect(service.hasPending('solves', 's1')).toBe(false);

    // Late response arrives after sign-out: must NOT call onSent.
    inFlight.flush({ id: 's1' });
    await flushAsync();

    expect(onSent).not.toHaveBeenCalled();
    expect(await db.outbox.count()).toBe(0);
  });

  it('keeps entry pending and backs off when onSent throws', async () => {
    let failOnce = true;
    const onSent = vi.fn().mockImplementation(async () => {
      if (failOnce) {
        failOnce = false;
        throw new Error('local write failed');
      }
    });
    service.register('solves.create', { onSent });
    await service.start();

    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ id: 's1' });
    await flushAsync();

    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected).toEqual([]);
    expect(service.hasPending('solves', 's1')).toBe(true);

    await vi.advanceTimersByTimeAsync(1_000);
    await flushAsync();

    http.expectOne('http://api/api/solves').flush({ id: 's1' });
    await flushAsync();

    expect(onSent).toHaveBeenCalledTimes(2);
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('refreshes proactively when accessToken is null and refreshToken is present', async () => {
    auth.accessToken = null;
    auth.refreshToken = 'stored-refresh';
    await service.start();

    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    expect(auth.refresh).toHaveBeenCalledTimes(1);
    http.expectOne('http://api/api/solves').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);
  });

  it('neither duplicates nor drops an entry enqueued concurrently with completion', async () => {
    await service.start();
    await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/1',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    const first = http.expectOne('http://api/api/solves/1');
    // Enqueue a second entry at the exact same tick the first completes.
    const enqueuePromise = service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/2',
      entity: 'solves',
      entityId: 's2',
    });
    first.flush({ id: 's1' });
    await enqueuePromise;
    await flushAsync();

    expect(latestPending.map(e => e.entityId)).toEqual(['s2']);
    expect(service.hasPending('solves', 's2')).toBe(true);
    http.expectOne('http://api/api/solves/2').flush({ id: 's2' });
    await flushAsync();

    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('prevents onSent and duplicate onDiscarded on concurrent discard, and unblocks next entry on head discard', async () => {
    let finishDiscard!: () => void;
    const onSent = vi.fn().mockResolvedValue(undefined);
    const onDiscarded = vi.fn().mockImplementation(
      () => new Promise<void>(resolve => { finishDiscard = resolve; }),
    );
    service.register('solves.create', { onSent, onDiscarded });
    await service.start();

    const firstEntry = await service.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves/1',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    const inFlight = http.expectOne('http://api/api/solves/1');

    // Start discarding twice concurrently while HTTP request is in flight.
    const d1 = service.discard(firstEntry.id);
    const d2 = service.discard(firstEntry.id);
    await flushAsync();

    // HTTP 200 arrives while onDiscarded is still running: onSent must NOT fire.
    inFlight.flush({ id: 's1' });
    await flushAsync();
    expect(onSent).not.toHaveBeenCalled();

    finishDiscard();
    await Promise.all([d1, d2]);
    expect(onDiscarded).toHaveBeenCalledTimes(1);
    expect(latestPending).toEqual([]);

    // Discarding a backed-off head entry unblocks the next entry immediately.
    const backedOff = await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/fail' });
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/next' });
    await flushAsync();

    http.expectOne('http://api/api/solves/fail').flush('err', { status: 500, statusText: 'Server Error' });
    await flushAsync();
    expect(latestStatus).toBe('waiting');

    onDiscarded.mockResolvedValue(undefined);
    await service.discard(backedOff.id);
    await flushAsync();

    // Next entry sends right away without waiting out the discarded entry's backoff.
    http.expectOne('http://api/api/solves/next').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('resumes draining for entries behind a non-head entry that gets promoted while discarding', async () => {
    let finishDiscard!: () => void;
    service.register('solves.create', {
      onDiscarded: () => new Promise<void>(resolve => { finishDiscard = resolve; }),
    });
    await service.start();

    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/1' });
    const second = await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/2' });
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves/3' });
    await flushAsync();

    const firstReq = http.expectOne('http://api/api/solves/1');
    // Discard #2 while #1 is in flight.
    const discardPromise = service.discard(second.id);
    await flushAsync();

    // #1 finishes while #2 is still running onDiscarded: drain yields to discard(#2).
    firstReq.flush({ ok: true });
    await flushAsync();
    http.expectNone('http://api/api/solves/2');
    http.expectNone('http://api/api/solves/3');

    // Once discard(#2) completes, #3 must drain automatically.
    finishDiscard();
    await discardPromise;
    await flushAsync();

    http.expectOne('http://api/api/solves/3').flush({ ok: true });
    await flushAsync();
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('idle');
  });

  it('keeps status paused if network goes offline after a 401 pause', async () => {
    await service.start();
    await service.enqueue({ kind: 'solves.create', method: 'POST', path: '/api/solves' });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush('no', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();
    expect(latestStatus).toBe('paused');

    network.notifyStatusChange(false);
    expect(latestStatus).toBe('paused');
  });
});

describe('ErnoOutboxService with ErnoAuthService and ernoHttpInterceptor', () => {
  let db: ErnoDatabaseService;
  let http: HttpTestingController;
  let outbox: ErnoOutboxService;
  let auth: ErnoAuthService;
  let latestStatus: OutboxStatus;
  let latestPending: OutboxEntry[];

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
    outbox.status$.subscribe(s => (latestStatus = s));
    outbox.pending$.subscribe(p => (latestPending = p));
  });

  afterEach(async () => {
    http.verify();
    TestBed.resetTestingModule();
    db.close();
    await Dexie.delete('erno');
    sessionStorage.clear();
    localStorage.clear();
  });

  it('wipes outbox and pauses when a 401 request triggers a fatal 401 refresh', async () => {
    const appWipe = vi.fn().mockResolvedValue(undefined);
    auth.registerLocalDataWipe(appWipe);

    await outbox.start();
    await outbox.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http.expectOne('http://api/api/auth/refresh').flush('revoked', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();

    expect(appWipe).toHaveBeenCalledTimes(1);
    expect(auth.currentUser()).toBeNull();
    expect(latestPending).toEqual([]);
    expect(latestStatus).toBe('paused');
    expect(await db.outbox.count()).toBe(0);
  });

  it('pauses without wiping when a retried request still returns 401 after a successful refresh', async () => {
    const appWipe = vi.fn().mockResolvedValue(undefined);
    auth.registerLocalDataWipe(appWipe);

    await outbox.start();
    await outbox.enqueue({
      kind: 'solves.create',
      method: 'POST',
      path: '/api/solves',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    http.expectOne('http://api/api/solves').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http.expectOne('http://api/api/auth/refresh').flush({
      access_token: 'fresh_access',
      refresh_token: 'fresh_refresh',
      user: { id: 'u1', email: 'u1@example.com' },
    });
    await flushAsync();

    const retried = http.expectOne('http://api/api/solves');
    expect(retried.request.headers.get('Authorization')).toBe('Bearer fresh_access');
    retried.flush('still unauthorized', { status: 401, statusText: 'Unauthorized' });
    await flushAsync();

    expect(appWipe).not.toHaveBeenCalled();
    expect(latestStatus).toBe('paused');
    expect(latestPending).toHaveLength(1);
    expect(await db.outbox.count()).toBe(1);
  });

  it('treats a 404 from /api/auth/refresh (boot liveness) as transient — never deletes accepted-404 deletes or rejects creates', async () => {
    const onDeleteSent = vi.fn().mockResolvedValue(undefined);
    outbox.register('solves.delete', { onSent: onDeleteSent, acceptStatuses: [404] });
    const latestRejected: OutboxEntry[][] = [];
    outbox.rejected$.subscribe(r => latestRejected.push(r));

    await outbox.start();
    await outbox.enqueue({
      kind: 'solves.delete',
      method: 'DELETE',
      path: '/api/solves/s1',
      entity: 'solves',
      entityId: 's1',
    });
    await flushAsync();

    // Delete gets 401 -> interceptor calls /api/auth/refresh -> boot server answers 404.
    http.expectOne('http://api/api/solves/s1').flush('expired', { status: 401, statusText: 'Unauthorized' });
    http.expectOne('http://api/api/auth/refresh').flush('booting', { status: 404, statusText: 'Not Found' });
    await flushAsync();

    // Must NOT treat /refresh 404 as the delete's accepted 404!
    expect(onDeleteSent).not.toHaveBeenCalled();
    expect(latestStatus).toBe('waiting');
    expect(latestPending).toHaveLength(1);
    expect(latestRejected[latestRejected.length - 1]).toEqual([]);
    expect(await db.outbox.count()).toBe(1);
  });
});
