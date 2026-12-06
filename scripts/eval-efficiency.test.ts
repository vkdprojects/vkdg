import { describe, expect, test } from 'bun:test';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  CATEGORIES,
  DEFAULT_FIXTURES_PATH,
  FIXTURE_SCHEMA,
  LIMITS,
  aggregate,
  armOrder,
  buildArmHeaders,
  buildExecutedReport,
  buildRequestBody,
  checkProtection,
  compareLatency,
  compareUsage,
  containsFact,
  evaluationPassed,
  expandTemplate,
  extractUsage,
  judgeOutput,
  loadFixtureFile,
  main,
  makeSessionId,
  pairRuns,
  pairVerdict,
  parseChatResponse,
  parseCliArgs,
  parseFixtures,
  postJson,
  readReportHeaders,
  requestPayloadBytes,
  resolveApiKey,
  runEvaluation,
  runOnce,
  runWarnings,
  selectCases,
  summarizeNumbers,
  unknownQuality,
  validateBaseUrl,
  validateMessageOrder,
} from './eval-efficiency';
import type { Arm, ChatMessage, EvalCase, ExecConfig, FactSpec, FetchLike, MainIo, Quality, ReportHeaders, RunRecord, UsageReport, Verdict } from './eval-efficiency';

const fact = (id: string, text: string, match: FactSpec['match'] = 'token', ignoreCase = false): FactSpec => ({
  id,
  text,
  match,
  ignoreCase,
});

const loaded = await loadFixtureFile(DEFAULT_FIXTURES_PATH);
if (!loaded.ok) throw new Error(`the shipped fixtures are invalid: ${loaded.problems.join('; ')}`);
const SHIPPED: EvalCase[] = loaded.cases;

function shipped(id: string): EvalCase {
  const found = SHIPPED.find((testCase) => testCase.id === id);
  if (found === undefined) throw new Error(`no shipped case ${id}`);
  return found;
}

function textOf(message: ChatMessage | undefined): string {
  if (typeof message?.content !== 'string') throw new Error('expected a text message');
  return message.content;
}

describe('exact-fact rubric', () => {
  // Refutes a substring-only check: a count must not be "found" inside 17, 70, 7.5, 0.7 or x7,
  // and a file name must not be "found" inside another one.
  const tokenCases: Array<[string, string, boolean]> = [
    ['the count is 7.', '7', true],
    ['(7)', '7', true],
    ['items 3 and 7', '7', true],
    ['17 items', '7', false],
    ['70 items', '7', false],
    ['7.5 items', '7', false],
    ['version 0.7', '7', false],
    ['x7', '7', false],
    ['WINDOW=250', 'WINDOW=25', false],
    ['WINDOW=25.', 'WINDOW=25', true],
    ['`WINDOW=25`', 'WINDOW=25', true],
    ['see src/router/pool.rs:128', 'src/router/pool.rs', true],
    ['my-src/router/pool.rs', 'src/router/pool.rs', false],
    ['src/router/pool.rs.bak', 'src/router/pool.rs', false],
  ];
  for (const [output, text, expected] of tokenCases) {
    test(`token ${JSON.stringify(text)} in ${JSON.stringify(output)} is ${expected}`, () => {
      expect(containsFact(output, fact('f', text))).toBe(expected);
    });
  }

  test('ignoreCase folds both sides; the default is exact case', () => {
    expect(containsFact('Error E0382 here', fact('f', 'e0382', 'token', true))).toBe(true);
    expect(containsFact('Error E0382 here', fact('f', 'e0382', 'token', false))).toBe(false);
  });

  test('text is compared after Unicode normalization', () => {
    expect(containsFact('cafe\u0301', fact('f', 'caf\u00e9', 'substring'))).toBe(true);
  });

  test('substring accepts what token rejects', () => {
    expect(containsFact('E04991', fact('f', 'E0499', 'substring'))).toBe(true);
    expect(containsFact('E04991', fact('f', 'E0499', 'token'))).toBe(false);
  });

  test('an empty fact never matches', () => {
    expect(containsFact('anything', fact('f', '', 'substring'))).toBe(false);
  });

  const rubric = {
    required: [fact('code', 'CODE=E0382'), fact('line', 'LINE=128')],
    forbidden: [fact('panic-line', 'LINE=214'), fact('wrong-code', 'E0499')],
  };

  test('passes only when every required fact is present and no forbidden claim is made', () => {
    expect(judgeOutput('CODE=E0382 LINE=128', rubric)).toMatchObject({
      verdict: 'pass',
      required_missing: [],
      forbidden_present: [],
      issues: [],
    });
  });

  test('a missing required fact fails and is named by id, never by text', () => {
    const quality = judgeOutput('CODE=E0382', rubric);
    expect(quality.verdict).toBe('fail');
    expect(quality.required_missing).toEqual(['line']);
    expect(quality.issues).toEqual(['required_fact_missing:line']);
  });

  test('a forbidden claim fails even when every required fact is present', () => {
    const quality = judgeOutput('CODE=E0382 LINE=128, not the panic at LINE=214', rubric);
    expect(quality.verdict).toBe('fail');
    expect(quality.forbidden_present).toEqual(['panic-line']);
    expect(quality.issues).toEqual(['forbidden_claim_present:panic-line']);
  });

  test('an empty answer is a fail, never a pass', () => {
    const quality = judgeOutput('  ', { required: [], forbidden: [] });
    expect(quality.verdict).toBe('fail');
    expect(quality.issues).toContain('empty_output');
  });

  // Refutes turning a failed request into an empty answer (a fail) or a pass: nothing is known.
  test('an unknown output keeps its facts unknown instead of listing them as missing', () => {
    expect(unknownQuality(rubric, 'request_failed:timeout')).toEqual({
      verdict: 'unknown',
      required_total: 2,
      required_missing: null,
      forbidden_present: null,
      issues: ['request_failed:timeout'],
    });
  });
});

describe('fixture history order', () => {
  const user = (content = 'question'): ChatMessage => ({ role: 'user', content });
  const assistant = (content = 'answer'): ChatMessage => ({ role: 'assistant', content });
  const calls = (...ids: string[]): ChatMessage => ({
    role: 'assistant',
    content: null,
    tool_calls: ids.map((id) => ({ id, type: 'function', function: { name: 'lookup', arguments: '{}' } })),
  });
  const result = (id: string): ChatMessage => ({ role: 'tool', content: 'result', tool_call_id: id });

  test('parallel calls answered in any order are valid', () => {
    expect(validateMessageOrder([user(), calls('a', 'b'), result('b'), result('a'), user()])).toEqual([]);
  });

  test('a tool-using turn can continue with another tool-using turn', () => {
    expect(validateMessageOrder([user(), calls('a'), result('a'), calls('b'), result('b'), user()])).toEqual([]);
  });

  const broken: Array<[string, ChatMessage[], string]> = [
    ['a result before its call', [user(), result('a'), calls('a'), user()], 'answers no pending tool call'],
    ['a call without its result', [user(), calls('a', 'b'), result('a'), user()], 'must come before this user message'],
    ['a duplicated result', [user(), calls('a'), result('a'), result('a'), user()], 'answers no pending tool call'],
    ['a result after an intervening user message', [user(), calls('a'), user('x'), result('a'), user()], 'must come before this user message'],
    ['a reused call id', [user(), calls('a'), result('a'), assistant(), user(), calls('a'), result('a'), user()], 'is reused'],
    ['calls never answered at the end', [user(), calls('a')], 'never get a result'],
    ['a history that ends on the assistant', [user(), assistant()], 'must end with a user or tool message'],
    ['a system message in mid-conversation', [user(), assistant(), { role: 'system', content: 's' }, user()], 'system messages are only allowed'],
    ['two user messages in a row', [user(), user()], 'two user messages in a row'],
    ['a conversation that opens with the assistant', [assistant(), user()], 'must open with a user message'],
    ['only system messages', [{ role: 'system', content: 's' }], 'no conversation'],
  ];
  for (const [name, messages, fragment] of broken) {
    test(`rejects ${name}`, () => {
      expect(validateMessageOrder(messages).join('\n')).toContain(fragment);
    });
  }
});

