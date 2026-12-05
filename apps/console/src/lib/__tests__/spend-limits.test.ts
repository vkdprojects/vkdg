// Pure logic behind spend limits: the form draft, its validation against the
// gateway's rules, and how progress reads. Each test names the wrong
// implementation it defeats.

import { describe, it, expect } from 'vitest';
import type { SpendLimitState, SpendPeriod } from '../api';
import {
  PERIODS,
  byPeriod,
  capShare,
  capState,
  draftFrom,
  draftProblems,
  emptyDraft,
  isDirty,
  limitsOf,
  parseUsd,
  resetsIn,
  tightest,
  toMicrodollars,
  usdProblem,
} from '../spend-limits';
import type { UsdProblem } from '../spend-limits';

function limit(per: SpendPeriod, over: Partial<SpendLimitState> = {}): SpendLimitState {
  return {
    per,
    limit_usd: 25,
    spent_usd: 0,
    remaining_usd: 25,
    capped: false,
    resets_in_secs: null,
    ...over,
  };
}

describe('usdProblem', () => {
  // Plausible wrong impl: `Number(text)`, which reads '' as 0 (no "enter an amount"), accepts
  // '1e3' and 'Infinity', and has no ceiling or floor: the form takes what the gateway then
  // refuses, after the operator typed it, or refuses what the gateway takes.
  it('mirrors the gateway: an amount above 0, to the microdollar, up to ten million', () => {
    const accepted = ['25', '25.5', '25,50', '.5', '12.', '0.000001', '10000000', '10000000.0', ' 7 '];
    for (const text of accepted) expect(usdProblem(text), text).toBeNull();
    const refused: [string, UsdProblem][] = [
      ['', 'required'],
      ['   ', 'required'],
      ['abc', 'not_a_number'],
      ['1e3', 'not_a_number'],
      ['Infinity', 'not_a_number'],
      ['1.2.3', 'not_a_number'],
      ['1,000.50', 'not_a_number'],
      ['-5', 'not_positive'],
      ['-0', 'not_positive'],
      ['0', 'not_positive'],
      ['0.0000004', 'too_small'],
      ['10000000.01', 'too_large'],
      ['99999999999', 'too_large'],
    ];
    for (const [text, problem] of refused) expect(usdProblem(text), text).toBe(problem);
  });
});

describe('parseUsd', () => {
  // Plausible wrong impl: `parseFloat`, which reads '1,000.50' as 1 and '25abc' as 25, silently
  // turning a typo into a smaller limit than the operator meant.
  it('reads a plain decimal, a comma as the point, and nothing else', () => {
    expect(parseUsd('25,50')).toBe(25.5);
    expect(parseUsd('.5')).toBe(0.5);
    expect(parseUsd('1,000.50')).toBeNull();
    expect(parseUsd('25abc')).toBeNull();
    expect(parseUsd('')).toBeNull();
  });
});

