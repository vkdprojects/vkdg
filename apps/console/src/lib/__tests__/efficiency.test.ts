// View logic for efficiency settings and measurements (src/lib/efficiency.ts).
// Each test names the wrong implementation it defeats.

import { describe, it, expect } from 'vitest';
import type { EfficiencyConfig, OptimizationReport, RequestSummary } from '../api';
import {
  NUMBER_FIELDS,
  compressionMode,
  compressionShare,
  draftChanged,
  draftIssues,
  draftToConfig,
  enabledFeatures,
  parseCount,
  parsePatternList,
  provenance,
  scaleBytes,
  settingsFromConflict,
  tenantsOf,
  toDraft,
} from '../efficiency';

// The gateway's defaults, as the gateway sends them: a field that holds its default is left out of its
// JSON, so none of the round-two fields (warm-up, shadow, duplicate pointers, replay list) is here.
const config: EfficiencyConfig = {
  response_cache: { enabled: false, path: null, ttl_secs: 300, max_entries: 1000, max_body_bytes: 1_048_576, max_bytes: 16_777_216 },
  dedup: { enabled: false, wait_timeout_ms: 30_000, max_in_flight: 1024, max_response_bytes: 1_048_576 },
  compression: { enabled: false, min_chars: 500, max_state_entries: 1024, max_state_bytes: 16_777_216, state_ttl_secs: 3600 },
  compaction: {
    enabled: false,
    trigger_tokens: 24_000,
    target_tokens: 16_000,
    keep_recent_turns: 4,
    strategy: 'truncate',
    summary: { model: '', max_tokens: 2048, timeout_ms: 15_000, max_input_bytes: 131_072, max_concurrent: 1 },
  },
};

// A policy carrying every round-two field, as the gateway sends it once they differ from the defaults.
const full: EfficiencyConfig = {
  ...config,
  response_cache: { ...config.response_cache, enabled: true, unset_temperature_models: ['claude-sonnet-5-*', 'gpt-5*'] },
  compression: { ...config.compression, enabled: true, shadow: true, dedupe_results: true, dedupe_min_chars: 4_000 },
  prefix_warmup: { enabled: true, min_tokens: 50_000, max_wait_ms: 8_000, max_in_flight: 64 },
};

// The same fields present but at their defaults, as a gateway that always wrote them would send them.
const explicit: EfficiencyConfig = {
  ...config,
  response_cache: { ...config.response_cache, unset_temperature_models: [] },
  compression: { ...config.compression, shadow: false, dedupe_results: false, dedupe_min_chars: 2_000 },
  prefix_warmup: { enabled: false, min_tokens: 30_000, max_wait_ms: 20_000, max_in_flight: 256 },
};

// Svelte hands the form a deep reactive proxy: every nested object and array is a proxy too.
const reactive = <T extends object>(value: T): T =>
  new Proxy(value, {
    get(target, key, receiver) {
      const v = Reflect.get(target, key, receiver);
      return v && typeof v === 'object' ? reactive(v) : v;
    },
  });

const LIST = 'response_cache.unset_temperature_models';