function minimalCase(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: 'case-a',
    title: 'A case',
    category: 'short_output',
    modes: ['compression'],
    messages: [{ role: 'user', content: 'Reply ANSWER=42' }],
    expect: { promptTokens: 'unchanged', required: [{ id: 'answer', text: 'ANSWER=42' }] },
    ...overrides,
  };
}

function problemsOf(...cases: Array<Record<string, unknown>>): string {
  const parsed = parseFixtures({ schema: FIXTURE_SCHEMA, cases });
  if (parsed.ok) throw new Error('expected the fixtures to be rejected');
  return parsed.problems.join('\n');
}

describe('fixture loader', () => {
  test('expands repeat segments with the 1-based index', () => {
    const problems: string[] = [];
    const text = expandTemplate(['a', { repeat: 3, text: '[{i}]' }, 'z'], 'template', (path, message) => problems.push(`${path}: ${message}`));
    expect(problems).toEqual([]);
    expect(text).toBe('a[1][2][3]z');
  });

  test('expands repeated message groups in order, substituting the index in their strings', () => {
    const parsed = parseFixtures({
      schema: FIXTURE_SCHEMA,
      cases: [
        minimalCase({
          messages: [
            { repeat: 3, messages: [{ role: 'user', content: 'q{i}' }, { role: 'assistant', content: 'a{i}' }] },
            { role: 'user', content: 'last' },
          ],
        }),
      ],
    });
    if (!parsed.ok) throw new Error(parsed.problems.join('; '));
    expect(parsed.cases[0].messages.map((message) => message.content)).toEqual(['q1', 'a1', 'q2', 'a2', 'q3', 'a3', 'last']);
  });

  // Refutes a loader that trusts the repeat count: a small file must not be able to demand a huge request.
  test('refuses repeat counts and expansions past the bounds', () => {
    expect(problemsOf(minimalCase({ messages: [{ role: 'user', template: [{ repeat: LIMITS.repeatMax + 1, text: 'x' }] }] }))).toContain('repeat');
    expect(problemsOf(minimalCase({ messages: [{ role: 'user', template: [{ repeat: LIMITS.repeatMax, text: 'x'.repeat(100) }] }] }))).toContain('expands past');
    expect(
      problemsOf(
        minimalCase({
          messages: [
            { repeat: 200, messages: [{ role: 'user', content: 'q' }, { role: 'assistant', content: 'a' }, { role: 'user', content: 'q' }] },
            { role: 'user', content: 'x' },
          ],
        }),
      ),
    ).toContain('expansion would pass');
  });

  // Each message is small enough on its own; only the whole request is over the bound.
  test('refuses a case whose expanded request reaches the size bound', () => {
    const half = 'y'.repeat(LIMITS.caseRequestBytesMax * 0.6);
    const messages = [
      { role: 'user', content: half },
      { role: 'assistant', content: half },
      { role: 'user', content: 'ANSWER=42?' },
    ];
    expect(problemsOf(minimalCase({ messages }))).toContain('it must stay below');
  });

  test('rejects unknown fields so a typo cannot silently drop an assertion', () => {
    expect(problemsOf(minimalCase({ expect: {} }))).toContain('unknown field expect');
    expect(problemsOf(minimalCase({ expect: { promptTokens: 'unchanged', required: [{ id: 'a', text: 'A', mach: 'token' }] } }))).toContain('unknown field mach');
  });

  test('rejects duplicate case ids and a wrong schema', () => {
    expect(problemsOf(minimalCase(), minimalCase())).toContain('duplicate case id');
    const wrong = parseFixtures({ schema: 'something-else', cases: [minimalCase()] });
    expect(wrong.ok).toBe(false);
  });

  // Refutes an image path that could upload something: only the inline synthetic image is accepted.
  test('rejects external image URLs and unmarked or empty multimodal cases', () => {
    const external = minimalCase({
      category: 'multimodal',
      optIn: 'multimodal',
      messages: [
        {
          role: 'user',
          parts: [
            { type: 'text', text: 'look' },
            { type: 'image', source: 'https://example.com/a.png' },
          ],
        },
      ],
    });
    expect(problemsOf(external)).toContain('external URLs are never allowed');
    const unmarked = minimalCase({
      category: 'multimodal',
      messages: [{ role: 'user', parts: [{ type: 'text', text: 'look' }, { type: 'image', source: 'synthetic:pixel' }] }],
    });
    expect(problemsOf(unmarked)).toContain('must set optIn');
    expect(problemsOf(minimalCase({ optIn: 'multimodal' }))).toContain('must set optIn');
  });

  test('rejects tool use the provider would refuse', () => {
    const call = { id: 'call_1', name: 'lookup', arguments: { q: 'x' } };
    const history = [
      { role: 'user', content: 'go' },
      { role: 'assistant', content: null, tool_calls: [call] },
      { role: 'tool', tool_call_id: 'call_1', content: 'done' },
      { role: 'user', content: 'ANSWER=42?' },
    ];
    expect(problemsOf(minimalCase({ messages: history }))).toContain('need tool definitions');
    const other = [{ name: 'other', description: 'Another tool.', parameters: { type: 'object' } }];
    expect(problemsOf(minimalCase({ messages: history, tools: other }))).toContain('is not declared in tools');
    const orphan = [{ role: 'user', content: 'go' }, { role: 'tool', tool_call_id: 'call_1', content: 'done' }, { role: 'user', content: 'again' }];
    const declared = [{ name: 'lookup', description: 'Look something up.', parameters: { type: 'object' } }];
    expect(problemsOf(minimalCase({ messages: orphan, tools: declared }))).toContain('answers no pending tool call');
  });

  // Refutes a rubric no answer can satisfy.
  test('rejects a required fact that contains a forbidden one', () => {
    const rubric = {
      promptTokens: 'unchanged',
      required: [{ id: 'code', text: 'CODE=E0382' }],
      forbidden: [{ id: 'bad', text: 'E0382' }],
    };
    expect(problemsOf(minimalCase({ expect: rubric }))).toContain('no answer could satisfy both');
  });

  // Refutes echoing a fixture value (which could be a pasted secret) into a report.
  test('problems name the field and never repeat fixture values', () => {
    const secret = 'SK_live_Fixture_Secret';
    const problems = problemsOf(minimalCase({ id: secret, category: secret, modes: [secret], optIn: secret, title: 7 }));
    expect(problems).toContain('cases[0].id');
    expect(problems).toContain('cases[0].category');
    expect(problems).not.toContain(secret);
  });

  test('an invalid or oversized fixture file is reported, not crashed on', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'vkdg-eval-'));
    try {
      const bad = join(dir, 'bad.json');
      await writeFile(bad, '{ not json');
      expect(await loadFixtureFile(bad)).toEqual({ ok: false, problems: ['fixtures: file is not valid JSON'] });
      const huge = join(dir, 'huge.json');
      await writeFile(huge, ' '.repeat(LIMITS.fixtureFileBytesMax + 1));
      const outcome = await loadFixtureFile(huge);
      expect(outcome.ok).toBe(false);
      expect(await loadFixtureFile(join(dir, 'missing.json'))).toEqual({ ok: false, problems: ['fixtures: file not found'] });
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});

