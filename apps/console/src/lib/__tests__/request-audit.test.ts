// View logic behind a request's audit: input estimate, cache write diagnostic and price snapshot
// (src/lib/request-audit.ts). Each test names the wrong implementation it defeats.

import { describe, it, expect } from 'vitest';
import en from '../../../messages/en.json';
import ptBR from '../../../messages/pt-BR.json';
import type { CacheDiagnostic, InputEstimate, OptimizationReport, PriceSnapshot, RequestSummary } from '../api';
import { requestAudit } from '../request-audit';

const request = (extra: Partial<RequestSummary> = {}): RequestSummary => ({
  request_id: 'r',
  model: 'claude-sonnet-5',
  api_type: 'anthropic',
  status: 'completed',
  connection_id: 'c1',
  started_at_ms: 0,
  duration_ms: 1,
  ...extra,
});

const report = (extra: Partial<OptimizationReport> = {}): OptimizationReport => ({
  delivery: 'upstream',
  cache: null,
  cache_bypass_reason: null,
  dedup: null,
  dedup_wait_ms: null,
  compression: null,
  summary: null,
  ...extra,
});

// A calibrated prediction that ran 10% high against a provider count of 25,000, from a raw estimate 20% low.
const estimate = (extra: Partial<InputEstimate> = {}): InputEstimate => ({
  raw_tokens: 20_000,
  tokens: 27_500,
  method: 'provider_calibrated',
  calibration_samples: 41,
  reported_tokens: 25_000,
  ratio: 1.25,
  ...extra,
});

const diagnostic = (extra: Partial<CacheDiagnostic> = {}): CacheDiagnostic => ({
  previous_gap_ms: 312_000,
  connection_changed: false,
  message_count_delta: 2,
  input_tokens_delta: 3_200,
  reason: 'compatible_with_expiry',
  large_write: false,
  cache_write_5m_tokens: 12_000,
  cache_write_1h_tokens: 30_000,
  cache_write_unspecified_tokens: 6_000,
  ...extra,
});

// A Sonnet-class list price in microdollars per million tokens: $3 in, $15 out, reads at 0.1x, writes at 1.25x and 2x.
const snapshot: PriceSnapshot = {
  pattern: 'claude-sonnet-5-*',
  input_per_mtok: 3_000_000,
  output_per_mtok: 15_000_000,
  cache_read_per_mtok: 300_000,
  cache_write_5m_per_mtok: 3_750_000,
  cache_write_1h_per_mtok: 6_000_000,
  revision: 'ttl-v1:9f3c1a77b2d04e58',
};

// Svelte hands a component a deep reactive proxy: every nested object is a proxy too.
const reactive = <T extends object>(value: T): T =>
  new Proxy(value, {
    get(target, key, receiver) {
      const v = Reflect.get(target, key, receiver);
      return v && typeof v === 'object' ? reactive(v) : v;
    },
  });

const deepFreeze = <T extends object>(value: T): T => {
  for (const v of Object.values(value)) if (v && typeof v === 'object') deepFreeze(v);
  return Object.freeze(value);
};

describe('a row recorded before the audit fields existed', () => {
  // Wrong impl: filling an estimate or a diagnostic with zeros and "same connection" for a row that carries
  // none, so an old request reads as a measured one with no error.
  it('has no estimate and no cache diagnostic, whether the report is missing, null or old', () => {
    for (const r of [request(), request({ optimization: null }), request({ optimization: report() })]) {
      const audit = requestAudit(r);
      expect(audit.estimate).toBeNull();
      expect(audit.cache).toBeNull();
    }
  });

  // Wrong impl: pricing the old row with today's rates, or showing it as free. A recorded cost stands with its
  // rates unknown; a missing cost is unpriced, and neither is a price.
  it('is never repriced: a cost without a snapshot is unrecorded, no cost is unpriced', () => {
    expect(requestAudit(request({ cost_microdollars: 12_336 })).price).toEqual({ kind: 'unrecorded' });
    expect(requestAudit(request({ cost_microdollars: null })).price).toEqual({ kind: 'unpriced' });
    expect(requestAudit(request()).price).toEqual({ kind: 'unpriced' });
  });

  // Wrong impl: `!cost_microdollars`, which reads a recorded cost of exactly 0 as no cost at all.
  it('reads a recorded cost of zero as a cost', () => {
    expect(requestAudit(request({ cost_microdollars: 0 })).price).toEqual({ kind: 'unrecorded' });
  });
});

