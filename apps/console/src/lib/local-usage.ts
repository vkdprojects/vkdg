// View logic behind an account's local usage: what this gateway counted from
// the responses it served. Pure (no DOM, no Paraglide) so it is testable alone.

import type { LocalUsage, LocalUsagePeriod } from './api.js';

/** How much of a window's cost is known. */
export type CostState =
  /** No request reported tokens: there is nothing to price. */
  | 'none'
  /** Tokens were reported but no request had a list price: the cost is unknown, never $0. */
  | 'unknown'
  /** Some requests were priced and some were not: the estimate is a lower bound. */
  | 'partial'
  /** Every request that reported tokens was priced. */
  | 'complete';

export function costState(period: LocalUsagePeriod): CostState {
  const { estimated_microdollars: estimate, unpriced_requests: unpriced } = period.cost;
  if (estimate == null) return unpriced > 0 ? 'unknown' : 'none';
  return unpriced > 0 ? 'partial' : 'complete';
}

/** True when the window counted no request at all. */
export function isEmpty(period: LocalUsagePeriod): boolean {
  const { completed, failed, cancelled } = period.requests;
  return completed + failed + cancelled === 0;
}

export type UsageScope = 'month' | 'all_time';

/**
 * The window a one-line cell leads with: this month while it has requests,
 * else everything counted so far, else nothing (`null`).
 */
export function headline(usage: LocalUsage): { scope: UsageScope; period: LocalUsagePeriod } | null {
  if (!isEmpty(usage.month)) return { scope: 'month', period: usage.month };
  if (!isEmpty(usage.all_time)) return { scope: 'all_time', period: usage.all_time };
  return null;
}