describe('draft', () => {
  // Plausible wrong impl: rows sent in the order they were clicked, a switched-off row sent
  // (a period the operator turned off stays on), or an enabled row with a bad amount dropped
  // (a limit silently not saved).
  it('sends the switched-on rows in period order, and nothing at all when one is bad', () => {
    const draft = emptyDraft();
    draft.total = { on: true, usd: '300' };
    draft.hour = { on: true, usd: '5' };
    draft.week = { on: false, usd: 'garbage left behind' };
    expect(limitsOf(draft)).toEqual([
      { usd: 5, per: 'hour' },
      { usd: 300, per: 'total' },
    ]);

    draft.day = { on: true, usd: '' };
    expect(limitsOf(draft)).toBeNull();
    expect(draftProblems(draft)).toEqual({ day: 'required' });
  });

  // Plausible wrong impl: the form starts blank (a Save then removes limits nobody meant to
  // touch), or lists the limits in the order the gateway happened to send them.
  it('starts from the limits as they are, switched on', () => {
    const draft = draftFrom([limit('total', { limit_usd: 100 }), limit('day', { limit_usd: 2.5 })]);
    expect(draft.day).toEqual({ on: true, usd: '2.5' });
    expect(draft.total).toEqual({ on: true, usd: '100' });
    expect(draft.hour.on || draft.week.on || draft.month.on).toBe(false);
    expect(limitsOf(draft)).toEqual([
      { usd: 2.5, per: 'day' },
      { usd: 100, per: 'total' },
    ]);
    expect(draftFrom(undefined)).toEqual(emptyDraft());
  });

  // Plausible wrong impl: comparing the typed strings, so "25.0" lights up Save for nothing,
  // or ignoring the switches, so turning a limit off never enables Save; or letting text left
  // in a switched-off row count as a change.
  it('is dirty on a switch or an amount, comparing money and not text', () => {
    const saved = [limit('day', { limit_usd: 25 })];
    const draft = draftFrom(saved);
    expect(isDirty(draft, saved)).toBe(false);

    draft.day.usd = '25.0';
    expect(isDirty(draft, saved)).toBe(false);
    draft.day.usd = '25,00';
    expect(isDirty(draft, saved)).toBe(false);
    draft.day.usd = '26';
    expect(isDirty(draft, saved)).toBe(true);

    draft.day.usd = '25';
    draft.week.usd = 'typed but off';
    expect(isDirty(draft, saved)).toBe(false);
    draft.week.on = true;
    expect(isDirty(draft, saved)).toBe(true);
    draft.week.on = false;
    draft.day.on = false;
    expect(isDirty(draft, saved)).toBe(true);
    expect(isDirty(emptyDraft(), [])).toBe(false);
  });

  // Plausible wrong impl: a period list that drifts from the gateway's (a sixth period, `total`
  // first), which would change the order of the rows and of the body.
  it('knows the five periods in the gateway order', () => {
    expect(PERIODS).toEqual(['hour', 'day', 'week', 'month', 'total']);
    expect(byPeriod([limit('week'), limit('hour')]).week?.per).toBe('week');
    expect(byPeriod(undefined)).toEqual({});
  });
});

describe('capState and capShare', () => {
  // Plausible wrong impl: deciding from `spent_usd >= limit_usd`. The two figures are rounded
  // from microdollars, so a connection the gateway holds out can show a hair under its limit
  // and the card would read "ok" while every request is refused.
  it('trusts the gateway flag over a comparison of the two dollar figures', () => {
    expect(capState(limit('day', { limit_usd: 25, spent_usd: 24.999999, capped: true }))).toBe('capped');
  });

  // Plausible wrong impl: `capped` derived from the share alone (or a flag that never clears),
  // which would keep a connection red after its spend aged out.
  it('reads ok again once the gateway lifts the limit, whatever was spent', () => {
    expect(capState(limit('day', { spent_usd: 3, capped: false }))).toBe('ok');
  });

  // Plausible wrong impl: a strict `>` at the threshold, or a threshold that drifts from the
  // meter's own warning point (80%), so the number and the bar disagree.
  it('turns near at 80% of the limit and not before', () => {
    expect(capState(limit('day', { spent_usd: 20 }))).toBe('near');
    expect(capState(limit('day', { spent_usd: 19.99 }))).toBe('ok');
  });

  // Plausible wrong impl: an unclamped ratio (spend passes the limit by what was in flight, and
  // a 124% fill overflows the bar), a division by a zero limit (NaN width), or a negative share.
  it('holds the share to 0..1 and never divides by a limit that is not positive', () => {
    expect(capShare(limit('day', { spent_usd: 31, capped: true }))).toBe(1);
    expect(capShare(limit('day', { limit_usd: 0, spent_usd: 4 }))).toBe(0);
    expect(capShare(limit('day', { limit_usd: 0, spent_usd: 4, capped: true }))).toBe(1);
    expect(capShare(limit('day', { spent_usd: -1 }))).toBe(0);
  });
});

