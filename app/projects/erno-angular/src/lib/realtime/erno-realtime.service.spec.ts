import { Injectable } from '@angular/core';
import { TestBed } from '@angular/core/testing';
import { firstValueFrom, of, Subject } from 'rxjs';
import type { WebSocketSubject } from 'rxjs/webSocket';
import { ERNO_CONFIG } from '../erno.config';
import { ErnoAuthService } from '../auth/erno-auth.service';
import { ErnoAppStateService } from '../app-state/erno-app-state.service';
import { ErnoNetworkService } from '../network/erno-network.service';
import { ErnoRealtimeService, SyncPushEvent } from './erno-realtime.service';

function jwtWithExp(exp: number): string {
  const payload = btoa(JSON.stringify({ exp }))
    .replace(/=+$/, '')
    .replace(/\+/g, '-')
    .replace(/\//g, '_');
  return `eyJhbGciOiJub25lIn0.${payload}.sig`;
}

@Injectable()
class TestableRealtimeService extends ErnoRealtimeService {
  sockets: Subject<unknown>[] = [];
  urls: string[] = [];

  handlers: { onOpen: () => void; onClose: () => void }[] = [];

  // ErnoWsMessage is private on the base; cast through unknown for the test seam.
  protected override createSocket(
    url: string,
    handlers: { onOpen: () => void; onClose: () => void },
  ): WebSocketSubject<any> {
    this.urls.push(url);
    this.handlers.push(handlers);
    const socket = new Subject<unknown>();
    this.sockets.push(socket);
    return socket as unknown as WebSocketSubject<any>;
  }

  /** A fake socket has no lifecycle, so specs drive open/close by hand. */
  openLatest(): void {
    this.handlers[this.handlers.length - 1]?.onOpen();
  }

  /** The currently-open socket, or undefined if none. */
  get latest(): Subject<unknown> | undefined {
    return this.sockets[this.sockets.length - 1];
  }
}

describe('ErnoRealtimeService', () => {
  let service: TestableRealtimeService;
  let appState: ErnoAppStateService;
  let network: ErnoNetworkService;

  beforeEach(() => {
    vi.useFakeTimers();
    TestBed.configureTestingModule({
      providers: [
        { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
        { provide: ErnoAuthService, useValue: { accessToken: 'tok' } },
        ErnoAppStateService,
        ErnoNetworkService,
        { provide: ErnoRealtimeService, useClass: TestableRealtimeService },
      ],
    });
    appState = TestBed.inject(ErnoAppStateService);
    network = TestBed.inject(ErnoNetworkService);
    service = TestBed.inject(ErnoRealtimeService) as unknown as TestableRealtimeService;
  });

  afterEach(() => vi.useRealTimers());

  it('opens a socket with the auth token on connect', () => {
    service.connect();
    expect(service.sockets.length).toBe(1);
    expect(service.urls[0]).toBe('ws://api/ws?token=tok');
  });

  it('forwards incoming messages to events$', () => {
    const received: SyncPushEvent[] = [];
    service.events$.subscribe((e) => received.push(e));
    service.connect();

    service.latest!.next({
      type: 'broadcast',
      broadcast: {
        type: 'application',
        entity_type: 'todo',
        entity_id: '1',
        sync_seq: 5,
        operation: 'update',
        snapshot: { title: 'hi' },
      },
    });

    expect(received).toEqual([
      {
        entity: 'todo',
        id: '1',
        sync_seq: 5,
        deleted: false,
        data: { title: 'hi' },
      },
    ]);
  });

  it('reconnects 3s after the server closes the socket', () => {
    service.connect();
    service.latest!.complete();

    expect(service.sockets.length).toBe(1);
    vi.advanceTimersByTime(3000);
    expect(service.sockets.length).toBe(2);
  });

  it('does not reconnect after an explicit disconnect', () => {
    service.connect();
    service.disconnect();

    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('tears down the socket on background without scheduling a reconnect', () => {
    service.connect();
    appState.notifyStateChange('background');

    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('reconnects on foreground resume if it had been connected', () => {
    service.connect();
    appState.notifyStateChange('background');
    appState.notifyStateChange('active');

    expect(service.sockets.length).toBe(2);
  });

  it('does nothing on resume when never connected', () => {
    appState.notifyStateChange('background');
    appState.notifyStateChange('active');

    expect(service.sockets.length).toBe(0);
  });

  it('opens the socket on resume when connect was called while backgrounded', () => {
    appState.notifyStateChange('background');
    service.connect();
    expect(service.sockets.length).toBe(0);

    appState.notifyStateChange('active');
    expect(service.sockets.length).toBe(1);
  });

  it('does not reconnect when backgrounded during the reconnect window', () => {
    service.connect();
    service.latest!.complete();
    // reconnect scheduled; background before it fires
    appState.notifyStateChange('background');

    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('tears down the socket when offline without scheduling a reconnect', () => {
    service.connect();
    network.notifyStatusChange(false);

    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('reconnects when connectivity returns if it had been connected', () => {
    service.connect();
    network.notifyStatusChange(false);
    network.notifyStatusChange(true);

    expect(service.sockets.length).toBe(2);
  });

  it('does not open the socket when connect is called while offline', () => {
    network.notifyStatusChange(false);
    service.connect();
    expect(service.sockets.length).toBe(0);

    network.notifyStatusChange(true);
    expect(service.sockets.length).toBe(1);
  });

  it('does not reconnect when going offline during the reconnect window', () => {
    service.connect();
    service.latest!.complete();
    network.notifyStatusChange(false);

    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('stays closed when online while still backgrounded', () => {
    service.connect();
    appState.notifyStateChange('background');
    network.notifyStatusChange(false);
    network.notifyStatusChange(true);

    expect(service.sockets.length).toBe(1);
    vi.advanceTimersByTime(4000);
    expect(service.sockets.length).toBe(1);
  });

  it('reports connected only once the socket actually opens', () => {
    const seen: boolean[] = [];
    service.connected$.subscribe((c) => seen.push(c));

    // Subscribing initiates the connection; the open lands later.
    service.connect();
    expect(seen).toEqual([false]);

    service.openLatest();
    expect(seen).toEqual([false, true]);
  });

  it('reports a false -> true edge across a silent drop and reconnect', () => {
    const seen: boolean[] = [];
    service.connected$.subscribe((c) => seen.push(c));
    service.connect();
    service.openLatest();

    // A silent drop: the socket errors, no app-state or network event fires.
    service.latest!.complete();
    vi.advanceTimersByTime(3000);
    service.openLatest();

    expect(seen).toEqual([false, true, false, true]);
  });

  describe('application requests', () => {
    /** Requests the service has written to the socket so far. */
    function sentRequests(): { id: string; request: Record<string, unknown> }[] {
      return sent.filter((m) => m['type'] === 'request') as never;
    }

    let sent: Record<string, unknown>[];

    beforeEach(() => {
      sent = [];
      service.connect();
      service.latest!.subscribe((m) => sent.push(m as Record<string, unknown>));
    });

    function answer(response: Record<string, unknown>, index = 0): void {
      service.latest!.next({ type: 'response', id: sentRequests()[index].id, response });
    }

    it('sends nothing until subscribed', () => {
      service.applicationRequest({ name: 'ping' });

      expect(sentRequests()).toEqual([]);
    });

    it('sends the body inside an application request', () => {
      // Never answered: the request fails when the service is destroyed.
      service.applicationRequest({ name: 'set-mode', mode: 'night' }).subscribe({ error: () => {} });

      expect(sentRequests().map((m) => m.request)).toEqual([
        { type: 'application', name: 'set-mode', mode: 'night' },
      ]);
    });

    it('emits the answer without the envelope type, then completes', async () => {
      const answered = firstValueFrom(service.applicationRequest({ name: 'ping' }));

      answer({ type: 'application', pong: true });

      await expect(answered).resolves.toEqual({ pong: true });
    });

    it('matches answers to requests by id, whatever order they arrive in', async () => {
      const first = firstValueFrom(service.applicationRequest({ name: 'first' }));
      const second = firstValueFrom(service.applicationRequest({ name: 'second' }));

      answer({ type: 'application', for: 'second' }, 1);
      answer({ type: 'application', for: 'first' }, 0);

      await expect(first).resolves.toEqual({ for: 'first' });
      await expect(second).resolves.toEqual({ for: 'second' });
    });

    it('errors with the backend text when the backend answers with an error', async () => {
      const answered = firstValueFrom(service.applicationRequest({ name: 'ping' }));

      answer({ type: 'error', error: 'refused' });

      await expect(answered).rejects.toThrow('refused');
    });

    it('errors when the socket is not open', async () => {
      service.disconnect();

      const answered = firstValueFrom(service.applicationRequest({ name: 'ping' }));

      await expect(answered).rejects.toThrow('Not connected');
    });

    it('errors a waiting request when the server closes the socket', async () => {
      const answered = firstValueFrom(service.applicationRequest({ name: 'ping' }));

      service.latest!.complete();

      await expect(answered).rejects.toThrow('Connection closed');
    });

    it('errors a waiting request when the socket is torn down', async () => {
      const answered = firstValueFrom(service.applicationRequest({ name: 'ping' }));

      appState.notifyStateChange('background');

      await expect(answered).rejects.toThrow('Connection closed');
    });
  });

  describe('application broadcasts', () => {
    let received: Record<string, unknown>[];
    let syncEvents: SyncPushEvent[];

    beforeEach(() => {
      received = [];
      syncEvents = [];
      service.applicationBroadcasts$.subscribe((m) => received.push(m));
      service.events$.subscribe((e) => syncEvents.push(e));
      service.connect();
    });

    it('emits an application broadcast without the envelope type', () => {
      service.latest!.next({
        type: 'broadcast',
        broadcast: { type: 'application', name: 'mode', mode: 'night' },
      });

      expect(received).toEqual([{ name: 'mode', mode: 'night' }]);
      expect(syncEvents).toEqual([]);
    });

    it('leaves sync change events to events$', () => {
      service.latest!.next({
        type: 'broadcast',
        broadcast: {
          type: 'application',
          entity_type: 'todo',
          entity_id: '1',
          sync_seq: 5,
          operation: 'update',
          snapshot: null,
        },
      });

      expect(received).toEqual([]);
      expect(syncEvents.length).toBe(1);
    });

    it('ignores share notifications', () => {
      service.latest!.next({
        type: 'broadcast',
        broadcast: { type: 'share-revoked', share_id: 's1' },
      });

      expect(received).toEqual([]);
    });
  });
});

describe('ErnoRealtimeService expired access token', () => {
  let service: TestableRealtimeService;
  let appState: ErnoAppStateService;
  let access: string;
  let refresh: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    vi.useFakeTimers();
    access = jwtWithExp(Date.now() / 1000 - 60);
    const fresh = jwtWithExp(Date.now() / 1000 + 600);
    refresh = vi.fn().mockName('refresh').mockImplementation(() => {
      access = fresh;
      return of({ access_token: fresh, refresh_token: 'r', user: { id: 'u', email: 'e' } });
    });
    TestBed.configureTestingModule({
      providers: [
        { provide: ERNO_CONFIG, useValue: { baseUrl: 'http://api', wsUrl: 'ws://api/ws' } },
        {
          provide: ErnoAuthService,
          useValue: {
            get accessToken() {
              return access;
            },
            refreshToken: 'refresh',
            refresh,
          },
        },
        ErnoAppStateService,
        ErnoNetworkService,
        { provide: ErnoRealtimeService, useClass: TestableRealtimeService },
      ],
    });
    appState = TestBed.inject(ErnoAppStateService);
    service = TestBed.inject(ErnoRealtimeService) as unknown as TestableRealtimeService;
  });

  afterEach(() => vi.useRealTimers());

  it('refreshes before opening the socket on connect', async () => {
    service.connect();
    expect(service.sockets.length).toBe(0);
    expect(refresh).toHaveBeenCalled();
    await Promise.resolve();
    expect(service.sockets.length).toBe(1);
    expect(service.urls[0]).toContain(access);
  });

  it('refreshes before reopening on foreground resume', async () => {
    access = 'tok';
    service.connect();
    expect(service.sockets.length).toBe(1);

    appState.notifyStateChange('background');
    access = jwtWithExp(Date.now() / 1000 - 60);
    appState.notifyStateChange('active');

    expect(service.sockets.length).toBe(1);
    expect(refresh).toHaveBeenCalled();
    await Promise.resolve();
    expect(service.sockets.length).toBe(2);
    expect(service.urls[1]).toContain(access);
  });
});
