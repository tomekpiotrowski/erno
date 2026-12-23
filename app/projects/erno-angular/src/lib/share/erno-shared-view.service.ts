import { Inject, Injectable, OnDestroy } from '@angular/core';
import { HttpClient } from '@angular/common/http';
import { BehaviorSubject, Observable, Subscription, firstValueFrom } from 'rxjs';
import { filter, skip } from 'rxjs/operators';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';
import {
  ErnoRealtimeService,
  ShareSubscription,
  SyncPushEvent,
} from '../realtime/erno-realtime.service';
import { SHARE_TOKEN_HEADER } from './erno-share.service';

interface SyncDeltaResponse {
  items: Array<Record<string, unknown> & { id: string; deleted_at?: string | null }>;
  next_since: number;
}

interface OpenShare {
  token: string;
  subscription: ShareSubscription;
  /** Per-share delta cursor — independent of the durable per-user lastSyncSeq. */
  sinces: Map<string, number>;
  /** Items fetched under this share, partitioned so closing one share never leaves ghosts. */
  itemsByEntity: Map<string, Map<string, Record<string, unknown>>>;
}

/**
 * Online-only view over shared data.
 *
 * Shared rows are held in memory and never written to the durable per-user
 * IndexedDB store: the owner's offline dataset stays pristine, and revocation
 * cleanup is simply dropping the view. Real-time updates arrive over the
 * WebSocket connection once the share is subscribed.
 *
 * Apps register each shared entity's delta endpoint once:
 * ```ts
 * sharedView.registerEntity('posts', '/api/posts/sync');
 * sharedView.registerEntity('comments', '/api/comments/sync');
 * await sharedView.open(shareService.tokenFromLocation()!);
 * sharedView.items$('comments').subscribe(...);
 * ```
 */
@Injectable()
export class ErnoSharedViewService implements OnDestroy {
  private entityEndpoints = new Map<string, string>();
  private stores = new Map<string, BehaviorSubject<Record<string, unknown>[]>>();
  private openShares = new Map<string, OpenShare>();
  private pushSubscription: Subscription | null = null;
  private revokeSubscription: Subscription | null = null;
  private reconnectSubscription: Subscription | null = null;

  constructor(
    @Inject(ERNO_CONFIG) private config: ErnoConfig,
    private http: HttpClient,
    private realtime: ErnoRealtimeService,
  ) {}

  /** Register the share-aware delta endpoint for an entity type. */
  registerEntity(entity: string, deltaPath: string): void {
    this.entityEndpoints.set(entity, deltaPath);
  }

  /** Reactive view of the shared rows currently held for an entity type. */
  items$(entity: string): Observable<Record<string, unknown>[]> {
    return this.storeFor(entity).asObservable();
  }

  /**
   * Open a shared view from a raw link token: attaches the share to the
   * WebSocket connection (live push) and pulls the share-scoped delta for
   * every registered entity into the in-memory store.
   */
  async open(token: string): Promise<ShareSubscription> {
    const subscription = await this.realtime.subscribeShare(token);
    this.openShares.set(subscription.share_id, {
      token,
      subscription,
      sinces: new Map(),
      itemsByEntity: new Map(),
    });
    this.ensureStreams();
    await this.pull(subscription.share_id);
    return subscription;
  }

  /** Catch up via delta for one open share (e.g. after a reconnect). */
  async pull(shareId: string): Promise<void> {
    const open = this.openShares.get(shareId);
    if (!open) return;

    for (const [entity, path] of this.entityEndpoints) {
      const since = open.sinces.get(entity) ?? 0;
      const response = await firstValueFrom(
        this.http.get<SyncDeltaResponse>(`${this.config.baseUrl}${path}`, {
          params: { since },
          headers: { [SHARE_TOKEN_HEADER]: open.token },
        }),
      );
      for (const item of response.items) {
        this.applyItemForShare(open, entity, item);
      }
      open.sinces.set(entity, response.next_since);
    }
  }

