// Browser admin client (src/lib/api.ts) against a mock HTTP server.
// Covers the account-routing endpoints; each test names the wrong implementation it defeats.

import { describe, it, expect, beforeAll, afterAll, afterEach } from 'vitest';
import { http, HttpResponse } from 'msw';
import { setupServer } from 'msw/node';
import { api, ApiError } from '../api';
import type { ConnectionSummary, EfficiencyConfig, EfficiencyView } from '../api';

// vitest.config.ts points VITE_ADMIN_URL here; api.ts reads it once at import time.
const BASE = 'http://admin.test';

const server = setupServer();

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }));
afterEach(() => server.resetHandlers());
afterAll(() => server.close());

const summary: ConnectionSummary = {
  id: 'claude-main',
  provider: 'claude-code',
  status: 'healthy',
  model_count: 2,
  models: ['claude-*', 'haiku-*'],
  weight: 3,
  active_requests: 0,
  max_concurrent: 8,
  account_id: 'acct-1',
};

describe('patchConnection', () => {
  // Wrong impl: PUT/POST instead of PATCH, or the patch is not serialised as the JSON body.
  it('PATCHes the encoded id with only the given fields and returns the updated summary', async () => {
    let seen: { method: string; body: unknown; contentType: string | null } | undefined;
    server.use(
      http.patch(`${BASE}/admin/v1/connections/:id`, async ({ request, params }) => {
        seen = {
          method: request.method,
          body: await request.json(),
          contentType: request.headers.get('content-type'),
        };
        expect(params['id']).toBe('team/claude main');
        return HttpResponse.json({ ...summary, weight: 5 });
      }),
    );

    const result = await api.patchConnection('team/claude main', { weight: 5, models: ['claude-*'] });

    expect(seen).toEqual({
      method: 'PATCH',
      body: { weight: 5, models: ['claude-*'] },
      contentType: 'application/json',
    });
    expect(result.weight).toBe(5);
    expect(result.models).toEqual(['claude-*', 'haiku-*']);
  });

  // Wrong impl: swallows the admin error shape and reports a bare "HTTP 422".
  it('surfaces the server validation message', async () => {
    server.use(
      http.patch(`${BASE}/admin/v1/connections/:id`, () =>
        HttpResponse.json(
          { code: 'validation_error', message: 'models must not be empty', request_id: 'r1' },
          { status: 422 },
        ),
      ),
    );

    await expect(api.patchConnection('claude-main', { models: [] })).rejects.toThrow('models must not be empty');
  });
});

describe('deleteConnection', () => {
  // Wrong impl: wrong verb, unencoded id, or the 204 body-less answer parsed as JSON.
  it('deletes the encoded id and resolves on 204', async () => {
    let seen: { method: string; id: unknown } | undefined;
    server.use(
      http.delete(`${BASE}/admin/v1/connections/:id`, ({ request, params }) => {
        seen = { method: request.method, id: params['id'] };
        return new HttpResponse(null, { status: 204 });
      }),
    );

    await expect(api.deleteConnection('claude code/1')).resolves.toBeUndefined();
    expect(seen).toEqual({ method: 'DELETE', id: 'claude code/1' });
  });

  // Wrong impl: a store failure is swallowed and the row disappears from the UI only to come back.
  it('surfaces the server error', async () => {
    server.use(
      http.delete(`${BASE}/admin/v1/connections/:id`, () =>
        HttpResponse.json({ code: 'store_error', message: 'disk full', request_id: 'r3' }, { status: 500 }),
      ),
    );

    await expect(api.deleteConnection('c1')).rejects.toThrow('disk full');
  });
});

describe('syncConnectionModels', () => {
  // Wrong impl: GET/PUT instead of POST, unencoded id, a body sent although the endpoint takes none,
  // or the { models, count } answer dropped.
  it('POSTs without a body to the encoded models/sync path and returns the parsed answer', async () => {
    let seen: { method: string; text: string; id: unknown } | undefined;
    server.use(
      http.post(`${BASE}/admin/v1/connections/:id/models/sync`, async ({ request, params }) => {
        seen = { method: request.method, text: await request.text(), id: params['id'] };
        return HttpResponse.json({ models: ['claude-sonnet-4-6', 'claude-haiku-4-5'], count: 2 });
      }),
    );

    const result = await api.syncConnectionModels('claude code/1');

    expect(seen).toEqual({ method: 'POST', text: '', id: 'claude code/1' });
    expect(result).toEqual({ models: ['claude-sonnet-4-6', 'claude-haiku-4-5'], count: 2 });
  });

  // Wrong impl: swallows the admin error shape and reports a bare "HTTP 502".
  it('surfaces the server message when discovery fails', async () => {
    server.use(
      http.post(`${BASE}/admin/v1/connections/:id/models/sync`, () =>
        HttpResponse.json(
          { code: 'model_sync_failed', message: 'provider returned no models', request_id: 'r4' },
          { status: 502 },
        ),
      ),
    );

    await expect(api.syncConnectionModels('claude-main')).rejects.toThrow('provider returned no models');
  });
});

