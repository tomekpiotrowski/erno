import { Inject, Injectable, OnDestroy, Optional } from '@angular/core';
import { HttpClient, HttpErrorResponse } from '@angular/common/http';
import { BehaviorSubject, Subscription, firstValueFrom } from 'rxjs';
import { skip } from 'rxjs/operators';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';
import {
  ErnoAuthService,
  isFatalRefreshError,
  jwtAccessTokenExpired,
} from '../auth/erno-auth.service';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';
import { nextDelayMs } from '../errors/backoff';
import {
  ErnoDatabaseService,
  NewOutboxEntry,
  OutboxEntry,
  OutboxHttpMethod,
} from './erno-database.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';

export type OutboxStatus = 'idle' | 'sending' | 'waiting' | 'offline' | 'paused';

export interface OutboxEnqueueInput {
  kind: string;
  method: OutboxHttpMethod;
  path: string;
  body?: unknown;
  entity?: string;
  entityId?: string;
  meta?: unknown;
}

export interface OutboxKindHandlers {
  /** Called with the server's response body after a 2xx or accepted status, before the entry is removed. */
  onSent?: (entry: OutboxEntry, responseBody: unknown) => Promise<void> | void;
  /** Called before removing an entry when the user or app discards it. */
  onDiscarded?: (entry: OutboxEntry) => Promise<void> | void;
  /** Extra HTTP status codes outside 2xx counted as sent (for example `[404]` on a delete). */
  acceptStatuses?: number[];
}

/**
 * Parse an HTTP `Retry-After` header value into a delay in milliseconds.
 *
 * Accepts both non-negative integer seconds and HTTP date strings. Returns
 * `null` when the header is missing or cannot be parsed.
 */
export function parseRetryAfterMs(
  header: string | null | undefined,
  nowMs = Date.now(),
): number | null {
  if (header == null) return null;
  const trimmed = header.trim();
  if (!trimmed) return null;
  if (/^\d+$/.test(trimmed)) {
    return Number(trimmed) * 1000;
  }
  if (!/[a-zA-Z]/.test(trimmed)) {
    return null;
  }
  const timestamp = Date.parse(trimmed);
  if (!Number.isNaN(timestamp)) {
    return Math.max(0, timestamp - nowMs);
  }
  return null;
}

/**
 * Durable outgoing change queue for offline-capable Erno applications.
 *
 * Stores unsent HTTP writes in IndexedDB (`ErnoDatabaseService.outbox`), sends
 * them strictly one at a time in insertion order for the signed-in user, paces
 * requests under the configured per-minute budget, retries transient failures
 * with jittered backoff, and keeps permanently refused writes so the app can
 * inspect, retry, or discard them.
 *
 * Register handlers per change kind via `register()`, then call `start()` once
 * (matching `ErnoSyncService`) so a page reload never sends an entry before its
 * `onSent` handler is attached.
 */
@Injectable()
export class ErnoOutboxService implements OnDestroy {
  private readonly _pending = new BehaviorSubject<OutboxEntry[]>([]);
  readonly pending$ = this._pending.asObservable();

  private readonly _rejected = new BehaviorSubject<OutboxEntry[]>([]);
  readonly rejected$ = this._rejected.asObservable();

  private readonly _status = new BehaviorSubject<OutboxStatus>('idle');
  readonly status$ = this._status.asObservable();

  private readonly handlers = new Map<string, OutboxKindHandlers>();
  private readonly protectedEntities = new Set<string>();
  private readonly discardingIds = new Set<number>();
  private readonly subscriptions = new Subscription();
  private readonly unregisterWipe: (() => void) | null;

  private started = false;
  private draining = false;
  private drainRequested = false;
  private completingEntryId: number | null = null;
  private pausedForAuth = false;
  private backoffAttempt = 0;
  private backoffUntil = 0;
  private rateLimitUntil = 0;
  private waitTimer: ReturnType<typeof setTimeout> | null = null;
  private loadedUserId: string | null = null;
  private loadGeneration = 0;
  private loadPromise: Promise<void> = Promise.resolve();
  private destroyed = false;

  get isStarted(): boolean {
    return this.started;
  }

