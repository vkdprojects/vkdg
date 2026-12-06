import { describe, expect, it } from 'vitest';
import { needsLogin } from '../reauth.js';

// Plausible wrong impl refuted: a banner that also raises on a missing `status`
// (older gateway payloads) would show "sign-in expired" for every legacy row;
// one that matches anything but the exact `needs_login` value raises on
// `expired`/`revoked` or on an account that only lacks a refresh token.
describe('needsLogin', () => {
  it('returns only accounts whose status is exactly needs_login', () => {
    const list = [
      { status: 'needs_login', label: 'a' },
      { status: 'active', label: 'b' },
      { status: 'expired', label: 'c' },
      { label: 'd' },
    ];
    expect(needsLogin(list)).toEqual([{ status: 'needs_login', label: 'a' }]);
  });

  it('is empty for a legacy payload with no status field at all', () => {
    expect(needsLogin([{ label: 'a' }, { label: 'b' }])).toEqual([]);
  });

  it('is empty for an empty account list', () => {
    expect(needsLogin([])).toEqual([]);
  });
});
