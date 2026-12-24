import { Inject, Injectable, OnDestroy } from '@angular/core';
import { toSignal } from '@angular/core/rxjs-interop';
import { HttpClient, HttpErrorResponse } from '@angular/common/http';
import { BehaviorSubject, Observable, Subscription, from, of, throwError, timer } from 'rxjs';
import { catchError, finalize, map, shareReplay, switchMap } from 'rxjs/operators';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';
import { ErnoDatabaseService } from '../sync/erno-database.service';

export interface AuthUser {
  id: string;
  email: string;
}

export interface LoginResponse {
  access_token: string;
  refresh_token: string;
  user: AuthUser;
}

export type OauthProviderName = 'google' | 'discord' | 'apple';

/**
 * The session as the router should see it.
 *
 * `restoring` is the cold-load window where tokens exist but the server has
 * not answered yet — a guard that treated it as `anonymous` would bounce a
 * signed-in user to the login page on every reload.
 */
export type ErnoAuthState = 'restoring' | 'authenticated' | 'anonymous';

export interface OauthProvidersResponse {
  providers: OauthProviderName[];
}

const ACCESS_KEY = 'erno_access_token';
const REFRESH_KEY = 'erno_refresh_token';
/** Persists `{ id, email }` so a page reload does not look signed-out. */
const USER_KEY = 'erno_user';
const AUTH_CHANNEL_NAME = 'erno-auth';
const REFRESH_LOCK_NAME = 'erno-auth-refresh';

type AuthChannelMessage =
  | { type: 'refreshed'; session: LoginResponse }
  | { type: 'signed-out' };

/** Read the access token without constructing `ErnoAuthService`. */
export function ernoAccessToken(): string | null {
  return sessionStorage.getItem(ACCESS_KEY);
}

/** Access tokens last 15 minutes; refresh this far before `exp`. */
const EXPIRY_SKEW_SECONDS = 30;

/**
 * True when `token` is a JWT whose `exp` is at/past now (with skew).
 *
 * Missing tokens and opaque non-JWTs are not expired — anonymous sockets and
 * tests that stub `accessToken: 'tok'` must not trigger a refresh.
 */
export function jwtAccessTokenExpired(
  token: string | null,
  nowMs = Date.now(),
  skewSeconds = EXPIRY_SKEW_SECONDS,
): boolean {
  if (!token) return false;
  const part = token.split('.')[1];
  if (!part) return false;
  const padded = part.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (part.length % 4)) % 4);
  try {
    const payload = JSON.parse(atob(padded)) as { exp?: unknown };
    return typeof payload.exp === 'number' && payload.exp * 1000 <= nowMs + skewSeconds * 1000;
  } catch {
    return false;
  }
}

/**
 * A failed `/api/auth/refresh` only means the session is dead when the server
 * rejected the token (`401`). Network errors, `404` from the boot liveness
 * server, `5xx`, `429` — those are the API being down, not a revoked session.
 */
export function isFatalRefreshError(err: unknown): boolean {
  return err instanceof HttpErrorResponse && err.status === 401;
}

function readStoredUser(): AuthUser | null {
  const raw = localStorage.getItem(USER_KEY);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as AuthUser;
    return parsed?.id && parsed?.email ? parsed : null;
  } catch {
    return null;
  }
}

@Injectable()
export class ErnoAuthService implements OnDestroy {
  private readonly localDataWipeHooks = new Set<() => Promise<void>>();
  private inFlightWipe: Promise<void> | null = null;
  private channel: BroadcastChannel | null = null;
  /** Bumped whenever this tab signs out or switches accounts, to discard stale in-flight renewals. */
  private sessionGeneration = 0;
  /** Most recent renewed session received from another tab over BroadcastChannel. */
  private lastCrossTabSession: LoginResponse | null = null;
  private readonly onStorage = (event: StorageEvent): void => this.handleStorageEvent(event);

  constructor(
    @Inject(ERNO_CONFIG) private config: ErnoConfig,
    private http: HttpClient,
    private db: ErnoDatabaseService,
  ) {
    this.setupCrossTabSync();
    this.restoreSession();
  }