  constructor(
    @Inject(ERNO_CONFIG) private readonly config: ErnoConfig,
    private readonly http: HttpClient,
    private readonly db: ErnoDatabaseService,
    private readonly auth: ErnoAuthService,
    private readonly network: ErnoNetworkService,
    private readonly appState: ErnoAppStateService,
    @Optional() private readonly budget: ErnoRequestBudgetService | null = null,
  ) {
    const initialUser = this.auth.currentUser();
    this.loadedUserId = initialUser?.id ?? null;
    if (!initialUser) {
      this._status.next('paused');
    }

    this.loadPromise = this.reloadForUser(this.loadedUserId);

    this.unregisterWipe = this.auth.registerLocalDataWipe
      ? this.auth.registerLocalDataWipe(() => this.handleLocalDataWiped())
      : null;

    if (this.auth.currentUser$) {
      this.subscriptions.add(
        this.auth.currentUser$.pipe(skip(1)).subscribe(user => {
          this.handleUserChange(user?.id ?? null);
        }),
      );
    }

    this.subscriptions.add(
      this.network.online$.subscribe(() => {
        this.backoffAttempt = 0;
        this.backoffUntil = 0;
        if (this.started) {
          this.clearWaitTimer();
          void this.drain();
        }
      }),
    );

    this.subscriptions.add(
      this.network.offline$.subscribe(() => {
        this.clearWaitTimer();
        if (
          this.started &&
          this.auth.currentUser() &&
          !this.pausedForAuth &&
          this._pending.value.length > 0
        ) {
          this._status.next('offline');
        }
      }),
    );

    this.subscriptions.add(
      this.appState.resumed$.subscribe(() => {
        if (this.started) {
          void this.drain();
        }
      }),
    );
  }

  /** Register `onSent`, `onDiscarded`, and accepted status codes for one change kind. */
  register(kind: string, handlers: OutboxKindHandlers): void {
    this.handlers.set(kind, handlers);
  }

  /** Wait until the current user's persisted outbox entries have been loaded from IndexedDB. */
  ready(): Promise<void> {
    return this.loadPromise;
  }

  /**
   * Begin sending queued changes. Idempotent.
   *
   * Call after registering all change kinds so reload recovery never sends an
   * entry before its `onSent` callback is registered.
   */
  async start(): Promise<void> {
    await this.ready();
    if (this.started) return;
    this.started = true;
    this.updateRestingStatus();
    void this.drain();
  }

  /**
   * Persist an outgoing change for the signed-in user before returning.
   *
   * Throws if no user is signed in. Triggers sending immediately once `start()`
   * has been called.
   */
  async enqueue(input: OutboxEnqueueInput): Promise<OutboxEntry> {
    const user = this.auth.currentUser();
    if (!user) {
      throw new Error('Cannot enqueue outbox entry while signed out');
    }

    await this.ready();
    if (this.auth.currentUser()?.id !== user.id) {
      throw new Error('Cannot enqueue outbox entry while signed out');
    }

    const record: NewOutboxEntry = {
      userId: user.id,
      kind: input.kind,
      method: input.method,
      path: input.path,
      ...(input.body !== undefined ? { body: input.body } : {}),
      ...(input.entity !== undefined ? { entity: input.entity } : {}),
      ...(input.entityId !== undefined ? { entityId: input.entityId } : {}),
      ...(input.meta !== undefined ? { meta: input.meta } : {}),
      status: 'pending',
      createdAt: Date.now(),
      attempts: 0,
      lastStatus: null,
      lastError: null,
      responseBody: null,
    };

    const id = await this.db.outbox.add(record);
    const entry: OutboxEntry = { ...record, id };

    // If the user signed out or switched accounts while the write was in flight,
    // remove the orphaned record so it cannot linger in IndexedDB.
    if (this.destroyed || this.auth.currentUser()?.id !== user.id || this.loadedUserId !== user.id) {
      await this.db.outbox.delete(id).catch(() => undefined);
      throw new Error('Cannot enqueue outbox entry while signed out');
    }

    // Reload from Dexie (bumping loadGeneration) so concurrent reload/complete
    // operations can neither duplicate nor overwrite the newly persisted entry.
    await this.reloadForUser(user.id);
    if (this.started) {
      void this.drain();
    }

    return entry;
  }

