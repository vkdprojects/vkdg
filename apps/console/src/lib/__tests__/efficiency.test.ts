// View logic for efficiency settings and measurements (src/lib/efficiency.ts).
// Each test names the wrong implementation it defeats.

import { describe, it, expect } from 'vitest';
import type { EfficiencyConfig, RequestSummary } from '../api';
import {
  NUMBER_FIELDS,
  compressionShare,
  draftChanged,
  draftIssues,
  draftToConfig,
  enabledFeatures,
  parseCount,
  provenance,
  scaleBytes,
  settingsFromConflict,
  tenantsOf,
  toDraft,
} from '../efficiency';

// The gateway's defaults, as the contract states them.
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

    expect(NUMBER_FIELDS.map((f) => f.path).sort()).toEqual(leaves(config).sort());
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
