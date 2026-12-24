import {
  Inject,
  Injectable,
  InjectionToken,
  OnDestroy,
  Optional,
  Provider,
} from '@angular/core';
import { HttpClient, HttpErrorResponse } from '@angular/common/http';
import Dexie, { Table, liveQuery } from 'dexie';
import {
  BehaviorSubject,
  Observable,
  Subject,
  Subscription,
  defer,
  firstValueFrom,
  from,
  isObservable,
  of,
} from 'rxjs';
import { map, shareReplay, skip, switchMap, timeout } from 'rxjs/operators';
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
  OutboxHeldRow,
  OutboxHttpMethod,
} from './erno-database.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';

export type OutboxStatus = 'idle' | 'sending' | 'waiting' | 'offline' | 'paused';

export interface OutboxEnqueueInput {
  kind: string;
  /** Needed unless the kind registers its own `send`. */
  method?: OutboxHttpMethod;
  /** Needed unless the kind registers its own `send`. */
  path?: string;
  body?: unknown;
  /** Every row the server changes because of this entry. */
  rowIds?: string[];
  /**
   * The rows whose earlier refused or waiting entries this one must wait for,
   * and that it holds up in turn. Defaults to all of `rowIds`.
   *
   * An entry that names extra rows only so their server versions are held back
   * (for example the items a split moves) leaves them out here, so a refusal of
   * one of them does not keep it waiting.
   */
  waitsOn?: string[];
  meta?: unknown;
}

export interface OutboxKindHandlers {
  /**
   * Sends the entry and returns the server's answer, replacing the built-in
   * `method`/`path`/`body` request.
   *
   * May make several requests. A returned value counts as a 2xx answer; a thrown
   * `HttpErrorResponse` is handled like the built-in request's errors, and any
   * other error means "try again later".
   */
  send?: (entry: OutboxEntry) => Promise<unknown> | Observable<unknown>;
  /** Called with the server's answer after a 2xx or accepted status, before the entry is removed. */
  onSent?: (entry: OutboxEntry, answer: unknown) => Promise<void> | void;
  /** Called before removing an entry when the user or app discards it. */
  onDiscarded?: (entry: OutboxEntry) => Promise<void> | void;
  /** Extra HTTP status codes outside 2xx counted as sent (for example `[404]` on a delete). */
  acceptStatuses?: number[];
}

/**
 * Where the outbox keeps its entries and held rows: two tables of one Dexie database.
 *
 * Handing in tables of the app's own database lets the app save its rows and
 * their outbox entries in one transaction, so a crash leaves both or neither.
 */
export interface ErnoOutboxStorage {
  entries: Table<OutboxEntry, number, NewOutboxEntry>;
  held: Table<OutboxHeldRow, string>;
}

export const ERNO_OUTBOX_STORAGE = new InjectionToken<ErnoOutboxStorage>('ERNO_OUTBOX_STORAGE');

/**
 * Keeps the outbox in the app's own Dexie database.
 *
 * IndexedDB cannot run one transaction across two databases, so an app that
 * needs its rows and their outbox entries saved together hands in two tables
 * of its database (declared with `ERNO_OUTBOX_TABLES`).
 *
 * The factory runs in an injection context. In this mode `onSent`, `onDiscarded`
 * and sync handlers run inside a transaction over every table of that database,
 * so they may only use that database.
 */
export function provideErnoOutboxStorage(factory: () => ErnoOutboxStorage): Provider {
  return { provide: ERNO_OUTBOX_STORAGE, useFactory: factory };
}

/** Applies a released held row through the sync handler. Returns false when no handler took it. */
export type OutboxRowApplier = (row: OutboxHeldRow) => Promise<boolean>;