  /**
   * True when `(entity, entityId)` has a waiting or refused change for the signed-in user.
   *
   * `ErnoSyncService` uses this to avoid overwriting local state with older
   * server rows until the queued change finishes or is discarded.
   */
  hasPending(entity: string, entityId: string): boolean {
    return this.protectedEntities.has(entityKey(entity, entityId));
  }

  /** Move a permanently refused entry back to pending and trigger sending. */
  async retry(id: number): Promise<void> {
    await this.ready();
    const userId = this.auth.currentUser()?.id;
    if (!userId || !this.db.outbox) return;

    const entry = await this.db.outbox.get(id);
    if (
      !entry ||
      entry.userId !== userId ||
      entry.status !== 'rejected' ||
      this.auth.currentUser()?.id !== userId ||
      this.loadedUserId !== userId
    ) {
      return;
    }

    await this.db.outbox.update(id, {
      status: 'pending',
      attempts: 0,
      lastStatus: null,
      lastError: null,
      responseBody: null,
    });

    await this.reloadForUser(userId);
    this.backoffAttempt = 0;
    this.backoffUntil = 0;
    this.clearWaitTimer();
    if (this.started) {
      void this.drain();
    }
  }

  /**
   * Discard a waiting or refused entry after awaiting its `onDiscarded` handler.
   *
   * If `onDiscarded` throws, the entry stays in IndexedDB so nothing is lost.
   */
  async discard(id: number): Promise<void> {
    if (this.discardingIds.has(id) || this.completingEntryId === id) {
      return;
    }
    this.discardingIds.add(id);
    try {
      await this.ready();
      const userId = this.auth.currentUser()?.id;
      if (!userId || !this.db.outbox) return;

      const entry = await this.db.outbox.get(id);
      if (
        !entry ||
        entry.userId !== userId ||
        this.auth.currentUser()?.id !== userId ||
        this.loadedUserId !== userId
      ) {
        return;
      }

      const wasHeadPending = this._pending.value[0]?.id === id;
      const handler = this.handlers.get(entry.kind);
      if (handler?.onDiscarded) {
        await handler.onDiscarded(entry);
      }

      if (this.destroyed || this.auth.currentUser()?.id !== userId || this.loadedUserId !== userId) {
        return;
      }

      await this.db.outbox.delete(id);
      this.discardingIds.delete(id);
      await this.reloadForUser(userId);

      if (wasHeadPending) {
        this.backoffAttempt = 0;
        this.backoffUntil = 0;
        this.clearWaitTimer();
      }
      this.updateRestingStatus();
    } finally {
      this.discardingIds.delete(id);
      if (
        !this.destroyed &&
        this.started &&
        this.auth.currentUser() &&
        !this.pausedForAuth &&
        this._pending.value.length > 0 &&
        this.waitTimer === null
      ) {
        void this.drain();
      }
    }
  }

  ngOnDestroy(): void {
    this.destroyed = true;
    this.clearWaitTimer();
    this.subscriptions.unsubscribe();
    this.unregisterWipe?.();
  }

  private handleUserChange(nextUserId: string | null): void {
    if (!nextUserId) {
      this.loadedUserId = null;
      this.loadGeneration++;
      this.pausedForAuth = false;
      this.backoffAttempt = 0;
      this.backoffUntil = 0;
      this.rateLimitUntil = 0;
      this.clearWaitTimer();
      this.setEntries([], []);
      this._status.next('paused');
      return;
    }

    if (nextUserId === this.loadedUserId) {
      // Same account re-authenticated (for example after a 401 pause) or refreshed tokens.
      const wasPaused = this.pausedForAuth;
      this.pausedForAuth = false;
      if (wasPaused && this.started) {
        this.clearWaitTimer();
        void this.drain();
      }
      return;
    }

    // Signed in from anonymous or switched accounts.
    this.loadedUserId = nextUserId;
    this.pausedForAuth = false;
    this.backoffAttempt = 0;
    this.backoffUntil = 0;
    this.rateLimitUntil = 0;
    this.clearWaitTimer();
    this.loadPromise = this.reloadForUser(nextUserId).then(() => {
      this.updateRestingStatus();
      if (this.started) {
        void this.drain();
      }
    });
  }