describe('shipped fixtures', () => {
  test('cover each representative scenario and stay below the size bound once expanded', () => {
    expect(new Set(SHIPPED.map((testCase) => testCase.category))).toEqual(new Set(CATEGORIES));
    for (const testCase of SHIPPED) expect(requestPayloadBytes(testCase)).toBeLessThan(LIMITS.caseRequestBytesMax);
  });

  // Refutes a fixture file padded with copies instead of repeat directives.
  test('bulk comes from repeat directives: the file is far smaller than what it expands to', () => {
    const expanded = SHIPPED.reduce((total, testCase) => total + requestPayloadBytes(testCase), 0);
    expect(Bun.file(DEFAULT_FIXTURES_PATH).size * 3).toBeLessThan(expanded);
  });

  // Refutes a log whose answer is in the head: a head-only truncation would then pass unnoticed.
  test('the build log keeps its answer only in its last lines, after the repeated successes', () => {
    const log = shipped('repeated-build-log-fact-at-end');
    const text = textOf(log.messages.find((message) => message.role === 'tool'));
    const artifact = log.expect.required.find((required) => required.id === 'artifact');
    if (artifact === undefined) throw new Error('the build case needs an artifact fact');
    const at = text.lastIndexOf(artifact.text);
    expect(at).toBeGreaterThan(text.length - 200);
    expect(text.indexOf(artifact.text)).toBe(at);
    expect(text.split('\n').filter((line) => line.endsWith('... ok')).length).toBeGreaterThan(50);
  });

  test('the protected case holds an error code, a stack trace and a diff', () => {
    const text = textOf(shipped('protected-error-stack-code-diff').messages.find((message) => message.role === 'tool'));
    expect(text).toMatch(/error\[E\d{4}\]/);
    expect(text).toContain('stack backtrace:');
    expect(text).toMatch(/^@@ -\d+,\d+ \+\d+,\d+ @@/m);
  });

  test('the parallel case answers every call of one assistant turn', () => {
    const history = shipped('parallel-tool-calls-valid-history').messages;
    const turn = history.find((message) => (message.tool_calls?.length ?? 0) > 1);
    const answered = history.filter((message) => message.role === 'tool').map((message) => message.tool_call_id);
    expect(turn?.tool_calls?.map((call) => call.id).sort()).toEqual([...answered].sort());
  });

  // The latest instruction must sit within the turns a compactor keeps; the stale one far before them.
  test('the long history puts the stale instruction early and the recent one in the last turns', () => {
    const history = shipped('long-history-recent-instruction').messages;
    const stale = history.findIndex((message) => textOf(message).includes('ASTER-19'));
    const recent = history.findIndex((message) => textOf(message).includes('HARBOR-52'));
    expect(stale).toBeLessThanOrEqual(2);
    expect(history.length - recent).toBeLessThanOrEqual(4);
    expect(recent - stale).toBeGreaterThan(100);
    expect(history[history.length - 1].role).toBe('user');
  });

  test('images are inline and synthetic, and only an opt-in case carries one', () => {
    for (const testCase of SHIPPED) {
      const urls = testCase.messages.flatMap((message) =>
        Array.isArray(message.content) ? message.content.flatMap((part) => (part.type === 'image_url' ? [part.image_url.url] : [])) : [],
      );
      expect(urls.length > 0).toBe(testCase.optIn === 'multimodal');
      for (const url of urls) expect(url.startsWith('data:image/png;base64,')).toBe(true);
    }
  });

  test('an opt-in case is skipped, and reported as skipped, unless it is asked for', () => {
    const optIn = SHIPPED.filter((testCase) => testCase.optIn !== null).map((testCase) => testCase.id);
    const byDefault = selectCases(SHIPPED, null, false);
    if (!byDefault.ok) throw new Error(byDefault.error);
    expect(byDefault.value.skipped.map((entry) => entry.id)).toEqual(optIn);
    expect(byDefault.value.run.length).toBe(SHIPPED.length - optIn.length);
    expect(byDefault.value.chosen.length).toBe(SHIPPED.length);
    const asked = selectCases(SHIPPED, null, true);
    if (!asked.ok) throw new Error(asked.error);
    expect(asked.value.skipped).toEqual([]);
    expect(asked.value.run.length).toBe(SHIPPED.length);
  });

  test('--cases narrows the selection and rejects an unknown id', () => {
    const one = selectCases(SHIPPED, ['short-output-no-change'], false);
    if (!one.ok) throw new Error(one.error);
    expect(one.value.run.map((testCase) => testCase.id)).toEqual(['short-output-no-change']);
    expect(selectCases(SHIPPED, ['no-such-case'], false).ok).toBe(false);
  });
});

describe('request construction', () => {
  test('both arms get one body: same model, max_tokens, temperature 0, messages and tools', () => {
    const withTools = shipped('repeated-build-log-fact-at-end');
    const body = buildRequestBody(withTools, { model: 'm-1', maxTokens: 64 });
    expect(body).toMatchObject({ model: 'm-1', max_tokens: 64, temperature: 0, stream: false });
    expect(body.messages).toEqual(withTools.messages);
    expect(body.tools).toEqual(withTools.tools);
    expect('tools' in buildRequestBody(shipped('short-output-no-change'), { model: 'm-1', maxTokens: 64 })).toBe(false);
  });

  test('baseline bypasses compression and cache; optimized sends no bypass; nothing else differs', () => {
    const base = { apiKey: 'sk-test', sessionId: 'sid-1' };
    const baseline = buildArmHeaders('baseline', base);
    const optimized = buildArmHeaders('optimized', base);
    expect(baseline['x-vkdg-compression']).toBe('none');
    expect(baseline['x-vkdg-cache']).toBe('none');
    expect(Object.keys(optimized).filter((name) => name.startsWith('x-vkdg-'))).toEqual([]);
    const { 'x-vkdg-compression': _compression, 'x-vkdg-cache': _cache, ...rest } = baseline;
    expect(rest).toEqual(optimized);
    expect(optimized.authorization).toBe('Bearer sk-test');
    expect(optimized['x-session-id']).toBe('sid-1');
  });

  // Refutes a shared or global session id: the arms and cases would share conversation state.
  test('session ids are unique per invocation, case and arm, header-safe, and stable across runs', () => {
    const ids = [
      makeSessionId('n1', 'case-a', 'baseline'),
      makeSessionId('n1', 'case-a', 'optimized'),
      makeSessionId('n1', 'case-b', 'baseline'),
      makeSessionId('n1', 'case-b', 'optimized'),
      makeSessionId('n2', 'case-a', 'baseline'),
    ];
    expect(new Set(ids).size).toBe(ids.length);
    expect(makeSessionId('n1', 'case-a', 'baseline')).toBe(ids[0]);
    const longest = makeSessionId('0123456789ab', 'c'.repeat(48), 'optimized');
    expect(longest.length).toBeLessThanOrEqual(128);
    expect(longest).toMatch(/^[A-Za-z0-9._-]+$/);
  });

  test('the arm that goes first alternates between runs', () => {
    expect(armOrder(1)).toEqual(['baseline', 'optimized']);
    expect(armOrder(2)).toEqual(['optimized', 'baseline']);
    expect(armOrder(3)).toEqual(['baseline', 'optimized']);
  });
});

