// Number formatting the request audit added to src/lib/format.ts. The locale is the Paraglide base locale
// (en), the one a test can rely on. Each test names the wrong implementation it defeats.

import { describe, it, expect } from 'vitest';
import { formatSigned, formatSignedPercent, formatUsdRate } from '../format';

describe('formatUsdRate', () => {
  // Wrong impl: reusing formatUsd, which keeps two decimals from a cent up, so a $0.1875 write rate reads
  // "$0.19" and the cost it made cannot be redone from the figure on screen.
  it('keeps a rate finer than a cent, and shows whole cents otherwise', () => {
    expect(formatUsdRate(0.1875)).toBe('$0.1875');
    expect(formatUsdRate(0.15)).toBe('$0.15');
    expect(formatUsdRate(3)).toBe('$3.00');
    expect(formatUsdRate(18.75)).toBe('$18.75');
  });
});

describe('signed changes', () => {
  // Wrong impl: an unsigned format (the direction of an error or a delta is the point), or signDisplay 'auto',
  // which prints "-0" for a change that is nothing, or 'always', which prints "+0".
  it('keeps the sign of a change and gives zero none', () => {
    expect(formatSigned(3_200)).toBe('+3,200');
    expect(formatSigned(-48_000)).toBe('-48,000');
    expect(formatSigned(0)).toBe('0');
    expect(formatSigned(-0)).toBe('0');
    expect(formatSignedPercent(0.031)).toBe('+3.1%');
    expect(formatSignedPercent(-0.184)).toBe('-18.4%');
    expect(formatSignedPercent(0)).toBe('0%');
  });

  // Wrong impl: a share that rounds to zero keeping its minus sign, which prints "-0%" for an estimate that was
  // right to within a tenth of a percent.
  it('gives a share that rounds to zero no sign', () => {
    expect(formatSignedPercent(-0.0004)).toBe('0%');
  });
});
