// Localised names for the efficiency vocabulary the gateway reports. An
// unknown value (a newer gateway) is shown as the gateway sent it instead of
// throwing, as the other status vocabularies do.

import { formatPercent, formatSignedPercent } from '$lib/format.js';
import { m } from '$lib/paraglide/messages.js';
import type { PriceAudit, PriceRateId } from '$lib/request-audit.js';
import { formatCountdown, formatDuration } from '$lib/status.js';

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

const estimateMethod: Record<string, () => string> = {
  bytes_per_4: m.eff_est_method_fallback,
  provider_calibrated: m.eff_est_method_calibrated,
};

// Each reason says what the gateway's history shows, never that it proved the cause.
const cacheReason: Record<string, () => string> = {
  first_observation: m.eff_cd_reason_first_observation,
  account_changed: m.eff_cd_reason_account_changed,
  concurrent_request: m.eff_cd_reason_concurrent_request,
  compatible_with_expiry: m.eff_cd_reason_compatible_with_expiry,
  context_shrank: m.eff_cd_reason_context_shrank,
  new_content: m.eff_cd_reason_new_content,
  unexplained_prefix_or_parallel_change: m.eff_cd_reason_unexplained_prefix_or_parallel_change,
  untracked_session: m.eff_cd_reason_untracked_session,
};

const priceRate: Record<PriceRateId, () => string> = {
  input: m.eff_price_input,
  output: m.eff_price_output,
  cache_read: m.eff_price_cache_read,
  cache_write_5m: m.eff_price_cache_write_5m,
  cache_write_1h: m.eff_price_cache_write_1h,
};

type PriceKind = PriceAudit['kind'];

// What a request that carries no price snapshot is: never a zero price, never a bill.
const priceVerdict: Record<Exclude<PriceKind, 'snapshot'>, () => string> = {
  replayed: m.eff_price_none,
  unrecorded: m.eff_price_unrecorded,
  unpriced: m.eff_price_unknown,
};

const priceNote: Record<PriceKind, () => string> = {
  snapshot: m.eff_price_note_snapshot,
  replayed: m.eff_price_note_replayed,
  unrecorded: m.eff_price_note_unrecorded,
  unpriced: m.eff_price_note_unpriced,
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
/** How an input estimate was made. A method this console does not know is shown as sent. */
export const estimateMethodLabel = (v: string): string => estimateMethod[v]?.() ?? v;
/** Why a request wrote cache tokens, worded as what the history shows. A reason this console does not know is shown as sent. */
export const cacheReasonLabel = (v: string): string => cacheReason[v]?.() ?? v;
export const priceRateLabel = (id: PriceRateId): string => priceRate[id]();
export const priceVerdictLabel = (kind: Exclude<PriceKind, 'snapshot'>): string => priceVerdict[kind]();
export const priceNoteLabel = (kind: PriceKind): string => priceNote[kind]();

// An unmeasured figure is a dash, never a zero.
export const shareLabel = (v: number | null): string => (v === null ? m.common_none() : formatPercent(v));
export const msLabel = (v: number | null): string => (v === null ? m.common_none() : formatDuration(v));
/** A signed share ("-3.2%"): its sign says whether an estimate ran high or low. */
export const signedShareLabel = (v: number | null): string => (v === null ? m.common_none() : formatSignedPercent(v));

/** The time between two requests: "840ms" under a second, else "4m 05s" or "1h 02m". */
export function gapLabel(ms: number | null): string {
  if (ms === null) return m.common_none();
  return ms < 1000 ? formatDuration(ms) : formatCountdown(Math.round(ms / 1000));
}