  private _currentUser = new BehaviorSubject<AuthUser | null>(null);
  readonly currentUser$ = this._currentUser.asObservable();
  /**
   * Signal view of `currentUser$`, so templates and `computed()` track the
   * session without a subscription of their own. The subject stays the single
   * source of truth — `toSignal` mirrors it synchronously, so a template and
   * an RxJS subscriber never disagree about who is signed in.
   */
  readonly currentUser = toSignal(this.currentUser$, { requireSync: true });

  private _authState = new BehaviorSubject<ErnoAuthState>('anonymous');
  readonly authState$ = this._authState.asObservable();
  /** Signal view of `authState$` — what routing should be derived from. */
  readonly authState = toSignal(this.authState$, { requireSync: true });

  get accessToken(): string | null { return ernoAccessToken(); }
  get refreshToken(): string | null { return localStorage.getItem(REFRESH_KEY); }

  /** The refresh currently in flight, if any. See `refresh()`. */
  private inFlightRefresh: Observable<LoginResponse> | null = null;

  ngOnDestroy(): void {
    this.channel?.close();
    this.channel = null;
    if (typeof window !== 'undefined' && typeof window.removeEventListener === 'function') {
      window.removeEventListener('storage', this.onStorage);
    }
  }

  /**
   * Register a cleanup function that wipes the application's own local stores on sign-out.
   *
   * Every registered function is awaited alongside Erno's own database wipe on
   * `logout()`, `deleteAccount()`, fatal token refresh errors, and before
   * completing sign-in when leftover data belongs to another account.
   *
   * Returns a callback that unregisters the function.
   */
  registerLocalDataWipe(fn: () => Promise<void>): () => void {
    this.localDataWipeHooks.add(fn);
    return () => {
      this.localDataWipeHooks.delete(fn);
    };
  }

  login(email: string, password: string): Observable<LoginResponse> {
    return this.http.post<LoginResponse>(`${this.config.baseUrl}/api/auth/login`, { email, password }).pipe(
      switchMap(res => this.applySession$(res)),
    );
  }

  register(email: string, password: string): Observable<void> {
    return this.http.post<void>(`${this.config.baseUrl}/api/auth/register`, { email, password });
  }

  logout(): Observable<void> {
    return this.http.post<void>(`${this.config.baseUrl}/api/auth/logout`, { refresh_token: this.refreshToken }).pipe(
      // Clear tokens synchronously so nothing reaches for a refresh again, then
      // await wiping Erno and app stores before completing/erroring so a
      // subsequent login on the same browser cannot race with an in-flight wipe.
      catchError(err => {
        this.clearSession();
        return from(this.wipeLocalData()).pipe(switchMap(() => throwError(() => err)));
      }),
      switchMap(() => {
        this.clearSession();
        return from(this.wipeLocalData());
      }),
    );
  }

  /** Permanently delete the current account and all its data.
   * Password accounts: pass the current password (`X-Confirm-Password`).
   * OAuth-only accounts: omit the password. */
  deleteAccount(password?: string): Observable<void> {
    const headers: Record<string, string> = {};
    if (password) {
      headers['X-Confirm-Password'] = password;
    }
    return this.http.delete<void>(`${this.config.baseUrl}/api/account`, { headers }).pipe(
      switchMap(() => {
        this.clearSession();
        return from(this.wipeLocalData());
      }),
    );
  }

  /**
   * Wipe Erno's local data and every registered application store.
   *
   * Runs all wipe tasks via `Promise.allSettled` so one failing hook never
   * prevents other stores from clearing, and only clears `ownerUserId` once
   * every wipe succeeds so an interrupted wipe is retried if another account
   * signs in next.
   */
  private wipeLocalData(): Promise<void> {
    const run = async (): Promise<void> => {
      const hooks = [...this.localDataWipeHooks];
      const clearErno = this.db.clearData ? () => this.db.clearData() : () => this.db.clear();
      const tasks: Promise<unknown>[] = [
        runSafely(clearErno),
        ...hooks.map(fn => runSafely(fn)),
      ];
      const results = await Promise.allSettled(tasks);
      const allSucceeded = results.every(result => result.status === 'fulfilled');
      if (allSucceeded && this.db.clearOwnerUserId) {
        try {
          await this.db.clearOwnerUserId();
        } catch {
          // Leave owner intact so a subsequent different-account sign-in retries.
        }
      }
    };

    const prev = this.inFlightWipe;
    const next = (prev ? prev.then(run, run) : run()).finally(() => {
      if (this.inFlightWipe === next) {
        this.inFlightWipe = null;
      }
    });
    this.inFlightWipe = next;
    return next;
  }

