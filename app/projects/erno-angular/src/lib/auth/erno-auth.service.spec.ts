import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie from 'dexie';
import { TestBed } from '@angular/core/testing';
import { HttpClient, HttpErrorResponse, provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { ERNO_CONFIG } from '../erno.config';
import { ErnoDatabaseService } from '../sync/erno-database.service';
import {
  ErnoAuthService,
  LoginResponse,
  isFatalRefreshError,
  jwtAccessTokenExpired,
} from './erno-auth.service';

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

/** Replaces `navigator.locks` for one test. Returns a function restoring it. */
function replaceLocks(value: unknown): () => void {
  const own = Object.getOwnPropertyDescriptor(navigator, 'locks');
  Object.defineProperty(navigator, 'locks', { value, configurable: true, writable: true });
  return () => {
    if (own) Object.defineProperty(navigator, 'locks', own);
    else delete (navigator as unknown as Record<string, unknown>)['locks'];
  };
}

/** Replaces global `BroadcastChannel` for one test. Returns a function restoring it. */
function replaceBroadcastChannel(value: unknown): () => void {
  const own = Object.getOwnPropertyDescriptor(globalThis, 'BroadcastChannel');
  Object.defineProperty(globalThis, 'BroadcastChannel', {
    value,
    configurable: true,
    writable: true,
  });
  return () => {
    if (own) Object.defineProperty(globalThis, 'BroadcastChannel', own);
    else delete (globalThis as unknown as Record<string, unknown>)['BroadcastChannel'];
  };
}

/** Minimal Web Locks stand-in: exclusive, FIFO, per lock name. */
function createLocksFake() {
  const tails = new Map<string, Promise<unknown>>();
  return {
    request(name: string, callback: () => Promise<unknown>): Promise<unknown> {
      const result = (tails.get(name) ?? Promise.resolve()).then(() => callback());
      tails.set(
        name,
        result.catch(() => undefined),
      );
      return result;
    },
  };
}

const REFRESH_URL = 'http://api/api/auth/refresh';

const pair = (suffix: string): LoginResponse => ({
  access_token: `access_${suffix}`,
  refresh_token: `refresh_${suffix}`,
  user: { id: 'user-1', email: 'user@example.com' },
});

describe('ErnoAuthService', () => {
  let service: ErnoAuthService;
  let http: HttpTestingController;

  /** Builds the service by hand so each test controls storage before construction. */
  function build(): void {
    TestBed.configureTestingModule({
      providers: [
        provideHttpClient(),
        provideHttpClientTesting(),
        { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
        { provide: ErnoDatabaseService, useValue: { clear: vi.fn().mockResolvedValue(undefined) } },
        ErnoAuthService,
      ],
    });
    http = TestBed.inject(HttpTestingController);
    service = TestBed.inject(ErnoAuthService);
  }

  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => http.verify());

  describe('refresh', () => {
    beforeEach(() => {
      // A session with a refresh token but no access token — the cold-load
      // shape that makes every caller reach for a refresh at once.
      localStorage.setItem('erno_refresh_token', 'stored_refresh');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'user@example.com' }));
    });

    it('shares one request across concurrent callers', () => {
      build();
      // Construction already started one refresh via restoreSession().
      const first = vi.fn().mockName('first');
      const second = vi.fn().mockName('second');
      service.refresh().subscribe(first);
      service.refresh().subscribe(second);

      // The server deletes the refresh-token row as it consumes it, so a second
      // request carrying the same token would come back 401.
      const req = http.expectOne(REFRESH_URL);
      expect(req.request.body).toEqual({ refresh_token: 'stored_refresh' });
      req.flush(pair('one'));

      expect(first).toHaveBeenCalledWith(pair('one'));
      expect(second).toHaveBeenCalledWith(pair('one'));
      expect(service.accessToken).toBe('access_one');
      expect(service.refreshToken).toBe('refresh_one');
    });

    it('starts a new request once the shared one has settled', () => {
      build();
      http.expectOne(REFRESH_URL).flush(pair('one'));

      const later = vi.fn().mockName('later');
      service.refresh().subscribe(later);

      const second = http.expectOne(REFRESH_URL);
      expect(second.request.body).toEqual({ refresh_token: 'refresh_one' });
      second.flush(pair('two'));

      expect(later).toHaveBeenCalledWith(pair('two'));
      expect(service.accessToken).toBe('access_two');
    });

    it('releases the shared request after a failure so the next caller retries', async () => {
      build();
      http.expectOne(REFRESH_URL).flush('nope', { status: 401, statusText: 'Unauthorized' });
      // restoreSession() clears the session and awaits wiping local data on 401.
      expect(service.refreshToken).toBeNull();
      await new Promise<void>(resolve => setTimeout(resolve, 0));

      localStorage.setItem('erno_refresh_token', 'another_refresh');
      const retry = vi.fn().mockName('retry');
      service.refresh().subscribe({ next: retry, error: () => undefined });

      const req = http.expectOne(REFRESH_URL);
      expect(req.request.body).toEqual({ refresh_token: 'another_refresh' });
      req.flush(pair('three'));
      expect(retry).toHaveBeenCalledWith(pair('three'));
    });

    it('keeps the restored session when the API is down', () => {
      build();
      http.expectOne(REFRESH_URL).flush('down', { status: 503, statusText: 'Service Unavailable' });
      expect(service.refreshToken).toBe('stored_refresh');
      expect(service.currentUser()).toEqual({ id: 'user-1', email: 'user@example.com' });
    });
  });

  describe('jwtAccessTokenExpired', () => {
    const now = 1_700_000_000_000;

    it('ignores missing and opaque tokens', () => {
      expect(jwtAccessTokenExpired(null, now)).toBe(false);
      expect(jwtAccessTokenExpired('tok', now)).toBe(false);
    });

    it('detects a live vs expired JWT', () => {
      expect(jwtAccessTokenExpired(jwtWithExp(now / 1000 + 120), now)).toBe(false);
      expect(jwtAccessTokenExpired(jwtWithExp(now / 1000 - 1), now)).toBe(true);
    });
  });

  describe('isFatalRefreshError', () => {
    it('is true only for HTTP 401', () => {
      expect(isFatalRefreshError(new HttpErrorResponse({ status: 401 }))).toBe(true);
      expect(isFatalRefreshError(new HttpErrorResponse({ status: 0 }))).toBe(false);
      expect(isFatalRefreshError(new HttpErrorResponse({ status: 404 }))).toBe(false);
      expect(isFatalRefreshError(new HttpErrorResponse({ status: 503 }))).toBe(false);
      expect(isFatalRefreshError(new Error('boom'))).toBe(false);
    });
  });

  it('does not refresh when there is no stored refresh token', () => {
    build();
    http.expectNone(REFRESH_URL);
    expect(service.currentUser()).toBeNull();
  });

  it('refreshes on construct when the stored access token is an expired JWT', () => {
    sessionStorage.setItem('erno_access_token', jwtWithExp(Date.now() / 1000 - 60));
    localStorage.setItem('erno_refresh_token', 'stored_refresh');
    localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'user@example.com' }));
    build();
    http.expectOne(REFRESH_URL).flush(pair('fresh'));
    expect(service.accessToken).toBe('access_fresh');
  });

  it('sends new_password when confirming a password reset', () => {
    build();
    service.confirmPasswordReset('reset-tok', 'new-secret-123').subscribe();
    const req = http.expectOne('http://api/api/auth/password-reset/confirm');
    expect(req.request.body).toEqual({ token: 'reset-tok', new_password: 'new-secret-123' });
    req.flush(pair('reset'));
    expect(service.accessToken).toBe('access_reset');
  });

  it('awaits wiping local sync storage before logout completes', async () => {
    localStorage.setItem('erno_refresh_token', 'stored_refresh');
    localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'user@example.com' }));
    sessionStorage.setItem('erno_access_token', 'live_access');
    build();
    const db = TestBed.inject(ErnoDatabaseService) as unknown as { clear: ReturnType<typeof vi.fn> };
    let finishClear!: () => void;
    db.clear.mockReturnValue(new Promise<void>(resolve => { finishClear = resolve; }));

    let completed = false;
    service.logout().subscribe({ complete: () => (completed = true) });
    http.expectOne('http://api/api/auth/logout').flush(null);

    expect(service.accessToken).toBeNull();
    expect(service.refreshToken).toBeNull();
    expect(db.clear).toHaveBeenCalledTimes(1);
    expect(completed).toBe(false);

    finishClear();
    await new Promise<void>(resolve => setTimeout(resolve, 0));
    expect(completed).toBe(true);
  });

  describe('local data wipe hooks and account-switch guard', () => {
    let realDb: ErnoDatabaseService;

    async function buildWithRealDb(): Promise<void> {
      TestBed.resetTestingModule();
      await Dexie.delete('erno');
      realDb = new ErnoDatabaseService();
      TestBed.configureTestingModule({
        providers: [
          provideHttpClient(),
          provideHttpClientTesting(),
          { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
          { provide: ErnoDatabaseService, useValue: realDb },
          ErnoAuthService,
        ],
      });
      http = TestBed.inject(HttpTestingController);
      service = TestBed.inject(ErnoAuthService);
    }

    afterEach(async () => {
      realDb?.close();
      await Dexie.delete('erno');
    });

    it('awaits registered wipe hooks on logout() (both success and server error)', async () => {
      localStorage.setItem('erno_refresh_token', 'r1');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      sessionStorage.setItem('erno_access_token', 'live_access');
      await buildWithRealDb();
      await realDb.setOwnerUserId('user-1');
      await realDb.setLastSyncSeq('solves', 5);

      let finishHook!: () => void;
      const hook = vi.fn().mockImplementation(
        () => new Promise<void>(resolve => { finishHook = resolve; }),
      );
      service.registerLocalDataWipe(hook);

      let completed = false;
      const done = new Promise<void>(resolve => {
        service.logout().subscribe({
          complete: () => {
            completed = true;
            resolve();
          },
        });
      });
      http.expectOne('http://api/api/auth/logout').flush(null);

      expect(hook).toHaveBeenCalledTimes(1);
      expect(completed).toBe(false);

      finishHook();
      await done;
      expect(completed).toBe(true);
      expect(await realDb.getLastSyncSeq('solves')).toBe(0);
      expect(await realDb.getOwnerUserId()).toBeNull();

      // Also awaits wipe hooks when /logout fails on the server.
      let errored = false;
      let finishHook2!: () => void;
      hook.mockImplementation(() => new Promise<void>(resolve => { finishHook2 = resolve; }));
      const failed = new Promise<void>(resolve => {
        service.logout().subscribe({
          error: () => {
            errored = true;
            resolve();
          },
        });
      });
      http
        .expectOne('http://api/api/auth/logout')
        .flush('down', { status: 500, statusText: 'Server Error' });
      expect(errored).toBe(false);

      finishHook2();
      await failed;
      expect(errored).toBe(true);
    });

    it('awaits registered wipe hooks on deleteAccount()', async () => {
      localStorage.setItem('erno_refresh_token', 'r1');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      sessionStorage.setItem('erno_access_token', 'live_access');
      await buildWithRealDb();

      let finishHook!: () => void;
      const hook = vi.fn().mockImplementation(
        () => new Promise<void>(resolve => { finishHook = resolve; }),
      );
      service.registerLocalDataWipe(hook);

      let completed = false;
      const done = new Promise<void>(resolve => {
        service.deleteAccount('secret').subscribe({
          complete: () => {
            completed = true;
            resolve();
          },
        });
      });
      const req = http.expectOne('http://api/api/account');
      expect(req.request.headers.get('X-Confirm-Password')).toBe('secret');
      req.flush(null);

      expect(hook).toHaveBeenCalledTimes(1);
      expect(completed).toBe(false);

      finishHook();
      await done;
      expect(completed).toBe(true);
      expect(service.currentUser()).toBeNull();
    });

    it('awaits registered wipe hooks on fatal 401 refresh error and supports unregistering', async () => {
      localStorage.setItem('erno_refresh_token', 'dead');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      sessionStorage.setItem('erno_access_token', 'live_access');
      await buildWithRealDb();
      await realDb.setLastSyncSeq('solves', 10);

      let finishHook!: () => void;
      const activeHook = vi.fn().mockImplementation(
        () => new Promise<void>(resolve => { finishHook = resolve; }),
      );
      const removedHook = vi.fn().mockResolvedValue(undefined);
      service.registerLocalDataWipe(activeHook);
      const unregister = service.registerLocalDataWipe(removedHook);
      unregister();

      let errored = false;
      const failed = new Promise<void>(resolve => {
        service.refresh().subscribe({
          error: () => {
            errored = true;
            resolve();
          },
        });
      });
      http.expectOne(REFRESH_URL).flush('revoked', { status: 401, statusText: 'Unauthorized' });

      expect(activeHook).toHaveBeenCalledTimes(1);
      expect(removedHook).not.toHaveBeenCalled();
      expect(service.refreshToken).toBeNull();
      expect(errored).toBe(false);

      finishHook();
      await failed;
      expect(errored).toBe(true);
      expect(await realDb.getLastSyncSeq('solves')).toBe(0);
      expect(await realDb.getOwnerUserId()).toBeNull();
    });

    it.each([
      { label: 'network error (0)', reply: (req: ReturnType<HttpTestingController['expectOne']>) => req.error(new ProgressEvent('error')) },
      { label: '404 boot liveness', reply: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('boot', { status: 404, statusText: 'Not Found' }) },
      { label: '429 rate limit', reply: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('slow down', { status: 429, statusText: 'Too Many Requests' }) },
      { label: '503 server down', reply: (req: ReturnType<HttpTestingController['expectOne']>) => req.flush('down', { status: 503, statusText: 'Service Unavailable' }) },
    ])('never wipes local data on non-fatal refresh error ($label)', async ({ reply }) => {
      localStorage.setItem('erno_refresh_token', 'stored');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      sessionStorage.setItem('erno_access_token', 'live_access');
      await buildWithRealDb();
      await realDb.setLastSyncSeq('solves', 15);
      await realDb.setOwnerUserId('user-1');

      const hook = vi.fn().mockResolvedValue(undefined);
      service.registerLocalDataWipe(hook);

      let errored = false;
      service.refresh().subscribe({ error: () => (errored = true) });
      reply(http.expectOne(REFRESH_URL));
      await new Promise<void>(resolve => setTimeout(resolve, 10));

      expect(errored).toBe(true);
      expect(hook).not.toHaveBeenCalled();
      expect(await realDb.getLastSyncSeq('solves')).toBe(15);
      expect(service.refreshToken).toBe('stored');
    });

    it('preserves guest data on first sign-in and wipes stale data when a different account signs in', async () => {
      await buildWithRealDb();
      const hook = vi.fn().mockResolvedValue(undefined);
      service.registerLocalDataWipe(hook);

      // Guest -> user-1: no previous owner recorded, so guest data must NOT be wiped.
      let loggedInUser: string | null = null;
      const login1 = new Promise<void>(resolve => {
        service.login('u1@example.com', 'pass').subscribe(res => {
          loggedInUser = res.user.id;
          resolve();
        });
      });
      http.expectOne('http://api/api/auth/login').flush(pair('u1'));
      await login1;

      expect(loggedInUser).toBe('user-1');
      expect(hook).not.toHaveBeenCalled();
      expect(await realDb.getOwnerUserId()).toBe('user-1');

      // Seed local data for user-1, then simulate an interrupted wipe (tokens gone, DB owner still user-1).
      await realDb.setLastSyncSeq('solves', 99);
      localStorage.clear();
      sessionStorage.clear();

      // Same user re-signing in does NOT wipe.
      const login1Again = new Promise<void>(resolve => {
        service.login('u1@example.com', 'pass').subscribe(() => resolve());
      });
      http.expectOne('http://api/api/auth/login').flush(pair('u1-again'));
      await login1Again;
      expect(hook).not.toHaveBeenCalled();
      expect(await realDb.getLastSyncSeq('solves')).toBe(99);

      // Different user signing in MUST wipe before completing login and emitting currentUser.
      let finishWipe!: () => void;
      hook.mockImplementation(() => new Promise<void>(resolve => { finishWipe = resolve; }));

      let user2Done = false;
      const login2 = new Promise<void>(resolve => {
        service.login('u2@example.com', 'pass').subscribe(() => {
          user2Done = true;
          resolve();
        });
      });
      http.expectOne('http://api/api/auth/login').flush({
        access_token: 'access_u2',
        refresh_token: 'refresh_u2',
        user: { id: 'user-2', email: 'u2@example.com' },
      });
      while (hook.mock.calls.length === 0) {
        await new Promise<void>(resolve => setTimeout(resolve, 1));
      }

      expect(hook).toHaveBeenCalledTimes(1);
      expect(user2Done).toBe(false);
      expect(service.currentUser()?.id).not.toBe('user-2');

      finishWipe();
      await login2;

      expect(user2Done).toBe(true);
      expect(service.currentUser()).toEqual({ id: 'user-2', email: 'u2@example.com' });
      expect(await realDb.getLastSyncSeq('solves')).toBe(0);
      expect(await realDb.getOwnerUserId()).toBe('user-2');
    });

    it('keeps ownerUserId if a wipe hook fails so the next different-account sign-in retries', async () => {
      localStorage.setItem('erno_refresh_token', 'r1');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      sessionStorage.setItem('erno_access_token', 'live_access');
      await buildWithRealDb();
      await realDb.setOwnerUserId('user-1');

      const failingHook = vi.fn().mockRejectedValueOnce(new Error('locked')).mockResolvedValue(undefined);
      const otherHook = vi.fn().mockResolvedValue(undefined);
      service.registerLocalDataWipe(failingHook);
      service.registerLocalDataWipe(otherHook);

      const logoutDone = new Promise<void>(resolve => {
        service.logout().subscribe({ complete: () => resolve() });
      });
      http.expectOne('http://api/api/auth/logout').flush(null);
      await logoutDone;

      // Both hooks ran despite the first failing, and ownerUserId remained for retry.
      expect(failingHook).toHaveBeenCalledTimes(1);
      expect(otherHook).toHaveBeenCalledTimes(1);
      expect(await realDb.getOwnerUserId()).toBe('user-1');

      // Different user signing in retries the wipe and then records the new owner.
      const login2 = new Promise<void>(resolve => {
        service.login('u2@example.com', 'pass').subscribe(() => resolve());
      });
      http.expectOne('http://api/api/auth/login').flush({
        access_token: 'access_u2',
        refresh_token: 'refresh_u2',
        user: { id: 'user-2', email: 'u2@example.com' },
      });
      await login2;

      expect(failingHook).toHaveBeenCalledTimes(2);
      expect(await realDb.getOwnerUserId()).toBe('user-2');
    });

    it('wipes on cold-load restoreSession fatal 401 and makes a subsequent login wait for the wipe', async () => {
      // Refresh token without access token triggers restoreSession() -> POST /refresh in constructor.
      localStorage.setItem('erno_refresh_token', 'dead_refresh');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      await buildWithRealDb();
      await realDb.setLastSyncSeq('solves', 7);
      await realDb.setOwnerUserId('user-1');

      let finishWipe!: () => void;
      const hook = vi.fn().mockImplementation(
        () => new Promise<void>(resolve => { finishWipe = resolve; }),
      );
      service.registerLocalDataWipe(hook);

      // Cold-load refresh comes back 401 -> starts wiping.
      http.expectOne(REFRESH_URL).flush('revoked', { status: 401, statusText: 'Unauthorized' });
      expect(hook).toHaveBeenCalledTimes(1);
      expect(service.currentUser()).toBeNull();

      // Another user logs in immediately while the wipe is still running: login must wait.
      let loginCompleted = false;
      const loginDone = new Promise<void>(resolve => {
        service.login('u2@example.com', 'pass').subscribe(() => {
          loginCompleted = true;
          resolve();
        });
      });
      http.expectOne('http://api/api/auth/login').flush({
        access_token: 'access_u2',
        refresh_token: 'refresh_u2',
        user: { id: 'user-2', email: 'u2@example.com' },
      });
      await new Promise<void>(resolve => setTimeout(resolve, 10));
      expect(loginCompleted).toBe(false);

      finishWipe();
      await loginDone;
      expect(loginCompleted).toBe(true);
      expect(service.currentUser()).toEqual({ id: 'user-2', email: 'u2@example.com' });
      expect(await realDb.getLastSyncSeq('solves')).toBe(0);
      expect(await realDb.getOwnerUserId()).toBe('user-2');
    });

    it('does not let ensureOwnerRecorded resurrect ownerUserId after a cold-load fatal 401 wipe', async () => {
      // Simulate upgrading from v0.4.0 (ownerUserId not yet stored) with a revoked refresh token.
      localStorage.setItem('erno_refresh_token', 'dead_refresh');
      localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
      await buildWithRealDb();

      // Immediately return 401 on the cold-load refresh while ensureOwnerRecorded may still be pending.
      http.expectOne(REFRESH_URL).flush('revoked', { status: 401, statusText: 'Unauthorized' });
      await new Promise<void>(resolve => setTimeout(resolve, 25));

      expect(service.currentUser()).toBeNull();
      expect(await realDb.getOwnerUserId()).toBeNull();
    });

    describe('cross-tab renewal and sign-out', () => {
      const extraTabs: ErnoAuthService[] = [];

      function createSecondTab(): ErnoAuthService {
        const tab = TestBed.runInInjectionContext(
          () =>
            new ErnoAuthService(
              { baseUrl: 'http://api', wsUrl: 'ws://api/ws' },
              TestBed.inject(HttpClient),
              realDb,
            ),
        );
        extraTabs.push(tab);
        return tab;
      }

      afterEach(() => {
        while (extraTabs.length > 0) {
          extraTabs.pop()?.ngOnDestroy();
        }
      });

      it('coordinates concurrent renewals across tabs via Web Locks and reuses the stored result without a second request', async () => {
        const restoreLocks = replaceLocks(createLocksFake());
        try {
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'access_old');
          await buildWithRealDb();
          await realDb.setLastSyncSeq('solves', 12);

          const tab1 = service;
          const tab2 = createSecondTab();
          const wipeHook = vi.fn().mockResolvedValue(undefined);
          tab1.registerLocalDataWipe(wipeHook);
          tab2.registerLocalDataWipe(wipeHook);

          const results1: LoginResponse[] = [];
          const results2: LoginResponse[] = [];
          const done1 = new Promise<void>(resolve =>
            tab1.refresh().subscribe(res => {
              results1.push(res);
              // Simulate tab 2 having its own per-tab sessionStorage still holding
              // `access_old`, proving adoption uses BroadcastChannel rather than
              // Vitest's shared global sessionStorage.
              sessionStorage.setItem('erno_access_token', 'access_old');
              resolve();
            }),
          );
          const done2 = new Promise<void>(resolve =>
            tab2.refresh().subscribe(res => {
              results2.push(res);
              resolve();
            }),
          );

          await new Promise<void>(resolve => setTimeout(resolve, 0));
          const req = http.expectOne(REFRESH_URL);
          expect(req.request.body).toEqual({ refresh_token: 'r1' });
          req.flush(pair('two'));

          await Promise.all([done1, done2]);

          http.expectNone(REFRESH_URL);
          expect(results1).toEqual([pair('two')]);
          expect(results2).toEqual([pair('two')]);
          expect(tab2.accessToken).toBe('access_two');
          expect(tab1.currentUser()).toEqual({ id: 'user-1', email: 'user@example.com' });
          expect(tab2.currentUser()).toEqual({ id: 'user-1', email: 'user@example.com' });
          expect(tab2.authState()).toBe('authenticated');
          expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_two');
          expect(wipeHook).not.toHaveBeenCalled();
          expect(await realDb.getLastSyncSeq('solves')).toBe(12);
        } finally {
          restoreLocks();
        }
      });

      it('uses the new stored refresh token instead of the old one when BroadcastChannel is unavailable and sessionStorage is separate', async () => {
        const restoreLocks = replaceLocks(createLocksFake());
        const restoreBc = replaceBroadcastChannel(undefined);
        try {
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'access_old');
          await buildWithRealDb();
          await realDb.setLastSyncSeq('solves', 12);

          const tab1 = service;
          const tab2 = createSecondTab();
          const wipeHook = vi.fn().mockResolvedValue(undefined);
          tab1.registerLocalDataWipe(wipeHook);
          tab2.registerLocalDataWipe(wipeHook);

          const results1: LoginResponse[] = [];
          const results2: LoginResponse[] = [];
          const done1 = new Promise<void>(resolve =>
            tab1.refresh().subscribe(res => {
              results1.push(res);
              // Stand in for tab 2 having its own per-tab sessionStorage still holding `access_old`.
              sessionStorage.setItem('erno_access_token', 'access_old');
              resolve();
            }),
          );
          const done2 = new Promise<void>(resolve =>
            tab2.refresh().subscribe(res => {
              results2.push(res);
              resolve();
            }),
          );

          await new Promise<void>(resolve => setTimeout(resolve, 0));
          const first = http.expectOne(REFRESH_URL);
          expect(first.request.body).toEqual({ refresh_token: 'r1' });
          first.flush(pair('two'));

          await done1;
          await new Promise<void>(resolve => setTimeout(resolve, 10));

          const second = http.expectOne(REFRESH_URL);
          expect(second.request.body).toEqual({ refresh_token: 'refresh_two' });
          second.flush(pair('three'));

          await done2;

          expect(results1).toEqual([pair('two')]);
          expect(results2).toEqual([pair('three')]);
          expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_three');
          expect(wipeHook).not.toHaveBeenCalled();
          expect(await realDb.getLastSyncSeq('solves')).toBe(12);
        } finally {
          restoreBc();
          restoreLocks();
        }
      });

      it('does not wipe or clear storage when two tabs race without Web Locks and the slower tab gets 401', async () => {
        localStorage.setItem('erno_refresh_token', 'r1');
        localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
        sessionStorage.setItem('erno_access_token', 'access_old');
        await buildWithRealDb();
        await realDb.setLastSyncSeq('solves', 12);

        const tab1 = service;
        const tab2 = createSecondTab();
        const wipeHook = vi.fn().mockResolvedValue(undefined);
        tab1.registerLocalDataWipe(wipeHook);
        tab2.registerLocalDataWipe(wipeHook);

        const results2: LoginResponse[] = [];
        const errors2: unknown[] = [];
        const done1 = new Promise<void>(resolve => tab1.refresh().subscribe(() => resolve()));
        const done2 = new Promise<void>(resolve =>
          tab2.refresh().subscribe({
            next: res => {
              results2.push(res);
              resolve();
            },
            error: err => {
              errors2.push(err);
              resolve();
            },
          }),
        );

        const reqs = http.match(REFRESH_URL);
        expect(reqs.length).toBe(2);
        reqs[0].flush(pair('two'));
        await done1;
        // Slower tab's stale request comes back 401 after tab 1 already stored `refresh_two`.
        reqs[1].flush('replaced', { status: 401, statusText: 'Unauthorized' });
        await done2;

        expect(errors2).toEqual([]);
        expect(results2).toEqual([pair('two')]);
        expect(wipeHook).not.toHaveBeenCalled();
        expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_two');
        expect(tab1.currentUser()).toEqual({ id: 'user-1', email: 'user@example.com' });
        expect(tab2.currentUser()).toEqual({ id: 'user-1', email: 'user@example.com' });
        expect(await realDb.getLastSyncSeq('solves')).toBe(12);
      });

      it('retries once with the newer stored token when two tabs race without Web Locks or BroadcastChannel', async () => {
        const restoreBc = replaceBroadcastChannel(undefined);
        try {
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'access_old');
          await buildWithRealDb();
          await realDb.setLastSyncSeq('solves', 12);

          const tab1 = service;
          const tab2 = createSecondTab();
          const wipeHook = vi.fn().mockResolvedValue(undefined);
          tab1.registerLocalDataWipe(wipeHook);
          tab2.registerLocalDataWipe(wipeHook);

          const results2: LoginResponse[] = [];
          const done1 = new Promise<void>(resolve => tab1.refresh().subscribe(() => resolve()));
          const done2 = new Promise<void>(resolve =>
            tab2.refresh().subscribe(res => {
              results2.push(res);
              resolve();
            }),
          );

          const reqs = http.match(REFRESH_URL);
          expect(reqs.length).toBe(2);
          reqs[0].flush(pair('two'));
          await done1;
          // Stand in for tab 2's separate sessionStorage still holding `access_old`.
          sessionStorage.setItem('erno_access_token', 'access_old');

          reqs[1].flush('replaced', { status: 401, statusText: 'Unauthorized' });
          const retryReq = http.expectOne(REFRESH_URL);
          expect(retryReq.request.body).toEqual({ refresh_token: 'refresh_two' });
          retryReq.flush(pair('three'));
          await done2;

          expect(results2).toEqual([pair('three')]);
          expect(wipeHook).not.toHaveBeenCalled();
          expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_three');
          expect(await realDb.getLastSyncSeq('solves')).toBe(12);
        } finally {
          restoreBc();
        }
      });

      it('does not resurrect a session when an in-flight renewal answers 200 after another tab signed out', async () => {
        localStorage.setItem('erno_refresh_token', 'r1');
        localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
        sessionStorage.setItem('erno_access_token', 'access_old');
        await buildWithRealDb();

        const tab1 = service;
        const tab2 = createSecondTab();

        let refreshError: unknown = null;
        const refreshDone = new Promise<void>(resolve =>
          tab2.refresh().subscribe({
            error: err => {
              refreshError = err;
              resolve();
            },
          }),
        );
        const refreshReq = http.expectOne(REFRESH_URL);

        const logoutDone = new Promise<void>(resolve =>
          tab1.logout().subscribe({ complete: () => resolve() }),
        );
        http.expectOne('http://api/api/auth/logout').flush(null);
        await logoutDone;

        // Now the late 200 reply arrives for tab 2's pre-logout renewal.
        refreshReq.flush(pair('resurrected'));
        await refreshDone;

        expect(refreshError).toBeTruthy();
        expect(localStorage.getItem('erno_refresh_token')).toBeNull();
        expect(tab2.currentUser()).toBeNull();
        expect(tab2.authState()).toBe('anonymous');
      });

      it('propagates logout, deleteAccount, and fatal 401 sign-out to another tab without a second logout request or re-wiping', async () => {
        for (const mode of ['logout', 'deleteAccount', 'fatal401'] as const) {
          while (extraTabs.length > 0) {
            extraTabs.pop()?.ngOnDestroy();
          }
          realDb?.close();
          localStorage.clear();
          sessionStorage.clear();
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'live_access');
          await buildWithRealDb();

          const tab1 = service;
          const tab2 = createSecondTab();
          const tab1Wipe = vi.fn().mockResolvedValue(undefined);
          const tab2Wipe = vi.fn().mockResolvedValue(undefined);
          tab1.registerLocalDataWipe(tab1Wipe);
          tab2.registerLocalDataWipe(tab2Wipe);

          expect(tab2.currentUser()).toEqual({ id: 'user-1', email: 'u1@example.com' });
          expect(tab2.authState()).toBe('authenticated');

          if (mode === 'logout') {
            const done = new Promise<void>(resolve =>
              tab1.logout().subscribe({ complete: () => resolve() }),
            );
            http.expectOne('http://api/api/auth/logout').flush(null);
            await done;
          } else if (mode === 'deleteAccount') {
            const done = new Promise<void>(resolve =>
              tab1.deleteAccount('secret').subscribe({ complete: () => resolve() }),
            );
            http.expectOne('http://api/api/account').flush(null);
            await done;
          } else {
            const done = new Promise<void>(resolve =>
              tab1.refresh().subscribe({ error: () => resolve() }),
            );
            http.expectOne(REFRESH_URL).flush('revoked', { status: 401, statusText: 'Unauthorized' });
            await done;
          }

          await new Promise<void>(resolve => setTimeout(resolve, 10));

          expect(tab2.currentUser()).toBeNull();
          expect(tab2.authState()).toBe('anonymous');
          expect(tab2.accessToken).toBeNull();
          expect(tab1Wipe).toHaveBeenCalledTimes(1);
          expect(tab2Wipe).not.toHaveBeenCalled();
          http.expectNone('http://api/api/auth/logout');
        }
      });

      it('handles cross-tab sign-out via StorageEvent without wiping guest or next-account data saved since', async () => {
        const restoreBc = replaceBroadcastChannel(undefined);
        try {
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'live_access');
          await buildWithRealDb();

          const tab1 = service;
          const tab2 = createSecondTab();
          const tab2Wipe = vi.fn().mockResolvedValue(undefined);
          tab2.registerLocalDataWipe(tab2Wipe);

          // Tab 1 signs out and wipes.
          const done = new Promise<void>(resolve =>
            tab1.logout().subscribe({ complete: () => resolve() }),
          );
          http.expectOne('http://api/api/auth/logout').flush(null);
          await done;

          // Before tab 2 processes the storage event, a guest or next account saves new local state.
          await realDb.setLastSyncSeq('solves', 77);
          localStorage.setItem('erno_refresh_token', 'r_next_account');
          localStorage.setItem(
            'erno_user',
            JSON.stringify({ id: 'user-2', email: 'u2@example.com' }),
          );

          // Now tab 2 receives the delayed storage event from tab 1's sign-out.
          window.dispatchEvent(
            new StorageEvent('storage', {
              key: 'erno_refresh_token',
              oldValue: 'r1',
              newValue: null,
              storageArea: localStorage,
            }),
          );

          expect(tab2.currentUser()).toBeNull();
          expect(tab2.authState()).toBe('anonymous');
          expect(tab2Wipe).not.toHaveBeenCalled();
          http.expectNone('http://api/api/auth/logout');
          // Both the new IndexedDB state and the next account's tokens in localStorage stay intact.
          expect(await realDb.getLastSyncSeq('solves')).toBe(77);
          expect(localStorage.getItem('erno_refresh_token')).toBe('r_next_account');
        } finally {
          restoreBc();
        }
      });

      it('signs out another tab when StorageEvent reports a switch to a different account', async () => {
        const restoreBc = replaceBroadcastChannel(undefined);
        try {
          localStorage.setItem('erno_refresh_token', 'r1');
          localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
          sessionStorage.setItem('erno_access_token', 'live_access');
          await buildWithRealDb();

          const tab2 = createSecondTab();
          const tab2Wipe = vi.fn().mockResolvedValue(undefined);
          tab2.registerLocalDataWipe(tab2Wipe);

          localStorage.setItem('erno_refresh_token', 'r2');
          localStorage.setItem(
            'erno_user',
            JSON.stringify({ id: 'user-2', email: 'u2@example.com' }),
          );
          window.dispatchEvent(
            new StorageEvent('storage', {
              key: 'erno_user',
              oldValue: JSON.stringify({ id: 'user-1', email: 'u1@example.com' }),
              newValue: JSON.stringify({ id: 'user-2', email: 'u2@example.com' }),
              storageArea: localStorage,
            }),
          );

          expect(tab2.currentUser()).toBeNull();
          expect(tab2.authState()).toBe('anonymous');
          expect(tab2Wipe).not.toHaveBeenCalled();
          expect(localStorage.getItem('erno_refresh_token')).toBe('r2');
        } finally {
          restoreBc();
        }
      });

      it('does not let a stale in-flight refresh destroy or overwrite a newly logged-in session in the same tab', async () => {
        localStorage.setItem('erno_refresh_token', 'r1');
        localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
        sessionStorage.setItem('erno_access_token', 'access_u1');
        await buildWithRealDb();

        const tab1 = service;
        const tab2 = createSecondTab();

        // Tab 2 starts refreshing user-1.
        let staleErr: unknown = null;
        const staleDone = new Promise<void>(resolve =>
          tab2.refresh().subscribe({
            error: err => {
              staleErr = err;
              resolve();
            },
          }),
        );
        const staleReq = http.expectOne(REFRESH_URL);

        // Tab 1 logs out user-1, signing out tab 2 as well.
        const logoutDone = new Promise<void>(resolve =>
          tab1.logout().subscribe({ complete: () => resolve() }),
        );
        http.expectOne('http://api/api/auth/logout').flush(null);
        await logoutDone;
        await new Promise<void>(resolve => setTimeout(resolve, 5));
        expect(tab2.currentUser()).toBeNull();

        // User-2 signs in on tab 2 while user-1's old refresh is still in flight.
        const loginDone = new Promise<void>(resolve =>
          tab2.login('u2@example.com', 'pass').subscribe(() => resolve()),
        );
        http.expectOne('http://api/api/auth/login').flush({
          access_token: 'access_u2',
          refresh_token: 'refresh_u2',
          user: { id: 'user-2', email: 'u2@example.com' },
        });
        await loginDone;
        expect(tab2.currentUser()).toEqual({ id: 'user-2', email: 'u2@example.com' });

        // User-1's stale refresh now fails with 401: must NOT clear user-2's session!
        staleReq.flush('revoked', { status: 401, statusText: 'Unauthorized' });
        await staleDone;

        expect(staleErr).toBeTruthy();
        expect(tab2.currentUser()).toEqual({ id: 'user-2', email: 'u2@example.com' });
        expect(tab2.authState()).toBe('authenticated');
        expect(tab2.accessToken).toBe('access_u2');
        expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_u2');

        // A new refresh in tab 2 starts a fresh request for user-2 instead of reusing the dying one.
        const freshDone = new Promise<void>(resolve =>
          tab2.refresh().subscribe(() => resolve()),
        );
        const freshReq = http.expectOne(REFRESH_URL);
        expect(freshReq.request.body).toEqual({ refresh_token: 'refresh_u2' });
        freshReq.flush({
          access_token: 'access_u2_fresh',
          refresh_token: 'refresh_u2_fresh',
          user: { id: 'user-2', email: 'u2@example.com' },
        });
        await freshDone;
        expect(tab2.accessToken).toBe('access_u2_fresh');
      });

      it('does not resurrect a session or wipe a new account if sign-out happens during applySession awaits', async () => {
        localStorage.setItem('erno_refresh_token', 'r1');
        localStorage.setItem('erno_user', JSON.stringify({ id: 'user-1', email: 'u1@example.com' }));
        sessionStorage.setItem('erno_access_token', 'access_u1');
        await buildWithRealDb();
        await realDb.setLastSyncSeq('solves', 42);

        const tab1 = service;
        const tab2 = createSecondTab();
        const wipeHook = vi.fn().mockResolvedValue(undefined);
        tab2.registerLocalDataWipe(wipeHook);

        // Pause `getOwnerUserId` so we can simulate a sign-out landing between
        // the 200 response and `storeSession`.
        let resumeOwnerCheck!: (owner: string | null) => void;
        const origGetOwner = realDb.getOwnerUserId.bind(realDb);
        vi.spyOn(realDb, 'getOwnerUserId').mockImplementationOnce(
          () => new Promise<string | null>(resolve => (resumeOwnerCheck = resolve)),
        );

        let refreshError: unknown = null;
        const refreshDone = new Promise<void>(resolve =>
          tab2.refresh().subscribe({
            error: err => {
              refreshError = err;
              resolve();
            },
          }),
        );
        http.expectOne(REFRESH_URL).flush(pair('late'));

        // While tab 2 is awaiting IndexedDB inside applySession, tab 1 signs out
        // and user-2 signs in on localStorage.
        const logoutDone = new Promise<void>(resolve =>
          tab1.logout().subscribe({ complete: () => resolve() }),
        );
        http.expectOne('http://api/api/auth/logout').flush(null);
        await logoutDone;
        await realDb.setOwnerUserId('user-2');
        await realDb.setLastSyncSeq('solves', 99);
        localStorage.setItem('erno_refresh_token', 'refresh_u2');
        localStorage.setItem(
          'erno_user',
          JSON.stringify({ id: 'user-2', email: 'u2@example.com' }),
        );

        resumeOwnerCheck('user-2');
        await refreshDone;

        expect(refreshError).toBeTruthy();
        expect(wipeHook).not.toHaveBeenCalled();
        expect(localStorage.getItem('erno_refresh_token')).toBe('refresh_u2');
        expect(await realDb.getOwnerUserId()).toBe('user-2');
        expect(await realDb.getLastSyncSeq('solves')).toBe(99);
        expect(tab2.currentUser()).toBeNull();
        void origGetOwner;
      });
    });
  });
});
