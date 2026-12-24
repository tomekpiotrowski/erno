import { Inject, Injectable, OnDestroy, Optional } from '@angular/core';
import { HttpClient } from '@angular/common/http';
import { BehaviorSubject, Subject, Subscription, firstValueFrom } from 'rxjs';
import { distinctUntilChanged, filter, map, skip, takeUntil } from 'rxjs/operators';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';
import { ErnoAuthService, jwtAccessTokenExpired } from '../auth/erno-auth.service';
import { ErnoDatabaseService } from './erno-database.service';
import { ErnoOutboxService } from './erno-outbox.service';
import type { OutboxHeldRow } from './erno-database.service';
import { ErnoRequestBudgetService } from './erno-request-budget.service';
import { ErnoRealtimeService, SyncPushEvent } from '../realtime/erno-realtime.service';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';

export type SyncStatus = 'idle' | 'syncing' | 'synced' | 'offline' | 'error';

/** Snapshot of one registered entity, for the devtools overlay. */
export interface SyncEntityInfo {
  entity: string;
  deltaPath: string;
  lastSyncSeq: number;
  lastPullAt: number | null;
  lastError: string | null;
}

/**
 * Normalized change applied to the local store.
 *
 * Delta pulls map each server row into this shape (`deleted` is true when
 * `deleted_at` is set). Realtime push events already look like this.
 */
export interface SyncDeltaItem {
  entity: string;
  id: string;
  sync_seq: number;
  deleted: boolean;
  /** Full row from delta pull, or the push snapshot when available. */
  data: unknown;
}

/** Server response from `GET {deltaPath}?since=N` (see erno sync_delta). */
export interface SyncDeltaResponse {
  items: Array<
    Record<string, unknown> & {
      id: string;
      sync_seq: number;
      deleted_at?: string | null;
    }
  >;
  next_since: number;
}

interface EntityRegistration {
  /** Path relative to baseUrl, e.g. `/api/sessions/sync`. */
  deltaPath: string;
  handler: (item: SyncDeltaItem) => Promise<void>;
}

/**
 * Pulls per-entity deltas and applies realtime push events.
 *
 * Apps register each syncable entity with its delta endpoint (mounted via
 * `sync_delta` / `sync_delta_shared` on the API), then call `start()` once.
 */
@Injectable()
export class ErnoSyncService implements OnDestroy {
  private _status = new BehaviorSubject<SyncStatus>('idle');
  readonly status$ = this._status.asObservable();

  private _lastError = new BehaviorSubject<string | null>(null);
  readonly lastError$ = this._lastError.asObservable();
  get lastError(): string | null {
    return this._lastError.value;
  }

  private entityHandlers = new Map<string, EntityRegistration>();
  private entityErrors = new Map<string, string>();
  private entityPullAt = new Map<string, number>();
  private started = false;
  private destroyed = false;
  /** Incremented whenever the signed-in account changes or ends, cancelling stale pulls. */
  private sessionGeneration = 0;
  private sessionChanged$ = new Subject<void>();
  private pullInFlight: { generation: number; promise: Promise<void> } | null = null;
  private subscriptions = new Subscription();

  get isStarted(): boolean {
    return this.started;
  }

  constructor(
    @Inject(ERNO_CONFIG) private config: ErnoConfig,
    private http: HttpClient,
    private db: ErnoDatabaseService,
    private realtime: ErnoRealtimeService,
    private appState: ErnoAppStateService,
    private network: ErnoNetworkService,
    private auth: ErnoAuthService,
    @Optional() private outbox: ErnoOutboxService | null = null,
    @Optional() private budget: ErnoRequestBudgetService | null = null,
  ) {
    // Rows held back while an outbox entry named them come back here once no
    // entry names them any more.
    this.outbox?.setRowApplier(row => this.applyHeld(row));
    // Stop any in-flight pull the moment the signed-in user signs out or
    // switches accounts, without reacting to routine token renewals for the same user.
    if (this.auth.currentUser$) {
      this.subscriptions.add(
        this.auth.currentUser$
          .pipe(
            map(user => user?.id ?? null),
            distinctUntilChanged(),
            skip(1),
          )
          .subscribe(userId => {
            this.sessionGeneration++;
            this.sessionChanged$.next();
            if (!userId) {
              this._lastError.next(null);
              this.entityErrors.clear();
              this.entityPullAt.clear();
              this._status.next('idle');
            }
          }),
      );
    }
    // On foreground resume the realtime socket reconnects on its own; pull a
    // delta to catch up on anything missed while the app was backgrounded.
    this.subscriptions.add(
      this.appState.resumed$.subscribe(() => {
        if (this.started) void this.pullDelta();
      }),
    );
    // Same catch-up when the network returns; socket resume is handled by
    // ErnoRealtimeService.
    this.subscriptions.add(
      this.network.online$.subscribe(() => {
        if (this.started) void this.pullDelta();
      }),
    );
    // A socket can also die silently — an API restart, a proxy idle timeout, a
    // reconnect carrying an expired token — which fires neither of the above.
    // The false -> true edge is the only signal that we were disconnected, so
    // catch up on it. `pullDelta` collapses this into the initial pull when the
    // first connect lands near `start()`.
    this.subscriptions.add(
      this.realtime.connected$.pipe(filter(Boolean)).subscribe(() => {
        if (this.started) void this.pullDelta();
      }),
    );
    this.subscriptions.add(
      this.network.offline$.subscribe(() => {
        if (this.started) this._status.next('offline');
      }),
    );
  }