describe('the policy draft', () => {
  // Wrong impl: a form that drops, retypes or renames a field on the way through (a null path becoming '',
  // numbers left as strings), so saving an untouched form would change the policy.
  it('round-trips the live policy unchanged and reports no change', () => {
    const draft = toDraft(config);

    expect(draftToConfig(config, draft)).toEqual(config);
    expect(draftChanged(config, draft)).toBe(false);
    expect(draftIssues(draft)).toEqual([]);
  });

  // Refutes cloning the base with structuredClone: the form passes a Svelte reactive
  // proxy, which structuredClone rejects, so Apply failed with "The object can not be cloned".
  it('builds the config from a reactive proxy of the live settings', () => {
    const proxied = new Proxy(config, {});
    expect(() => structuredClone(proxied)).toThrow();
    expect(draftToConfig(proxied, toDraft(config))).toEqual(config);
  });

  // Wrong impl: an edit that lands on the wrong field, or that leaves the rest of the policy changed.
  it('applies an edit to its own field only, trimming text', () => {
    const draft = toDraft(config);
    draft.numbers['response_cache.ttl_secs'] = ' 120 ';
    draft.numbers['compaction.summary.max_concurrent'] = '4';
    draft.response_cache.enabled = true;
    draft.response_cache.path = '  /var/lib/vkdg/cache.db ';
    draft.compaction.enabled = true;
    draft.compaction.strategy = 'summarize';
    draft.compaction.model = ' claude-haiku-4-5 ';

    expect(draftChanged(config, draft)).toBe(true);
    expect(draftIssues(draft)).toEqual([]);
    expect(draftToConfig(config, draft)).toEqual({
      ...config,
      response_cache: { ...config.response_cache, enabled: true, path: '/var/lib/vkdg/cache.db', ttl_secs: 120 },
      compaction: {
        ...config.compaction,
        enabled: true,
        strategy: 'summarize',
        summary: { ...config.compaction.summary, model: 'claude-haiku-4-5', max_concurrent: 4 },
      },
    });
  });

  // Wrong impl: a blank path sent as "" (the gateway refuses an empty path) instead of "keep it in memory".
  it('sends a blank storage path as null', () => {
    const draft = toDraft({ ...config, response_cache: { ...config.response_cache, path: '/tmp/c.db' } });
    draft.response_cache.path = '   ';

    expect(draftToConfig(config, draft).response_cache.path).toBeNull();
  });

  // Wrong impl: the form edits a value the draft never reads back, or the bounds drift from the gateway's.
  it('knows every integer field of the policy, and only those', () => {
    const leaves = (node: unknown, path = ''): string[] =>
      node && typeof node === 'object'
        ? Object.entries(node).flatMap(([key, value]) => leaves(value, path ? `${path}.${key}` : key))
        : typeof node === 'number'
          ? [path]
          : [];

    expect(NUMBER_FIELDS.map((f) => f.path).sort()).toEqual(leaves(full).sort());
  });

  // Wrong impl: a missing field shown as "undefined" or 0, so saving the form would write a bad value
  // into a field the gateway left out because it holds its default.
  it('shows the gateway default for each field the gateway left out', () => {
    const draft = toDraft(config);

    expect(draft.numbers).toMatchObject({
      'compression.dedupe_min_chars': '2000',
      'prefix_warmup.min_tokens': '30000',
      'prefix_warmup.max_wait_ms': '20000',
      'prefix_warmup.max_in_flight': '256',
    });
    expect(draft.prefix_warmup).toEqual({ enabled: false });
    expect(draft.compression).toEqual({ enabled: false, shadow: false, dedupe_results: false });
    expect(draft.response_cache.unset_temperature_models).toBe('');
  });

  // Wrong impl: a form that drops or retypes a round-two field on the way through (the list flattened, a
  // section rebuilt without its numbers), or one that clones with structuredClone, which a Svelte reactive
  // proxy defeats.
  it('round-trips a policy that carries every round-two field, through a deep reactive proxy', () => {
    expect(() => structuredClone(reactive(full))).toThrow();
    const draft = toDraft(reactive(full));

    expect(draft.response_cache.unset_temperature_models).toBe('claude-sonnet-5-*\ngpt-5*');
    expect(draftToConfig(reactive(full), draft)).toEqual(full);
    expect(draftChanged(full, draft)).toBe(false);
    expect(draftIssues(draft)).toEqual([]);
  });

  // Wrong impl: a form that writes the default into a field the gateway left out (an older gateway refuses
  // the unknown key), or one that deletes a default-valued field the live policy did carry.
  it('sends back exactly the round-two fields the live policy had', () => {
    const untouched = draftToConfig(config, toDraft(config));

    expect(untouched).not.toHaveProperty('prefix_warmup');
    expect(untouched.compression).not.toHaveProperty('shadow');
    expect(untouched.compression).not.toHaveProperty('dedupe_results');
    expect(untouched.compression).not.toHaveProperty('dedupe_min_chars');
    expect(untouched.response_cache).not.toHaveProperty('unset_temperature_models');
    expect(draftToConfig(explicit, toDraft(explicit))).toEqual(explicit);
  });

  // Wrong impl: an edit of a round-two field landing on another field, a half-written warm-up section, or a
  // pattern list sent as typed (blanks and blank lines included).
  it('applies an edit of the round-two fields to those fields only', () => {
    const draft = toDraft(config);
    draft.prefix_warmup.enabled = true;
    draft.numbers['prefix_warmup.min_tokens'] = ' 50000 ';
    draft.compression.shadow = true;
    draft.compression.dedupe_results = true;
    draft.numbers['compression.dedupe_min_chars'] = '4000';
    draft.response_cache.unset_temperature_models = '  claude-sonnet-5-*  \r\n\r\ngpt-5*\n';

    expect(draftChanged(config, draft)).toBe(true);
    expect(draftIssues(draft)).toEqual([]);
    expect(draftToConfig(config, draft)).toEqual({
      ...config,
      response_cache: { ...config.response_cache, unset_temperature_models: ['claude-sonnet-5-*', 'gpt-5*'] },
      compression: { ...config.compression, shadow: true, dedupe_results: true, dedupe_min_chars: 4_000 },
      prefix_warmup: { enabled: true, min_tokens: 50_000, max_wait_ms: 20_000, max_in_flight: 256 },
    });
  });

  // Wrong impl: clearing a field the live policy carried leaves the old value behind.
  it('writes a round-two field back to its default when the live policy carried it', () => {
    const draft = toDraft(full);
    draft.prefix_warmup.enabled = false;
    draft.compression.shadow = false;
    draft.compression.dedupe_results = false;
    draft.response_cache.unset_temperature_models = '';
    const sent = draftToConfig(full, draft);

    expect(sent.prefix_warmup).toEqual({ enabled: false, min_tokens: 50_000, max_wait_ms: 8_000, max_in_flight: 64 });
    expect(sent.compression).toMatchObject({ shadow: false, dedupe_results: false, dedupe_min_chars: 4_000 });
    expect(sent.response_cache.unset_temperature_models).toEqual([]);
  });

  // Wrong impl: rebuilding the policy from the fields the form models, which loses whatever a newer gateway added.
  it('keeps fields it does not know, in every section', () => {
    const future = JSON.parse(JSON.stringify(full));
    future.response_cache.future_flag = true;
    future.compression.future_limits = { depth: 2 };
    future.prefix_warmup.future_mode = 'eager';
    future.future_section = { a: 1 };

    expect(draftToConfig(reactive(future), toDraft(future))).toEqual(future);
  });
});