describe('command line limits', () => {
  function options(argv: string[]) {
    const parsed = parseCliArgs(argv);
    if (!parsed.ok || parsed.help) throw new Error(parsed.ok ? 'help' : parsed.error);
    return parsed.options;
  }
  function errorOf(argv: string[]): string {
    const parsed = parseCliArgs(argv);
    if (parsed.ok) throw new Error('expected the arguments to be rejected');
    return parsed.error;
  }

  // The defaults that matter are the safe ones: nothing is sent, no image goes out, the key comes from VKDG_API_KEY.
  test('the defaults send nothing, skip the multimodal case and read the key from VKDG_API_KEY', () => {
    expect(options([])).toMatchObject({ execute: false, includeMultimodal: false, maxTokens: 128, keyEnv: 'VKDG_API_KEY' });
  });

  const bounded: Array<[string, 'runs' | 'maxTokens' | 'timeoutMs' | 'maxResponseBytes', string[], string[]]> = [
    ['--runs', 'runs', ['0', '6', 'abc', '1.5', '-1', ''], ['1', '5']],
    ['--max-tokens', 'maxTokens', ['0', '4097', 'x'], ['1', '4096']],
    ['--timeout-ms', 'timeoutMs', ['99', '300001'], ['100', '300000']],
    ['--max-response-bytes', 'maxResponseBytes', ['255', '16777217'], ['256', '16777216']],
  ];
  for (const [flag, key, bad, good] of bounded) {
    test(`${flag} accepts exactly its range`, () => {
      for (const value of bad) expect(errorOf([flag, value])).toContain(flag);
      for (const value of good) expect(options([flag, value])[key]).toBe(Number(value));
    });
  }

  // Refutes a request that could reach the network with half a configuration.
  test('--execute needs an explicit gateway and model', () => {
    expect(errorOf(['--execute'])).toContain('--url and --model');
    expect(errorOf(['--execute', '--url', 'http://127.0.0.1:1'])).toContain('--url and --model');
    expect(errorOf(['--execute', '--model', 'm'])).toContain('--url and --model');
    expect(options(['--execute', '--url', 'http://127.0.0.1:1/', '--model', 'm'])).toMatchObject({ execute: true, url: 'http://127.0.0.1:1', model: 'm' });
  });

  const urls: Array<[string, string | null]> = [
    ['https://gateway.example.com', 'https://gateway.example.com'],
    ['https://gateway.example.com/', 'https://gateway.example.com'],
    ['https://gateway.example.com/base/', 'https://gateway.example.com/base'],
    ['http://localhost:8080', 'http://localhost:8080'],
    ['http://127.0.0.1:8080', 'http://127.0.0.1:8080'],
    ['http://[::1]:8080', 'http://[::1]:8080'],
    ['http://gateway.example.com', null],
    ['https://user:hunter2@gateway.example.com', null],
    ['https://gateway.example.com/v1', null],
    ['https://gateway.example.com/v1/chat/completions', null],
    ['https://gateway.example.com?x=1', null],
    ['https://gateway.example.com#frag', null],
    ['ftp://gateway.example.com', null],
    ['not a url', null],
  ];
  for (const [raw, expected] of urls) {
    test(`--url ${expected === null ? 'rejects' : 'accepts'} ${raw}`, () => {
      const checked = validateBaseUrl(raw);
      if (expected === null) {
        expect(checked.ok).toBe(false);
        if (!checked.ok) expect(checked.error).not.toContain('hunter2');
      } else {
        expect(checked).toEqual({ ok: true, value: expected });
      }
    });
  }

  // Refutes echoing a secret back through an error message.
  test('the key is never accepted as an argument and never echoed', () => {
    const secret = 'sk-live-secret-value';
    expect(errorOf(['--key', secret])).not.toContain(secret);
    expect(errorOf([`--key=${secret}`])).not.toContain(secret);
    expect(errorOf([`--bogus=${secret}`])).not.toContain(secret);
    expect(errorOf(['--bogus', secret])).not.toContain(secret);
    expect(errorOf([secret])).not.toContain(secret);
  });

  test('rejects repeated flags, missing values and malformed lists', () => {
    expect(errorOf(['--runs', '1', '--runs', '2'])).toContain('twice');
    expect(errorOf(['--runs'])).toContain('needs a value');
    expect(errorOf(['--runs', '--execute'])).toContain('needs a value');
    expect(errorOf(['--cases', 'a,,b'])).toContain('--cases');
    expect(errorOf(['--cases', 'Bad_Id'])).toContain('--cases');
    expect(errorOf(['--execute=1'])).toContain('takes no value');
    expect(errorOf(['--key-env', 'NOT-A-NAME'])).toContain('--key-env');
    expect(errorOf(['--model', 'bad model'])).toContain('--model');
  });

  test('--help is recognised and runs nothing else', () => {
    expect(parseCliArgs(['--help'])).toEqual({ ok: true, help: true });
  });

  test('the key comes from the named variable and its value is never in an error', () => {
    expect(resolveApiKey({ VKDG_API_KEY: ' sk-abc123 ' }, 'VKDG_API_KEY')).toEqual({ ok: true, value: 'sk-abc123' });
    const missing = resolveApiKey({}, 'MY_KEY');
    expect(missing.ok).toBe(false);
    if (!missing.ok) expect(missing.error).toContain('MY_KEY');
    for (const bad of ['has a space', 'line\nbreak', 'tab\there', 'k'.repeat(513)]) {
      const outcome = resolveApiKey({ K: bad }, 'K');
      expect(outcome.ok).toBe(false);
      if (!outcome.ok) expect(outcome.error).not.toContain(bad.slice(0, 5));
    }
  });
});

describe('response parsing', () => {
  test('reads usage as reported, including the OpenAI cached_tokens counter', () => {
    expect(
      extractUsage({
        prompt_tokens: 120,
        completion_tokens: 9,
        total_tokens: 129,
        prompt_tokens_details: { cached_tokens: 64 },
        cache_creation_input_tokens: 2000,
      }),
    ).toEqual({ prompt_tokens: 120, completion_tokens: 9, total_tokens: 129, cached_tokens: 64, cache_creation_input_tokens: 2000 });
  });

  // Refutes defaulting an absent counter to 0, which would read as "nothing was cached".
  test('a counter the response omits or mangles stays null instead of becoming zero', () => {
    expect(extractUsage({ prompt_tokens: 120, completion_tokens: 9 })).toEqual({
      prompt_tokens: 120,
      completion_tokens: 9,
      total_tokens: null,
      cached_tokens: null,
      cache_creation_input_tokens: null,
    });
    const mangled = { prompt_tokens: '120', completion_tokens: -3, total_tokens: 1.5, prompt_tokens_details: { cached_tokens: null } };
    expect(extractUsage(mangled)).toBeNull();
  });

  test('no usage object means unknown usage', () => {
    expect(extractUsage(undefined)).toBeNull();
    expect(extractUsage({})).toBeNull();
    expect(extractUsage([1, 2])).toBeNull();
  });

  test('a completion with tool calls and no text is an empty answer, not a failure', () => {
    const body = { choices: [{ message: { role: 'assistant', content: null, tool_calls: [{}] }, finish_reason: 'tool_calls' }] };
    expect(parseChatResponse(body)).toEqual({ ok: true, output: '', finishReason: 'tool_calls', usage: null });
  });

  test('a body without a usable first choice is unusable, not an empty answer', () => {
    const unusable = [null, 'text', {}, { choices: [] }, { choices: [{}] }, { choices: [{ message: { content: ['part'] } }] }, { choices: [{ message: 'x' }] }];
    for (const body of unusable) expect(parseChatResponse(body)).toEqual({ ok: false });
  });

  test('finish reasons are mapped to a closed set', () => {
    const finish = (value: unknown) => parseChatResponse({ choices: [{ message: { content: 'x' }, finish_reason: value }] });
    expect(finish('length')).toMatchObject({ finishReason: 'length' });
    expect(finish('weird <script>')).toMatchObject({ finishReason: 'other' });
    expect(finish(undefined)).toMatchObject({ finishReason: null });
  });
});

describe('gateway report headers', () => {
  test('reads only headers the gateway already sends, as an enum and a number', () => {
    const headers = new Headers({
      'x-vkdg-cache': 'HIT',
      'x-vkdg-tokens-saved': '412',
      'x-vkdg-stream-guard': 'active',
      'content-type': 'application/json',
      'x-request-id': 'abc',
    });
    expect(readReportHeaders(headers)).toEqual({ cache: 'hit', tokens_saved_estimate: 412, other_vkdg_headers: ['x-vkdg-stream-guard'] });
  });

  // Refutes reading a missing header as "the mode is off".
  test('absent headers are null', () => {
    expect(readReportHeaders(new Headers())).toEqual({ cache: null, tokens_saved_estimate: null, other_vkdg_headers: [] });
  });

  test('malformed values are not trusted or echoed', () => {
    const report = readReportHeaders(new Headers({ 'x-vkdg-cache': 'sk-secret-value', 'x-vkdg-tokens-saved': '12abc' }));
    expect(report.cache).toBe('other');
    expect(report.tokens_saved_estimate).toBeNull();
    expect(JSON.stringify(report)).not.toContain('sk-secret-value');
  });

  test('other gateway header names are listed, bounded, and their values never are', () => {
    const headers = new Headers();
    for (let i = 0; i < 40; i++) headers.set(`x-vkdg-extra-${String(i).padStart(2, '0')}`, `value-${i}`);
    const report = readReportHeaders(headers);
    expect(report.other_vkdg_headers.length).toBe(16);
    expect(JSON.stringify(report)).not.toContain('value-');
  });
});

