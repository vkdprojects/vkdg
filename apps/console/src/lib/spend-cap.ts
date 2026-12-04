// View logic behind a connection's spend cap. Pure (no DOM, no Paraglide) so it
// is testable alone. The figures are what this gateway counted from finished
// responses at list price; none of it is provider billing.

import type { SpendCap } from './api.js';

/** Where a cap stands. */
export type CapState =
  /** The limit is reached: the connection takes no requests. */
  | 'capped'
  /** Most of the limit is spent. */
  | 'near'
  | 'ok';

/** Share of the limit at which a cap reads as near. The same point `Meter` turns to warning. */
export const NEAR_SHARE = 0.8;

/**
 * Share of the limit spent, held to 0..1 for a bar: spend can pass the limit by
 * what was in flight when it was reached, and the figures carry the exact number.
 */
export function capShare(cap: SpendCap): number {
  if (!(cap.limit_usd > 0)) return cap.capped ? 1 : 0;
  return Math.min(Math.max(cap.spent_usd / cap.limit_usd, 0), 1);
}

/**
 * The gateway's own verdict (`capped`) decides, not a comparison of the two
 * dollar figures: they are rounded from microdollars and may sit a hair apart.
 */
export function capState(cap: SpendCap): CapState {
  if (cap.capped) return 'capped';
  return capShare(cap) >= NEAR_SHARE ? 'near' : 'ok';
}

/** Microdollars for `formatUsd`, from the dollars the admin API reports. */
export function toMicrodollars(usd: number): number {
  return Math.round(usd * 1_000_000);
}

export type ResetUnit = 'minute' | 'hour' | 'day';

/**
 * When a capped connection takes requests again, as a count of one unit for
 * `Intl.RelativeTimeFormat`. Rounded up, so the text never promises capacity
 * sooner than the gateway computed, and never says "in 0 minutes" while capped.
 * `null` when no time was given.
 */
export function resetsIn(secs: number | null | undefined): { value: number; unit: ResetUnit } | null {
  if (secs == null || !Number.isFinite(secs)) return null;
  const minutes = Math.max(1, Math.ceil(secs / 60));
  if (minutes <= 120) return { value: minutes, unit: 'minute' };
  const hours = Math.ceil(minutes / 60);
  if (hours <= 48) return { value: hours, unit: 'hour' };
  return { value: Math.ceil(hours / 24), unit: 'day' };
}
