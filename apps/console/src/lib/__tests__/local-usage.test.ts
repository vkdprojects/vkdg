// Pure logic behind an account's local usage (what this gateway counted).
// Each test names the wrong implementation it defeats.

import { describe, it, expect } from 'vitest';
import type { LocalUsage, LocalUsagePeriod } from '../api';
import { costState, headline, isEmpty } from '../local-usage';

function period(over: {
  requests?: Partial<LocalUsagePeriod['requests']>;
  cost?: Partial<LocalUsagePeriod['cost']>;
}): LocalUsagePeriod {
  return {
    requests: { completed: 0, failed: 0, cancelled: 0, ...over.requests },
    tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0 },
    cost: {
      currency: 'USD',
      estimated_microdollars: null,
      priced_requests: 0,
      unpriced_requests: 0,
      unpriced_models: [],
      ...over.cost,
    },
  };
}

function usage(month: LocalUsagePeriod, allTime: LocalUsagePeriod): LocalUsage {
  return {
    source: 'gateway_requests',
    since_ms: 1_764_000_000_000,
    month_start_ms: 1_764_547_200_000,
    all_time: allTime,
    month,
  };
}

describe('costState', () => {
  // Wrong impl: a null estimate (no price known) read as 0 → "$0.00" for a model
  // whose price is simply not known.
  it('treats tokens without any priced request as unknown, not free', () => {
    expect(costState(period({ cost: { unpriced_requests: 3, unpriced_models: ['claude-opus-9'] } }))).toBe('unknown');
  });

  // Wrong impl: unknown shown when nothing happened at all.
  it('has nothing to price when no request reported tokens', () => {
    expect(costState(period({ requests: { failed: 2 } }))).toBe('none');
  });

  // Wrong impl: the known part presented as the whole cost.
  it('marks the estimate partial while any request is unpriced, complete once none is', () => {
    const priced = { estimated_microdollars: 1_350, priced_requests: 2 };
    expect(costState(period({ cost: { ...priced, unpriced_requests: 1 } }))).toBe('partial');
    expect(costState(period({ cost: priced }))).toBe('complete');
  });

  // Wrong impl: a zero estimate (everything cost nothing) confused with unknown.
  it('keeps a real zero estimate as a known cost', () => {
    expect(costState(period({ cost: { estimated_microdollars: 0, priced_requests: 1 } }))).toBe('complete');
  });
});

describe('headline', () => {
  const busy = period({ requests: { completed: 4 } });
  const quiet = period({});

  // Wrong impl: always the lifetime figure, so a card never shows this month's spend.
  it('leads with this month while it has requests', () => {
    expect(headline(usage(busy, busy))?.scope).toBe('month');
  });

  // Wrong impl: an account idle this month shown as having no usage at all.
  it('falls back to everything counted so far, and to nothing when nothing was', () => {
    expect(headline(usage(quiet, busy))?.scope).toBe('all_time');
    expect(headline(usage(quiet, quiet))).toBeNull();
  });

  // Wrong impl: failed-only traffic counted as "no requests", hiding an account that only errors.
  it('counts failed and cancelled requests as requests', () => {
    expect(isEmpty(period({ requests: { failed: 1 } }))).toBe(false);
    expect(isEmpty(period({ requests: { cancelled: 1 } }))).toBe(false);
    expect(isEmpty(quiet)).toBe(true);
  });
});