/** One pulled or pushed server row, as `ErnoSyncService` hands it to the outbox. */
export interface OutboxIncomingRow {
  entity: string;
  id: string;
  sync_seq: number;
  deleted: boolean;
  data: unknown;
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

const DEFAULT_ANSWER_TIMEOUT_MS = 60_000;

type SendOutcome = 'sent' | 'continue' | 'stop';

/**
 * Durable outgoing change queue for offline-capable Erno applications.
 *
 * Changes made offline, or just before the app closes, are lost when a request
 * is sent once and forgotten. The outbox keeps each one in IndexedDB until the
 * server has answered it, and never silently drops one the server refused.
 *
 * The database is the source of truth: every step reads the next entry from
 * it, so several tabs (one sending at a time, through `navigator.locks`) and
 * entries saved in the app's own transactions are both safe. Entries go one at
 * a time, oldest first. A refused entry keeps later entries naming one of its
 * rows waiting, and lets the others go on. While an entry names a row,
 * `ErnoSyncService` holds pulled and pushed versions of it back here, and
 * applies the newest once no entry names the row.
 *
 * Register handlers per change kind via `register()`, then call `start()` once
 * (matching `ErnoSyncService`) so a page reload never sends an entry before its
 * handlers are attached.
 */
@Injectable()
export class ErnoOutboxService implements OnDestroy {
  private readonly _status = new BehaviorSubject<OutboxStatus>('idle');
  readonly status$ = this._status.asObservable();

  private readonly _saved = new Subject<void>();
  /** Emits once after a run of entries has reached the server. */
  readonly saved$ = this._saved.asObservable();

  private readonly _refused = new Subject<OutboxEntry>();
  /** Emits each entry the first time the server refuses it. */
  readonly refused$ = this._refused.asObservable();

  /** Waiting entries of the signed-in user, oldest first. Updates across tabs. */
  readonly pending$: Observable<OutboxEntry[]>;
  /** Refused entries of the signed-in user, oldest first. Updates across tabs. */
  readonly rejected$: Observable<OutboxEntry[]>;

  private readonly baseUrl: string;
  private readonly entries: Table<OutboxEntry, number, NewOutboxEntry>;
  private readonly held: Table<OutboxHeldRow, string>;
  /** The tables live in the app's database, so row changes share one transaction with them. */
  private readonly shared: boolean;
  private readonly answerTimeoutMs: number;
  private readonly retryRefusedAtStart: boolean;

  private readonly handlers = new Map<string, OutboxKindHandlers>();
  /**
   * Entries this tab is discarding. With the outbox in Erno's own database no
   * transaction keeps a send and a discard apart, so these are neither sent
   * nor completed meanwhile.
   */
  private readonly discarding = new Set<number>();
  /** The entry this tab is sending, until its answer has been handled. */
  private sending: { id: number; done: Promise<void> } | null = null;
  private readonly subscriptions = new Subscription();
  private readonly unregisterWipe: (() => void) | null;
  private applyRow: OutboxRowApplier | null = null;

  private started = false;
  private draining = false;
  private drainRequested = false;
  private pausedForAuth = false;
  private backoffAttempt = 0;
  private backoffUntil = 0;
  private rateLimitUntil = 0;
  private waitTimer: ReturnType<typeof setTimeout> | null = null;
  private signedInUserId: string | null;
  private destroyed = false;

  get isStarted(): boolean {
    return this.started;
  }

