// View logic behind spend limits: the draft a form edits, its validation (which
// mirrors the gateway's), and how a limit's progress reads. Pure (no DOM, no
// Paraglide) so it is testable alone. Every figure is what this gateway counted
// from finished responses at list price; none of it is provider billing.

import type { SpendLimitInput, SpendLimitState, SpendPeriod } from './api.js';

/** Every period, shortest window first and `total` last: the order the gateway lists them in. */
export const PERIODS: readonly SpendPeriod[] = ['hour', 'day', 'week', 'month', 'total'];

/** The largest limit the gateway accepts, in dollars. */
export const MAX_USD = 10_000_000;

export interface DraftRow {
  /** The period has a limit. */
  on: boolean;
  /** The amount as typed, in dollars. */
  usd: string;
}

/** What a form edits: one row per period. */
export type Draft = Record<SpendPeriod, DraftRow>;

export function emptyDraft(): Draft {
  return {
    hour: { on: false, usd: '' },
    day: { on: false, usd: '' },
    week: { on: false, usd: '' },
    month: { on: false, usd: '' },
    total: { on: false, usd: '' },
  };
}

/** The draft that shows `limits` as they are: a row per limit, switched on. */
export function draftFrom(limits: readonly SpendLimitState[] | undefined | null): Draft {
  const draft = emptyDraft();
  for (const limit of limits ?? []) draft[limit.per] = { on: true, usd: String(limit.limit_usd) };
  return draft;
}

/**
 * The amount as dollars, or `null` when the text is not a plain decimal number.
 * A comma may stand for the point ("25,50"); a thousands separator is refused
 * rather than misread, and so is an exponent.
 */
export function parseUsd(text: string): number | null {
  const normalized = text.trim().replace(',', '.');
  if (!/^(\d+\.?\d*|\.\d+)$/.test(normalized)) return null;
  const value = Number(normalized);
  return Number.isFinite(value) ? value : null;
}

export type UsdProblem = 'required' | 'not_a_number' | 'not_positive' | 'too_small' | 'too_large';

/** What is wrong with an amount, by the gateway's rules; `null` when it takes it. */
export function usdProblem(text: string): UsdProblem | null {
  const trimmed = text.trim();
  if (trimmed === '') return 'required';
  const negative = trimmed.startsWith('-');
  const value = parseUsd(negative ? trimmed.slice(1) : trimmed);
  if (value === null) return 'not_a_number';
  if (negative || value === 0) return 'not_positive';
  if (value > MAX_USD) return 'too_large';
  // The gateway rounds to a whole microdollar and refuses what rounds to nothing.
  if (Math.round(value * 1_000_000) < 1) return 'too_small';
  return null;
}

/** The problem of each switched-on row; switched-off rows are not checked. */
export function draftProblems(draft: Draft): Partial<Record<SpendPeriod, UsdProblem>> {
  const problems: Partial<Record<SpendPeriod, UsdProblem>> = {};
  for (const period of PERIODS) {
    const row = draft[period];
    const problem = row.on ? usdProblem(row.usd) : null;
    if (problem) problems[period] = problem;
  }
  return problems;
}

/**
 * The body to send: the switched-on rows in period order. `null` when a row is
 * switched on with an amount the gateway would refuse, so a bad amount can never
 * turn into a limit that silently is not there.
 */
export function limitsOf(draft: Draft): SpendLimitInput[] | null {
  const limits: SpendLimitInput[] = [];
  for (const period of PERIODS) {
    const row = draft[period];
    if (!row.on) continue;
    const usd = usdProblem(row.usd) === null ? parseUsd(row.usd) : null;
    if (usd === null) return null;
    limits.push({ usd, per: period });
  }
  return limits;
}

function sameAmount(a: string, b: string): boolean {
  const x = parseUsd(a);
  const y = parseUsd(b);
  if (x === null || y === null) return a.trim() === b.trim();
  return Math.round(x * 1_000_000) === Math.round(y * 1_000_000);
}

/**
 * The draft differs from `limits` in a switch or an amount. Amounts compare as
 * money ("25" is "25.0"); what is typed in a switched-off row does not count.
 */
export function isDirty(draft: Draft, limits: readonly SpendLimitState[] | undefined | null): boolean {
  const saved = draftFrom(limits);
  return PERIODS.some((period) => {
    const row = draft[period];
    if (row.on !== saved[period].on) return true;
    return row.on && !sameAmount(row.usd, saved[period].usd);
  });
}

/** The limits keyed by period. */
export function byPeriod(limits: readonly SpendLimitState[] | undefined | null): Partial<Record<SpendPeriod, SpendLimitState>> {
  const out: Partial<Record<SpendPeriod, SpendLimitState>> = {};
  for (const limit of limits ?? []) out[limit.per] = limit;
  return out;
}

/** Where a limit stands. */
export type CapState =
  /** The limit is reached: the connection takes no requests. */
  | 'capped'
  /** Most of the limit is spent. */
  | 'near'
  | 'ok';

/** Share of the limit at which it reads as near. The same point `Meter` turns to warning. */
export const NEAR_SHARE = 0.8;

/**
 * Share of the limit spent, held to 0..1 for a bar: spend can pass the limit by
 * what was in flight when it was reached, and the figures carry the exact number.
 */
export function capShare(limit: SpendLimitState): number {
  if (!(limit.limit_usd > 0)) return limit.capped ? 1 : 0;
  return Math.min(Math.max(limit.spent_usd / limit.limit_usd, 0), 1);
}

/**
 * The gateway's own verdict (`capped`) decides, not a comparison of the two
 * dollar figures: they are rounded from microdollars and may sit a hair apart.
 */
export function capState(limit: SpendLimitState): CapState {
  if (limit.capped) return 'capped';
  return capShare(limit) >= NEAR_SHARE ? 'near' : 'ok';
}

/**
 * The limit a one-line summary leads with: a reached one first (a `total`, which
 * never frees by itself, else the one that frees last, as the gateway words its
 * refusal), else the one closest to its limit. `null` without limits.
 */
export function tightest(limits: readonly SpendLimitState[] | undefined | null): SpendLimitState | null {
  if (!limits || limits.length === 0) return null;
  const reached = limits.filter((limit) => limit.capped);
  if (reached.length > 0) {
    const total = reached.find((limit) => limit.per === 'total');
    if (total) return total;
    return reached.reduce((a, b) => ((b.resets_in_secs ?? 0) > (a.resets_in_secs ?? 0) ? b : a));
  }
  return limits.reduce((a, b) => (capShare(b) > capShare(a) ? b : a));
}

/** Microdollars for `formatUsd`, from the dollars the admin API reports. */
export function toMicrodollars(usd: number): number {
  return Math.round(usd * 1_000_000);
}

export type ResetUnit = 'minute' | 'hour' | 'day';

/**
 * When a closed connection takes requests again, as a count of one unit for
 * `Intl.RelativeTimeFormat`. Rounded up, so the text never promises capacity
 * sooner than the gateway computed, and never says "in 0 minutes" while closed.
 * `null` when no time was given (a `total` limit gives none).
 */
export function resetsIn(secs: number | null | undefined): { value: number; unit: ResetUnit } | null {
  if (secs == null || !Number.isFinite(secs)) return null;
  const minutes = Math.max(1, Math.ceil(secs / 60));
  if (minutes <= 120) return { value: minutes, unit: 'minute' };
  const hours = Math.ceil(minutes / 60);
  if (hours <= 48) return { value: hours, unit: 'hour' };
  return { value: Math.ceil(hours / 24), unit: 'day' };
}