function usage(overrides: Partial<UsageReport> = {}): UsageReport {
  return { prompt_tokens: 100, completion_tokens: 10, total_tokens: 110, cached_tokens: 0, cache_creation_input_tokens: null, ...overrides };
}

function quality(verdict: Verdict): Quality {
  const known = verdict !== 'unknown';
  return { verdict, required_total: 1, required_missing: known ? [] : null, forbidden_present: known ? [] : null, issues: [] };
}

function record(arm: Arm, overrides: Partial<RunRecord> = {}): RunRecord {
  return {
    case_id: 'case-a',
    arm,
    run: 1,
    session_id: 'sid',
    ok: true,
    http_status: 200,
    failure: null,
    error_code: null,
    ttfb_ms: 100,
    total_ms: 200,
    usage: usage(),
    report: null,
    finish_reason: 'stop',
    output_chars: 9,
    quality: quality('pass'),
    warnings: [],
    ...overrides,
  };
}

function failed(arm: Arm, overrides: Partial<RunRecord> = {}): RunRecord {
  return record(arm, {
    ok: false,
    http_status: 502,
    failure: 'http_status',
    ttfb_ms: 50,
    total_ms: 60,
    usage: null,
    finish_reason: null,
    output_chars: null,
    quality: quality('unknown'),
    ...overrides,
  });
}

const hit: ReportHeaders = { cache: 'hit', tokens_saved_estimate: null, other_vkdg_headers: [] };

function evalCase(promptTokens: 'unchanged' | 'may_reduce', id = 'case-a'): EvalCase {
  return {
    id,
    title: 'a case',
    category: 'short_output',
    modes: ['compression'],
    optIn: null,
    messages: [{ role: 'user', content: 'q' }],
    tools: [],
    expect: { promptTokens, required: [fact('a', 'A')], forbidden: [] },
  };
}

describe('paired comparison', () => {
  const verdicts: Array<[Verdict, Verdict, string]> = [
    ['pass', 'pass', 'both_pass'],
    ['pass', 'fail', 'regression'],
    ['fail', 'pass', 'improvement'],
    ['fail', 'fail', 'both_fail'],
    ['unknown', 'pass', 'unknown'],
    ['pass', 'unknown', 'unknown'],
  ];
  for (const [baseline, optimized, expected] of verdicts) {
    test(`a ${baseline} baseline with a ${optimized} optimized run is ${expected}`, () => {
      const pair = { baseline: record('baseline', { quality: quality(baseline) }), optimized: record('optimized', { quality: quality(optimized) }) };
      expect(pairVerdict(pair)).toBe(expected);
    });
  }

  test('a side that was never recorded makes the pair unknown', () => {
    expect(pairVerdict({ baseline: record('baseline'), optimized: null })).toBe('unknown');
  });

  // Refutes `?? 0`: counting an unreported counter as zero would invent a saving or a loss.
  test('a counter one arm did not report is unknown and stays out of the sums', () => {
    const pairs = pairRuns([
      record('baseline', { run: 1, usage: usage({ prompt_tokens: 100 }) }),
      record('optimized', { run: 1, usage: usage({ prompt_tokens: 60 }) }),
      record('baseline', { run: 2, usage: usage({ prompt_tokens: 500 }) }),
      record('optimized', { run: 2, usage: null }),
    ]);
    expect(compareUsage(pairs, 'prompt_tokens')).toEqual({
      pairs_compared: 1,
      pairs_unknown: 1,
      pairs_replayed_excluded: 0,
      baseline_sum: 100,
      optimized_sum: 60,
      delta_sum: -40,
      reduction_pct: 40,
    });
  });

  test('a missing cached counter is not read as zero cached tokens', () => {
    const pairs = pairRuns([record('baseline', { usage: usage({ cached_tokens: 0 }) }), record('optimized', { usage: usage({ cached_tokens: null }) })]);
    expect(compareUsage(pairs, 'cached_tokens')).toEqual({
      pairs_compared: 0,
      pairs_unknown: 1,
      pairs_replayed_excluded: 0,
      baseline_sum: null,
      optimized_sum: null,
      delta_sum: null,
      reduction_pct: null,
    });
    expect(compareUsage(pairs, 'prompt_tokens').pairs_compared).toBe(1);
  });

  // Refutes counting a replayed response's usage frames as new provider usage or as a saving.
  test('a response replayed from the gateway cache is excluded from usage sums and counted', () => {
    const pairs = pairRuns([record('baseline'), record('optimized', { report: hit })]);
    expect(compareUsage(pairs, 'prompt_tokens')).toEqual({
      pairs_compared: 0,
      pairs_unknown: 0,
      pairs_replayed_excluded: 1,
      baseline_sum: null,
      optimized_sum: null,
      delta_sum: null,
      reduction_pct: null,
    });
  });

  test('summaries use the real median of an odd and an even sample', () => {
    expect(summarizeNumbers([])).toBeNull();
    expect(summarizeNumbers([5, 1, 3])).toEqual({ n: 3, min: 1, median: 3, mean: 3, max: 5 });
    expect(summarizeNumbers([4, 1, 2, 3])).toEqual({ n: 4, min: 1, median: 2.5, mean: 2.5, max: 4 });
  });

  test('latency pairs are split by whether the optimized response was replayed, and failures are left out', () => {
    const pairs = pairRuns([
      record('baseline', { run: 1, ttfb_ms: 900, total_ms: 1000 }),
      record('optimized', { run: 1, ttfb_ms: 700, total_ms: 800 }),
      record('baseline', { run: 2, ttfb_ms: 900, total_ms: 1000 }),
      record('optimized', { run: 2, report: hit, ttfb_ms: 15, total_ms: 20 }),
      record('baseline', { run: 3, ttfb_ms: 900, total_ms: 1000 }),
      failed('optimized', { run: 3 }),
    ]);
    const latency = compareLatency(pairs);
    expect(latency.like_for_like.pairs).toBe(1);
    expect(latency.like_for_like.total.delta_ms).toEqual({ n: 1, min: -200, median: -200, mean: -200, max: -200 });
    expect(latency.like_for_like.ttfb.baseline_ms?.mean).toBe(900);
    expect(latency.replayed_optimized.pairs).toBe(1);
    expect(latency.replayed_optimized.total.delta_ms?.mean).toBe(-980);
  });
});

describe('protected content', () => {
  const unchanged = { promptTokens: 'unchanged' } as const;
  const pairOf = (before: number | null, after: number | null, overrides: Partial<RunRecord> = {}) => ({
    baseline: record('baseline', { usage: before === null ? null : usage({ prompt_tokens: before }) }),
    optimized: record('optimized', { usage: after === null ? null : usage({ prompt_tokens: after }), ...overrides }),
  });

  // Refutes a check with no tolerance (false alarms from provider token counts) and one that is
  // all tolerance (a real compaction slips through).
  const table: Array<[string, number | null, number | null, string]> = [
    ['equal prompts', 100, 100, 'ok'],
    ['a reduction at the small-prompt tolerance', 100, 92, 'ok'],
    ['a reduction past the small-prompt tolerance', 100, 91, 'violated'],
    ['a large prompt reduced by 1.5%', 1000, 985, 'ok'],
    ['a large prompt reduced by 2.5%', 1000, 975, 'violated'],
    ['an increase', 100, 140, 'ok'],
    ['unknown baseline usage', null, 100, 'unverified'],
    ['unknown optimized usage', 100, null, 'unverified'],
  ];
  for (const [name, before, after, expected] of table) {
    test(`${name} is ${expected}`, () => {
      expect(checkProtection(unchanged, pairOf(before, after)).status).toBe(expected);
    });
  }

  test('the gateway reporting removed tokens violates protection even when usage looks equal', () => {
    const pair = pairOf(100, 100, { report: { cache: null, tokens_saved_estimate: 40, other_vkdg_headers: [] } });
    expect(checkProtection(unchanged, pair)).toEqual({ status: 'violated', issues: ['gateway_reported_tokens_removed'] });
  });

  test('a case that may shrink is not checked, and a failed run leaves the check unverified', () => {
    expect(checkProtection({ promptTokens: 'may_reduce' }, pairOf(1000, 10)).status).toBe('not_applicable');
    expect(checkProtection(unchanged, { baseline: record('baseline'), optimized: failed('optimized') }).status).toBe('unverified');
  });
});