describe('draft validation', () => {
  const issueFor = (path: string, value: string) => {
    const draft = toDraft(config);
    draft.numbers[path] = value;
    return draftIssues(draft).filter((i) => i.path === path);
  };

  // Wrong impl: Number('') === 0 or parseInt('12abc') === 12 accepted as typed.
  it.each([
    ['empty', ''],
    ['fraction', '1.5'],
    ['trailing text', '12abc'],
    ['negative', '-3'],
    ['exponent', '1e3'],
    ['sixteen digits', '1000000000000000'],
  ])('refuses %s as a whole number', (_name, text) => {
    expect(issueFor('response_cache.ttl_secs', text)).toEqual([{ path: 'response_cache.ttl_secs', kind: 'integer' }]);
  });

  // Wrong impl: an off-by-one at either end of a bound, or a bound the gateway does not have.
  it.each([
    ['response_cache.ttl_secs', '0', 'range'],
    ['response_cache.ttl_secs', '1', null],
    ['response_cache.ttl_secs', '86400', null],
    ['response_cache.ttl_secs', '86401', 'range'],
    ['dedup.wait_timeout_ms', '120001', 'range'],
    ['compression.min_chars', '499', 'range'],
    ['compression.min_chars', '500', null],
    ['compression.min_chars', '99999999', null],
    ['compaction.keep_recent_turns', '1001', 'range'],
    ['compaction.summary.max_concurrent', '17', 'range'],
    ['compaction.summary.max_concurrent', '16', null],
    ['compression.dedupe_min_chars', '499', 'range'],
    ['compression.dedupe_min_chars', '500', null],
    ['compression.dedupe_min_chars', '1000000', null],
    ['compression.dedupe_min_chars', '1000001', 'range'],
    ['prefix_warmup.min_tokens', '999', 'range'],
    ['prefix_warmup.min_tokens', '1000', null],
    ['prefix_warmup.min_tokens', '1000000', null],
    ['prefix_warmup.min_tokens', '1000001', 'range'],
    ['prefix_warmup.max_wait_ms', '99', 'range'],
    ['prefix_warmup.max_wait_ms', '100', null],
    ['prefix_warmup.max_wait_ms', '120000', null],
    ['prefix_warmup.max_wait_ms', '120001', 'range'],
    ['prefix_warmup.max_in_flight', '0', 'range'],
    ['prefix_warmup.max_in_flight', '100000', null],
    ['prefix_warmup.max_in_flight', '100001', 'range'],
  ])('%s = %s: %s', (path, text, kind) => {
    const issues = issueFor(path, text);

    expect(issues.map((i) => i.kind)).toEqual(kind ? [kind] : []);
  });

  // Wrong impl: the relations between fields skipped, which the gateway would only refuse after the click.
  it('refuses an entry larger than the whole cache and a target not below the trigger', () => {
    const draft = toDraft(config);
    draft.numbers['response_cache.max_body_bytes'] = '20000000';
    draft.numbers['compaction.target_tokens'] = '24000';

    expect(draftIssues(draft)).toEqual([
      { path: 'response_cache.max_body_bytes', kind: 'order' },
      { path: 'compaction.target_tokens', kind: 'order' },
    ]);
  });

  // Wrong impl: a summarizer with no model (or a pattern) accepted while enabled, or demanded while it is off.
  it('needs one explicit model only when summarizing is enabled', () => {
    const draft = toDraft(config);
    draft.compaction.strategy = 'summarize';
    expect(draftIssues(draft)).toEqual([]);

    draft.compaction.enabled = true;
    for (const model of ['', '   ', 'claude-*', 'gpt-?']) {
      draft.compaction.model = model;
      expect(draftIssues(draft), JSON.stringify(model)).toEqual([{ path: 'compaction.summary.model', kind: 'model' }]);
    }
    draft.compaction.model = 'claude-haiku-4-5';
    expect(draftIssues(draft)).toEqual([]);
    draft.compaction.strategy = 'truncate';
    draft.compaction.model = '';
    expect(draftIssues(draft)).toEqual([]);
  });

  it.each([
    ['12', 12],
    [' 7 ', 7],
    ['007', 7],
    ['', null],
    ['1_000', null],
  ])('parseCount(%j) is %j', (text, expected) => {
    expect(parseCount(text)).toBe(expected);
  });

  const listIssues = (text: string) => {
    const draft = toDraft(config);
    draft.response_cache.unset_temperature_models = text;
    return draftIssues(draft);
  };

  // Wrong impl: patterns kept with their blanks or CRLF, or empty lines kept as empty patterns (the gateway
  // refuses an empty one).
  it('reads one pattern per line, trimmed, without the empty lines', () => {
    expect(parsePatternList(' claude-sonnet-5-* \r\n\n\t\ngpt-5*\r  ')).toEqual(['claude-sonnet-5-*', 'gpt-5*']);
    expect(parsePatternList('')).toEqual([]);
    expect(parsePatternList('  \n \r\n')).toEqual([]);
  });

  // Wrong impl: a limit of 31 or 33, or blank lines counted against it.
  it('allows 32 patterns and refuses the 33rd, counting only real patterns', () => {
    const lines = (n: number) => Array.from({ length: n }, (_, i) => `model-${i}`).join('\n');

    expect(listIssues(lines(32))).toEqual([]);
    expect(listIssues(`${lines(32)}\n\n   \n`)).toEqual([]);
    expect(listIssues(lines(33))).toEqual([{ path: LIST, kind: 'too_many', max: 32 }]);
  });

  // Wrong impl: a length in characters, so a long non-ASCII pattern passes here and is refused by the gateway.
  it('measures a pattern in bytes, as the gateway does', () => {
    const tooLong = [{ path: LIST, kind: 'too_long', max: 128 }];

    expect(listIssues('a'.repeat(128))).toEqual([]);
    expect(listIssues('a'.repeat(129))).toEqual(tooLong);
    expect(listIssues('é'.repeat(64))).toEqual([]);
    expect(listIssues('é'.repeat(65))).toEqual(tooLong);
  });

  // Wrong impl: the wildcard check made before trimming, or every pattern with a star in it refused.
  it('refuses a bare wildcard, which would replay every model, but not a specific pattern', () => {
    expect(listIssues('*')).toEqual([{ path: LIST, kind: 'wildcard' }]);
    expect(listIssues('  *  ')).toEqual([{ path: LIST, kind: 'wildcard' }]);
    expect(listIssues('claude-*\ngpt-5*')).toEqual([]);
  });

  // Wrong impl: refusing as soon as both switches are on (the gateway accepts that while compression is off,
  // so a valid save would be blocked), or never refusing it.
  it('refuses repeated-result pointers beside compaction only once compression is on', () => {
    const conflict = [{ path: 'compression.dedupe_results', kind: 'conflict' }];
    const draft = toDraft(config);
    draft.compression.dedupe_results = true;
    draft.compaction.enabled = true;
    expect(draftIssues(draft)).toEqual([]);

    draft.compression.enabled = true;
    expect(draftIssues(draft)).toEqual(conflict);
    draft.compaction.enabled = false;
    expect(draftIssues(draft)).toEqual([]);
    draft.compaction.enabled = true;
    draft.compression.dedupe_results = false;
    expect(draftIssues(draft)).toEqual([]);
  });

  // Wrong impl: whitespace-only edits counted as unsaved changes, or a real edit of the list missed.
  it('treats blanks around patterns and empty lines as no change, and a real edit as one', () => {
    const draft = toDraft(full);
    draft.response_cache.unset_temperature_models = ' claude-sonnet-5-* \n\n gpt-5* \n';
    expect(draftChanged(full, draft)).toBe(false);

    draft.response_cache.unset_temperature_models = 'claude-sonnet-5-*';
    expect(draftChanged(full, draft)).toBe(true);
  });
});