  private async handleLocalDataWiped(): Promise<void> {
    this.loadGeneration++;
    this.pausedForAuth = false;
    this.backoffAttempt = 0;
    this.backoffUntil = 0;
    this.rateLimitUntil = 0;
    this.clearWaitTimer();
    this.setEntries([], []);
    this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
  }

  private reloadForUser(userId: string | null): Promise<void> {
    if (userId !== this.loadedUserId) {
      return this.loadPromise;
    }
    const gen = ++this.loadGeneration;
    const promise = this.readEntries(userId)
      .then(({ pending, rejected }) => {
        if (gen !== this.loadGeneration || this.destroyed || userId !== this.loadedUserId) return;
        this.setEntries(pending, rejected);
      })
      .catch(() => {
        // Ignore database teardown errors once the service has been destroyed.
      });
    this.loadPromise = promise;
    return promise;
  }

  private async readEntries(
    userId: string | null,
  ): Promise<{ pending: OutboxEntry[]; rejected: OutboxEntry[] }> {
    if (!userId || !this.db.outbox) {
      return { pending: [], rejected: [] };
    }
    const rows = await this.db.outbox.where('userId').equals(userId).sortBy('id');
    const pending: OutboxEntry[] = [];
    const rejected: OutboxEntry[] = [];
    for (const row of rows) {
      if (row.status === 'rejected') {
        rejected.push(row);
      } else {
        pending.push(row);
      }
    }
    return { pending, rejected };
  }

  private setEntries(pending: OutboxEntry[], rejected: OutboxEntry[]): void {
    this.protectedEntities.clear();
    for (const entry of pending) {
      if (entry.entity && entry.entityId) {
        this.protectedEntities.add(entityKey(entry.entity, entry.entityId));
      }
    }
    for (const entry of rejected) {
      if (entry.entity && entry.entityId) {
        this.protectedEntities.add(entityKey(entry.entity, entry.entityId));
      }
    }
    this._pending.next(pending);
    this._rejected.next(rejected);
  }

  private updateRestingStatus(): void {
    if (this.draining) return;
    if (!this.auth.currentUser() || this.pausedForAuth) {
      this._status.next('paused');
      return;
    }
    if (this._pending.value.length === 0) {
      this._status.next('idle');
      return;
    }
    if (!this.network.connected) {
      this._status.next('offline');
      return;
    }
    if (this.waitTimer !== null) {
      this._status.next('waiting');
      return;
    }
    this._status.next('idle');
  }

  private async drain(): Promise<void> {
    if (this.destroyed || !this.started) return;
    if (this.draining) {
      this.drainRequested = true;
      return;
    }

    this.draining = true;
    try {
      do {
        this.drainRequested = false;
        await this.drainLoop();
      } while (this.drainRequested && !this.destroyed && this.started);
    } finally {
      this.draining = false;
    }
  }

  private async drainLoop(): Promise<void> {
    while (!this.destroyed && this.started) {
      await this.ready();

      const user = this.auth.currentUser();
      if (!user || this.pausedForAuth) {
        this.clearWaitTimer();
        this._status.next('paused');
        return;
      }

      const nextEntry = this._pending.value[0];
      if (!nextEntry || nextEntry.userId !== user.id) {
        this.clearWaitTimer();
        this.backoffAttempt = 0;
        this.backoffUntil = 0;
        this._status.next('idle');
        return;
      }

      if (this.discardingIds.has(nextEntry.id)) {
        // Wait for the in-progress discard of the head entry to finish before
        // sending anything behind it; `discard()` resumes draining once done.
        return;
      }

      if (!this.network.connected) {
        this.clearWaitTimer();
        this._status.next('offline');
        return;
      }

      const now = Date.now();
      const budgetDelay = this.budget ? this.budget.msUntilAvailable(now) : 0;
      const waitDelay = Math.max(
        0,
        this.backoffUntil - now,
        this.rateLimitUntil - now,
        budgetDelay,
      );
      if (waitDelay > 0) {
        this._status.next('waiting');
        this.scheduleWait(waitDelay);
        return;
      }

      this.clearWaitTimer();
      this._status.next('sending');

      const refreshed = await this.refreshTokenIfExpired();
      if (refreshed === 'stop') {
        return;
      }

      // Re-verify session and entry after async refresh.
      if (this.destroyed || this.auth.currentUser()?.id !== nextEntry.userId) {
        this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
        return;
      }
      const stillPending = await this.entryStillPending(nextEntry);
      if (!stillPending) {
        await this.reloadForUser(this.auth.currentUser()?.id ?? null);
        continue;
      }

      const outcome = await this.sendEntry(stillPending);
      if (outcome === 'stop') {
        return;
      }
    }
  }

