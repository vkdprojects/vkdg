/**
 * Accounts whose sign-in is expired and must be reconnected before they can
 * serve again. An older payload without `status` reads as fine: a missing
 * field must never raise a false "log in again" alarm.
 */
export function needsLogin<T extends { status?: string; label: string }>(accounts: T[]): T[] {
  return accounts.filter((a) => a.status === 'needs_login');
}