describe('the price of a request that was not billed', () => {
  // Wrong impl: calling a request that is still streaming "unpriced": its price settles with the response.
  it('has no verdict while the request is pending', () => {
    expect(requestAudit(request({ status: 'pending' })).price).toBeNull();
  });

  // Wrong impl: a replay shown as unpriced (cost unknown) or given rates: it used no provider tokens.
  it('names a replayed response as not priced', () => {
    for (const delivery of ['response_cache', 'deduplicated'] as const) {
      expect(requestAudit(request({ optimization: report({ delivery }) })).price).toEqual({ kind: 'replayed' });
    }
  });

  // Wrong impl: an estimate standing in for usage, so a request nobody counted shows a billed input or rates.
  it('never turns an estimate into the provider count or a price', () => {
    const audit = requestAudit(
      request({
        input_tokens: null,
        cost_microdollars: null,
        optimization: report({ input_estimate: estimate({ reported_tokens: null, ratio: null }) }),
      }),
    );

    expect(audit.estimate).toMatchObject({ predictedTokens: 27_500, reportedTokens: null });
    expect(audit.price).toEqual({ kind: 'unpriced' });
  });
});

describe('the input estimate', () => {
  const audited = (e: InputEstimate) => requestAudit(request({ optimization: report({ input_estimate: e }) })).estimate;

  // Wrong impl: error = predicted - (reported ?? 0), which reports the whole prediction as error for a request
  // the provider never counted.
  it('has no provider count and no error until the provider counted', () => {
    expect(audited(estimate({ reported_tokens: null, ratio: null }))).toEqual({
      rawTokens: 20_000,
      predictedTokens: 27_500,
      method: 'provider_calibrated',
      calibrated: true,
      priorSamples: 41,
      reportedTokens: null,
      predictedError: null,
      rawError: null,
    });
  });

  // Wrong impl: the error taken against the prediction rather than the provider count, an absolute value that
  // loses the direction, or a share of the estimate instead of the count.
  it('measures the signed error of the prediction and of the raw estimate against the provider count', () => {
    // 27,500 - 25,000 = +2,500, which is +10% of 25,000. 20,000 - 25,000 = -5,000, which is -20%.
    const a = audited(estimate());

    expect(a?.reportedTokens).toBe(25_000);
    expect(a?.predictedError).toEqual({ tokens: 2_500, share: 0.1 });
    expect(a?.rawError).toEqual({ tokens: -5_000, share: -0.2 });
  });

  // Wrong impl: showing a provider count of 0 as a measurement, with an error of the whole estimate (or a share
  // of Infinity from dividing by it), while the gateway's own stats leave that row out as unmeasured.
  it('reads a provider count of zero as unmeasured, as the gateway does', () => {
    const a = audited(
      estimate({ raw_tokens: 12, tokens: 12, method: 'bytes_per_4', calibration_samples: 0, reported_tokens: 0, ratio: null }),
    );

    expect(a).toMatchObject({ rawTokens: 12, predictedTokens: 12, reportedTokens: null, predictedError: null, rawError: null });
  });

  // Wrong impl: `raw_tokens || null`, which hides the estimate of an empty request as if none was made.
  it('keeps an estimate of zero tokens as an estimate', () => {
    const a = audited(
      estimate({ raw_tokens: 0, tokens: 0, method: 'bytes_per_4', calibration_samples: 0, reported_tokens: null, ratio: null }),
    );

    expect(a).toMatchObject({ rawTokens: 0, predictedTokens: 0, reportedTokens: null });
  });

  // Wrong impl: the same error shown twice for a fallback prediction, which is the raw estimate itself.
  it('reports one error for a fallback prediction', () => {
    const a = audited(estimate({ tokens: 20_000, method: 'bytes_per_4', calibration_samples: 3 }));

    expect(a).toMatchObject({
      calibrated: false,
      priorSamples: 3,
      predictedError: { tokens: -5_000, share: -0.2 },
      rawError: null,
    });
  });

  // Wrong impl: every method but the fallback read as calibrated, so a newer gateway's method claims calibration.
  it('calls only provider_calibrated calibrated, and keeps another method as sent', () => {
    expect(audited(estimate({ method: 'provider_calibrated' }))?.calibrated).toBe(true);
    expect(audited(estimate({ method: 'bytes_per_4' }))?.calibrated).toBe(false);
    expect(audited(estimate({ method: 'exact_tokenizer' }))).toMatchObject({ calibrated: false, method: 'exact_tokenizer' });
  });
});