describe('enabledFeatures', () => {
  it('lists the switched-on features in display order', () => {
    const on: EfficiencyConfig = {
      ...config,
      compaction: { ...config.compaction, enabled: true },
      response_cache: { ...config.response_cache, enabled: true },
    };

    expect(enabledFeatures(config)).toEqual([]);
    expect(enabledFeatures(on)).toEqual(['response_cache', 'compaction']);
  });

  // Wrong impl: a warm-up the gateway runs missing from the list, so the dashboard would say everything is off.
  it('counts the prefix warm-up, between the deduplication and the compression', () => {
    const on: EfficiencyConfig = {
      ...config,
      dedup: { ...config.dedup, enabled: true },
      compression: { ...config.compression, enabled: true },
      prefix_warmup: { enabled: true, min_tokens: 30_000, max_wait_ms: 20_000, max_in_flight: 256 },
    };

    expect(enabledFeatures(on)).toEqual(['dedup', 'prefix_warmup', 'compression']);
    expect(enabledFeatures({ ...on, prefix_warmup: undefined })).toEqual(['dedup', 'compression']);
  });
});

describe('compressionMode', () => {
  // Wrong impl: "measuring" shown while compression is on (the shadow flag is ignored then), or an off
  // compression shown as measuring.
  it('says whether compression is off, only measuring, or applying', () => {
    expect(compressionMode({ enabled: false, shadow: false })).toBe('off');
    expect(compressionMode({ enabled: false, shadow: true })).toBe('measuring');
    expect(compressionMode({ enabled: true, shadow: true })).toBe('on');
    expect(compressionMode({ enabled: true, shadow: false })).toBe('on');
  });
});