  /**
   * Register a handler for one syncable entity.
   *
   * @param entity Entity type string (must match `Syncable::entity_type()` / table name).
   * @param deltaPath Absolute path under the API host, e.g. `/api/sessions/sync`.
   * @param handler Applies one change to the app's local store.
   */
  register(
    entity: string,
    deltaPath: string,
    handler: (item: SyncDeltaItem) => Promise<void>,
  ): void {
    this.entityHandlers.set(entity, { deltaPath, handler });
  }

  async start(): Promise<void> {
    if (this.started) return;
    this.started = true;
    this.subscriptions.add(this.realtime.events$.subscribe(event => void this.applyPush(event)));
    this.realtime.connect();
    try {
      await this.outbox?.releaseHeld();
    } catch (err) {
      this._lastError.next(pullErrorMessage(err));
    }
    await this.pullDelta();
  }

  ngOnDestroy(): void {
    this.destroyed = true;
    this.sessionGeneration++;
    this.sessionChanged$.next();
    this.sessionChanged$.complete();
    this.subscriptions.unsubscribe();
  }

  pullDelta(): Promise<void> {
    const generation = this.sessionGeneration;
    if (this.pullInFlight && this.pullInFlight.generation === generation) {
      return this.pullInFlight.promise;
    }

    const previous = this.pullInFlight?.promise ?? null;
    const run = (async () => {
      if (previous) {
        // The older pull belongs to a previous session and has already been
        // cancelled; wait for any active handler call to settle before starting.
        await previous.catch(() => undefined);
      }
      if (this.destroyed || this.sessionGeneration !== generation) return;
      await this.doPullDelta(generation);
    })();

    const entry = { generation, promise: run };
    this.pullInFlight = entry;
    void run.finally(() => {
      if (this.pullInFlight === entry) {
        this.pullInFlight = null;
      }
    });
    return run;
  }

  /** Registered entities with cursor, last pull, and last error. */
  async entities(): Promise<SyncEntityInfo[]> {
    const rows: SyncEntityInfo[] = [];
    for (const [entity, reg] of this.entityHandlers) {
      rows.push({
        entity,
        deltaPath: reg.deltaPath,
        lastSyncSeq: await this.db.getLastSyncSeq(entity),
        lastPullAt: this.entityPullAt.get(entity) ?? null,
        lastError: this.entityErrors.get(entity) ?? null,
      });
    }
    return rows;
  }

  /** Wipe the local cursor for one entity and pull from the beginning. */
  async resetCursor(entity: string): Promise<void> {
    // An in-flight pull already captured `since` and will write `next_since`
    // when it finishes — wait it out, then zero, then pull from 0.
    const generation = this.sessionGeneration;
    if (this.pullInFlight) await this.pullInFlight.promise;
    if (this.destroyed || this.sessionGeneration !== generation) return;
    await this.db.setLastSyncSeq(entity, 0);
    if (this.destroyed || this.sessionGeneration !== generation) return;
    this.entityErrors.delete(entity);
    await this.pullDelta();
  }

  private currentUserId(): string | null {
    if (typeof this.auth.currentUser === 'function') {
      return this.auth.currentUser()?.id ?? null;
    }
    // Minimal test stubs without `currentUser` signal fall back to token presence.
    return this.auth.accessToken || this.auth.refreshToken ? '__stub__' : null;
  }

  private isSessionCurrent(generation: number, pullUserId: string): boolean {
    return (
      !this.destroyed &&
      this.sessionGeneration === generation &&
      this.currentUserId() === pullUserId
    );
  }