describe('aggregation', () => {
  test('a clean run passes and sums the comparable usage', () => {
    const records = [record('baseline'), record('optimized', { usage: usage({ prompt_tokens: 70 }) })];
    const { overall, cases } = aggregate([evalCase('may_reduce')], records);
    expect(overall.pairs).toMatchObject({ total: 1, both_pass: 1, regression: 0, unknown: 0 });
    expect(overall.usage.prompt_tokens).toMatchObject({ baseline_sum: 100, optimized_sum: 70, delta_sum: -30, reduction_pct: 30 });
    expect(cases[0].protection).toBe('not_applicable');
    expect(evaluationPassed(overall)).toBe(true);
  });

  // Refutes treating a failed request as a skipped or passing pair.
  test('a failed request is unknown, tallied by kind, and fails the run', () => {
    const { overall } = aggregate([evalCase('may_reduce')], [record('baseline'), failed('optimized', { failure: 'timeout', http_status: null })]);
    expect(overall.pairs).toMatchObject({ total: 1, unknown: 1, both_pass: 0 });
    expect(overall.quality.optimized).toEqual({ pass: 0, fail: 0, unknown: 1 });
    expect(overall.failures).toEqual({ timeout: 1 });
    expect(evaluationPassed(overall)).toBe(false);
  });

  test('a quality regression fails the run although every request succeeded', () => {
    const { overall } = aggregate([evalCase('may_reduce')], [record('baseline'), record('optimized', { quality: quality('fail') })]);
    expect(overall.pairs.regression).toBe(1);
    expect(evaluationPassed(overall)).toBe(false);
  });

  test('a protected case that shrank fails the run although both answers pass', () => {
    const records = [record('baseline', { usage: usage({ prompt_tokens: 1000 }) }), record('optimized', { usage: usage({ prompt_tokens: 400 }) })];
    const { overall, cases } = aggregate([evalCase('unchanged')], records);
    expect(cases[0].protection).toBe('violated');
    expect(cases[0].protection_issues).toEqual(['prompt_tokens_reduced']);
    expect(overall.protection.violated_cases).toBe(1);
    expect(evaluationPassed(overall)).toBe(false);
  });

  test('a run that recorded nothing never passes', () => {
    expect(evaluationPassed(aggregate([], []).overall)).toBe(false);
  });

  test('warnings are tallied by code across arms', () => {
    const records = [
      record('baseline', { warnings: ['cached_usage_counter_missing'] }),
      record('optimized', { warnings: ['cached_usage_counter_missing', 'truncated_by_max_tokens'] }),
    ];
    expect(aggregate([evalCase('may_reduce')], records).overall.warnings).toEqual({ cached_usage_counter_missing: 2, truncated_by_max_tokens: 1 });
  });

  // Refutes labelling a mode from the case design alone: only what a response showed counts.
  test('mode evidence reports only what the responses showed', () => {
    const quiet = aggregate([evalCase('may_reduce')], [record('baseline'), record('optimized')]).cases[0];
    expect(quiet.mode_evidence).toEqual({ response_cache: 'not_observed', request_shrink: 'not_reported' });
    const shown = aggregate(
      [evalCase('may_reduce')],
      [record('baseline'), record('optimized', { report: { cache: 'hit', tokens_saved_estimate: 9, other_vkdg_headers: [] } })],
    ).cases[0];
    expect(shown.mode_evidence).toEqual({ response_cache: 'hit_observed', request_shrink: 'tokens_saved_reported' });
    expect(shown.designed_for_modes).toEqual(['compression']);
  });
});

describe('run warnings', () => {
  const none: ReportHeaders = { cache: null, tokens_saved_estimate: null, other_vkdg_headers: [] };

  test('warns when the cached usage counter is missing and stays silent when it is reported, even as zero', () => {
    expect(runWarnings('optimized', usage({ cached_tokens: null }), 'stop', none)).toEqual(['cached_usage_counter_missing']);
    expect(runWarnings('optimized', usage({ cached_tokens: 0 }), 'stop', none)).toEqual([]);
  });

  test('warns about missing usage, truncation and a baseline that was replayed', () => {
    expect(runWarnings('optimized', null, 'stop', none)).toEqual(['usage_missing']);
    expect(runWarnings('optimized', usage({ cached_tokens: 0 }), 'length', none)).toEqual(['truncated_by_max_tokens']);
    expect(runWarnings('baseline', usage({ cached_tokens: 0 }), 'stop', hit)).toEqual(['baseline_replayed_from_cache']);
    expect(runWarnings('optimized', usage({ cached_tokens: 0 }), 'stop', hit)).toEqual([]);
  });
});

describe('http bounds', () => {
  const deps = { fetchImpl: fetch, now: () => performance.now() };
  const limits = { timeoutMs: 2000, maxResponseBytes: 1024 };

  async function withServer<T>(handler: (request: Request) => Response | Promise<Response>, use: (url: string) => Promise<T>): Promise<T> {
    const server = Bun.serve({ port: 0, hostname: '127.0.0.1', fetch: handler });
    try {
      return await use(`http://127.0.0.1:${server.port}/`);
    } finally {
      await server.stop(true);
    }
  }

  test('a normal response is read whole, with ttfb no later than total', async () => {
    const respond = () => new Response('{"ok":true}', { headers: { 'x-vkdg-cache': 'hit' } });
    const outcome = await withServer(respond, (url) => postJson(url, {}, '{}', limits, deps));
    if (outcome.kind !== 'response') throw new Error('expected a response');
    expect(outcome.text).toBe('{"ok":true}');
    expect(outcome.headers.get('x-vkdg-cache')).toBe('hit');
    expect(outcome.ttfbMs).toBeLessThanOrEqual(outcome.totalMs);
  });

  test('a response past the byte bound is cut off and reported as body_too_large', async () => {
    const outcome = await withServer(() => new Response('x'.repeat(10_000)), (url) => postJson(url, {}, '{}', limits, deps));
    expect(outcome).toMatchObject({ kind: 'failure', failure: 'body_too_large', status: 200 });
  });

  test('a server that never answers is cut off by the timeout', async () => {
    const silent = () => new Promise<Response>(() => {});
    const outcome = await withServer(silent, (url) => postJson(url, {}, '{}', { timeoutMs: 150, maxResponseBytes: 1024 }, deps));
    expect(outcome).toMatchObject({ kind: 'failure', failure: 'timeout', status: null, ttfbMs: null });
  });

  // Refutes a timeout that only covers the headers: a body that stalls must be cut off too.
  test('a body that stalls after its headers is cut off by the same timeout', async () => {
    const stalls = () =>
      new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(new TextEncoder().encode('{'));
          },
        }),
      );
    const outcome = await withServer(stalls, (url) => postJson(url, {}, '{}', { timeoutMs: 150, maxResponseBytes: 1024 }, deps));
    expect(outcome).toMatchObject({ kind: 'failure', failure: 'timeout', status: 200 });
  });

  test('a refused connection is a network failure labelled by error class', async () => {
    const server = Bun.serve({ port: 0, hostname: '127.0.0.1', fetch: () => new Response('') });
    const url = `http://127.0.0.1:${server.port}/`;
    await server.stop(true);
    const outcome = await postJson(url, {}, '{}', limits, deps);
    if (outcome.kind !== 'failure') throw new Error('expected a failure');
    expect(outcome.failure).toBe('network');
    expect(outcome.errorCode).toMatch(/^[A-Za-z0-9_.:-]+$/);
  });

  test('a non-2xx response comes back with an empty body, never the provider text', async () => {
    const respond = () => new Response('upstream said: sk-provider-secret', { status: 502 });
    const outcome = await withServer(respond, (url) => postJson(url, {}, '{}', limits, deps));
    expect(outcome).toMatchObject({ kind: 'response', status: 502, text: '' });
  });

  // Refutes following redirects with the Authorization header attached.
  test('a redirect is not followed, so the key never reaches another host', async () => {
    let reached = 0;
    const target = () => {
      reached += 1;
      return new Response('target');
    };
    await withServer(target, async (targetUrl) => {
      const redirect = () => new Response(null, { status: 302, headers: { location: targetUrl } });
      const outcome = await withServer(redirect, (url) => postJson(url, { authorization: 'Bearer k' }, '{}', limits, deps));
      expect(outcome.kind === 'failure' || outcome.status === 302).toBe(true);
    });
    expect(reached).toBe(0);
  });
});

