// The words for each spend period. Kept apart from `spend-limits.ts` so that file
// stays free of Paraglide and testable alone.

import { m } from '$lib/paraglide/messages.js';
import type { SpendPeriod } from './api.js';
import type { UsdProblem } from './spend-limits.js';

/** A period as a row label: "Hour", "Total". */
export const periodNames: Record<SpendPeriod, () => string> = {
  hour: m.spend_period_hour,
  day: m.spend_period_day,
  week: m.spend_period_week,
  month: m.spend_period_month,
  total: m.spend_period_total,
};

/** What a period counts over, in a phrase: "Last 24 hours, rolling". */
export const periodHints: Record<SpendPeriod, () => string> = {
  hour: m.spend_hint_hour,
  day: m.spend_hint_day,
  week: m.spend_hint_week,
  month: m.spend_hint_month,
  total: m.spend_hint_total,
};

/** A period after an amount in a one-line summary: "per hour", "in total". */
export const periodShort: Record<SpendPeriod, () => string> = {
  hour: m.spend_short_hour,
  day: m.spend_short_day,
  week: m.spend_short_week,
  month: m.spend_short_month,
  total: m.spend_short_total,
};

/** Why an amount was refused. */
export const problemText: Record<UsdProblem, () => string> = {
  required: m.spend_err_required,
  not_a_number: m.spend_err_not_a_number,
  not_positive: m.spend_err_not_positive,
  too_small: m.spend_err_too_small,
  too_large: m.spend_err_too_large,
};