  /**
   * Exchange the refresh token for a fresh pair, coordinating within and across tabs.
   *
   * Within one tab, concurrent callers share `inFlightRefresh`. Across tabs,
   * `navigator.locks` serializes renewals when available and `BroadcastChannel`
   * shares the renewed pair so a waiting tab adopts the stored result without
   * sending its own old token. If two tabs still race (e.g. without Web Locks),
   * a `401` on a token another tab already replaced never clears storage or wipes
   * local data.
   *
   * On a definitive rejection (`isFatalRefreshError`) for the current token,
   * clears the session (notifying other tabs) and awaits wiping Erno and app
   * stores before re-throwing. Non-fatal errors (network failure, 404, 429, 5xx)
   * leave session and data intact.
   */
  refresh(): Observable<LoginResponse> {
    if (!this.inFlightRefresh) {
      const tokenAtStart = this.refreshToken;
      const accessAtStart = this.accessToken;
      const userIdAtStart = this._currentUser.value?.id ?? null;
      const generationAtStart = this.sessionGeneration;

      const obs = this.runWithRefreshLock(() =>
        this.executeRefresh(tokenAtStart, accessAtStart, userIdAtStart, generationAtStart, true),
      ).pipe(
        finalize(() => {
          if (this.inFlightRefresh === obs) {
            this.inFlightRefresh = null;
          }
        }),
        shareReplay({ bufferSize: 1, refCount: false }),
      );
      this.inFlightRefresh = obs;
    }
    return this.inFlightRefresh;
  }

  verifyEmail(token: string): Observable<LoginResponse> {
    return this.http.post<LoginResponse>(`${this.config.baseUrl}/api/auth/email/verify`, { token }).pipe(
      switchMap(res => this.applySession$(res)),
    );
  }

  resendVerification(email: string): Observable<void> {
    return this.http.post<void>(`${this.config.baseUrl}/api/auth/email/resend-verification`, { email });
  }

  requestPasswordReset(email: string): Observable<void> {
    return this.http.post<void>(`${this.config.baseUrl}/api/auth/password-reset/request`, { email });
  }

  confirmPasswordReset(token: string, newPassword: string): Observable<LoginResponse> {
    return this.http
      .post<LoginResponse>(`${this.config.baseUrl}/api/auth/password-reset/confirm`, {
        token,
        new_password: newPassword,
      })
      .pipe(switchMap(res => this.applySession$(res)));
  }

  /** Configured OAuth providers (for showing social buttons). */
  listOauthProviders(): Observable<OauthProvidersResponse> {
    return this.http.get<OauthProvidersResponse>(`${this.config.baseUrl}/api/auth/oauth/providers`);
  }

  /** Absolute URL that starts the OAuth redirect for `provider`. */
  oauthStartUrl(provider: OauthProviderName): string {
    return `${this.config.baseUrl}/api/auth/oauth/${provider}/start`;
  }

  /** Navigate the browser to the OAuth provider start endpoint. */
  beginOauth(provider: OauthProviderName): void {
    window.location.assign(this.oauthStartUrl(provider));
  }

  /** Exchange the one-time code from `/oauth/callback?code=` for a session. */
  exchangeOauthCode(code: string): Observable<LoginResponse> {
    return this.http.post<LoginResponse>(`${this.config.baseUrl}/api/auth/oauth/exchange`, { code }).pipe(
      switchMap(res => this.applySession$(res)),
    );
  }

  private runWithRefreshLock<T>(work: () => Observable<T>): Observable<T> {
    const locks = typeof navigator !== 'undefined' ? navigator.locks : undefined;
    if (!locks) {
      return work();
    }
    return new Observable<T>(subscriber => {
      let innerSub: Subscription | null = null;
      let releaseLock: (() => void) | null = null;
      let unsubscribed = false;
      const done = () => {
        releaseLock?.();
        releaseLock = null;
      };
      void locks
        .request(REFRESH_LOCK_NAME, () => {
          if (unsubscribed) return Promise.resolve();
          return new Promise<void>(resolve => {
            releaseLock = resolve;
            innerSub = work().subscribe({
              next: value => subscriber.next(value),
              error: err => {
                subscriber.error(err);
                done();
              },
              complete: () => {
                subscriber.complete();
                done();
              },
            });
          });
        })
        .catch(err => {
          if (!unsubscribed) subscriber.error(err);
        });
      return () => {
        unsubscribed = true;
        innerSub?.unsubscribe();
        done();
      };
    });
  }