describe('enableAccount', () => {
  // Wrong impl: wrong verb/path, or a body sent although the endpoint takes none.
  it('POSTs without a body to the account connection endpoint and returns the connection id', async () => {
    let seen: { method: string; text: string } | undefined;
    server.use(
      http.post(`${BASE}/admin/v1/accounts/:id/connection`, async ({ request, params }) => {
        seen = { method: request.method, text: await request.text() };
        expect(params['id']).toBe('acct 1');
        return HttpResponse.json({ connection_id: 'claude-acct-1' }, { status: 201 });
      }),
    );

    const result = await api.enableAccount('acct 1');

    expect(seen).toEqual({ method: 'POST', text: '' });
    expect(result).toEqual({ connection_id: 'claude-acct-1' });
  });

  // Wrong impl: 200 "already existed" treated as failure, or 422 not thrown.
  it('accepts the 200 of an existing connection', async () => {
    server.use(
      http.post(`${BASE}/admin/v1/accounts/:id/connection`, () =>
        HttpResponse.json({ connection_id: 'claude-acct-1' }, { status: 200 }),
      ),
    );

    await expect(api.enableAccount('acct-1')).resolves.toEqual({ connection_id: 'claude-acct-1' });
  });

  it('surfaces the server message when the provider cannot be routed yet', async () => {
    server.use(
      http.post(`${BASE}/admin/v1/accounts/:id/connection`, () =>
        HttpResponse.json(
          { code: 'no_default_models', message: 'antigravity has no default models yet', request_id: 'r2' },
          { status: 422 },
        ),
      ),
    );

    await expect(api.enableAccount('acct-2')).rejects.toThrow('antigravity has no default models yet');
  });
});

const policy: EfficiencyConfig = {
  response_cache: { enabled: true, path: null, ttl_secs: 120, max_entries: 1000, max_body_bytes: 1_048_576, max_bytes: 16_777_216 },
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

const efficiencyView: EfficiencyView = { revision: 8, source: 'admin', config: policy, editable: true };

describe('saveEfficiencyConfig', () => {
  // Wrong impl: the revision the page was edited from is dropped (a blind overwrite), or revision 0,
  // a falsy number, is treated as absent.
  it('PUTs the whole policy with the revision it was edited from, including revision 0', async () => {
    const seen: { method: string; body: unknown }[] = [];
    server.use(
      http.put(`${BASE}/admin/v1/efficiency/config`, async ({ request }) => {
        seen.push({ method: request.method, body: await request.json() });
        return HttpResponse.json(efficiencyView);
      }),
    );

    const saved = await api.saveEfficiencyConfig(7, policy);
    await api.saveEfficiencyConfig(0, policy);

    expect(seen).toEqual([
      { method: 'PUT', body: { expected_revision: 7, config: policy } },
      { method: 'PUT', body: { expected_revision: 0, config: policy } },
    ]);
    expect(saved).toEqual(efficiencyView);
  });

  // Wrong impl: a stale-revision refusal is flattened to its message, so the page cannot react in the
  // user's language or adopt the live settings it carries.
  it('keeps the refusal code, status and live settings on the error', async () => {
    server.use(
      http.put(`${BASE}/admin/v1/efficiency/config`, () =>
        HttpResponse.json(
          {
            code: 'revision_conflict',
            message: 'the efficiency settings changed since they were loaded',
            request_id: 'r9',
            details: { revision: 9, source: 'admin', config: policy },
          },
          { status: 409 },
        ),
      ),
    );

    const error = await api.saveEfficiencyConfig(7, policy).catch((e: unknown) => e);

    expect(error).toBeInstanceOf(ApiError);
    const refusal = error as ApiError;
    expect(refusal.message).toBe('the efficiency settings changed since they were loaded');
    expect([refusal.status, refusal.code]).toEqual([409, 'revision_conflict']);
    expect(refusal.details).toEqual({ revision: 9, source: 'admin', config: policy });
  });

  // Wrong impl: an error body that is not the admin shape loses the status.
  it('reports a bare status when the body is not an admin error', async () => {
    server.use(http.put(`${BASE}/admin/v1/efficiency/config`, () => new HttpResponse('upstream down', { status: 502 })));

    const error = (await api.saveEfficiencyConfig(1, policy).catch((e: unknown) => e)) as ApiError;

    expect([error.message, error.status, error.code, error.details]).toEqual(['HTTP 502', 502, null, null]);
  });
});

// What the second round of efficiency features adds to the policy. The gateway leaves a field out of its
// JSON while it holds its default, so a policy reaches the console with these fields or without them.
const roundTwo: EfficiencyConfig = {
  ...policy,
  response_cache: { ...policy.response_cache, unset_temperature_models: ['claude-sonnet-5-*', 'gpt-5*'] },
  compression: { ...policy.compression, enabled: true, dedupe_results: true, dedupe_min_chars: 4_000 },
  prefix_warmup: { enabled: true, min_tokens: 50_000, max_wait_ms: 8_000, max_in_flight: 64 },
};

describe('the round-two efficiency settings', () => {
  // Wrong impl: a client that rebuilds the body from the fields it knew at the time, so a save drops the warm-up,
  // the duplicate pointer, shadow mode and the replay list, or one that adds defaults to a policy that left them out.
  it('PUTs the policy as given, new and unknown fields included, and adds none', async () => {
    const bodies: unknown[] = [];
    server.use(
      http.put(`${BASE}/admin/v1/efficiency/config`, async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json(efficiencyView);
      }),
    );
    const future = { ...roundTwo, future_section: { depth: 1 } } as EfficiencyConfig;

    await api.saveEfficiencyConfig(3, roundTwo);
    await api.saveEfficiencyConfig(4, future);
    await api.saveEfficiencyConfig(5, policy);

    expect(bodies).toEqual([
      { expected_revision: 3, config: roundTwo },
      { expected_revision: 4, config: future },
      { expected_revision: 5, config: policy },
    ]);
    expect(bodies[2]).not.toHaveProperty('config.prefix_warmup');
    expect(bodies[2]).not.toHaveProperty('config.compression.shadow');
  });

  // Wrong impl: a client that fills the missing fields with defaults, which would show the policy as having
  // settings the gateway never reported (and send them back to a gateway that may not know them).
  it('returns the view as the gateway sent it, with the new fields present or left out', async () => {
    const views: EfficiencyView[] = [
      { revision: 1, source: 'file', config: policy, editable: true },
      { revision: 2, source: 'admin', config: roundTwo, editable: true },
    ];
    let next = 0;
    server.use(http.get(`${BASE}/admin/v1/efficiency/config`, () => HttpResponse.json(views[next++])));

    const sparse = await api.efficiencyConfig();
    const rich = await api.efficiencyConfig();

    expect(sparse).toEqual(views[0]);
    expect(sparse.config).not.toHaveProperty('prefix_warmup');
    expect(sparse.config.compression).not.toHaveProperty('dedupe_min_chars');
    expect(rich).toEqual(views[1]);
    expect(rich.config.prefix_warmup?.max_wait_ms).toBe(8_000);
  });
});

