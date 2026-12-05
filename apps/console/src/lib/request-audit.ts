// View logic behind a request's audit: how its input was estimated, why it wrote cache tokens, and
// the price its cost came from. Pure (no DOM, no Paraglide) so it is testable alone.
//
// Everything is read as the gateway recorded it. A figure the gateway did not record stays `null`:
// an estimate is never shown as the provider's count, and an unknown is never shown as zero, as "no
// change" or as free.

import type { PriceSnapshot, RequestSummary } from './api.js';

/** How far an estimate was from the provider's count. */
export interface EstimateError {
  /** estimate - reported. Negative: the estimate was below the provider's count. */
  tokens: number;
  /** `tokens / reported`: a fraction of the provider's count, so 0.1 is 10%. */
  share: number;
}

export interface EstimateAudit {
  /** The size of the request as sent upstream, roughly bytes ÷ 4. */
  rawTokens: number;
  /** The prediction made before the request ran. */
  predictedTokens: number;
  /** As the gateway named it: `bytes_per_4` or `provider_calibrated`. Another value is kept as sent. */
  method: string;
  /** True only for `provider_calibrated`. */
  calibrated: boolean;
  /** Earlier measured requests of the same key, connection, upstream model and size band behind the prediction. */
  priorSamples: number;
  /** What the provider counted; `null` until it did. A count of 0 is a response without usage and reads as `null`. Never filled in from an estimate. */
  reportedTokens: number | null;
  /** The prediction against the provider's count; `null` until the provider counted. */
  predictedError: EstimateError | null;
  /**
   * The raw estimate against the provider's count; `null` until the provider counted, and when the
   * prediction is the raw estimate itself (one error, not two).
   */
  rawError: EstimateError | null;
}

export interface CacheAudit {
  /** The gateway's heuristic classification, as sent. Never proof of why the provider wrote the cache. */
  reason: string;
  largeWrite: boolean;
  /** Start to start, in milliseconds; `null` with no earlier request. */
  previousGapMs: number | null;
  /** `null` is unknown: never read it as the same connection. */
  connectionChanged: boolean | null;
  /** Signed; negative when the conversation shrank. `null`: nothing to compare with. */
  messageCountDelta: number | null;
  inputTokensDelta: number | null;
  /** Tokens written per lifetime. `null`: the provider reported no such figure. `0`: it reported none written. */
  writes: { fiveMinutes: number | null; oneHour: number | null; unspecified: number | null };
}

export type PriceRateId = 'input' | 'output' | 'cache_read' | 'cache_write_5m' | 'cache_write_1h';

export interface PriceRate {
  id: PriceRateId;
  /** US dollars per million tokens: the snapshot's microdollars per million tokens ÷ 1,000,000. */
  usdPerMtok: number;
}

export type PriceAudit =
  /** The rates the request's cost was computed from. */
  | { kind: 'snapshot'; pattern: string; revision: string; rates: PriceRate[] }
  /** A replayed response used no provider tokens: nothing was priced. */
  | { kind: 'replayed' }
  /** Costed by a gateway that kept no snapshot. The cost stands as recorded; the rates behind it are unknown. */
  | { kind: 'unrecorded' }
  /** No price was applied. The cost is unknown, which is not zero. */
  | { kind: 'unpriced' };

export interface RequestAudit {
  estimate: EstimateAudit | null;
  cache: CacheAudit | null;
  /** `null` while the request is still streaming: its price settles with the response. */
  price: PriceAudit | null;
}

const CALIBRATED = 'provider_calibrated';
const MICRODOLLARS_PER_DOLLAR = 1_000_000;

function distance(estimate: number, reported: number | null): EstimateError | null {
  if (reported === null) return null;
  const tokens = estimate - reported;
  return { tokens, share: tokens / reported };
}

function estimateOf(r: RequestSummary): EstimateAudit | null {
  const e = r.optimization?.input_estimate;
  if (!e) return null;
  // The gateway counts a provider count of 0 as unmeasured (a response without usage), and so do its stats:
  // only a positive count is a measurement, so an error always has a count to divide by.
  const reported = e.reported_tokens || null;
  return {
    rawTokens: e.raw_tokens,
    predictedTokens: e.tokens,
    method: e.method,
    calibrated: e.method === CALIBRATED,
    priorSamples: e.calibration_samples,
    reportedTokens: reported,
    predictedError: distance(e.tokens, reported),
    rawError: e.tokens === e.raw_tokens ? null : distance(e.raw_tokens, reported),
  };
}

function cacheOf(r: RequestSummary): CacheAudit | null {
  const c = r.optimization?.provider_cache;
  if (!c) return null;
  return {
    reason: c.reason,
    largeWrite: c.large_write,
    previousGapMs: c.previous_gap_ms ?? null,
    connectionChanged: c.connection_changed ?? null,
    messageCountDelta: c.message_count_delta ?? null,
    inputTokensDelta: c.input_tokens_delta ?? null,
    writes: {
      fiveMinutes: c.cache_write_5m_tokens ?? null,
      oneHour: c.cache_write_1h_tokens ?? null,
      unspecified: c.cache_write_unspecified_tokens ?? null,
    },
  };
}

function ratesOf(p: PriceSnapshot): PriceRate[] {
  const usd = (microdollarsPerMtok: number) => microdollarsPerMtok / MICRODOLLARS_PER_DOLLAR;
  return [
    { id: 'input', usdPerMtok: usd(p.input_per_mtok) },
    { id: 'output', usdPerMtok: usd(p.output_per_mtok) },
    { id: 'cache_read', usdPerMtok: usd(p.cache_read_per_mtok) },
    { id: 'cache_write_5m', usdPerMtok: usd(p.cache_write_5m_per_mtok) },
    { id: 'cache_write_1h', usdPerMtok: usd(p.cache_write_1h_per_mtok) },
  ];
}

function priceOf(r: RequestSummary): PriceAudit | null {
  const snapshot = r.optimization?.price;
  if (snapshot) {
    return { kind: 'snapshot', pattern: snapshot.pattern, revision: snapshot.revision, rates: ratesOf(snapshot) };
  }
  if (r.status === 'pending') return null;
  if (r.optimization && r.optimization.delivery !== 'upstream') return { kind: 'replayed' };
  // A cost of exactly 0 is a cost; only a missing one is unpriced.
  return r.cost_microdollars == null ? { kind: 'unpriced' } : { kind: 'unrecorded' };
}

/**
 * What the gateway recorded to audit one request. A row from a gateway that predates a field has
 * `null` for it, never a zero or a default. Reads the request without changing or cloning it, so a
 * frozen snapshot or a Svelte reactive proxy both work.
 */
export function requestAudit(r: RequestSummary): RequestAudit {
  return { estimate: estimateOf(r), cache: cacheOf(r), price: priceOf(r) };
}
