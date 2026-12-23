import { Inject, Injectable } from '@angular/core';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';

/** Default client-side request cap per rolling minute, below Erno's 100/minute server limit. */
export const DEFAULT_MAX_REQUESTS_PER_MINUTE = 60;

const WINDOW_MS = 60_000;

/**
 * Rolling 60-second request budget shared between outbox uploads and sync pulls.
 *
 * Keeps bulk offline uploads (such as moving hundreds of guest records on first
 * sign-in) comfortably under Erno's server rate limit while still accounting
 * for incoming delta pulls.
 *
 * Sync pulls record their timestamps here without waiting, so interactive pulls
 * stay fast while the outbox yields whenever the rolling window fills up.
 */
@Injectable()
export class ErnoRequestBudgetService {
  readonly limit: number;
  private timestamps: number[] = [];

  constructor(@Inject(ERNO_CONFIG) config: ErnoConfig) {
    const configured = config.outbox?.maxRequestsPerMinute;
    this.limit =
      typeof configured === 'number' && Number.isFinite(configured) && configured >= 1
        ? Math.floor(configured)
        : DEFAULT_MAX_REQUESTS_PER_MINUTE;
  }

  /** Record one outgoing request in the rolling 60-second window. */
  record(now = Date.now()): void {
    this.prune(now);
    this.timestamps.push(now);
  }

  /** Milliseconds until a request slot is available, or 0 when ready now. */
  msUntilAvailable(now = Date.now()): number {
    this.prune(now);
    if (this.timestamps.length < this.limit) {
      return 0;
    }
    return Math.max(1, this.timestamps[0] + WINDOW_MS - now);
  }

  /** Clear recorded timestamps. */
  reset(): void {
    this.timestamps = [];
  }

  private prune(now: number): void {
    const cutoff = now - WINDOW_MS;
    while (this.timestamps.length > 0 && this.timestamps[0] <= cutoff) {
      this.timestamps.shift();
    }
  }
}