  private isRefreshStillValid(
    expectedGeneration: number,
    sentToken: string | null,
    expectedUserId: string | null,
    responseUserId?: string,
  ): boolean {
    if (this.sessionGeneration !== expectedGeneration) return false;
    if (sentToken && localStorage.getItem(REFRESH_KEY) === null) return false;
    const storedUser = readStoredUser();
    if (expectedUserId && storedUser && storedUser.id !== expectedUserId) return false;
    if (expectedUserId && responseUserId && responseUserId !== expectedUserId) return false;
    return true;
  }

  private executeRefresh(
    tokenAtStart: string | null,
    accessAtStart: string | null,
    userIdAtStart: string | null,
    generationAtStart: number,
    allowStaleRetry: boolean,
  ): Observable<LoginResponse> {
    const refreshUrl = `${this.config.baseUrl}/api/auth/refresh`;
    const currentRefresh = this.refreshToken;
    const storedUser = readStoredUser();

    // This tab already transitioned sessions (signed out or logged in as someone
    // else) while waiting for the lock: abort without touching the active session.
    if (this.sessionGeneration !== generationAtStart) {
      return throwError(
        () => new HttpErrorResponse({ status: 401, statusText: 'Unauthorized', url: refreshUrl }),
      );
    }

    // Another tab signed out or switched accounts in localStorage before notifying us.
    if (
      (tokenAtStart && !currentRefresh) ||
      (userIdAtStart && storedUser && storedUser.id !== userIdAtStart)
    ) {
      this.clearLocalTabState();
      return throwError(
        () => new HttpErrorResponse({ status: 401, statusText: 'Unauthorized', url: refreshUrl }),
      );
    }

    // Another tab already rotated the refresh token for this account.
    if (tokenAtStart && currentRefresh && currentRefresh !== tokenAtStart) {
      const adopted = this.tryAdoptCrossTabSession(currentRefresh, userIdAtStart, accessAtStart);
      if (adopted) {
        return of(adopted);
      }
      // `BroadcastChannel` delivers on a macrotask, so a tab waking from Web Locks
      // can run before the other tab's `refreshed` message lands. Yield one turn
      // before falling back to sending the newer stored refresh token.
      if (this.channel) {
        return timer(0).pipe(
          switchMap(() => {
            if (this.sessionGeneration !== generationAtStart) {
              return throwError(
                () =>
                  new HttpErrorResponse({
                    status: 401,
                    statusText: 'Unauthorized',
                    url: refreshUrl,
                  }),
              );
            }
            const refreshedAgain = this.refreshToken;
            if (!refreshedAgain) {
              this.clearLocalTabState();
              return throwError(
                () =>
                  new HttpErrorResponse({
                    status: 401,
                    statusText: 'Unauthorized',
                    url: refreshUrl,
                  }),
              );
            }
            const delayedAdopted = this.tryAdoptCrossTabSession(
              refreshedAgain,
              userIdAtStart,
              accessAtStart,
            );
            if (delayedAdopted) {
              return of(delayedAdopted);
            }
            return this.postRefresh(
              refreshUrl,
              refreshedAgain,
              accessAtStart,
              userIdAtStart,
              allowStaleRetry,
            );
          }),
        );
      }
      // Fall through and send `currentRefresh` (the newer stored token, not `tokenAtStart`).
    }

    return this.postRefresh(
      refreshUrl,
      currentRefresh,
      accessAtStart,
      userIdAtStart,
      allowStaleRetry,
    );
  }