  private async refreshTokenIfExpired(): Promise<'ok' | 'stop'> {
    if (
      (this.auth.accessToken && !jwtAccessTokenExpired(this.auth.accessToken)) ||
      !this.auth.refreshToken
    ) {
      return 'ok';
    }
    try {
      await firstValueFrom(this.auth.refresh());
      return 'ok';
    } catch (err) {
      if (isFatalRefreshError(err)) {
        // `refresh()` already cleared session and wiped local data.
        this._status.next('paused');
        return 'stop';
      }
      this.scheduleTransientWait(err);
      return 'stop';
    }
  }

  private async sendEntry(entry: OutboxEntry): Promise<'continue' | 'stop'> {
    const handler = this.handlers.get(entry.kind);
    this.budget?.record();

    try {
      const response = await firstValueFrom(
        this.http.request(entry.method, `${this.config.baseUrl}${entry.path}`, {
          body: entry.body,
          observe: 'response',
        }),
      );
      return await this.completeEntry(entry, response.body, handler);
    } catch (err) {
      if (err instanceof HttpErrorResponse) {
        // An error from the interceptor's `/api/auth/refresh` attempt (such as
        // a 404 from the boot liveness server) belongs to auth recovery, never
        // to the target outbox endpoint.
        if (isRefreshError(err)) {
          if (isFatalRefreshError(err)) {
            this._status.next('paused');
            return 'stop';
          }
          this.scheduleTransientWait(err);
          return 'stop';
        }
        if (handler?.acceptStatuses?.includes(err.status)) {
          return await this.completeEntry(entry, err.error, handler);
        }
        return await this.handleHttpError(entry, err);
      }

      if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
        this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
        return 'stop';
      }
      // Non-HTTP error (for example a dropped request or unexpected transport failure).
      await this.recordAttempt(entry, null, errorMessage(err));
      this.scheduleTransientWait(err);
      return 'stop';
    }
  }

  private async completeEntry(
    entry: OutboxEntry,
    responseBody: unknown,
    handler: OutboxKindHandlers | undefined,
  ): Promise<'continue' | 'stop'> {
    // Guard against a sign-out, wipe, or manual discard that occurred while the request was in flight.
    if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
      this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
      return 'stop';
    }
    const current = await this.entryStillPending(entry);
    if (!current) {
      await this.reloadForUser(this.auth.currentUser()?.id ?? null);
      return 'continue';
    }

    this.completingEntryId = current.id;
    try {
      if (handler?.onSent) {
        try {
          await handler.onSent(current, responseBody);
        } catch (err) {
          if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
            this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
            return 'stop';
          }
          await this.recordAttempt(current, null, errorMessage(err));
          this.scheduleTransientWait(err);
          return 'stop';
        }
      }

      // Re-check before deleting in case sign-out happened during `onSent`.
      if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
        this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
        return 'stop';
      }

      this.backoffAttempt = 0;
      this.backoffUntil = 0;
      await this.db.outbox.delete(entry.id);
      await this.reloadForUser(entry.userId);
      return 'continue';
    } finally {
      if (this.completingEntryId === current.id) {
        this.completingEntryId = null;
      }
    }
  }

  private async handleHttpError(
    entry: OutboxEntry,
    err: HttpErrorResponse,
  ): Promise<'continue' | 'stop'> {
    if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
      this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
      return 'stop';
    }

    const current = await this.entryStillPending(entry);
    if (!current) {
      await this.reloadForUser(this.auth.currentUser()?.id ?? null);
      return 'continue';
    }

    const status = err.status;

    if (status === 429) {
      await this.recordAttempt(current, 429, errorMessage(err));
      if (this.destroyed || this.auth.currentUser()?.id !== entry.userId || this.pausedForAuth) {
        return 'stop';
      }
      const retryAfter = parseRetryAfterMs(err.headers?.get('Retry-After'));
      const delay = retryAfter !== null ? retryAfter : nextDelayMs(++this.backoffAttempt);
      this.rateLimitUntil = Date.now() + delay;
      this._status.next('waiting');
      this.scheduleWait(delay);
      return 'stop';
    }

    if (status === 401) {
      // Interceptor already ran refresh when a refresh token existed.
      // If refresh fatally failed, `currentUser()` is already null and wiped;
      // otherwise pause until the next sign-in without marking refused.
      this.pausedForAuth = true;
      this.clearWaitTimer();
      this._status.next('paused');
      return 'stop';
    }

    if (status === 0 || status === 408 || status >= 500) {
      await this.recordAttempt(current, status || null, errorMessage(err));
      this.scheduleTransientWait(err);
      return 'stop';
    }

    if (status >= 400 && status < 500) {
      // Permanently refused by the server: keep it visible and move on to the next change.
      this.backoffAttempt = 0;
      this.backoffUntil = 0;
      await this.db.outbox.update(current.id, {
        status: 'rejected',
        attempts: current.attempts + 1,
        lastStatus: status,
        lastError: errorMessage(err),
        responseBody: err.error ?? null,
      });
      await this.reloadForUser(entry.userId);
      return 'continue';
    }

    await this.recordAttempt(current, status || null, errorMessage(err));
    this.scheduleTransientWait(err);
    return 'stop';
  }

  private scheduleTransientWait(err: unknown): void {
    if (this.destroyed || !this.auth.currentUser() || this.pausedForAuth) {
      return;
    }
    if (!this.network.connected) {
      this.clearWaitTimer();
      this._status.next('offline');
      return;
    }

    let delay: number;
    if (err instanceof HttpErrorResponse && err.status === 429) {
      const retryAfter = parseRetryAfterMs(err.headers?.get('Retry-After'));
      delay = retryAfter !== null ? retryAfter : nextDelayMs(++this.backoffAttempt);
      this.rateLimitUntil = Date.now() + delay;
    } else {
      delay = nextDelayMs(++this.backoffAttempt);
      this.backoffUntil = Date.now() + delay;
    }

    this._status.next('waiting');
    this.scheduleWait(delay);
  }

  private async recordAttempt(
    entry: OutboxEntry,
    lastStatus: number | null,
    lastError: string,
  ): Promise<void> {
    if (!this.db.outbox) return;
    await this.db.outbox.update(entry.id, {
      attempts: entry.attempts + 1,
      lastStatus,
      lastError,
    });
    await this.reloadForUser(entry.userId);
  }

  private async entryStillPending(entry: OutboxEntry): Promise<OutboxEntry | null> {
    if (!this.db.outbox || this.discardingIds.has(entry.id)) return null;
    const latest = await this.db.outbox.get(entry.id);
    if (!latest || latest.userId !== entry.userId || latest.status !== 'pending') {
      return null;
    }
    return latest;
  }

  private scheduleWait(delayMs: number): void {
    this.clearWaitTimer();
    if (this.destroyed) return;
    this.waitTimer = setTimeout(() => {
      this.waitTimer = null;
      void this.drain();
    }, Math.max(0, delayMs));
  }

  private clearWaitTimer(): void {
    if (this.waitTimer !== null) {
      clearTimeout(this.waitTimer);
      this.waitTimer = null;
    }
  }
}

function isRefreshError(err: HttpErrorResponse): boolean {
  return Boolean(err.url?.includes('/api/auth/refresh'));
}

function entityKey(entity: string, entityId: string): string {
  return `${entity}\0${entityId}`;
}

function errorMessage(err: unknown): string {
  if (err instanceof HttpErrorResponse) {
    if (
      err.error &&
      typeof err.error === 'object' &&
      'message' in err.error &&
      typeof (err.error as { message?: unknown }).message === 'string'
    ) {
      return (err.error as { message: string }).message;
    }
    if (typeof err.error === 'string' && err.error.trim()) {
      return err.error.trim();
    }
    return err.message || `HTTP ${err.status}`;
  }
  if (err instanceof Error) {
    return err.message;
  }
  return String(err);
}