describe('the cache write diagnostic', () => {
  const audited = (c: CacheDiagnostic) => requestAudit(request({ optimization: report({ provider_cache: c }) })).cache;

  // Wrong impl: `?? 0` or `?? false` on the unknowns, which turns "no previous request" into a 0 ms gap, an unknown
  // connection into "same connection", and a TTL part the provider never reported into 0 tokens written.
  it('keeps every unknown as null', () => {
    const first = diagnostic({
      reason: 'first_observation',
      previous_gap_ms: null,
      connection_changed: null,
      message_count_delta: null,
      input_tokens_delta: null,
      cache_write_5m_tokens: null,
      cache_write_1h_tokens: null,
      cache_write_unspecified_tokens: 48_000,
    });

    expect(audited(first)).toEqual({
      reason: 'first_observation',
      largeWrite: false,
      previousGapMs: null,
      connectionChanged: null,
      messageCountDelta: null,
      inputTokensDelta: null,
      writes: { fiveMinutes: null, oneHour: null, unspecified: 48_000 },
    });
  });

  // Wrong impl: `||` fallbacks, which turn a reported 0 or false into null: "reported none" read as "not reported".
  it('keeps a reported zero and a reported false apart from unknown', () => {
    const reported = diagnostic({
      previous_gap_ms: 0,
      connection_changed: false,
      message_count_delta: 0,
      input_tokens_delta: 0,
      cache_write_5m_tokens: 0,
      cache_write_1h_tokens: 0,
      cache_write_unspecified_tokens: 0,
    });

    expect(audited(reported)).toMatchObject({
      previousGapMs: 0,
      connectionChanged: false,
      messageCountDelta: 0,
      inputTokensDelta: 0,
      writes: { fiveMinutes: 0, oneHour: 0, unspecified: 0 },
    });
  });

  // Wrong impl: Math.abs on the deltas, which hides that the conversation shrank, the usual cause of a rewrite;
  // or swapping the 5-minute and 1-hour parts, which are priced 1.25x and 2x.
  it('keeps the sign of the deltas and the 5-minute, 1-hour and unspecified parts apart', () => {
    const shrank = diagnostic({ reason: 'context_shrank', message_count_delta: -4, input_tokens_delta: -48_000, large_write: true });

    expect(audited(shrank)).toMatchObject({
      largeWrite: true,
      messageCountDelta: -4,
      inputTokensDelta: -48_000,
      writes: { fiveMinutes: 12_000, oneHour: 30_000, unspecified: 6_000 },
    });
  });

  // Wrong impl: a reason from a newer gateway replaced by a default, so it reads as a cause the gateway never named.
  it('keeps a reason it does not know, as sent', () => {
    expect(audited(diagnostic({ reason: 'prefix_edited_by_hook' }))?.reason).toBe('prefix_edited_by_hook');
  });
});

