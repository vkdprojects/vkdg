// Localised names for the efficiency vocabulary the gateway reports. An
// unknown value (a newer gateway) is shown as the gateway sent it instead of
// throwing, as the other status vocabularies do.

import { formatPercent } from '$lib/format.js';
import { m } from '$lib/paraglide/messages.js';
import { formatDuration } from '$lib/status.js';

const delivery: Record<string, () => string> = {
  upstream: m.eff_delivery_upstream,
  response_cache: m.eff_delivery_response_cache,
  deduplicated: m.eff_delivery_deduplicated,
};

const deliveryShort: Record<string, () => string> = {
  response_cache: m.eff_delivery_short_response_cache,
  deduplicated: m.eff_delivery_short_deduplicated,
};

const cacheOutcome: Record<string, () => string> = {
  hit: m.eff_cache_outcome_hit,
  miss: m.eff_cache_outcome_miss,
  bypass: m.eff_cache_outcome_bypass,
  stored: m.eff_cache_outcome_stored,
};

const dedupOutcome: Record<string, () => string> = {
  leader: m.eff_dedup_outcome_leader,
  follower: m.eff_dedup_outcome_follower,
  timed_out: m.eff_dedup_outcome_timed_out,
  leader_cancelled: m.eff_dedup_outcome_leader_cancelled,
  bypass: m.eff_dedup_outcome_bypass,
};

const warmupOutcome: Record<string, () => string> = {
  leader: m.eff_warmup_outcome_leader,
  follower: m.eff_warmup_outcome_follower,
  timed_out: m.eff_warmup_outcome_timed_out,
  leader_failed: m.eff_warmup_outcome_leader_failed,
};

// Only the outcomes that held a request back earn a badge in a list of requests.
const warmupShort: Record<string, () => string> = {
  follower: m.eff_warmup_short_follower,
  timed_out: m.eff_warmup_short_timed_out,
};

const toolClass: Record<string, () => string> = {
  log: m.eff_class_log,
  test_output: m.eff_class_test_output,
  source_code: m.eff_class_source_code,
  json: m.eff_class_json,
  diff: m.eff_class_diff,
  error: m.eff_class_error,
  text: m.eff_class_text,
  other: m.eff_class_other,
};

const summaryStatus: Record<string, () => string> = {
  completed: m.eff_summary_status_completed,
  failed: m.eff_summary_status_failed,
  cached: m.eff_summary_status_cached,
  skipped: m.eff_summary_status_skipped,
};

export const deliveryLabel = (v: string): string => delivery[v]?.() ?? v;
/** Short badge text for a response that did not come from the provider; `undefined` for an upstream one. */
export const deliveryShortLabel = (v: string): string | undefined => deliveryShort[v]?.();
export const cacheOutcomeLabel = (v: string): string => cacheOutcome[v]?.() ?? v;
export const dedupOutcomeLabel = (v: string): string => dedupOutcome[v]?.() ?? v;
export const warmupOutcomeLabel = (v: string): string => warmupOutcome[v]?.() ?? v;
/** Short badge text for a request the warm-up gate held back; `undefined` for any other outcome. */
export const warmupShortLabel = (v: string): string | undefined => warmupShort[v]?.();
/** The name of a class of tool result (`log`, `json`, ...). */
export const toolClassLabel = (v: string): string => toolClass[v]?.() ?? v;
export const summaryStatusLabel = (v: string): string => summaryStatus[v]?.() ?? v;

// An unmeasured figure is a dash, never a zero.
export const shareLabel = (v: number | null): string => (v === null ? m.common_none() : formatPercent(v));
export const msLabel = (v: number | null): string => (v === null ? m.common_none() : formatDuration(v));
