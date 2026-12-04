// Pure logic behind a connection's spend cap card. Each test names the wrong
// implementation it defeats.

import { describe, it, expect } from 'vitest';
import type { SpendCap } from '../api';
import { capShare, capState, resetsIn, toMicrodollars } from '../spend-cap';

function cap(over: Partial<SpendCap> = {}): SpendCap {
  return {
    limit_usd: 25,
    window_hours: 24,
    spent_usd: 0,
    capped: false,
    resets_in_secs: null,
    ...over,
  };
}

describe('capState', () => {
  // Plausible wrong impl refuted: deciding from `spent_usd >= limit_usd`. The two figures
  // are rounded from microdollars, so a connection the gateway holds out can show a hair
  // under its limit and the card would read "ok" while every request is refused.
  it('trusts the gateway flag over a comparison of the two dollar figures', () => {
    expect(capState(cap({ spent_usd: 24.999999, capped: true }))).toBe('capped');
  });

  // Plausible wrong impl refuted: `capped` derived from the share alone (or a flag that
  // never clears), which would keep a connection red after its spend aged out.
  it('reads ok again once the gateway lifts the cap, whatever was spent', () => {
    expect(capState(cap({ spent_usd: 3, capped: false }))).toBe('ok');
  });

  // Plausible wrong impl refuted: a strict `>` at the threshold, or a threshold that
  // drifts from the meter's own warning point (80%), so the number and the bar disagree.
  it('turns near at 80% of the limit and not before', () => {
    expect(capState(cap({ spent_usd: 20 }))).toBe('near');
    expect(capState(cap({ spent_usd: 19.99 }))).toBe('ok');
  });
});

describe('capShare', () => {
  // Plausible wrong impl refuted: an unclamped ratio. Spend passes the limit by what was
  // in flight when it was reached, and a 124% fill would overflow the bar.
  it('holds the share at 1 when spend overshoots the limit', () => {
    expect(capShare(cap({ spent_usd: 31, capped: true }))).toBe(1);
  });

  // Plausible wrong impl refuted: dividing by a zero or missing limit, which gives
  // Infinity or NaN and renders a broken bar width.
  it('never divides by a limit that is not positive', () => {
    expect(capShare(cap({ limit_usd: 0, spent_usd: 4 }))).toBe(0);
    expect(capShare(cap({ limit_usd: 0, spent_usd: 4, capped: true }))).toBe(1);
  });

  // Plausible wrong impl refuted: a negative share from a negative spend figure.
  it('does not go below 0', () => {
    expect(capShare(cap({ spent_usd: -1 }))).toBe(0);
  });
});

describe('toMicrodollars', () => {
  // Plausible wrong impl refuted: truncating (`Math.floor`, `| 0`), which drops a
  // microdollar whenever the float product lands just under the integer.
  it('rounds to the nearest microdollar', () => {
    expect(toMicrodollars(1.005)).toBe(1_005_000);
    expect(toMicrodollars(25)).toBe(25_000_000);
  });
});

describe('resetsIn', () => {
  // Plausible wrong impl refuted: `Math.round`/`Math.floor`, which tell the operator
  // "1 minute" while 61 seconds remain, so they retry into a cap that is still on.
  it('rounds up, so the text never promises capacity sooner than the gateway computed', () => {
    expect(resetsIn(61)).toEqual({ value: 2, unit: 'minute' });
    expect(resetsIn(60)).toEqual({ value: 1, unit: 'minute' });
  });

  // Plausible wrong impl refuted: flooring to the unit, which prints "in 0 minutes" for a
  // cap that has seconds left (or `null`, which would drop the line from a capped card).
  it('never says zero while the connection is still capped', () => {
    expect(resetsIn(0)).toEqual({ value: 1, unit: 'minute' });
    expect(resetsIn(1)).toEqual({ value: 1, unit: 'minute' });
  });

  // Plausible wrong impl refuted: switching to hours at the first full hour, which turns
  // 61 minutes into "in 2 hours" and doubles the wait the card reports.
  it('stays in minutes up to two hours, then hours up to two days, then days', () => {
    expect(resetsIn(61 * 60)).toEqual({ value: 61, unit: 'minute' });
    expect(resetsIn(120 * 60)).toEqual({ value: 120, unit: 'minute' });
    expect(resetsIn(120 * 60 + 1)).toEqual({ value: 3, unit: 'hour' });
    expect(resetsIn(48 * 3600)).toEqual({ value: 48, unit: 'hour' });
    expect(resetsIn(48 * 3600 + 1)).toEqual({ value: 3, unit: 'day' });
    // The longest window the config allows (720 hours) is 30 days.
    expect(resetsIn(720 * 3600)).toEqual({ value: 30, unit: 'day' });
  });

  // Plausible wrong impl refuted: formatting a missing or non-finite time as 0 or NaN
  // ("in NaN minutes"); no time given means no reset line.
  it('gives nothing when the gateway gave no time', () => {
    expect(resetsIn(null)).toBeNull();
    expect(resetsIn(undefined)).toBeNull();
    expect(resetsIn(Number.NaN)).toBeNull();
    expect(resetsIn(Number.POSITIVE_INFINITY)).toBeNull();
  });
});