const KEY = 'sk-test-secret-0123456789';

interface Seen {
  url: string;
  headers: Record<string, string>;
  body: string;
}

function recordingFetch(respond: (seen: Seen) => Response | Promise<Response>): { fetchImpl: FetchLike; seen: Seen[] } {
  const seen: Seen[] = [];
  const fetchImpl: FetchLike = async (url, init) => {
    const entry: Seen = { url, headers: { ...(init.headers as Record<string, string>) }, body: String(init.body) };
    seen.push(entry);
    return respond(entry);
  };
  return { fetchImpl, seen };
}

/** A clock that advances 10 ms per reading, so timings are exact. */
function fakeClock(step = 10): () => number {
  let now = 0;
  return () => (now += step);
}

function execConfig(overrides: Partial<ExecConfig> = {}): ExecConfig {
  return {
    baseUrl: 'http://127.0.0.1:9',
    model: 'test-model',
    apiKey: KEY,
    runs: 1,
    maxTokens: 128,
    timeoutMs: 1000,
    maxResponseBytes: 65_536,
    nonce: 'nonce0000001',
    ...overrides,
  };
}

function chatBody(content: string, reported: Record<string, unknown> | null): string {
  const completion = { id: 'chatcmpl-1', object: 'chat.completion', model: 'test-model', choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }] };
  return JSON.stringify(reported === null ? completion : { ...completion, usage: reported });
}

/** The answer a correct model gives, keyed on the format line each shipped case ends with. */
function correctAnswer(body: { messages: Array<{ content: unknown }> }): string {
  const last = JSON.stringify(body.messages[body.messages.length - 1].content);
  if (last.includes('TICKET=<id>')) return 'TICKET=OPS-4417 WINDOW=25';
  if (last.includes('ARTIFACT=<file name')) return 'ARTIFACT=vkdg-linux-amd64-0.4.2.tar.gz WARNINGS=3';
  if (last.includes('CODE=<error code>')) return 'CODE=E0382 FILE=src/router/pool.rs LINE=128 HUNKS=2';
  if (last.includes('DOWN=<service>')) return 'DOWN=worker SINCE=2026-03-14T09:12:44Z';
  if (last.includes('CODENAME=<value>')) return 'CODENAME=HARBOR-52';
  if (last.includes('TAG=<tag>')) return 'TAG=LANTERN-64';
  return 'I do not know';
}

/** A gateway whose model answers correctly. Only the baseline response reports a cached-token counter. */
function healthyGateway(seen: Seen): Response {
  const baseline = seen.headers['x-vkdg-cache'] === 'none';
  const reported = baseline
    ? { prompt_tokens: 120, completion_tokens: 9, total_tokens: 129, prompt_tokens_details: { cached_tokens: 64 } }
    : { prompt_tokens: 120, completion_tokens: 9, total_tokens: 129 };
  const answer = correctAnswer(JSON.parse(seen.body) as { messages: Array<{ content: unknown }> });
  return new Response(chatBody(answer, reported), { headers: { 'content-type': 'application/json' } });
}

describe('paired runs against a fake gateway', () => {
  const testCase = shipped('short-output-no-change');

  const failures: Array<[string, () => Response, string]> = [
    ['an error status', () => new Response('provider said sk-provider-secret', { status: 502 }), 'http_status'],
    ['a body that is not JSON', () => new Response('<html>sk-provider-secret</html>'), 'invalid_json'],
    ['JSON without a choice', () => new Response(JSON.stringify({ error: 'sk-provider-secret' })), 'invalid_shape'],
  ];
  for (const [name, respond, kind] of failures) {
    test(`${name} is a failed run with unknown output, and its body is never echoed`, async () => {
      const { fetchImpl } = recordingFetch(respond);
      const run = await runOnce(testCase, 'optimized', 1, '{}', execConfig(), { fetchImpl, now: fakeClock() });
      expect(run).toMatchObject({ ok: false, failure: kind, usage: null, output_chars: null });
      expect(run.quality).toMatchObject({ verdict: 'unknown', required_missing: null, forbidden_present: null });
      expect(JSON.stringify(run)).not.toContain('sk-provider-secret');
    });
  }

  test('a thrown network error is a failed run labelled by class, never by message', async () => {
    const fetchImpl: FetchLike = async () => {
      throw Object.assign(new Error('connect to https://internal.example failed with sk-provider-secret'), { code: 'ECONNREFUSED' });
    };
    const run = await runOnce(testCase, 'baseline', 1, '{}', execConfig(), { fetchImpl, now: fakeClock() });
    expect(run).toMatchObject({ ok: false, failure: 'network', error_code: 'ECONNREFUSED', http_status: null });
    expect(JSON.stringify(run)).not.toContain('internal.example');
    expect(JSON.stringify(run)).not.toContain('sk-provider-secret');
  });

  test('ttfb and total are the clock readings around the request, in that order', async () => {
    const { fetchImpl } = recordingFetch(healthyGateway);
    const body = JSON.stringify(buildRequestBody(testCase, { model: 'test-model', maxTokens: 128 }));
    const run = await runOnce(testCase, 'optimized', 1, body, execConfig(), { fetchImpl, now: fakeClock(10) });
    expect(run).toMatchObject({ ok: true, ttfb_ms: 10, total_ms: 20, http_status: 200 });
  });

  test('both arms send the identical body; only the bypass headers and the session id differ', async () => {
    const cases = [shipped('short-output-no-change'), shipped('protected-error-stack-code-diff')];
    const { fetchImpl, seen } = recordingFetch(healthyGateway);
    const config = execConfig({ runs: 2 });
    const records = await runEvaluation(cases, config, { fetchImpl, now: fakeClock() });
    expect(seen.length).toBe(cases.length * 2 * 2);
    for (const each of cases) {
      const ids = { baseline: makeSessionId(config.nonce, each.id, 'baseline'), optimized: makeSessionId(config.nonce, each.id, 'optimized') };
      const mine = seen.filter((entry) => entry.headers['x-session-id'] === ids.baseline || entry.headers['x-session-id'] === ids.optimized);
      expect(mine.length).toBe(4);
      expect(new Set(mine.map((entry) => entry.body)).size).toBe(1);
      expect(JSON.parse(mine[0].body)).toMatchObject({ model: 'test-model', max_tokens: 128, temperature: 0, stream: false });
      expect(mine.map((entry) => (entry.headers['x-session-id'] === ids.baseline ? 'baseline' : 'optimized'))).toEqual([
        'baseline',
        'optimized',
        'optimized',
        'baseline',
      ]);
      for (const entry of mine) {
        const isBaseline = entry.headers['x-session-id'] === ids.baseline;
        expect(entry.headers['x-vkdg-compression']).toBe(isBaseline ? 'none' : undefined);
        expect(entry.headers['x-vkdg-cache']).toBe(isBaseline ? 'none' : undefined);
        expect(entry.headers.authorization).toBe(`Bearer ${KEY}`);
        expect(entry.url).toBe(`${config.baseUrl}/v1/chat/completions`);
      }
    }
    expect(new Set(seen.map((entry) => entry.headers['x-session-id'])).size).toBe(cases.length * 2);
    expect(records.length).toBe(seen.length);
  });

  test('reported usage is captured per arm, and the missing cached counter is a warning, not a zero', async () => {
    const { fetchImpl } = recordingFetch(healthyGateway);
    const records = await runEvaluation([testCase], execConfig(), { fetchImpl, now: fakeClock() });
    const baseline = records.find((entry) => entry.arm === 'baseline');
    const optimized = records.find((entry) => entry.arm === 'optimized');
    expect(baseline?.usage).toEqual({ prompt_tokens: 120, completion_tokens: 9, total_tokens: 129, cached_tokens: 64, cache_creation_input_tokens: null });
    expect(baseline?.warnings).toEqual([]);
    expect(optimized?.usage?.cached_tokens).toBeNull();
    expect(optimized?.warnings).toEqual(['cached_usage_counter_missing']);
    expect(records.map((entry) => entry.quality.verdict)).toEqual(['pass', 'pass']);
  });

  test('the report holds ids and numbers only: no key, prompt, answer or provider text', async () => {
    const cases = [shipped('short-output-no-change'), shipped('protected-error-stack-code-diff')];
    const { fetchImpl } = recordingFetch(healthyGateway);
    const config = execConfig();
    const records = await runEvaluation(cases, config, { fetchImpl, now: fakeClock() });
    const selection = { chosen: cases, run: cases, skipped: [] };
    const text = JSON.stringify(buildExecutedReport({ selection, totalCases: SHIPPED.length, config, records }));
    for (const leaked of [KEY, 'terse assistant', 'OPS-4417', 'E0382', 'pool.rs', 'Reply with exactly']) expect(text).not.toContain(leaked);
  });
});