describe('tightest', () => {
  // Plausible wrong impl: leading with the first limit or the shortest period, so a card reads
  // "10% of the hour limit" while the connection is closed by its total.
  it('leads with a reached limit: a total over a window, else the one that frees last', () => {
    const hour = limit('hour', { capped: true, resets_in_secs: 600, spent_usd: 25 });
    const day = limit('day', { capped: true, resets_in_secs: 7_200, spent_usd: 25 });
    const total = limit('total', { capped: true, resets_in_secs: null, spent_usd: 25 });
    expect(tightest([hour, day])?.per).toBe('day');
    expect(tightest([day, hour])?.per).toBe('day');
    expect(tightest([hour, day, total])?.per).toBe('total');
  });

  // Plausible wrong impl: the largest amount, not the fullest limit, so a $5 limit that is 90%
  // spent hides behind a $300 one that is 10% spent.
  it('else leads with the limit closest to its ceiling, and has nothing to say without limits', () => {
    const nearly = limit('hour', { limit_usd: 5, spent_usd: 4.5 });
    const roomy = limit('total', { limit_usd: 300, spent_usd: 30 });
    expect(tightest([roomy, nearly])?.per).toBe('hour');
    expect(tightest([])).toBeNull();
    expect(tightest(undefined)).toBeNull();
  });
});

describe('toMicrodollars', () => {
  // Plausible wrong impl: truncating (`Math.floor`, `| 0`), which drops a microdollar whenever
  // the float product lands just under the integer.
  it('rounds to the nearest microdollar', () => {
    expect(toMicrodollars(1.005)).toBe(1_005_000);
    expect(toMicrodollars(25)).toBe(25_000_000);
  });
});

describe('resetsIn', () => {
  // Plausible wrong impl: `Math.round`/`Math.floor`, which tell the operator "1 minute" while
  // 61 seconds remain, so they retry into a limit that is still on.
  it('rounds up, so the text never promises capacity sooner than the gateway computed', () => {
    expect(resetsIn(61)).toEqual({ value: 2, unit: 'minute' });
    expect(resetsIn(60)).toEqual({ value: 1, unit: 'minute' });
  });

  // Plausible wrong impl: flooring to the unit, which prints "in 0 minutes" for a limit that
  // has seconds left.
  it('never says zero while the connection is still closed', () => {
    expect(resetsIn(0)).toEqual({ value: 1, unit: 'minute' });
    expect(resetsIn(1)).toEqual({ value: 1, unit: 'minute' });
  });

  // Plausible wrong impl: switching to hours at the first full hour, which turns 61 minutes
  // into "in 2 hours" and doubles the wait the card reports.
  it('stays in minutes up to two hours, then hours up to two days, then days', () => {
    expect(resetsIn(61 * 60)).toEqual({ value: 61, unit: 'minute' });
    expect(resetsIn(120 * 60)).toEqual({ value: 120, unit: 'minute' });
    expect(resetsIn(120 * 60 + 1)).toEqual({ value: 3, unit: 'hour' });
    expect(resetsIn(48 * 3600)).toEqual({ value: 48, unit: 'hour' });
    expect(resetsIn(48 * 3600 + 1)).toEqual({ value: 3, unit: 'day' });
    // The longest window the gateway has (a month, 30 days).
    expect(resetsIn(720 * 3600)).toEqual({ value: 30, unit: 'day' });
  });

  // Plausible wrong impl: formatting a missing or non-finite time as 0 or NaN ("in NaN
  // minutes"); a total gives no time, so there is no reset line.
  it('gives nothing when the gateway gave no time', () => {
    expect(resetsIn(null)).toBeNull();
    expect(resetsIn(undefined)).toBeNull();
    expect(resetsIn(Number.NaN)).toBeNull();
    expect(resetsIn(Number.POSITIVE_INFINITY)).toBeNull();
  });
});
