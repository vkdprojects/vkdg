import type { RequestSummary } from '$lib/api.js';
import { formatNumber, formatSigned, formatSignedPercent } from '$lib/format.js';
import { m } from '$lib/paraglide/messages.js';
import type { EstimateError } from '$lib/request-audit.js';

/** Localized usage; each absent metric stays distinct from a reported numeric zero. */
export function fmtTokens(r: RequestSummary): string {
  return m.request_tokens_value({
    input: r.input_tokens == null ? m.request_metric_unavailable() : formatNumber(r.input_tokens),
    output: r.output_tokens == null ? m.request_metric_unavailable() : formatNumber(r.output_tokens),
  });
}

/** USD from microdollars; an explicit localized empty value when no price was reported. */
export function fmtCost(micro: number | null | undefined): string {
  if (micro == null) return m.request_metric_unavailable();
  const usd = micro / 1_000_000;
  return `$${usd < 0.01 ? usd.toFixed(6) : usd.toFixed(4)}`;
}

/** "21,904 tokens". */
export const fmtTokenCount = (n: number): string => m.eff_est_tokens({ n: formatNumber(n) });

/** An estimate's error against the provider's count, e.g. "-1.2% (-254 tokens)". */
export function fmtEstimateError(e: EstimateError): string {
  const tokens = m.eff_est_tokens({ n: formatSigned(e.tokens) });
  return m.eff_est_error_value({ share: formatSignedPercent(e.share), tokens });
}

/** A change since the previous request, signed. A dash when there was nothing to compare with: unknown is not "no change". */
export const fmtChange = (n: number | null): string => (n === null ? m.common_none() : formatSigned(n));