const request = (extra: Partial<RequestSummary> = {}): RequestSummary => ({
  request_id: 'r',
  model: 'm',
  api_type: 'anthropic',
  status: 'completed',
  connection_id: null,
  started_at_ms: 0,
  duration_ms: 1,
  ...extra,
});

const report = {
  delivery: 'upstream' as const,
  cache: null,
  cache_bypass_reason: null,
  dedup: null,
  dedup_wait_ms: null,
  compression: null,
  summary: null,
};

describe('provenance', () => {
  // Wrong impl: inventing "upstream, nothing recorded" for a row the gateway wrote no efficiency data for.
  it('is null for a row with nothing recorded', () => {
    expect(provenance(request())).toBeNull();
  });

  // Wrong impl: a replay shown as a billable provider call, or the cache outcome lost.
  it('flags a replay as using no provider usage and keeps its outcomes', () => {
    const p = provenance(
      request({
        optimization: { ...report, delivery: 'response_cache', cache: 'hit' },
        input_tokens: null,
      }),
    );

    expect(p).toMatchObject({ delivery: 'response_cache', replayed: true, cache: { outcome: 'hit', bypassReason: null } });
    expect(provenance(request({ optimization: { ...report, cache: 'miss' } }))).toMatchObject({
      delivery: 'upstream',
      replayed: false,
    });
  });

  // Wrong impl: a saving that goes negative when the compressor grew the input, or bytes saved read as tokens.
  it('computes savings from before and after, never below zero', () => {
    const outcome = {
      strategy: 'tool_result',
      input_bytes_before: 10_000,
      input_bytes_after: 4_000,
      estimated_tokens_before: 2_500,
      estimated_tokens_after: 1_000,
      messages_before: 8,
      messages_after: 8,
      lossless: true,
      elapsed_us: 120,
    };
    const saved = provenance(request({ optimization: { ...report, compression: outcome } }));
    const grew = provenance(
      request({
        optimization: {
          ...report,
          compression: { ...outcome, input_bytes_after: 12_000, estimated_tokens_after: 3_000 },
        },
      }),
    );

    expect(saved?.compression).toMatchObject({ bytesSaved: 6_000, estimatedTokensSaved: 1_500 });
    expect(grew?.compression).toMatchObject({ bytesSaved: 0, estimatedTokensSaved: 0 });
  });

  // Wrong impl: a reused summary shown as spend, or a summary made for a replayed request hidden.
  it('marks a summary as spent only when it reached the model, even for a replay', () => {
    const summary = (status: string) => ({
      model: 'haiku',
      connection_id: 'c',
      status,
      input_tokens: 500,
      output_tokens: 50,
      cache_read_tokens: null,
      cache_write_tokens: null,
      cost_microdollars: 90,
      latency_ms: 700,
      error_code: null,
    });
    const spent = (status: string) =>
      provenance(request({ optimization: { ...report, delivery: 'response_cache', summary: summary(status) } }))?.summary?.spent;

    expect(['completed', 'failed', 'cached', 'skipped'].map(spent)).toEqual([true, true, false, false]);
  });

  // Wrong impl: showing the requested model when it is the same as the recorded one, or dropping a measured time.
  it('keeps measured times and the session, and names the requested model only when it differs', () => {
    const p = provenance(request({ ttfb_ms: 180, ttft_ms: 950, session_ref: '0123456789abcdef', model_requested: 'm' }));

    expect(p).toMatchObject({ ttfbMs: 180, ttftMs: 950, sessionRef: '0123456789abcdef', requestedModel: null });
    expect(provenance(request({ model_requested: 'alias' }))?.requestedModel).toBe('alias');
    expect(provenance(request({ ttfb_ms: 40 }))).toMatchObject({ ttfbMs: 40, ttftMs: null });
  });

  // Wrong impl: repeating the recorded model as an "upstream model", or losing the model a combo resolved to.
  it('names the upstream model only when a combo sent another one', () => {
    const upstream = (name: string | null | undefined) =>
      provenance(request({ optimization: { ...report, upstream_model: name } }))?.upstreamModel;

    expect(upstream('claude-haiku-5')).toBe('claude-haiku-5');
    expect(upstream('m')).toBeNull();
    expect(upstream(null)).toBeNull();
    expect(upstream(undefined)).toBeNull();
  });

  // Wrong impl: a wait invented for the request that sent first, or the outcome lost.
  it('keeps the warm-up outcome and its wait, and has none for a request the gate never saw', () => {
    const held = provenance(request({ optimization: { ...report, warmup: 'follower', warmup_wait_ms: 1_800 } }));

    expect(held?.warmup).toEqual({ outcome: 'follower', waitMs: 1_800 });
    expect(provenance(request({ optimization: { ...report, warmup: 'leader' } }))?.warmup).toEqual({
      outcome: 'leader',
      waitMs: null,
    });
    expect(provenance(request({ optimization: report }))?.warmup).toBeNull();
  });

  // Wrong impl: `applied: !!c.applied`, which reads a row from before shadow mode (it has no flag) as a
  // measurement, and a measurement as compression that happened.
  it('marks a shadow measurement as not applied, and a row from before shadow mode as applied', () => {
    const outcome = {
      strategy: 'tool_result',
      input_bytes_before: 10_000,
      input_bytes_after: 4_000,
      estimated_tokens_before: 2_500,
      estimated_tokens_after: 1_000,
      messages_before: 8,
      messages_after: 8,
      lossless: false,
      elapsed_us: 120,
    };
    const shadow = provenance(
      request({
        optimization: {
          ...report,
          compression: { ...outcome, applied: false, duplicate_results: 2, duplicate_bytes: 3_000 },
        },
      }),
    );
    const legacy = provenance(request({ optimization: { ...report, compression: outcome } }));

    expect(shadow?.compression).toMatchObject({
      applied: false,
      duplicateResults: 2,
      duplicateBytes: 3_000,
      bytesSaved: 6_000,
    });
    expect(legacy?.compression).toMatchObject({ applied: true, duplicateResults: 0, duplicateBytes: 0 });
  });

  // Wrong impl: a request-body row for every request, or sizes of 0 where the gateway recorded none.
  it('reports the request body encoding only when the client sent one', () => {
    const sent = (extra: Partial<OptimizationReport>) =>
      provenance(request({ optimization: { ...report, ...extra } }))?.requestBody;

    expect(sent({ request_encoding: 'gzip', request_wire_bytes: 120, request_decoded_bytes: 900 })).toEqual({
      encoding: 'gzip',
      wireBytes: 120,
      decodedBytes: 900,
    });
    expect(sent({ request_encoding: 'zstd' })).toEqual({ encoding: 'zstd', wireBytes: null, decodedBytes: null });
    expect(sent({ request_encoding: null })).toBeNull();
    expect(sent({})).toBeNull();
  });
});