describe('the price snapshot', () => {
  const ratesOf = (price: PriceSnapshot) => {
    const audit = requestAudit(request({ cost_microdollars: 1, optimization: report({ price }) })).price;
    return audit?.kind === 'snapshot' ? audit.rates.map((rate) => [rate.id, rate.usdPerMtok]) : null;
  };

  // Wrong impl: reading microdollars per million tokens as microdollars per token or per thousand, or mixing up
  // the five rates (the two write rates differ, so a swap shows).
  it('converts microdollars per million tokens to dollars per million tokens, each rate under its own name', () => {
    // 3,000,000 microdollars per million tokens is $3 per million tokens.
    expect(ratesOf(snapshot)).toEqual([
      ['input', 3],
      ['output', 15],
      ['cache_read', 0.3],
      ['cache_write_5m', 3.75],
      ['cache_write_1h', 6],
    ]);
  });

  // Wrong impl: rounding a rate to whole cents, which shows a $0.1875 write rate as $0.19.
  it('keeps a rate finer than a cent', () => {
    expect(ratesOf({ ...snapshot, input_per_mtok: 150_000, cache_write_5m_per_mtok: 187_500 })).toEqual([
      ['input', 0.15],
      ['output', 15],
      ['cache_read', 0.3],
      ['cache_write_5m', 0.1875],
      ['cache_write_1h', 6],
    ]);
  });

  // Wrong impl: dropping the matched pattern or the revision, the two facts that let a cost be audited later.
  it('names the matched pattern and the revision it was costed with', () => {
    const audit = requestAudit(request({ cost_microdollars: 1, optimization: report({ price: snapshot }) })).price;

    expect(audit).toMatchObject({ kind: 'snapshot', pattern: 'claude-sonnet-5-*', revision: 'ttl-v1:9f3c1a77b2d04e58' });
  });
});

describe('reading a recorded request', () => {
  const recorded = () =>
    request({
      cost_microdollars: 9_900,
      optimization: report({ input_estimate: estimate(), provider_cache: diagnostic(), price: { ...snapshot } }),
    });

  // Wrong impl: converting the rates in place, which rewrites the snapshot the row recorded; writing to a frozen
  // object throws in strict mode, so this fails loudly.
  it('leaves the recorded snapshot, estimate and diagnostic untouched', () => {
    const frozen = deepFreeze(recorded());
    const before = JSON.stringify(frozen);

    expect(requestAudit(frozen).price).toMatchObject({ kind: 'snapshot' });
    expect(JSON.stringify(frozen)).toBe(before);
  });

  // Wrong impl: copying the request with structuredClone, which a Svelte reactive proxy refuses: the drawer would
  // fail with "The object can not be cloned" on every request it opens.
  it('reads a reactive proxy without cloning it', () => {
    expect(requestAudit(reactive(recorded()))).toMatchObject({
      estimate: { rawTokens: 20_000, predictedTokens: 27_500 },
      cache: { reason: 'compatible_with_expiry' },
      price: { kind: 'snapshot', pattern: 'claude-sonnet-5-*' },
    });
  });
});

describe('the wording of a cache write reason', () => {
  const locales: Record<string, Record<string, string>> = { en, 'pt-BR': ptBR };
  // The reasons the gateway sends, from its contract: a closed set with one label each.
  const reasons = [
    'first_observation',
    'account_changed',
    'concurrent_request',
    'compatible_with_expiry',
    'context_shrank',
    'new_content',
    'unexplained_prefix_or_parallel_change',
    'untracked_session',
  ];

  // Wrong impl: a reason with no label in one language, which the drawer then shows as raw snake_case.
  it.each(Object.keys(locales))('has a label for every reason in %s', (locale) => {
    for (const reason of reasons) expect(locales[locale][`eff_cd_reason_${reason}`], reason).toMatch(/\S/);
  });

  // Wrong impl: a label that states timing as the cause ("The cache expired"), or a reason shown without saying
  // it is a heuristic: a long gap makes expiry possible, never certain.
  it('says the entry may have expired and never that it did, and calls the reason a heuristic', () => {
    expect(en.eff_cd_reason_compatible_with_expiry).toMatch(/\bmay\b/);
    expect(ptBR.eff_cd_reason_compatible_with_expiry).toMatch(/\bpode\b/);
    expect(en.eff_cd_reason).toMatch(/heuristic/i);
    expect(ptBR.eff_cd_reason).toMatch(/heur[ií]stica/i);
    expect(en.eff_cw_reasons).toMatch(/heuristic/i);
    expect(ptBR.eff_cw_reasons).toMatch(/heur[ií]stica/i);
  });
});