  /** Close one shared view: detach from the socket and drop its data. */
  async close(shareId: string): Promise<void> {
    if (!this.openShares.delete(shareId)) return;
    try {
      await this.realtime.unsubscribeShare(shareId);
    } catch {
      // Connection may already be gone; dropping local state is what matters.
    }
    this.emitAllStores();
  }

  ngOnDestroy(): void {
    this.pushSubscription?.unsubscribe();
    this.revokeSubscription?.unsubscribe();
    this.reconnectSubscription?.unsubscribe();
    this.openShares.clear();
    this.emitAllStores();
  }

  private ensureStreams(): void {
    this.pushSubscription ??= this.realtime.events$.subscribe(event =>
      this.applyPush(event),
    );
    // A revoked share closes its view and drops its rows immediately.
    this.revokeSubscription ??= this.realtime.shareEvents$.subscribe(event => {
      if (event.type === 'share-revoked' && this.openShares.delete(event.share_id)) {
        this.emitAllStores();
      }
    });
    // When the socket drops and reconnects, share subscriptions live only on
    // the connection principal — re-subscribe each open share and catch up.
    if (!this.reconnectSubscription && this.realtime.connected$) {
      this.reconnectSubscription = this.realtime.connected$
        .pipe(filter(Boolean), skip(1))
        .subscribe(() => void this.resubscribeAll());
    }
  }

  private async resubscribeAll(): Promise<void> {
    for (const [shareId, open] of [...this.openShares.entries()]) {
      try {
        await this.realtime.subscribeShare(open.token);
        await this.pull(shareId);
      } catch {
        // Share may have expired or been revoked while disconnected.
        this.openShares.delete(shareId);
        this.emitAllStores();
      }
    }
  }

  private applyPush(event: SyncPushEvent): void {
    if (this.openShares.size === 0) return;
    if (!this.entityEndpoints.has(event.entity)) return;
    const data = event.data as Record<string, unknown> | null;
    const normalized = {
      id: event.id,
      ...(data ?? {}),
      deleted_at: event.deleted
        ? new Date().toISOString()
        : ((data?.['deleted_at'] as string | null | undefined) ?? null),
    };

    // When the server tags which active shares matched this push, route it
    // exclusively to those shares. A private push (`share_ids: []`) is ignored
    // so a signed-in user's own rows never leak into an open shared view.
    if (event.share_ids !== undefined) {
      for (const shareId of event.share_ids) {
        const open = this.openShares.get(shareId);
        if (open) {
          this.applyItemForShare(open, event.entity, normalized);
        }
      }
      return;
    }

    // Fallback when `share_ids` is absent (e.g., older server or unit-test stub):
    // update only shares that already hold this item or target it directly.
    for (const open of this.openShares.values()) {
      const entityItems = open.itemsByEntity.get(event.entity);
      if (
        entityItems?.has(event.id) ||
        (open.subscription.entity_type === event.entity &&
          open.subscription.entity_id === event.id)
      ) {
        this.applyItemForShare(open, event.entity, normalized);
      }
    }
  }

  private applyItemForShare(
    open: OpenShare,
    entity: string,
    item: Record<string, unknown> & { id: string; deleted_at?: string | null },
  ): void {
    const items = open.itemsByEntity.get(entity) ?? new Map();
    if (item.deleted_at != null) {
      items.delete(item.id);
    } else {
      items.set(item.id, item);
    }
    open.itemsByEntity.set(entity, items);
    this.emitStore(entity);
  }

  private emitStore(entity: string): void {
    const merged = new Map<string, Record<string, unknown>>();
    for (const open of this.openShares.values()) {
      const items = open.itemsByEntity.get(entity);
      if (!items) continue;
      for (const [id, item] of items) {
        merged.set(id, item);
      }
    }
    this.storeFor(entity).next([...merged.values()]);
  }

  private emitAllStores(): void {
    for (const entity of this.stores.keys()) {
      this.emitStore(entity);
    }
  }

  private storeFor(entity: string): BehaviorSubject<Record<string, unknown>[]> {
    let store = this.stores.get(entity);
    if (!store) {
      store = new BehaviorSubject<Record<string, unknown>[]>([]);
      this.stores.set(entity, store);
    }
    return store;
  }
}