describe('settingsFromConflict', () => {
  // Wrong impl: adopting a malformed answer as the live policy, which would then be edited and saved back.
  it('accepts the live settings and refuses every other shape', () => {
    const live = { revision: 9, source: 'admin', config };

    expect(settingsFromConflict(live)).toEqual(live);
    for (const bad of [
      null,
      'text',
      {},
      { ...live, revision: '9' },
      { ...live, source: 'cloud' },
      { ...live, config: null },
      { ...live, config: { response_cache: {} } },
    ]) {
      expect(settingsFromConflict(bad), JSON.stringify(bad)).toBeNull();
    }
  });
});

describe('small helpers', () => {
  // Wrong impl: tenants of revoked keys duplicated, or the anonymous tenant missing from the picker.
  it('lists each tenant once, always including the anonymous default', () => {
    expect(tenantsOf([])).toEqual(['default']);
    expect(tenantsOf([{ tenant_id: 'zeta' }, { tenant_id: 'acme' }, { tenant_id: 'zeta' }, { tenant_id: 'default' }])).toEqual([
      'acme',
      'default',
      'zeta',
    ]);
  });

  it('scales bytes to the largest binary unit at or above one', () => {
    expect(scaleBytes(0)).toEqual({ value: 0, unit: 'B' });
    expect(scaleBytes(1023)).toEqual({ value: 1023, unit: 'B' });
    expect(scaleBytes(1024)).toEqual({ value: 1, unit: 'KiB' });
    expect(scaleBytes(1_048_576 * 3)).toEqual({ value: 3, unit: 'MiB' });
    expect(scaleBytes(5 * 1024 ** 4)).toEqual({ value: 5120, unit: 'GiB' });
    expect(scaleBytes(-5)).toEqual({ value: 0, unit: 'B' });
  });

  // Wrong impl: a share over 100% when byte counts disagree, or a share of nothing.
  it('derives the compression share from bytes and never exceeds all of it', () => {
    const stats = { bytes_before: 1000, bytes_saved: 250 } as Parameters<typeof compressionShare>[0];

    expect(compressionShare(stats)).toBe(0.25);
    expect(compressionShare({ ...stats, bytes_saved: 5000 })).toBe(1);
    expect(compressionShare({ ...stats, bytes_before: 0 })).toBeNull();
  });
});