describe('clearEfficiencyOverride', () => {
  // Wrong impl: wrong verb, or the revision left out of the query so the gateway cannot refuse a stale clear.
  it('sends DELETE naming the revision in the query and returns the live settings', async () => {
    let seen: { method: string; revision: string | null; text: string } | undefined;
    server.use(
      http.delete(`${BASE}/admin/v1/efficiency/config`, async ({ request }) => {
        seen = {
          method: request.method,
          revision: new URL(request.url).searchParams.get('expected_revision'),
          text: await request.text(),
        };
        return HttpResponse.json({ ...efficiencyView, revision: 6, source: 'file' });
      }),
    );

    const live = await api.clearEfficiencyOverride(5);

    expect(seen).toEqual({ method: 'DELETE', revision: '5', text: '' });
    expect([live.revision, live.source]).toEqual([6, 'file']);
  });
});

describe('invalidateResponseCache', () => {
  // Wrong impl: anything beyond the tenant sent (a key, a wildcard), or the count dropped.
  it('POSTs only the tenant and returns how many entries went', async () => {
    let seen: { method: string; body: unknown } | undefined;
    server.use(
      http.post(`${BASE}/admin/v1/efficiency/cache/invalidate`, async ({ request }) => {
        seen = { method: request.method, body: await request.json() };
        return HttpResponse.json({ tenant_id: 'acme corp', removed: 7 });
      }),
    );

    const done = await api.invalidateResponseCache('acme corp');

    expect(seen).toEqual({ method: 'POST', body: { tenant_id: 'acme corp' } });
    expect(done).toEqual({ tenant_id: 'acme corp', removed: 7 });
  });

  it('surfaces why the cache could not be invalidated', async () => {
    server.use(
      http.post(`${BASE}/admin/v1/efficiency/cache/invalidate`, () =>
        HttpResponse.json(
          { code: 'cache_unavailable', message: 'response cache is not enabled', request_id: 'r5' },
          { status: 503 },
        ),
      ),
    );

    await expect(api.invalidateResponseCache('acme')).rejects.toThrow('response cache is not enabled');
  });
});

describe('efficiencyStats', () => {
  // Wrong impl: the window or group limit not reaching the query, so a large history is always read in full.
  it('asks for the window and group limit and returns the measurements as sent', async () => {
    const queries: Record<string, string>[] = [];
    const stats = { source: 'gateway_requests', window: { requests: 3, limit: 500, truncated: false, since_ms: 1, until_ms: 9 } };
    server.use(
      http.get(`${BASE}/admin/v1/efficiency/stats`, ({ request }) => {
        queries.push(Object.fromEntries(new URL(request.url).searchParams));
        return HttpResponse.json(stats);
      }),
    );

    const defaults = await api.efficiencyStats();
    const sized = await api.efficiencyStats(500, 3);

    expect(queries).toEqual([
      { limit: '2000', group_limit: '10' },
      { limit: '500', group_limit: '3' },
    ]);
    expect(defaults).toEqual(stats);
    expect(sized).toEqual(stats);
  });
});