  private postRefresh(
    refreshUrl: string,
    sentToken: string | null,
    accessAtStart: string | null,
    userIdAtStart: string | null,
    allowStaleRetry: boolean,
  ): Observable<LoginResponse> {
    const storedUser = readStoredUser();
    const sentGeneration = this.sessionGeneration;
    const sentUserId = userIdAtStart ?? storedUser?.id ?? null;

    return this.http
      .post<LoginResponse>(refreshUrl, {
        refresh_token: sentToken,
      })
      .pipe(
        switchMap(res => {
          // Never resurrect a signed-out session or overwrite a newly signed-in account.
          if (!this.isRefreshStillValid(sentGeneration, sentToken, sentUserId, res.user?.id)) {
            return throwError(
              () =>
                new HttpErrorResponse({
                  status: 401,
                  statusText: 'Unauthorized',
                  url: refreshUrl,
                }),
            );
          }
          return this.applySession$(res, true, () =>
            this.isRefreshStillValid(sentGeneration, sentToken, sentUserId, res.user?.id),
          );
        }),
        catchError(err => {
          if (!isFatalRefreshError(err)) {
            return throwError(() => err);
          }

          // This tab already transitioned sessions while our POST was in flight:
          // do NOT touch the new session or localStorage.
          if (this.sessionGeneration !== sentGeneration) {
            return throwError(() => err);
          }

          const latestRefresh = this.refreshToken;
          const latestUser = readStoredUser();
          const sameAccount =
            !sentUserId || !latestUser || latestUser.id === sentUserId;

          // Another tab already rotated this account's token while our POST was in flight.
          if (sentToken && latestRefresh && latestRefresh !== sentToken && sameAccount) {
            const adopted = this.tryAdoptCrossTabSession(
              latestRefresh,
              sentUserId,
              accessAtStart,
            );
            if (adopted) {
              return of(adopted);
            }
            if (allowStaleRetry) {
              return this.executeRefresh(
                latestRefresh,
                accessAtStart,
                sentUserId,
                this.sessionGeneration,
                false,
              );
            }
            return throwError(() => err);
          }

          // Another tab already signed out (or switched accounts) while our POST was in flight.
          // Drop this tab's in-memory session without touching localStorage or re-wiping.
          if ((sentToken && !latestRefresh) || !sameAccount) {
            this.clearLocalTabState();
            return throwError(() => err);
          }

          // Genuinely revoked session: clear shared storage, notify other tabs, and wipe.
          this.clearSession();
          return from(this.wipeLocalData()).pipe(switchMap(() => throwError(() => err)));
        }),
      );
  }

  private tryAdoptCrossTabSession(
    expectedRefresh: string,
    userIdAtStart: string | null,
    accessAtStart: string | null,
  ): LoginResponse | null {
    const storedUser = readStoredUser();
    if (userIdAtStart && storedUser && storedUser.id !== userIdAtStart) {
      return null;
    }

    if (
      this.lastCrossTabSession &&
      this.lastCrossTabSession.refresh_token === expectedRefresh &&
      (!userIdAtStart || this.lastCrossTabSession.user.id === userIdAtStart)
    ) {
      const session = this.lastCrossTabSession;
      sessionStorage.setItem(ACCESS_KEY, session.access_token);
      this._currentUser.next(session.user);
      this._authState.next('authenticated');
      return session;
    }

    const currentAccess = this.accessToken;
    if (
      currentAccess &&
      currentAccess !== accessAtStart &&
      !jwtAccessTokenExpired(currentAccess) &&
      storedUser &&
      (!userIdAtStart || storedUser.id === userIdAtStart)
    ) {
      const session: LoginResponse = {
        access_token: currentAccess,
        refresh_token: expectedRefresh,
        user: storedUser,
      };
      this._currentUser.next(storedUser);
      this._authState.next('authenticated');
      return session;
    }

    return null;
  }

