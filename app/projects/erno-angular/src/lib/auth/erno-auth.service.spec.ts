import 'fake-indexeddb/auto';
import { IDBKeyRange, indexedDB } from 'fake-indexeddb';
import Dexie from 'dexie';
import { TestBed } from '@angular/core/testing';
import { HttpErrorResponse, provideHttpClient } from '@angular/common/http';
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
  });
});