describe('command line entry', () => {
  const gateway = ['--url', 'http://127.0.0.1:1', '--model', 'test-model'];

  function harness(overrides: Partial<MainIo> = {}) {
    const out: string[] = [];
    const err: string[] = [];
    let calls = 0;
    const io: MainIo = {
      env: { VKDG_API_KEY: KEY },
      stdout: (text) => {
        out.push(text);
      },
      stderr: (text) => {
        err.push(text);
      },
      fetchImpl: async () => {
        calls += 1;
        throw new Error('the network must not be used');
      },
      now: fakeClock(),
      nonce: () => 'nonce0000001',
      ...overrides,
    };
    return { io, out, err, calls: () => calls };
  }

  // Refutes a default run that touches the network or implies a measured result.
  test('without --execute nothing is sent and no quality, latency or savings claim is made', async () => {
    const { io, out, err, calls } = harness();
    expect(await main([], io)).toBe(0);
    expect(calls()).toBe(0);
    const report = JSON.parse(out.join(''));
    expect(report).toMatchObject({
      mode: 'offline',
      status: 'checked',
      passed: true,
      claims: { model_quality: 'not_evaluated', latency: 'not_evaluated', savings: 'not_evaluated' },
      results: null,
      execution: null,
    });
    expect(report.plan.length).toBe(SHIPPED.length);
    const skipped = report.plan.filter((entry: { execution: string }) => entry.execution === 'skipped');
    expect(skipped.map((entry: { id: string }) => entry.id)).toEqual(['multimodal-inline-image-skip']);
    expect(err).toEqual([]);
  });

  test('--execute without the key variable stops before any request and names only the variable', async () => {
    const { io, out, err, calls } = harness({ env: {} });
    expect(await main(['--execute', ...gateway], io)).toBe(2);
    expect(calls()).toBe(0);
    expect(out).toEqual([]);
    expect(err.join('')).toContain('VKDG_API_KEY');
  });

  test('bad arguments exit 2 with a message on stderr and nothing on stdout', async () => {
    const bad = [['--execute'], ['--runs', '9'], ['--cases', 'no-such-case'], ['--execute', ...gateway, '--cases', 'multimodal-inline-image-skip']];
    for (const argv of bad) {
      const { io, out, err, calls } = harness();
      expect(await main(argv, io)).toBe(2);
      expect(out).toEqual([]);
      expect(err.join('')).toContain('error:');
      expect(calls()).toBe(0);
    }
  });

  test('--execute runs both arms of every default case and reports a pass with exit 0', async () => {
    const { fetchImpl, seen } = recordingFetch(healthyGateway);
    const { io, out, err } = harness({ fetchImpl });
    expect(await main(['--execute', ...gateway, '--runs', '2'], io)).toBe(0);
    const runnable = SHIPPED.filter((entry) => entry.optIn === null).length;
    expect(seen.length).toBe(runnable * 2 * 2);
    expect(seen.some((entry) => entry.body.includes('image_url'))).toBe(false);
    expect(err.filter((line) => line.startsWith('[')).length).toBe(seen.length);
    expect(err).toContain(`warning: cached_usage_counter_missing in ${runnable * 2} run(s)\n`);
    const report = JSON.parse(out.join(''));
    expect(report).toMatchObject({ mode: 'execute', status: 'completed', passed: true });
    expect(report.results.overall.runs).toEqual({ total: seen.length, ok: seen.length, failed: 0 });
    expect(report.results.overall.pairs).toMatchObject({ both_pass: runnable * 2, unknown: 0 });
    expect(report.results.overall.warnings.cached_usage_counter_missing).toBe(runnable * 2);
  });

  test('--key-env names the variable that holds the key', async () => {
    const { fetchImpl, seen } = recordingFetch(healthyGateway);
    const { io } = harness({ fetchImpl, env: { EVAL_KEY: 'sk-other-key' } });
    const argv = ['--execute', ...gateway, '--cases', 'short-output-no-change', '--key-env', 'EVAL_KEY'];
    expect(await main(argv, io)).toBe(0);
    expect(seen.every((entry) => entry.headers.authorization === 'Bearer sk-other-key')).toBe(true);
  });

  test('the opt-in multimodal case is sent only when asked for', async () => {
    const { fetchImpl, seen } = recordingFetch(healthyGateway);
    const { io } = harness({ fetchImpl });
    const argv = ['--execute', ...gateway, '--cases', 'multimodal-inline-image-skip', '--include-multimodal'];
    expect(await main(argv, io)).toBe(0);
    expect(seen.length).toBe(2);
    expect(seen.every((entry) => entry.body.includes('data:image/png;base64,'))).toBe(true);
  });

  test('a failing gateway fails the run with exit 1 and its body is never printed', async () => {
    const { fetchImpl } = recordingFetch(() => new Response('upstream said sk-provider-secret', { status: 502 }));
    const { io, out } = harness({ fetchImpl });
    expect(await main(['--execute', ...gateway, '--cases', 'short-output-no-change'], io)).toBe(1);
    const text = out.join('');
    expect(text).not.toContain('sk-provider-secret');
    const report = JSON.parse(text);
    expect(report.passed).toBe(false);
    expect(report.results.overall.failures).toEqual({ http_status: 2 });
    expect(report.results.overall.quality.optimized).toEqual({ pass: 0, fail: 0, unknown: 1 });
  });

  test('a wrong answer fails the run with exit 1 and names the missing fact by id only', async () => {
    const { fetchImpl } = recordingFetch(() => new Response(chatBody('TICKET=OPS-0000', { prompt_tokens: 5, completion_tokens: 2, total_tokens: 7 })));
    const { io, out } = harness({ fetchImpl });
    expect(await main(['--execute', ...gateway, '--cases', 'short-output-no-change'], io)).toBe(1);
    const text = out.join('');
    expect(text).toContain('required_fact_missing:window');
    expect(text).not.toContain('OPS-0000');
  });

  test('invalid fixtures stop the run before any request', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'vkdg-eval-'));
    try {
      const path = join(dir, 'cases.json');
      await writeFile(path, JSON.stringify({ schema: FIXTURE_SCHEMA, cases: [{ id: 'Bad Id' }] }));
      const { io, out, calls } = harness();
      expect(await main(['--execute', ...gateway, '--fixtures', path], io)).toBe(1);
      expect(calls()).toBe(0);
      expect(JSON.parse(out.join(''))).toMatchObject({ status: 'fixtures_invalid', passed: false });
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