  constructor(
    @Inject(ERNO_CONFIG) config: ErnoConfig,
    private readonly http: HttpClient,
    db: ErnoDatabaseService,
    private readonly auth: ErnoAuthService,
    private readonly network: ErnoNetworkService,
    private readonly appState: ErnoAppStateService,
    @Optional() private readonly budget: ErnoRequestBudgetService | null = null,
    @Optional() @Inject(ERNO_OUTBOX_STORAGE) storage: ErnoOutboxStorage | null = null,
  ) {
    this.baseUrl = config.baseUrl;
    this.answerTimeoutMs = config.outbox?.answerTimeoutMs ?? DEFAULT_ANSWER_TIMEOUT_MS;
    this.retryRefusedAtStart = config.outbox?.retryRefusedAtStart ?? true;

    if (storage) {
      if (storage.entries.db !== storage.held.db) {
        throw new Error('ErnoOutboxStorage: entries and held must be tables of one database');
      }
      this.entries = storage.entries;
      this.held = storage.held;
      this.shared = true;
    } else {
      this.entries = db.outbox;
      this.held = db.outboxHeld;
      this.shared = false;
    }

    const user$ = this.auth.currentUser$ ?? of(this.auth.currentUser());
    const entries$ = user$.pipe(
      map(user => user?.id ?? null),
      switchMap(userId =>
        userId
          ? from(liveQuery(() => this.entries.where('userId').equals(userId).sortBy('id')))
          : of([] as OutboxEntry[]),
      ),
      shareReplay({ bufferSize: 1, refCount: true }),
    );
    this.pending$ = entries$.pipe(map(rows => rows.filter(row => row.status === 'pending')));
    this.rejected$ = entries$.pipe(map(rows => rows.filter(row => row.status === 'rejected')));

    this.signedInUserId = this.auth.currentUser()?.id ?? null;
    if (!this.signedInUserId) {
      this._status.next('paused');
    }

    this.unregisterWipe = this.auth.registerLocalDataWipe
      ? this.auth.registerLocalDataWipe(() => this.wipe())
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
        this.resetBackoff();
        this.clearWaitTimer();
        void this.drain();
      }),
    );

    this.subscriptions.add(
      this.network.offline$.subscribe(() => {
        this.clearWaitTimer();
        void this.drain();
      }),
    );

    this.subscriptions.add(this.appState.resumed$.subscribe(() => void this.drain()));
  }

  /** Register `send`, `onSent`, `onDiscarded`, and accepted status codes for one change kind. */
  register(kind: string, handlers: OutboxKindHandlers): void {
    this.handlers.set(kind, handlers);
  }

  /**
   * Begin sending queued changes. Idempotent.
   *
   * Call after registering all change kinds so reload recovery never sends an
   * entry before its handlers are registered. Unless `retryRefusedAtStart` is
   * off, refused entries are tried once more.
   */
  async start(): Promise<void> {
    if (this.started) return;
    this.started = true;
    if (this.retryRefusedAtStart) {
      await this.entries
        .filter(entry => entry.status === 'rejected')
        .modify({
          status: 'pending',
          attempts: 0,
          lastStatus: null,
          lastError: null,
          responseBody: null,
        });
    }
    void this.drain();
  }

  /**
   * Persist an outgoing change for the signed-in user.
   *
   * Called inside a Dexie transaction of the database holding the outbox, the
   * entry is saved with that transaction, and sending starts only after it
   * commits. Throws if no user is signed in, or if the entry has neither
   * `method` and `path` nor a registered `send` for its kind.
   */
  async enqueue(input: OutboxEnqueueInput): Promise<OutboxEntry> {
    // Nothing asynchronous may run before `add()`: awaiting anything else
    // would let the caller's transaction commit without the entry.
    const user = this.auth.currentUser();
    if (!user) {
      throw new Error('Cannot enqueue outbox entry while signed out');
    }
    if (!(input.method && input.path) && !this.handlers.get(input.kind)?.send) {
      throw new Error(
        `Outbox entry of kind "${input.kind}" needs method and path, or a registered send`,
      );
    }

    const record: NewOutboxEntry = {
      userId: user.id,
      kind: input.kind,
      ...(input.method !== undefined ? { method: input.method } : {}),
      ...(input.path !== undefined ? { path: input.path } : {}),
      ...(input.body !== undefined ? { body: input.body } : {}),
      rowIds: [...new Set(input.rowIds ?? [])],
      ...(input.waitsOn !== undefined ? { waitsOn: [...new Set(input.waitsOn)] } : {}),
      ...(input.meta !== undefined ? { meta: input.meta } : {}),
      status: 'pending',
      reported: false,
      createdAt: Date.now(),
      attempts: 0,
      lastStatus: null,
      lastError: null,
      responseBody: null,
    };

    const id = await this.entries.add(record);
    // A new change is worth trying at once, even after a failure; a rate limit
    // still holds (`rateLimitUntil`).
    this.backoffUntil = 0;
    this.kick();
    return { ...record, id };
  }

  /**
   * Entries naming any of `rowIds`, oldest first.
   *
   * Lets a kind's `send` look at other entries, for example to leave out rows
   * whose create was refused. Joins the current transaction.
   */
  async entriesNaming(rowIds: string[]): Promise<OutboxEntry[]> {
    const userId = this.auth.currentUser()?.id;
    if (!userId || rowIds.length === 0) return [];
    return this.entries
      .where('rowIds')
      .anyOf(rowIds)
      .distinct()
      .filter(entry => entry.userId === userId)
      .sortBy('id');
  }

  /** Move a permanently refused entry back to pending and trigger sending. */
  async retry(id: number): Promise<void> {
    const userId = this.auth.currentUser()?.id;
    if (!userId) return;
    const changed = await this.entries
      .where('id')
      .equals(id)
      .filter(entry => entry.userId === userId && entry.status === 'rejected')
      .modify({
        status: 'pending',
        attempts: 0,
        lastStatus: null,
        lastError: null,
        responseBody: null,
      });
    if (changed === 0) return;
    this.resetBackoff();
    this.clearWaitTimer();
    this.kick();
  }

  /**
   * Discard a waiting or refused entry after awaiting its `onDiscarded` handler.
   *
   * Rows no other entry names get their held server version applied. If
   * `onDiscarded` throws, the entry stays, so nothing is lost.
   */
  async discard(id: number): Promise<void> {
    const userId = this.auth.currentUser()?.id;
    if (!userId) return;
    // An entry on its way is discarded only once its answer is in: undoing a
    // change locally while the server takes it would make the two disagree.
    while (this.sending?.id === id) {
      await this.sending.done;
    }
    if (this.discarding.has(id)) return;
    this.discarding.add(id);
    let discarded: boolean;
    try {
      discarded = await this.withRows(async () => {
        if (this.auth.currentUser()?.id !== userId) return false;
        const entry = await this.entries.get(id);
        if (!entry || entry.userId !== userId) return false;
        await this.handlers.get(entry.kind)?.onDiscarded?.(entry);
        await this.entries.delete(id);
        await this.releaseRows(entry.rowIds, userId);
        return true;
      });
    } finally {
      this.discarding.delete(id);
      // Entries behind it may have waited for the discard to finish.
      this.kick();
    }
    if (!discarded) return;
    this.resetBackoff();
    this.clearWaitTimer();
    this.kick();
  }

  /**
   * Applies a pulled or pushed server row, or holds it back.
   *
   * Used by `ErnoSyncService`. While an entry (waiting or refused) names the
   * row, the server does not know the latest change yet: the newest version by
   * `sync_seq` is kept, and applied once no entry names the row. A deletion is
   * applied at once.
   */
  async receive(
    row: OutboxIncomingRow,
    apply: () => Promise<void>,
    expectedUserId?: string,
  ): Promise<void> {
    const hasCurrentUser = typeof this.auth.currentUser === 'function';
    const userId = expectedUserId ?? (hasCurrentUser ? this.auth.currentUser()?.id ?? null : null);
    const isStillActive = () =>
      !hasCurrentUser || (userId !== null && this.auth.currentUser()?.id === userId);

    await this.withRows(async () => {
      if (!isStillActive()) return;
      if (!row.deleted && (await this.entries.where('rowIds').equals(row.id).count()) > 0) {
        if (!isStillActive()) return;
        const held = await this.held.get(row.id);
        if (!isStillActive()) return;
        if (!held || held.sync_seq <= row.sync_seq) {
          await this.held.put({
            id: row.id,
            entity: row.entity,
            sync_seq: row.sync_seq,
            data: row.data,
          });
          // Without a transaction (Erno's own database), the last entry naming
          // the row may have finished meanwhile, after looking for a held row.
          if (!this.shared && isStillActive()) await this.releaseRows([row.id], userId);
        }
        return;
      }
      if (!isStillActive()) return;
      await apply();
      if (!isStillActive()) return;
      await this.held.delete(row.id);
    });
  }

  /**
   * Sets how released held rows reach the sync handlers. Used by `ErnoSyncService`.
   */
  setRowApplier(apply: OutboxRowApplier): void {
    this.applyRow = apply;
  }

  /**
   * Applies held rows no entry names any more.
   *
   * Used by `ErnoSyncService.start()`. Recovers rows held when the app stopped
   * between finishing an entry and applying them.
   */
  async releaseHeld(): Promise<void> {
    const userId =
      typeof this.auth.currentUser === 'function' ? this.auth.currentUser()?.id ?? null : null;
    if (typeof this.auth.currentUser === 'function' && !userId) return;
    await this.withRows(async () => {
      const ids = (await this.held.toCollection().primaryKeys()) as string[];
      await this.releaseRows(ids, userId);
    });
  }

  ngOnDestroy(): void {
    this.destroyed = true;
    this.clearWaitTimer();
    this.subscriptions.unsubscribe();
    this.unregisterWipe?.();
  }

  private handleUserChange(nextUserId: string | null): void {
    if (!nextUserId) {
      this.signedInUserId = null;
      this.pausedForAuth = false;
      this.resetWaits();
      this._status.next('paused');
      return;
    }

    if (nextUserId === this.signedInUserId) {
      // The same person again: a renewed sign-in, or signing in after a 401
      // pause. Only the pause is a reason to send; renewing alone is not, or a
      // server that refuses the renewed sign-in too would be asked forever.
      if (this.pausedForAuth) {
        this.pausedForAuth = false;
        this.clearWaitTimer();
        void this.drain();
      }
      return;
    }

    this.signedInUserId = nextUserId;
    this.pausedForAuth = false;
    this.resetWaits();
    void this.drain();
  }

  private async wipe(): Promise<void> {
    this.pausedForAuth = false;
    this.resetWaits();
    if (this.shared) {
      await Promise.all([this.entries.clear(), this.held.clear()]);
    }
    this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
  }

  /** Starts sending once the current transaction, if any, has finished. */
  private kick(): void {
    Dexie.ignoreTransaction(() => void this.drain());
  }

  /** Sends what is waiting. Asking again meanwhile makes it look once more. */
  private async drain(): Promise<void> {
    if (this.destroyed || !this.started) return;
    this.drainRequested = true;
    if (this.draining) return;

    this.draining = true;
    try {
      while (this.drainRequested && !this.destroyed && this.started) {
        this.drainRequested = false;
        try {
          await this.oneTabAtATime(() => this.sendRun());
        } catch (err) {
          console.error('[ErnoOutboxService] sending failed', err);
          this.scheduleTransientWait();
        }
      }
    } finally {
      this.draining = false;
    }
  }

  /** Several tabs share the database; only one of them sends at a time. */
  private async oneTabAtATime(work: () => Promise<void>): Promise<void> {
    const locks = typeof navigator !== 'undefined' ? navigator.locks : undefined;
    if (!locks) return work();
    await locks.request(`${this.entries.db.name}-erno-outbox`, work);
  }

  /** Sends entries until none is left or one has to wait. */
  private async sendRun(): Promise<void> {
    let saved = false;
    try {
      while (!this.destroyed && this.started) {
        const user = this.auth.currentUser();
        if (!user || this.pausedForAuth) {
          this.clearWaitTimer();
          this._status.next('paused');
          return;
        }

        const entry = await this.nextEntry(user.id);
        if (!this.auth.currentUser() || this.pausedForAuth) {
          this.clearWaitTimer();
          this._status.next('paused');
          return;
        }
        if (!entry) {
          this.clearWaitTimer();
          this.resetBackoff();
          this._status.next('idle');
          return;
        }

        if (!this.network.connected) {
          this.clearWaitTimer();
          this._status.next('offline');
          return;
        }

        const now = Date.now();
        const waitDelay = Math.max(
          0,
          this.backoffUntil - now,
          this.rateLimitUntil - now,
          this.budget ? this.budget.msUntilAvailable(now) : 0,
        );
        if (waitDelay > 0) {
          this._status.next('waiting');
          this.scheduleWait(waitDelay);
          return;
        }

        this.clearWaitTimer();
        this._status.next('sending');

        if ((await this.refreshTokenIfExpired()) === 'stop') return;

        // Checked right before sending: the request carries the sign-in of the moment.
        if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
          this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
          return;
        }

        const outcome = await this.sendEntry(entry);
        if (outcome === 'sent') saved = true;
        if (outcome === 'stop') return;
      }
    } finally {
      if (saved) this._saved.next();
    }
  }

  /**
   * The oldest waiting entry of `userId` that is not stuck.
   *
   * A row is stuck once an entry waiting on it (`waitsOn`, by default all its
   * rows) is refused, being discarded, or is itself stuck: a later change to a
   * row must never overtake an earlier one.
   */
  private nextEntry(userId: string): Promise<OutboxEntry | undefined> {
    const stuck = new Set<string>();
    return this.entries
      .where('userId')
      .equals(userId)
      .filter(entry => {
        if (
          entry.status === 'pending' &&
          !this.discarding.has(entry.id) &&
          !waitsOn(entry).some(id => stuck.has(id))
        ) {
          return true;
        }
        for (const id of waitsOn(entry)) stuck.add(id);
        return false;
      })
      .first();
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
        // `refresh()` already cleared the session and wiped local data.
        this._status.next('paused');
        return 'stop';
      }
      this.scheduleTransientWait();
      return 'stop';
    }
  }

  private async sendEntry(entry: OutboxEntry): Promise<SendOutcome> {
    const handler = this.handlers.get(entry.kind);
    this.budget?.record();

    let finished!: () => void;
    this.sending = { id: entry.id, done: new Promise<void>(resolve => (finished = resolve)) };
    try {
      let answer: unknown;
      try {
        answer = await firstValueFrom(
          this.request(entry, handler).pipe(timeout(this.answerTimeoutMs)),
          { defaultValue: null },
        );
      } catch (err) {
        return await this.handleFailure(entry, handler, err);
      }
      return await this.complete(entry, handler, answer);
    } finally {
      this.sending = null;
      finished();
    }
  }

  private request(entry: OutboxEntry, handler: OutboxKindHandlers | undefined): Observable<unknown> {
    const send = handler?.send;
    if (send) {
      return defer(() => {
        const result = send(entry);
        return isObservable(result) ? result : from(result);
      });
    }
    if (!entry.method || !entry.path) {
      return defer(() => {
        throw new Error(`No send registered for outbox kind "${entry.kind}"`);
      });
    }
    return this.http
      .request(entry.method, `${this.baseUrl}${entry.path}`, {
        body: entry.body,
        observe: 'response',
      })
      .pipe(map(response => response.body));
  }

  private async handleFailure(
    entry: OutboxEntry,
    handler: OutboxKindHandlers | undefined,
    err: unknown,
  ): Promise<SendOutcome> {
    if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
      this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
      return 'stop';
    }

    if (!(err instanceof HttpErrorResponse)) {
      // No answer: a timeout, a dropped request, or a failing custom send.
      await this.recordAttempt(entry, null, errorMessage(err));
      this.scheduleTransientWait();
      return 'stop';
    }

    // An error from renewing the sign-in (such as a 404 from the boot liveness
    // server) says nothing about the change itself.
    if (isSignInError(err)) {
      if (isFatalRefreshError(err)) {
        this._status.next('paused');
        return 'stop';
      }
      this.scheduleTransientWait();
      return 'stop';
    }

    const status = err.status;

    if (handler?.acceptStatuses?.includes(status)) {
      return this.complete(entry, handler, err.error);
    }

    if (status === 429) {
      await this.recordAttempt(entry, 429, errorMessage(err));
      if (this.destroyed || this.pausedForAuth || this.auth.currentUser()?.id !== entry.userId) {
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
      // The interceptor already renewed the sign-in when it could. If renewing
      // failed fatally, the session is gone and the data wiped; otherwise wait
      // for the next sign-in, without refusing the entry.
      this.pausedForAuth = true;
      this.clearWaitTimer();
      this._status.next('paused');
      return 'stop';
    }

    if (status >= 400 && status < 500 && status !== 408) {
      await this.refuse(entry, err);
      return 'continue';
    }

    // 0, 408, 5xx, or anything else without a clear answer.
    await this.recordAttempt(entry, status || null, errorMessage(err));
    this.scheduleTransientWait();
    return 'stop';
  }

  /** Records the server's answer, removes the entry, and applies held rows it released. */
  private async complete(
    entry: OutboxEntry,
    handler: OutboxKindHandlers | undefined,
    answer: unknown,
  ): Promise<SendOutcome> {
    // Guard against a sign-out or wipe while the request was in flight.
    if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
      this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
      return 'stop';
    }

    let completed: boolean;
    try {
      completed = await this.withRows(async () => {
        const current = await this.entries.get(entry.id);
        // Discarded, or being discarded, while the request was in flight.
        if (
          !current ||
          this.discarding.has(current.id) ||
          current.userId !== entry.userId ||
          current.status !== 'pending'
        ) {
          return false;
        }
        await handler?.onSent?.(current, answer);
        await this.entries.delete(current.id);
        await this.releaseRows(current.rowIds, entry.userId);
        return true;
      });
    } catch (err) {
      if (this.destroyed || this.auth.currentUser()?.id !== entry.userId) {
        this._status.next(this.auth.currentUser() ? 'idle' : 'paused');
        return 'stop';
      }
      await this.recordAttempt(entry, null, errorMessage(err));
      this.scheduleTransientWait();
      return 'stop';
    }

    this.resetBackoff();
    return completed ? 'sent' : 'continue';
  }

  private async refuse(entry: OutboxEntry, err: HttpErrorResponse): Promise<void> {
    this.resetBackoff();
    if (this.discarding.has(entry.id)) return;
    // `modify` changes nothing when the entry was discarded or wiped meanwhile;
    // writing the whole entry back would bring it back.
    let firstTime = false;
    let refused: OutboxEntry | null = null;
    await this.entries
      .where('id')
      .equals(entry.id)
      .filter(current => current.status === 'pending' && current.userId === entry.userId)
      .modify(current => {
        firstTime = !current.reported;
        current.status = 'rejected';
        current.reported = true;
        current.attempts += 1;
        current.lastStatus = err.status;
        current.lastError = errorMessage(err);
        current.responseBody = err.error ?? null;
        refused = { ...current };
      });
    if (refused && firstTime) this._refused.next(refused);
  }

  /**
   * Applies the held version of each row no entry names any more.
   *
   * Runs inside the caller's `withRows`. A row whose entity has no sync
   * handler stays held.
   */
  private async releaseRows(rowIds: string[], expectedUserId?: string | null): Promise<void> {
    if (!this.applyRow) return;
    const hasCurrentUser = typeof this.auth.currentUser === 'function';
    for (const id of rowIds) {
      if (
        hasCurrentUser &&
        expectedUserId !== undefined &&
        (expectedUserId === null || this.auth.currentUser()?.id !== expectedUserId)
      ) {
        return;
      }
      const held = await this.held.get(id);
      if (!held) continue;
      if ((await this.entries.where('rowIds').equals(id).count()) > 0) continue;
      if (
        hasCurrentUser &&
        expectedUserId !== undefined &&
        (expectedUserId === null || this.auth.currentUser()?.id !== expectedUserId)
      ) {
        return;
      }
      let applied: boolean;
      try {
        applied = await this.applyRow(held);
      } catch (err) {
        // The handler refused this version. It stays held, and the entry that
        // released it still counts as sent: sending it again would only earn a
        // refusal for a change the server already has.
        console.error('[ErnoOutboxService] applying a held row failed', err);
        continue;
      }
      // A newer version may have been held while this one was being applied.
      if (applied) {
        await this.held
          .where('id')
          .equals(id)
          .filter(row => row.sync_seq === held.sync_seq)
          .delete();
      }
    }
  }

  /**
   * Runs `work` in one transaction over every table of the app's database when
   * the outbox lives there; joins the transaction already open on it.
   *
   * With the outbox in Erno's own database there is no transaction: the steps
   * are ordered so stopping between them is recovered (entries are sent again,
   * held rows are released at the next start).
   */
  private withRows<T>(work: () => Promise<T>): Promise<T> {
    if (!this.shared) return work();
    const db = this.entries.db;
    if (Dexie.currentTransaction?.db === db) return work();
    return db.transaction('rw', db.tables, work);
  }

  private async recordAttempt(
    entry: OutboxEntry,
    lastStatus: number | null,
    lastError: string,
  ): Promise<void> {
    await this.entries
      .where('id')
      .equals(entry.id)
      .modify(current => {
        current.attempts += 1;
        current.lastStatus = lastStatus;
        current.lastError = lastError;
      });
  }

  private scheduleTransientWait(): void {
    if (this.destroyed || !this.auth.currentUser() || this.pausedForAuth) {
      return;
    }
    if (!this.network.connected) {
      this.clearWaitTimer();
      this._status.next('offline');
      return;
    }
    const delay = nextDelayMs(++this.backoffAttempt);
    this.backoffUntil = Date.now() + delay;
    this._status.next('waiting');
    this.scheduleWait(delay);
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

  private resetBackoff(): void {
    this.backoffAttempt = 0;
    this.backoffUntil = 0;
  }

  private resetWaits(): void {
    this.resetBackoff();
    this.rateLimitUntil = 0;
    this.clearWaitTimer();
  }
}

/** The rows whose earlier entries `entry` waits for. */
function waitsOn(entry: OutboxEntry): string[] {
  return entry.waitsOn ?? entry.rowIds;
}

/** Renewing the sign-in failed. It says nothing about the change. */
function isSignInError(err: HttpErrorResponse): boolean {
  return Boolean(err.url?.includes('/api/auth/'));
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