  private setupCrossTabSync(): void {
    if (typeof BroadcastChannel !== 'undefined') {
      try {
        this.channel = new BroadcastChannel(AUTH_CHANNEL_NAME);
        this.channel.onmessage = (event: MessageEvent<AuthChannelMessage>) =>
          this.handleChannelMessage(event.data);
      } catch {
        this.channel = null;
      }
    }
    if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
      window.addEventListener('storage', this.onStorage);
    }
  }

  private postChannelMessage(message: AuthChannelMessage): void {
    try {
      this.channel?.postMessage(message);
    } catch {
      // Ignore closed or unavailable channel errors.
    }
  }

  private handleChannelMessage(message: AuthChannelMessage | null | undefined): void {
    if (!message || typeof message !== 'object') return;
    if (message.type === 'signed-out') {
      this.clearLocalTabState();
      return;
    }
    if (
      message.type === 'refreshed' &&
      message.session?.refresh_token &&
      message.session?.access_token &&
      message.session?.user?.id
    ) {
      // Ignore stale broadcasts if storage has already moved on or cleared.
      if (localStorage.getItem(REFRESH_KEY) !== message.session.refresh_token) {
        return;
      }
      const currentId = this._currentUser.value?.id ?? null;
      if (currentId && currentId !== message.session.user.id) {
        this.clearLocalTabState();
        return;
      }
      if (currentId === message.session.user.id || this._authState.value === 'restoring') {
        this.lastCrossTabSession = message.session;
        sessionStorage.setItem(ACCESS_KEY, message.session.access_token);
        this._currentUser.next(message.session.user);
        this._authState.next('authenticated');
      }
    }
  }

  private handleStorageEvent(event: StorageEvent): void {
    if (event.storageArea && event.storageArea !== localStorage) return;

    if ((event.key === REFRESH_KEY || event.key === null) && event.newValue === null) {
      this.clearLocalTabState();
      return;
    }

    if (event.key === USER_KEY) {
      if (event.newValue === null) {
        if (!this.refreshToken) {
          this.clearLocalTabState();
        }
        return;
      }
      try {
        const nextUser = JSON.parse(event.newValue) as AuthUser;
        if (this._currentUser.value && nextUser?.id !== this._currentUser.value.id) {
          this.clearLocalTabState();
        }
      } catch {
        // Ignore malformed user storage entries.
      }
      return;
    }

    if (event.key === REFRESH_KEY && event.newValue !== null) {
      const storedUser = readStoredUser();
      if (this._currentUser.value && storedUser && storedUser.id !== this._currentUser.value.id) {
        this.clearLocalTabState();
      }
    }
  }

  private applySession$(
    res: LoginResponse,
    broadcastRefresh = false,
    guard?: () => boolean,
  ): Observable<LoginResponse> {
    if (!this.inFlightWipe && !this.db.getOwnerUserId) {
      if (guard && !guard()) {
        return throwError(
          () =>
            new HttpErrorResponse({
              status: 401,
              statusText: 'Unauthorized',
              url: `${this.config.baseUrl}/api/auth/refresh`,
            }),
        );
      }
      this.storeSession(res, broadcastRefresh);
      return of(res);
    }
    return from(this.applySession(res, broadcastRefresh, guard)).pipe(map(() => res));
  }

  private async applySession(
    res: LoginResponse,
    broadcastRefresh: boolean,
    guard?: () => boolean,
  ): Promise<void> {
    while (this.inFlightWipe) {
      await this.inFlightWipe;
    }
    if (guard && !guard()) {
      throw new HttpErrorResponse({
        status: 401,
        statusText: 'Unauthorized',
        url: `${this.config.baseUrl}/api/auth/refresh`,
      });
    }

    let previousOwner: string | null = null;
    if (this.db.getOwnerUserId) {
      try {
        previousOwner = await this.db.getOwnerUserId();
      } catch {
        previousOwner = null;
      }
    }

    if (guard && !guard()) {
      throw new HttpErrorResponse({
        status: 401,
        statusText: 'Unauthorized',
        url: `${this.config.baseUrl}/api/auth/refresh`,
      });
    }

    // Only wipe when existing data belongs to a different account. Leaving
    // `previousOwner === null` untouched preserves guest data on first sign-in.
    if (previousOwner && previousOwner !== res.user.id) {
      await this.wipeLocalData();
    }

    if (guard && !guard()) {
      throw new HttpErrorResponse({
        status: 401,
        statusText: 'Unauthorized',
        url: `${this.config.baseUrl}/api/auth/refresh`,
      });
    }

    if (this.db.setOwnerUserId) {
      try {
        await this.db.setOwnerUserId(res.user.id);
      } catch {
        // Do not block sign-in if IndexedDB is unavailable.
      }
    }

    if (guard && !guard()) {
      throw new HttpErrorResponse({
        status: 401,
        statusText: 'Unauthorized',
        url: `${this.config.baseUrl}/api/auth/refresh`,
      });
    }

    this.storeSession(res, broadcastRefresh);
  }

  private async ensureOwnerRecorded(userId: string): Promise<void> {
    if (!this.db.getOwnerUserId || !this.db.setOwnerUserId) return;
    if (this._currentUser.value?.id !== userId || this.inFlightWipe) return;
    try {
      const existing = await this.db.getOwnerUserId();
      if (existing || this._currentUser.value?.id !== userId || this.inFlightWipe) {
        return;
      }
      await this.db.setOwnerUserId(userId);
    } catch {
      // Ignore storage errors during passive session rehydration.
    }
  }

  private storeSession(res: LoginResponse, broadcastRefresh = false): void {
    const userChanged = this._currentUser.value?.id !== res.user.id;
    if (!broadcastRefresh || userChanged) {
      // Fresh sign-in or account switch: invalidate any stale in-flight renewal.
      this.sessionGeneration++;
      this.inFlightRefresh = null;
    }
    sessionStorage.setItem(ACCESS_KEY, res.access_token);
    localStorage.setItem(REFRESH_KEY, res.refresh_token);
    localStorage.setItem(USER_KEY, JSON.stringify(res.user));
    this._currentUser.next(res.user);
    this._authState.next('authenticated');
    if (broadcastRefresh) {
      this.lastCrossTabSession = res;
      this.postChannelMessage({ type: 'refreshed', session: res });
    }
  }

  /**
   * Drop this tab's in-memory session and access token after another tab signed
   * out or switched accounts. Never touches `localStorage` or wipes IndexedDB,
   * so data saved by a guest or the next account since is preserved.
   */
  private clearLocalTabState(): void {
    this.lastCrossTabSession = null;
    this.inFlightRefresh = null;
    sessionStorage.removeItem(ACCESS_KEY);
    this.sessionGeneration++;
    if (this._currentUser.value !== null) {
      this._currentUser.next(null);
    }
    if (this._authState.value !== 'anonymous') {
      this._authState.next('anonymous');
    }
  }

  private clearSession(): void {
    this.lastCrossTabSession = null;
    this.inFlightRefresh = null;
    sessionStorage.removeItem(ACCESS_KEY);
    localStorage.removeItem(REFRESH_KEY);
    localStorage.removeItem(USER_KEY);
    this.sessionGeneration++;
    this._currentUser.next(null);
    this._authState.next('anonymous');
    this.postChannelMessage({ type: 'signed-out' });
  }

  /**
   * After a full page load, tokens may still be in storage but `currentUser`
   * starts null. Rehydrate the user from localStorage; if we still lack a
   * user or access token, exchange the refresh token for a full session.
   */
  private restoreSession(): void {
    if (!this.refreshToken) {
      // Leave guest state clean (no partial token crumbs).
      sessionStorage.removeItem(ACCESS_KEY);
      localStorage.removeItem(USER_KEY);
      return;
    }

    const raw = localStorage.getItem(USER_KEY);
    if (raw) {
      try {
        const user = JSON.parse(raw) as AuthUser;
        if (user?.id && user?.email) {
          this._currentUser.next(user);
          this._authState.next('authenticated');
          void this.ensureOwnerRecorded(user.id);
        }
      } catch {
        localStorage.removeItem(USER_KEY);
      }
    }

    // Missing access token (new tab), expired JWT, or user profile (upgrade /
    // cleared key): refresh re-issues both and repopulates storage.
    if (!this.accessToken || !this.currentUser() || jwtAccessTokenExpired(this.accessToken)) {
      // With no rehydrated user there is nothing to show yet, and a guard that
      // ran now would send a signed-in user to /login. Hold it at `restoring`
      // until the server answers.
      if (this._authState.value === 'anonymous') {
        this._authState.next('restoring');
      }
      this.refresh().subscribe({
        error: err => {
          // Fatal refresh errors already cleared the session and wiped local
          // data inside `refresh()`. Non-fatal errors (network failure, 404
          // from the boot server, 5xx) leave the stored refresh token intact.
          if (!isFatalRefreshError(err) && this._authState.value === 'restoring') {
            this._authState.next(this._currentUser.value ? 'authenticated' : 'anonymous');
          }
        },
      });
    }
  }
}

function runSafely(fn: () => Promise<void>): Promise<void> {
  try {
    return Promise.resolve(fn());
  } catch (err) {
    return Promise.reject(err);
  }
}