  private async doPullDelta(generation: number): Promise<void> {
    const pullUserId = this.currentUserId();
    if (!pullUserId) {
      return;
    }
    if (!this.network.connected) {
      this._status.next('offline');
      return;
    }
    if (jwtAccessTokenExpired(this.auth.accessToken) && this.auth.refreshToken) {
      try {
        await firstValueFrom(
          this.auth.refresh().pipe(takeUntil(this.sessionChanged$)),
          { defaultValue: null },
        );
      } catch {
        // Non-fatal: continue and let the GET 401 if we still cannot auth.
      }
      if (!this.isSessionCurrent(generation, pullUserId)) return;
    }
    this._status.next('syncing');
    try {
      for (const [entity, reg] of this.entityHandlers) {
        if (!this.isSessionCurrent(generation, pullUserId)) return;
        try {
          const since = await this.db.getLastSyncSeq(entity);
          if (!this.isSessionCurrent(generation, pullUserId)) return;
          this.budget?.record();
          const response = await firstValueFrom(
            this.http
              .get<SyncDeltaResponse>(`${this.config.baseUrl}${reg.deltaPath}`, {
                params: { since },
              })
              .pipe(takeUntil(this.sessionChanged$)),
            { defaultValue: null },
          );
          if (!response || !this.isSessionCurrent(generation, pullUserId)) return;

          for (const row of response.items) {
            if (!this.isSessionCurrent(generation, pullUserId)) return;
            await this.apply(
              reg,
              {
                entity,
                id: row.id,
                sync_seq: row.sync_seq,
                deleted: row.deleted_at != null,
                data: row,
              },
              () => this.isSessionCurrent(generation, pullUserId),
              pullUserId,
            );
          }
          if (!this.isSessionCurrent(generation, pullUserId)) return;
          await this.db.setLastSyncSeq(entity, response.next_since);
          if (!this.isSessionCurrent(generation, pullUserId)) return;
          this.entityErrors.delete(entity);
          this.entityPullAt.set(entity, Date.now());
        } catch (err) {
          if (!this.isSessionCurrent(generation, pullUserId)) return;
          const msg = pullErrorMessage(err);
          this.entityErrors.set(entity, msg);
          this._lastError.next(`${entity}: ${msg}`);
          throw err;
        }
      }
      if (!this.isSessionCurrent(generation, pullUserId)) return;
      this._lastError.next(null);
      this._status.next('synced');
    } catch (err) {
      if (!this.isSessionCurrent(generation, pullUserId)) return;
      this._status.next(this.network.connected ? 'error' : 'offline');
      if (!this._lastError.value) {
        this._lastError.next(pullErrorMessage(err));
      }
    }
  }

  /**
   * Hands one server row to its handler, through the outbox.
   *
   * While an outbox entry names the row, the outbox holds the version back
   * instead, and hands it over once no entry names the row. The cursor still
   * moves on, because the held version is stored.
   */
  private apply(
    reg: EntityRegistration,
    item: SyncDeltaItem,
    isStillCurrent?: () => boolean,
    userId?: string,
  ): Promise<void> {
    const runHandler = async (): Promise<void> => {
      if (isStillCurrent && !isStillCurrent()) return;
      await reg.handler(item);
    };
    if (!this.outbox) return runHandler();
    const expectedUserId = userId && userId !== '__stub__' ? userId : undefined;
    return this.outbox.receive(item, runHandler, expectedUserId);
  }

  /** Applies a row the outbox held back. False when its entity has no handler. */
  private async applyHeld(row: OutboxHeldRow): Promise<boolean> {
    if (this.destroyed || !this.currentUserId()) return false;
    const reg = this.entityHandlers.get(row.entity);
    if (!reg) return false;
    await reg.handler({
      entity: row.entity,
      id: row.id,
      sync_seq: row.sync_seq,
      deleted: false,
      data: row.data,
    });
    return true;
  }

  private async applyPush(event: SyncPushEvent): Promise<void> {
    // Share-only pushes belong to ErnoSharedViewService, never the private
    // per-user IndexedDB store.
    if (event.owned === false) return;
    const generation = this.sessionGeneration;
    const pushUserId = this.currentUserId();
    if (!pushUserId) return;
    const reg = this.entityHandlers.get(event.entity);
    if (!reg) return;
    try {
      await this.apply(
        reg,
        {
          entity: event.entity,
          id: event.id,
          sync_seq: event.sync_seq,
          deleted: event.deleted,
          data: event.data,
        },
        () => this.isSessionCurrent(generation, pushUserId),
        pushUserId,
      );
      // Do not advance `lastSyncSeq` from ephemeral pushes: `erno_sync_clock`
      // is global across all users and entities, so advancing the durable delta
      // cursor on push would skip any missed push or late-arriving row. The
      // durable cursor advances solely through `doPullDelta()`.
    } catch (err) {
      if (!this.isSessionCurrent(generation, pushUserId)) return;
      const msg = pullErrorMessage(err);
      this.entityErrors.set(event.entity, msg);
      this._lastError.next(`${event.entity}: ${msg}`);
    }
  }
}

function pullErrorMessage(err: unknown): string {
  if (err && typeof err === 'object' && 'message' in err && typeof (err as { message: unknown }).message === 'string') {
    return (err as { message: string }).message;
  }
  return String(err);
}
