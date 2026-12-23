import {
  DEFAULT_MAX_REQUESTS_PER_MINUTE,
  ErnoRequestBudgetService,
} from './erno-request-budget.service';

describe('ErnoRequestBudgetService', () => {
  it('defaults to 60 requests per minute', () => {
    const budget = new ErnoRequestBudgetService({ baseUrl: 'http://api', wsUrl: 'ws://api/ws' });
    expect(budget.limit).toBe(DEFAULT_MAX_REQUESTS_PER_MINUTE);
    expect(budget.limit).toBe(60);
  });

  it('honours a configured limit and guards against non-positive values', () => {
    const custom = new ErnoRequestBudgetService({
      baseUrl: 'http://api',
      wsUrl: 'ws://api/ws',
      outbox: { maxRequestsPerMinute: 25 },
    });
    expect(custom.limit).toBe(25);

    const invalid = new ErnoRequestBudgetService({
      baseUrl: 'http://api',
      wsUrl: 'ws://api/ws',
      outbox: { maxRequestsPerMinute: 0 },
    });
    expect(invalid.limit).toBe(DEFAULT_MAX_REQUESTS_PER_MINUTE);
  });

  it('returns the wait time until the oldest request falls out of the 60-second window', () => {
    const budget = new ErnoRequestBudgetService({
      baseUrl: 'http://api',
      wsUrl: 'ws://api/ws',
      outbox: { maxRequestsPerMinute: 2 },
    });

    expect(budget.msUntilAvailable(1_000)).toBe(0);
    budget.record(1_000);
    expect(budget.msUntilAvailable(5_000)).toBe(0);
    budget.record(5_000);

    // Window is full; oldest timestamp (1_000) expires at 61_000.
    expect(budget.msUntilAvailable(10_000)).toBe(51_000);
    expect(budget.msUntilAvailable(60_999)).toBe(1);
    expect(budget.msUntilAvailable(61_000)).toBe(0);
  });
});
