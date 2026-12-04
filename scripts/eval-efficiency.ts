#!/usr/bin/env bun
/**
 * Paired efficiency evaluation for the VKDG gateway.
 *
 * The same synthetic requests are sent twice: once with every efficiency policy
 * bypassed (baseline: `X-VKDG-Compression: none`, `X-VKDG-Cache: none`) and once the
 * way a normal client calls the gateway (optimized: no bypass headers).
 *
 * Default run is OFFLINE: it validates the fixtures and prints what would be sent.
 * Nothing is sent, so the output says NOTHING about model quality, latency or
 * savings. `--execute` is the only way to touch the network.
 *
 *   bun scripts/eval-efficiency.ts
 *   VKDG_API_KEY=... bun scripts/eval-efficiency.ts --execute \
 *     --url https://gateway.example --model <model-id> --runs 2
 *   bun test scripts/eval-efficiency.test.ts
 *
 * The report (JSON on stdout) carries ids, numbers and quality issue codes only: no
 * key, prompt, answer or upstream error body is ever printed. Exit codes: 0 = all
 * checks passed, 1 = a request failed or a quality/protection check failed (or the
 * fixtures are invalid), 2 = bad arguments or missing key.
 */
import { join } from 'node:path';

// ── Limits and vocabulary ───────────────────────────────────────────────────

export const FIXTURE_SCHEMA = 'vkdg-efficiency-cases/1';
export const REPORT_SCHEMA = 'vkdg-efficiency-eval-report/1';
export const ENDPOINT_PATH = '/v1/chat/completions';
export const DEFAULT_KEY_ENV = 'VKDG_API_KEY';
export const SESSION_PREFIX = 'vkdg-eval';
export const DEFAULT_FIXTURES_PATH = join(import.meta.dir, '..', 'spec', 'efficiency', 'cases.json');

export const LIMITS = {
  runsMin: 1,
  runsMax: 5,
  runsDefault: 1,
  maxTokensMin: 1,
  maxTokensMax: 4096,
  maxTokensDefault: 128,
  timeoutMsMin: 100,
  timeoutMsMax: 300_000,
  timeoutMsDefault: 60_000,
  responseBytesMin: 256,
  responseBytesMax: 16 * 1024 * 1024,
  responseBytesDefault: 1024 * 1024,
  fixtureFileBytesMax: 256 * 1024,
  casesMax: 32,
  messagesMax: 400,
  segmentsMax: 32,
  partsMax: 8,
  toolsMax: 8,
  factsMax: 16,
  factTextMax: 200,
  repeatMax: 2000,
  /** Each expanded case request must stay below this many bytes. */
  caseRequestBytesMax: 100_000,
  problemsMax: 50,
} as const;

/** Tolerance for "prompt tokens must not shrink" checks: providers may count a few tokens differently. */
export const PROTECTED_TOKEN_TOLERANCE = { absolute: 8, ratio: 0.02 } as const;

/** What the baseline arm sends on top of the common headers. The optimized arm sends none. */
export const BASELINE_BYPASS_HEADERS: Readonly<Record<string, string>> = Object.freeze({
  'x-vkdg-compression': 'none',
  'x-vkdg-cache': 'none',
});

export const ARMS = ['baseline', 'optimized'] as const;
export type Arm = (typeof ARMS)[number];
export const ROLES = ['system', 'user', 'assistant', 'tool'] as const;
export type Role = (typeof ROLES)[number];
export const CATEGORIES = [
  'short_output',
  'repeated_log',
  'protected_content',
  'tool_history',
  'long_history',
  'multimodal',
] as const;
export type Category = (typeof CATEGORIES)[number];
/** Efficiency modes a case is designed to exercise. Dedup needs concurrent identical requests, so it is not listed. */
export const MODES = ['response_cache', 'compression', 'compaction_truncate', 'compaction_summarize'] as const;
export type Mode = (typeof MODES)[number];
export const OPT_INS = ['multimodal'] as const;
export type OptIn = (typeof OPT_INS)[number];
export const PROMPT_EXPECTATIONS = ['unchanged', 'may_reduce'] as const;
export type PromptTokensExpectation = (typeof PROMPT_EXPECTATIONS)[number];
export const MATCH_KINDS = ['substring', 'token'] as const;
export type MatchKind = (typeof MATCH_KINDS)[number];

/** The only images a fixture may carry: inline, synthetic, never fetched from anywhere. */
export const SYNTHETIC_IMAGES: Readonly<Record<string, string>> = Object.freeze({
  'synthetic:pixel':
    'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg==',
});

const CASE_ID_RE = /^[a-z0-9][a-z0-9-]{0,47}$/;
const FACT_ID_RE = /^[a-z0-9][a-z0-9_-]{0,39}$/;
/** Tool names and tool call ids. */
const TOOL_TOKEN_RE = /^[A-Za-z0-9_-]{1,64}$/;
const MODEL_RE = /^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,199}$/;
const ENV_NAME_RE = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;

// ── Types ───────────────────────────────────────────────────────────────────

export interface ToolCall {
  id: string;
  type: 'function';
  function: { name: string; arguments: string };
}
export type ContentPart = { type: 'text'; text: string } | { type: 'image_url'; image_url: { url: string } };
export interface ChatMessage {
  role: Role;
  content: string | ContentPart[] | null;
  tool_calls?: ToolCall[];
  tool_call_id?: string;
}
export interface ToolDef {
  type: 'function';
  function: { name: string; description: string; parameters: Record<string, unknown> };
}
export interface FactSpec {
  id: string;
  text: string;
  match: MatchKind;
  ignoreCase: boolean;
}
export interface Expectations {
  promptTokens: PromptTokensExpectation;
  required: FactSpec[];
  forbidden: FactSpec[];
}
export interface EvalCase {
  id: string;
  title: string;
  category: Category;
  modes: Mode[];
  optIn: OptIn | null;
  messages: ChatMessage[];
  tools: ToolDef[];
  expect: Expectations;
}

export type Result<T> = { ok: true; value: T } | { ok: false; error: string };

// ── Small utilities ─────────────────────────────────────────────────────────

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

export function round(value: number, digits = 1): number {
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

export function utf8Bytes(text: string): number {
  return Buffer.byteLength(text, 'utf8');
}

/** Rough input-token estimate (bytes / 4). An estimate, never provider usage. */
export function estimateTokens(bytes: number): number {
  return Math.ceil(bytes / 4);
}

/** Keeps only characters that are safe to print as an identifier. */
export function sanitizeLabel(text: string, max = 40): string {
  return text.replace(/[^A-Za-z0-9_.:-]/g, '_').slice(0, max);
}

// ── CLI ─────────────────────────────────────────────────────────────────────

interface CommonOptions {
  keyEnv: string;
  runs: number;
  maxTokens: number;
  timeoutMs: number;
  maxResponseBytes: number;
  cases: string[] | null;
  fixturesPath: string;
  includeMultimodal: boolean;
}
/** `execute: true` always carries the gateway and the model: a real request never uses a default for either. */
export type CliOptions =
  | (CommonOptions & { execute: false; url: string | null; model: string | null })
  | (CommonOptions & { execute: true; url: string; model: string });
export type ParsedCli = { ok: true; help: true } | { ok: true; help: false; options: CliOptions } | { ok: false; error: string };

const VALUE_FLAGS: Record<string, true> = {
  url: true,
  model: true,
  'key-env': true,
  runs: true,
  'max-tokens': true,
  'timeout-ms': true,
  'max-response-bytes': true,
  cases: true,
  fixtures: true,
};
const SWITCH_FLAGS: Record<string, true> = { execute: true, 'include-multimodal': true, help: true };

export const HELP = `Usage: bun scripts/eval-efficiency.ts [options]

Without --execute nothing is sent: fixtures are validated and the plan is printed.
That says nothing about model quality, latency or savings.

  --execute                  send real requests (baseline vs optimized, sequential)
  --url <base>               gateway base URL, without /v1 (required with --execute)
  --model <id>               model id, same for both arms (required with --execute)
  --key-env <NAME>           environment variable holding the client key (default ${DEFAULT_KEY_ENV})
  --runs <1..${LIMITS.runsMax}>              repetitions per case and arm (default ${LIMITS.runsDefault})
  --max-tokens <n>           max_tokens for both arms (default ${LIMITS.maxTokensDefault})
  --timeout-ms <n>           per-request timeout (default ${LIMITS.timeoutMsDefault})
  --max-response-bytes <n>   response body bound (default ${LIMITS.responseBytesDefault})
  --cases <id,id>            run only these case ids
  --fixtures <path>          fixture file (default spec/efficiency/cases.json)
  --include-multimodal       also send the opt-in multimodal case (inline synthetic image)
  --help

Exit codes: 0 passed, 1 failed checks or failed requests, 2 bad arguments.
`;

function boundedInt(raw: string | undefined, flag: string, min: number, max: number, fallback: number): Result<number> {
  if (raw === undefined) return { ok: true, value: fallback };
  const error = `--${flag} must be an integer from ${min} to ${max}`;
  if (!/^\d{1,9}$/.test(raw)) return { ok: false, error };
  const value = Number(raw);
  if (value < min || value > max) return { ok: false, error };
  return { ok: true, value };
}

/** The gateway base: http(s), no credentials/query/fragment, plain http only on loopback. */
export function validateBaseUrl(raw: string): Result<string> {
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    return { ok: false, error: '--url must be an absolute http(s) URL' };
  }
  if (url.protocol !== 'https:' && url.protocol !== 'http:') {
    return { ok: false, error: '--url must use http or https' };
  }
  if (url.username !== '' || url.password !== '') {
    return { ok: false, error: '--url must not carry credentials; the key comes from the environment' };
  }
  if (url.search !== '' || url.hash !== '') {
    return { ok: false, error: '--url must not carry a query or fragment' };
  }
  const loopback = url.hostname === 'localhost' || url.hostname === '[::1]' || /^127(\.\d{1,3}){3}$/.test(url.hostname);
  if (url.protocol === 'http:' && !loopback) {
    return { ok: false, error: '--url must be https unless the host is loopback, so the key never travels in clear text' };
  }
  const path = url.pathname.replace(/\/+$/, '');
  if (/(^|\/)v1(\/|$)/.test(path)) {
    return { ok: false, error: `--url is the gateway base: ${ENDPOINT_PATH} is appended to it` };
  }
  return { ok: true, value: `${url.origin}${path}` };
}

function parseList(raw: string, flag: string): Result<string[]> {
  const items = raw.split(',').map((item) => item.trim());
  if (items.length === 0 || items.some((item) => item === '')) {
    return { ok: false, error: `--${flag} must be a comma-separated list without empty items` };
  }
  return { ok: true, value: [...new Set(items)] };
}

export function parseCliArgs(argv: readonly string[]): ParsedCli {
  const values = new Map<string, string>();
  const switches = new Set<string>();
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (!arg.startsWith('--')) return { ok: false, error: 'unexpected argument: every option starts with --' };
    const eq = arg.indexOf('=');
    const name = eq === -1 ? arg.slice(2) : arg.slice(2, eq);
    if (name === 'key') {
      return { ok: false, error: '--key is not supported: the key is read from an environment variable named with --key-env' };
    }
    if (SWITCH_FLAGS[name] === true) {
      if (eq !== -1) return { ok: false, error: `--${name} takes no value` };
      if (switches.has(name)) return { ok: false, error: `--${name} given twice` };
      switches.add(name);
      continue;
    }
    if (VALUE_FLAGS[name] !== true) return { ok: false, error: `unknown option --${sanitizeLabel(name, 32)}` };
    if (values.has(name)) return { ok: false, error: `--${name} given twice` };
    if (eq !== -1) {
      values.set(name, arg.slice(eq + 1));
    } else {
      const next = argv[i + 1];
      if (next === undefined || next.startsWith('--')) return { ok: false, error: `--${name} needs a value` };
      values.set(name, next);
      i++;
    }
  }
  if (switches.has('help')) return { ok: true, help: true };

  const runs = boundedInt(values.get('runs'), 'runs', LIMITS.runsMin, LIMITS.runsMax, LIMITS.runsDefault);
  if (!runs.ok) return runs;
  const maxTokens = boundedInt(values.get('max-tokens'), 'max-tokens', LIMITS.maxTokensMin, LIMITS.maxTokensMax, LIMITS.maxTokensDefault);
  if (!maxTokens.ok) return maxTokens;
  const timeoutMs = boundedInt(values.get('timeout-ms'), 'timeout-ms', LIMITS.timeoutMsMin, LIMITS.timeoutMsMax, LIMITS.timeoutMsDefault);
  if (!timeoutMs.ok) return timeoutMs;
  const responseBytes = boundedInt(
    values.get('max-response-bytes'),
    'max-response-bytes',
    LIMITS.responseBytesMin,
    LIMITS.responseBytesMax,
    LIMITS.responseBytesDefault,
  );
  if (!responseBytes.ok) return responseBytes;

  let url: string | null = null;
  const rawUrl = values.get('url');
  if (rawUrl !== undefined) {
    const checked = validateBaseUrl(rawUrl);
    if (!checked.ok) return checked;
    url = checked.value;
  }
  const model = values.get('model') ?? null;
  if (model !== null && !MODEL_RE.test(model)) {
    return { ok: false, error: '--model must be a model id (letters, digits and . _ : / @ + -)' };
  }
  const keyEnv = values.get('key-env') ?? DEFAULT_KEY_ENV;
  if (!ENV_NAME_RE.test(keyEnv)) return { ok: false, error: '--key-env must be an environment variable name' };

  let cases: string[] | null = null;
  const rawCases = values.get('cases');
  if (rawCases !== undefined) {
    const list = parseList(rawCases, 'cases');
    if (!list.ok) return list;
    if (list.value.length > LIMITS.casesMax || list.value.some((id) => !CASE_ID_RE.test(id))) {
      return { ok: false, error: '--cases must list case ids (lowercase letters, digits, hyphens)' };
    }
    cases = list.value;
  }
  const fixturesPath = values.get('fixtures') ?? DEFAULT_FIXTURES_PATH;
  if (fixturesPath === '' || fixturesPath.length > 4096) return { ok: false, error: '--fixtures must be a file path' };

  const common = {
    keyEnv,
    runs: runs.value,
    maxTokens: maxTokens.value,
    timeoutMs: timeoutMs.value,
    maxResponseBytes: responseBytes.value,
    cases,
    fixturesPath,
    includeMultimodal: switches.has('include-multimodal'),
  };
  if (!switches.has('execute')) return { ok: true, help: false, options: { ...common, execute: false, url, model } };
  if (url === null || model === null) {
    return { ok: false, error: '--execute needs both --url and --model: real requests never use defaults' };
  }
  return { ok: true, help: false, options: { ...common, execute: true, url, model } };
}

/** The client key from the environment. The message names the variable, never its value. */
export function resolveApiKey(env: Readonly<Record<string, string | undefined>>, name: string): Result<string> {
  const raw = env[name];
  if (raw === undefined || raw.trim() === '') {
    return { ok: false, error: `environment variable ${name} is not set` };
  }
  const key = raw.trim();
  if (key.length > 512 || !/^[\x21-\x7e]+$/.test(key)) {
    return { ok: false, error: `environment variable ${name} does not hold a usable header value` };
  }
  return { ok: true, value: key };
}

// ── Fixtures ────────────────────────────────────────────────────────────────

/** Records one problem; the path says where and the message names fields, never fixture values. */
export type Report = (path: string, message: string) => void;

function checkKeys(value: Record<string, unknown>, allowed: readonly string[], path: string, report: Report): void {
  for (const key of Object.keys(value)) {
    if (!allowed.includes(key)) report(path, `unknown field ${sanitizeLabel(key)}`);
  }
}

function readString(value: unknown, path: string, report: Report, max: number): string | null {
  if (typeof value !== 'string' || value.trim() === '' || value.length > max) {
    report(path, `must be a non-empty string of at most ${max} characters`);
    return null;
  }
  return value;
}

function readRepeat(value: unknown): number | null {
  return typeof value === 'number' && Number.isInteger(value) && value >= 1 && value <= LIMITS.repeatMax ? value : null;
}

/** Replaces `{i}` in every string of `value` with the 1-based repetition index. */
function substituteIndex(value: unknown, index: number): unknown {
  if (typeof value === 'string') return value.split('{i}').join(String(index));
  if (Array.isArray(value)) return value.map((item) => substituteIndex(item, index));
  if (isRecord(value)) {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, substituteIndex(item, index)]));
  }
  return value;
}

/**
 * Expands a template into one string. A segment is a literal string or
 * `{repeat, text}`; inside `text`, `{i}` is the 1-based repetition index. Repeat
 * counts and the expanded size are bounded, so a fixture file stays small while
 * the request it describes can be large.
 */
export function expandTemplate(raw: unknown, path: string, report: Report): string | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > LIMITS.segmentsMax) {
    report(path, `template must list 1..${LIMITS.segmentsMax} segments`);
    return null;
  }
  let out = '';
  for (const [index, segment] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (typeof segment === 'string') {
      out += segment;
    } else if (isRecord(segment)) {
      checkKeys(segment, ['repeat', 'text'], at, report);
      const count = readRepeat(segment.repeat);
      const text = segment.text;
      if (count === null || typeof text !== 'string' || text === '') {
        report(at, `a repeat segment needs an integer repeat of 1..${LIMITS.repeatMax} and non-empty text`);
        return null;
      }
      if (utf8Bytes(text) * count > LIMITS.caseRequestBytesMax) {
        report(at, `repeat expands past ${LIMITS.caseRequestBytesMax} bytes`);
        return null;
      }
      for (let i = 1; i <= count; i++) out += text.split('{i}').join(String(i));
    } else {
      report(at, 'segment must be a string or {repeat, text}');
      return null;
    }
    if (out.length > LIMITS.caseRequestBytesMax) {
      report(at, `template expands past ${LIMITS.caseRequestBytesMax} characters`);
      return null;
    }
  }
  return out;
}

function buildParts(raw: unknown, path: string, report: Report): ContentPart[] | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > LIMITS.partsMax) {
    report(path, `parts must list 1..${LIMITS.partsMax} items`);
    return null;
  }
  const parts: ContentPart[] = [];
  for (const [index, item] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (!isRecord(item)) {
      report(at, 'part must be an object');
      return null;
    }
    if (item.type === 'text') {
      checkKeys(item, ['type', 'text', 'template'], at, report);
      if ((item.text === undefined) === (item.template === undefined)) {
        report(at, 'a text part needs exactly one of text or template');
        return null;
      }
      const text =
        item.text !== undefined
          ? readString(item.text, `${at}.text`, report, LIMITS.caseRequestBytesMax)
          : expandTemplate(item.template, `${at}.template`, report);
      if (text === null) return null;
      parts.push({ type: 'text', text });
    } else if (item.type === 'image') {
      checkKeys(item, ['type', 'source'], at, report);
      const source = item.source;
      if (typeof source !== 'string' || !Object.hasOwn(SYNTHETIC_IMAGES, source)) {
        report(at, `image source must be one of ${Object.keys(SYNTHETIC_IMAGES).join(', ')}: external URLs are never allowed`);
        return null;
      }
      parts.push({ type: 'image_url', image_url: { url: SYNTHETIC_IMAGES[source] } });
    } else {
      report(at, 'part type must be text or image');
      return null;
    }
  }
  if (!parts.some((part) => part.type === 'text')) {
    report(path, 'parts need at least one text part');
    return null;
  }
  return parts;
}

function buildToolCalls(raw: unknown, path: string, report: Report): ToolCall[] | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > LIMITS.toolsMax) {
    report(path, `tool_calls must list 1..${LIMITS.toolsMax} calls`);
    return null;
  }
  const calls: ToolCall[] = [];
  for (const [index, item] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (!isRecord(item)) {
      report(at, 'tool call must be an object');
      return null;
    }
    checkKeys(item, ['id', 'name', 'arguments'], at, report);
    const { id, name, arguments: args } = item;
    if (typeof id !== 'string' || !TOOL_TOKEN_RE.test(id) || typeof name !== 'string' || !TOOL_TOKEN_RE.test(name) || !isRecord(args)) {
      report(at, 'a tool call needs an id, a tool name and an arguments object');
      return null;
    }
    calls.push({ id, type: 'function', function: { name, arguments: JSON.stringify(args) } });
  }
  return calls;
}

function buildMessage(raw: unknown, path: string, report: Report, allowTemplate: boolean): ChatMessage | null {
  if (!isRecord(raw)) {
    report(path, 'message must be an object');
    return null;
  }
  checkKeys(raw, ['role', 'content', 'template', 'parts', 'tool_calls', 'tool_call_id'], path, report);
  const role = raw.role;
  if (typeof role !== 'string' || !(ROLES as readonly string[]).includes(role)) {
    report(path, `role must be one of ${ROLES.join(', ')}`);
    return null;
  }
  const forms = (['content', 'template', 'parts'] as const).filter((key) => raw[key] !== undefined);
  if (forms.length > 1) {
    report(path, 'use only one of content, template, parts');
    return null;
  }
  let content: string | ContentPart[] | null = null;
  if (raw.content !== undefined && raw.content !== null) {
    content = readString(raw.content, `${path}.content`, report, LIMITS.caseRequestBytesMax);
    if (content === null) return null;
  } else if (raw.template !== undefined) {
    if (!allowTemplate) {
      report(path, 'template is not allowed inside a repeated message group');
      return null;
    }
    content = expandTemplate(raw.template, `${path}.template`, report);
    if (content === null) return null;
  } else if (raw.parts !== undefined) {
    if (role !== 'user') {
      report(path, 'parts are only allowed in user messages');
      return null;
    }
    content = buildParts(raw.parts, `${path}.parts`, report);
    if (content === null) return null;
  }
  const message: ChatMessage = { role: role as Role, content };
  if (raw.tool_calls !== undefined) {
    if (role !== 'assistant') {
      report(path, 'only assistant messages carry tool_calls');
      return null;
    }
    const calls = buildToolCalls(raw.tool_calls, `${path}.tool_calls`, report);
    if (calls === null) return null;
    message.tool_calls = calls;
  }
  if (raw.tool_call_id !== undefined) {
    const id = raw.tool_call_id;
    if (role !== 'tool' || typeof id !== 'string' || !TOOL_TOKEN_RE.test(id)) {
      report(path, 'tool_call_id is for tool messages and must be a short token');
      return null;
    }
    message.tool_call_id = id;
  }
  if (role === 'tool' && message.tool_call_id === undefined) {
    report(path, 'a tool message needs tool_call_id');
    return null;
  }
  if (message.content === null && !(role === 'assistant' && message.tool_calls !== undefined)) {
    report(path, `a ${role} message needs content`);
    return null;
  }
  return message;
}

/** Messages, with `{repeat, messages}` groups expanded (`{i}` = 1-based index in the group's strings). */
function buildMessages(raw: unknown, path: string, report: Report): ChatMessage[] | null {
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > LIMITS.messagesMax) {
    report(path, `messages must list 1..${LIMITS.messagesMax} entries`);
    return null;
  }
  const messages: ChatMessage[] = [];
  for (const [index, entry] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (isRecord(entry) && entry.repeat !== undefined) {
      checkKeys(entry, ['repeat', 'messages'], at, report);
      const count = readRepeat(entry.repeat);
      const group = entry.messages;
      if (count === null || !Array.isArray(group) || group.length === 0 || group.length > 8) {
        report(at, `a repeated group needs repeat 1..${LIMITS.repeatMax} and 1..8 messages`);
        return null;
      }
      if (messages.length + count * group.length > LIMITS.messagesMax) {
        report(at, `expansion would pass ${LIMITS.messagesMax} messages`);
        return null;
      }
      for (let i = 1; i <= count; i++) {
        for (const [inner, member] of group.entries()) {
          const built = buildMessage(substituteIndex(member, i), `${at}.messages[${inner}]`, report, false);
          if (built === null) return null;
          messages.push(built);
        }
      }
    } else {
      const built = buildMessage(entry, at, report, true);
      if (built === null) return null;
      messages.push(built);
    }
  }
  return messages;
}

/**
 * The order rules providers enforce on tool use. One line per violation, empty
 * when the history is valid: system messages lead, the conversation opens with a
 * user message and ends with a user or tool message, every tool call gets exactly
 * one result before the next user/assistant message, ids are never reused, and
 * user/assistant turns do not repeat a role. Parallel calls may be answered in any
 * order.
 */
export function validateMessageOrder(messages: readonly ChatMessage[]): string[] {
  let start = 0;
  while (start < messages.length && messages[start].role === 'system') start++;
  if (start >= messages.length) return ['messages: no conversation after the system messages'];
  const problems: string[] = [];
  if (messages[start].role !== 'user') problems.push(`messages[${start}]: the conversation must open with a user message`);

  const seenIds = new Set<string>();
  let pending = new Set<string>();
  let previous: Role | null = null;
  for (let i = start; i < messages.length; i++) {
    const message = messages[i];
    const at = `messages[${i}]`;
    if (message.role === 'system') {
      problems.push(`${at}: system messages are only allowed before the conversation starts`);
      continue;
    }
    if (message.role === 'tool') {
      const id = message.tool_call_id ?? '';
      if (pending.has(id)) {
        pending.delete(id);
      } else {
        problems.push(`${at}: tool result ${sanitizeLabel(id, 64)} answers no pending tool call`);
      }
      previous = 'tool';
      continue;
    }
    if (pending.size > 0) {
      problems.push(`${at}: results for tool calls ${[...pending].map((id) => sanitizeLabel(id, 64)).join(', ')} must come before this ${message.role} message`);
      pending = new Set();
    }
    if (message.role === previous) problems.push(`${at}: two ${message.role} messages in a row`);
    for (const call of message.tool_calls ?? []) {
      if (seenIds.has(call.id)) problems.push(`${at}: tool call id ${sanitizeLabel(call.id, 64)} is reused`);
      seenIds.add(call.id);
      pending.add(call.id);
    }
    previous = message.role;
  }
  if (pending.size > 0) {
    problems.push(`messages: tool calls ${[...pending].map((id) => sanitizeLabel(id, 64)).join(', ')} never get a result`);
  }
  const last = messages[messages.length - 1];
  if (last.role !== 'user' && last.role !== 'tool') {
    problems.push(`messages[${messages.length - 1}]: the conversation must end with a user or tool message`);
  }
  return problems;
}

function buildTools(raw: unknown, path: string, report: Report): ToolDef[] | null {
  if (raw === undefined) return [];
  if (!Array.isArray(raw) || raw.length === 0 || raw.length > LIMITS.toolsMax) {
    report(path, `tools must list 1..${LIMITS.toolsMax} definitions`);
    return null;
  }
  const tools: ToolDef[] = [];
  const names = new Set<string>();
  for (const [index, item] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (!isRecord(item)) {
      report(at, 'tool must be an object');
      return null;
    }
    checkKeys(item, ['name', 'description', 'parameters'], at, report);
    const name = item.name;
    if (typeof name !== 'string' || !TOOL_TOKEN_RE.test(name) || names.has(name)) {
      report(at, 'a tool needs a unique name made of letters, digits, _ or -');
      return null;
    }
    const description = readString(item.description, `${at}.description`, report, 400);
    if (description === null) return null;
    if (!isRecord(item.parameters) || item.parameters.type !== 'object') {
      report(at, 'parameters must be a JSON schema object with type "object"');
      return null;
    }
    names.add(name);
    tools.push({ type: 'function', function: { name, description, parameters: item.parameters } });
  }
  return tools;
}

function buildFacts(raw: unknown, path: string, report: Report, atLeastOne: boolean): FactSpec[] | null {
  if (!Array.isArray(raw) || raw.length > LIMITS.factsMax || (atLeastOne && raw.length === 0)) {
    report(path, atLeastOne ? `must list 1..${LIMITS.factsMax} facts` : `must list at most ${LIMITS.factsMax} facts`);
    return null;
  }
  const facts: FactSpec[] = [];
  for (const [index, item] of raw.entries()) {
    const at = `${path}[${index}]`;
    if (!isRecord(item)) {
      report(at, 'fact must be an object');
      return null;
    }
    checkKeys(item, ['id', 'text', 'match', 'ignoreCase'], at, report);
    const { id, text } = item;
    const match = item.match ?? 'substring';
    const ignoreCase = item.ignoreCase ?? false;
    if (typeof id !== 'string' || !FACT_ID_RE.test(id)) {
      report(at, 'fact id must be lowercase letters, digits, - or _ (at most 40)');
      return null;
    }
    if (typeof text !== 'string' || text === '' || text !== text.trim() || text.length > LIMITS.factTextMax || /[\u0000-\u001f]/.test(text)) {
      report(at, `fact text must be a trimmed single line of 1..${LIMITS.factTextMax} characters`);
      return null;
    }
    if (typeof match !== 'string' || !(MATCH_KINDS as readonly string[]).includes(match)) {
      report(at, `fact match must be one of ${MATCH_KINDS.join(', ')}`);
      return null;
    }
    if (typeof ignoreCase !== 'boolean') {
      report(at, 'fact ignoreCase must be true or false');
      return null;
    }
    facts.push({ id, text, match: match as MatchKind, ignoreCase });
  }
  return facts;
}

function buildExpectations(raw: unknown, path: string, report: Report): Expectations | null {
  if (!isRecord(raw)) {
    report(path, 'expect must be an object');
    return null;
  }
  checkKeys(raw, ['promptTokens', 'required', 'forbidden'], path, report);
  const promptTokens = raw.promptTokens;
  if (typeof promptTokens !== 'string' || !(PROMPT_EXPECTATIONS as readonly string[]).includes(promptTokens)) {
    report(`${path}.promptTokens`, `must be one of ${PROMPT_EXPECTATIONS.join(', ')}`);
    return null;
  }
  const required = buildFacts(raw.required, `${path}.required`, report, true);
  const forbidden = buildFacts(raw.forbidden ?? [], `${path}.forbidden`, report, false);
  if (required === null || forbidden === null) return null;
  const ids = new Set<string>();
  for (const fact of [...required, ...forbidden]) {
    if (ids.has(fact.id)) report(path, `fact id ${fact.id} is used twice`);
    ids.add(fact.id);
  }
  for (const need of required) {
    for (const ban of forbidden) {
      if (need.text.toLowerCase().includes(ban.text.toLowerCase())) {
        report(path, `required fact ${need.id} contains forbidden fact ${ban.id}: no answer could satisfy both`);
      }
    }
  }
  return { promptTokens: promptTokens as PromptTokensExpectation, required, forbidden };
}

function readModes(raw: unknown, path: string, report: Report): Mode[] | null {
  const valid =
    Array.isArray(raw) &&
    raw.length > 0 &&
    raw.length <= MODES.length &&
    raw.every((mode) => typeof mode === 'string' && (MODES as readonly string[]).includes(mode)) &&
    new Set(raw).size === raw.length;
  if (!valid) {
    report(path, `must list each mode at most once, from: ${MODES.join(', ')}`);
    return null;
  }
  return raw as Mode[];
}

/** UTF-8 size of the part of the request the fixture controls (messages and tool definitions). */
export function requestPayloadBytes(testCase: Pick<EvalCase, 'messages' | 'tools'>): number {
  return utf8Bytes(JSON.stringify({ messages: testCase.messages, tools: testCase.tools }));
}

export function countImages(messages: readonly ChatMessage[]): number {
  let count = 0;
  for (const message of messages) {
    if (Array.isArray(message.content)) count += message.content.filter((part) => part.type === 'image_url').length;
  }
  return count;
}

function crossCheckCase(testCase: EvalCase, path: string, report: Report): void {
  for (const problem of validateMessageOrder(testCase.messages)) report(path, problem);
  const declared = testCase.tools.map((tool) => tool.function.name);
  let usesTools = false;
  for (const [index, message] of testCase.messages.entries()) {
    if (message.role === 'tool') usesTools = true;
    for (const call of message.tool_calls ?? []) {
      usesTools = true;
      if (!declared.includes(call.function.name)) {
        report(path, `messages[${index}]: tool ${sanitizeLabel(call.function.name, 64)} is not declared in tools`);
      }
    }
  }
  if (usesTools && testCase.tools.length === 0) {
    report(path, 'tool calls and results need tool definitions: providers reject history that uses undeclared tools');
  }
  const images = countImages(testCase.messages);
  if ((images > 0) !== (testCase.optIn === 'multimodal')) {
    report(path, 'a case with an image must set optIn "multimodal", and only such a case may');
  }
  if ((testCase.category === 'multimodal') !== (images > 0)) {
    report(path, 'category multimodal and carrying an image must go together');
  }
  const bytes = requestPayloadBytes(testCase);
  if (bytes >= LIMITS.caseRequestBytesMax) {
    report(path, `expanded request is ${bytes} bytes; it must stay below ${LIMITS.caseRequestBytesMax}`);
  }
}

function buildCase(raw: unknown, path: string, report: Report): EvalCase | null {
  if (!isRecord(raw)) {
    report(path, 'case must be an object');
    return null;
  }
  let failed = false;
  const here: Report = (at, message) => {
    failed = true;
    report(at, message);
  };
  checkKeys(raw, ['id', 'title', 'category', 'modes', 'optIn', 'messages', 'tools', 'expect'], path, here);

  const id = typeof raw.id === 'string' && CASE_ID_RE.test(raw.id) ? raw.id : null;
  if (id === null) here(`${path}.id`, 'must be lowercase letters, digits and hyphens, at most 48 characters');
  const title = readString(raw.title, `${path}.title`, here, 120);
  const category =
    typeof raw.category === 'string' && (CATEGORIES as readonly string[]).includes(raw.category) ? (raw.category as Category) : null;
  if (category === null) here(`${path}.category`, `must be one of ${CATEGORIES.join(', ')}`);
  const modes = readModes(raw.modes, `${path}.modes`, here);
  let optIn: OptIn | null = null;
  if (raw.optIn !== undefined) {
    if (typeof raw.optIn === 'string' && (OPT_INS as readonly string[]).includes(raw.optIn)) {
      optIn = raw.optIn as OptIn;
    } else {
      here(`${path}.optIn`, `must be one of ${OPT_INS.join(', ')}`);
    }
  }
  const messages = buildMessages(raw.messages, `${path}.messages`, here);
  const tools = buildTools(raw.tools, `${path}.tools`, here);
  const expectations = buildExpectations(raw.expect, `${path}.expect`, here);
  if (failed || id === null || title === null || category === null || modes === null) return null;
  if (messages === null || tools === null || expectations === null) return null;

  const testCase: EvalCase = { id, title, category, modes, optIn, messages, tools, expect: expectations };
  crossCheckCase(testCase, path, here);
  return failed ? null : testCase;
}

export type Fixtures = { ok: true; cases: EvalCase[] } | { ok: false; problems: string[] };

/**
 * Validates a parsed fixture document and expands its repeat directives.
 *
 * Document: `{ schema, cases: [{ id, title, category, modes, optIn?, messages, tools?, expect }] }`.
 * A message is `{ role, content | template | parts, tool_calls?, tool_call_id? }`, or a group
 * `{ repeat, messages }` whose strings may use `{i}`. `expect` holds the assertions, written
 * independently of any model output: `promptTokens` (`unchanged` for content that must not
 * shrink) and `required` / `forbidden` facts `{ id, text, match?, ignoreCase? }`.
 */
export function parseFixtures(raw: unknown): Fixtures {
  const problems: string[] = [];
  const report: Report = (path, message) => {
    if (problems.length < LIMITS.problemsMax) problems.push(`${path}: ${message}`);
  };
  if (!isRecord(raw)) return { ok: false, problems: ['fixtures: the top level must be an object'] };
  checkKeys(raw, ['schema', 'cases'], 'fixtures', report);
  if (raw.schema !== FIXTURE_SCHEMA) report('fixtures.schema', `must be ${FIXTURE_SCHEMA}`);
  const list = raw.cases;
  const cases: EvalCase[] = [];
  if (!Array.isArray(list) || list.length === 0 || list.length > LIMITS.casesMax) {
    report('fixtures.cases', `must list 1..${LIMITS.casesMax} cases`);
  } else {
    const ids = new Set<string>();
    for (const [index, item] of list.entries()) {
      const built = buildCase(item, `cases[${index}]`, report);
      if (built === null) continue;
      if (ids.has(built.id)) report(`cases[${index}].id`, 'duplicate case id');
      ids.add(built.id);
      cases.push(built);
    }
  }
  return problems.length === 0 ? { ok: true, cases } : { ok: false, problems };
}

export async function loadFixtureFile(path: string): Promise<Fixtures> {
  const file = Bun.file(path);
  if (!(await file.exists())) return { ok: false, problems: ['fixtures: file not found'] };
  if (file.size > LIMITS.fixtureFileBytesMax) {
    return {
      ok: false,
      problems: [`fixtures: file is larger than ${LIMITS.fixtureFileBytesMax} bytes; use repeat directives instead of copies`],
    };
  }
  let raw: unknown;
  try {
    raw = JSON.parse(await file.text());
  } catch {
    return { ok: false, problems: ['fixtures: file is not valid JSON'] };
  }
  return parseFixtures(raw);
}

export interface Selection {
  /** Cases picked by `--cases` (all of them by default), in fixture order. */
  chosen: EvalCase[];
  /** The chosen cases that will be sent. */
  run: EvalCase[];
  skipped: Array<{ id: string; reason: string }>;
}

/** Applies `--cases` and the opt-in rule. An opt-in case is skipped, and reported as skipped, unless asked for. */
export function selectCases(all: readonly EvalCase[], ids: readonly string[] | null, includeMultimodal: boolean): Result<Selection> {
  if (ids !== null) {
    const known = all.map((testCase) => testCase.id);
    const unknown = ids.filter((id) => !known.includes(id));
    if (unknown.length > 0) return { ok: false, error: `unknown case id: ${unknown.map((id) => sanitizeLabel(id, 48)).join(', ')}` };
  }
  const chosen = ids === null ? [...all] : all.filter((testCase) => ids.includes(testCase.id));
  const run: EvalCase[] = [];
  const skipped: Selection['skipped'] = [];
  for (const testCase of chosen) {
    if (testCase.optIn === 'multimodal' && !includeMultimodal) {
      skipped.push({ id: testCase.id, reason: 'opt-in required: pass --include-multimodal to send the inline synthetic image' });
    } else {
      run.push(testCase);
    }
  }
  return { ok: true, value: { chosen, run, skipped } };
}

// ── Exact-fact rubric ───────────────────────────────────────────────────────

export const VERDICTS = ['pass', 'fail', 'unknown'] as const;
export type Verdict = (typeof VERDICTS)[number];

/** Characters that make a match part of a longer token. */
const WORD_CHAR = /^[\p{L}\p{N}_-]$/u;

/** The code point that ends just before `index`. */
function codePointBefore(text: string, index: number): string {
  const low = text.charCodeAt(index - 1);
  if (low >= 0xdc00 && low <= 0xdfff && index >= 2) {
    const high = text.charCodeAt(index - 2);
    if (high >= 0xd800 && high <= 0xdbff) return text.slice(index - 2, index);
  }
  return text.slice(index - 1, index);
}

/** True when what precedes `start` continues a token: the `7` of `17`, `0.7` or `x-7`. */
function joinsBefore(text: string, start: number): boolean {
  if (start === 0) return false;
  const previous = codePointBefore(text, start);
  if (WORD_CHAR.test(previous)) return true;
  return previous === '.' && start >= 2 && WORD_CHAR.test(codePointBefore(text, start - 1));
}

/** True when what follows `end` continues a token: the `7` of `70`, `7.5` or `7-x`. */
function joinsAfter(text: string, end: number): boolean {
  const next = text.codePointAt(end);
  if (next === undefined) return false;
  if (WORD_CHAR.test(String.fromCodePoint(next))) return true;
  if (next !== 0x2e) return false;
  const afterDot = text.codePointAt(end + 1);
  return afterDot !== undefined && WORD_CHAR.test(String.fromCodePoint(afterDot));
}

/**
 * One exact-fact check. `substring`: the text occurs. `token`: it occurs and is not
 * part of a longer token, so `7` is not found in `17`, `7.5` or `x7`, and a file name
 * is not found inside another one. Both sides are compared after Unicode NFC
 * normalization; `ignoreCase` lowercases both.
 */
export function containsFact(output: string, fact: FactSpec): boolean {
  const fold = (text: string): string => (fact.ignoreCase ? text.normalize('NFC').toLowerCase() : text.normalize('NFC'));
  const haystack = fold(output);
  const needle = fold(fact.text);
  if (needle === '') return false;
  for (let from = 0; ; ) {
    const at = haystack.indexOf(needle, from);
    if (at === -1) return false;
    if (fact.match === 'substring' || (!joinsBefore(haystack, at) && !joinsAfter(haystack, at + needle.length))) return true;
    from = at + 1;
  }
}

/** Per-run quality. Facts come from the fixture, never from either arm's output. */
export interface Quality {
  verdict: Verdict;
  required_total: number;
  /** Ids of required facts the output lacks; null when the output is unknown. */
  required_missing: string[] | null;
  /** Ids of forbidden claims the output makes; null when the output is unknown. */
  forbidden_present: string[] | null;
  /** Codes only (`required_fact_missing:<id>`, ...): never output text. */
  issues: string[];
}

/** Scores a known output against the case's required and forbidden facts. */
export function judgeOutput(output: string, expect: Pick<Expectations, 'required' | 'forbidden'>): Quality {
  const requiredMissing = expect.required.filter((fact) => !containsFact(output, fact)).map((fact) => fact.id);
  const forbiddenPresent = expect.forbidden.filter((fact) => containsFact(output, fact)).map((fact) => fact.id);
  const issues = [
    ...requiredMissing.map((id) => `required_fact_missing:${id}`),
    ...forbiddenPresent.map((id) => `forbidden_claim_present:${id}`),
  ];
  if (output.trim() === '') issues.push('empty_output');
  return {
    verdict: issues.length === 0 ? 'pass' : 'fail',
    required_total: expect.required.length,
    required_missing: requiredMissing,
    forbidden_present: forbiddenPresent,
    issues,
  };
}

/** The verdict when no output exists (the request failed): unknown, never a pass or a fail. */
export function unknownQuality(expect: Pick<Expectations, 'required'>, reason: string): Quality {
  return { verdict: 'unknown', required_total: expect.required.length, required_missing: null, forbidden_present: null, issues: [reason] };
}

// ── Response parsing ────────────────────────────────────────────────────────

/** Counters the gateway can report in an OpenAI-shaped `usage`; each is null when absent. */
export const USAGE_KEYS = ['prompt_tokens', 'completion_tokens', 'total_tokens', 'cached_tokens', 'cache_creation_input_tokens'] as const;
export type UsageKey = (typeof USAGE_KEYS)[number];
/** `cached_tokens` is `prompt_tokens_details.cached_tokens`; `cache_creation_input_tokens` is never part of `prompt_tokens`. */
export type UsageReport = Record<UsageKey, number | null>;

function readTokenCount(value: unknown): number | null {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/** Reads the provider-reported usage. Anything absent or malformed stays null: unknown is never counted as zero. */
export function extractUsage(raw: unknown): UsageReport | null {
  if (!isRecord(raw)) return null;
  const details = isRecord(raw.prompt_tokens_details) ? raw.prompt_tokens_details : null;
  const usage: UsageReport = {
    prompt_tokens: readTokenCount(raw.prompt_tokens),
    completion_tokens: readTokenCount(raw.completion_tokens),
    total_tokens: readTokenCount(raw.total_tokens),
    cached_tokens: details === null ? null : readTokenCount(details.cached_tokens),
    cache_creation_input_tokens: readTokenCount(raw.cache_creation_input_tokens),
  };
  return USAGE_KEYS.some((key) => usage[key] !== null) ? usage : null;
}

export type FinishReason = 'stop' | 'length' | 'tool_calls' | 'content_filter' | 'other';
const FINISH_REASONS: Record<string, FinishReason> = {
  stop: 'stop',
  length: 'length',
  tool_calls: 'tool_calls',
  content_filter: 'content_filter',
};

export type ParsedResponse =
  | { ok: true; output: string; finishReason: FinishReason | null; usage: UsageReport | null }
  | { ok: false };

/** Reads the first choice of a chat completion. A body without one is unusable, not an empty answer. */
export function parseChatResponse(json: unknown): ParsedResponse {
  if (!isRecord(json) || !Array.isArray(json.choices) || json.choices.length === 0) return { ok: false };
  const choice: unknown = json.choices[0];
  if (!isRecord(choice) || !isRecord(choice.message)) return { ok: false };
  const content = choice.message.content;
  if (content !== null && content !== undefined && typeof content !== 'string') return { ok: false };
  const rawFinish = choice.finish_reason;
  let finishReason: FinishReason | null = null;
  if (typeof rawFinish === 'string') finishReason = Object.hasOwn(FINISH_REASONS, rawFinish) ? FINISH_REASONS[rawFinish] : 'other';
  return { ok: true, output: content ?? '', finishReason, usage: extractUsage(json.usage) };
}

/**
 * What the gateway says about a response, readable without the admin API. Only
 * headers the gateway already sends are read: `x-vkdg-cache` and `x-vkdg-tokens-saved`
 * (the gateway's own estimate, not provider usage). Other `x-vkdg-*` header names are
 * listed, never interpreted. A missing header proves nothing about whether a mode is on.
 */
export interface ReportHeaders {
  cache: 'hit' | 'miss' | 'bypass' | 'stored' | 'other' | null;
  tokens_saved_estimate: number | null;
  other_vkdg_headers: string[];
}
const CACHE_HEADER_VALUES: Record<string, 'hit' | 'miss' | 'bypass' | 'stored'> = {
  hit: 'hit',
  miss: 'miss',
  bypass: 'bypass',
  stored: 'stored',
};
const OTHER_HEADER_NAMES_MAX = 16;

export function readReportHeaders(headers: Headers): ReportHeaders {
  const rawCache = headers.get('x-vkdg-cache')?.trim().toLowerCase();
  let cache: ReportHeaders['cache'] = null;
  if (rawCache !== undefined) cache = Object.hasOwn(CACHE_HEADER_VALUES, rawCache) ? CACHE_HEADER_VALUES[rawCache] : 'other';
  const rawSaved = headers.get('x-vkdg-tokens-saved')?.trim();
  const names: string[] = [];
  headers.forEach((_value, name) => {
    const lower = name.toLowerCase();
    const known = lower === 'x-vkdg-cache' || lower === 'x-vkdg-tokens-saved';
    if (lower.startsWith('x-vkdg-') && !known && names.length < OTHER_HEADER_NAMES_MAX) names.push(sanitizeLabel(lower, 48));
  });
  return {
    cache,
    tokens_saved_estimate: rawSaved !== undefined && /^\d{1,12}$/.test(rawSaved) ? Number(rawSaved) : null,
    other_vkdg_headers: names.sort(),
  };
}

// ── Request construction ────────────────────────────────────────────────────

export interface RequestOptions {
  model: string;
  maxTokens: number;
}

/** The one request body both arms send: same model, max_tokens, temperature 0, and case facts. Never streamed. */
export function buildRequestBody(testCase: EvalCase, options: RequestOptions): Record<string, unknown> {
  const body: Record<string, unknown> = {
    model: options.model,
    messages: testCase.messages,
    max_tokens: options.maxTokens,
    temperature: 0,
    stream: false,
  };
  if (testCase.tools.length > 0) body.tools = testCase.tools;
  return body;
}

/**
 * Headers for one arm. Baseline bypasses compression, compaction, cache and dedup;
 * optimized sends none of that, exactly like a normal client. Only `x-session-id`
 * differs between cases and arms.
 */
export function buildArmHeaders(arm: Arm, options: { apiKey: string; sessionId: string }): Record<string, string> {
  const headers: Record<string, string> = {
    authorization: `Bearer ${options.apiKey}`,
    'content-type': 'application/json',
    accept: 'application/json',
    'x-session-id': options.sessionId,
  };
  if (arm === 'baseline') Object.assign(headers, BASELINE_BYPASS_HEADERS);
  return headers;
}

/**
 * Unique per invocation, case and arm. Runs of one case and arm share it, so repeated
 * optimized runs can be answered from the response cache (which keys on the session id)
 * while the arms and cases never share conversation state with each other.
 */
export function makeSessionId(nonce: string, caseId: string, arm: Arm): string {
  return `${SESSION_PREFIX}-${nonce}-${caseId}-${arm}`;
}

/** Alternates which arm goes first, so slow drift in provider latency does not favor one arm. */
export function armOrder(run: number): readonly Arm[] {
  return run % 2 === 1 ? ARMS : [ARMS[1], ARMS[0]];
}

// ── HTTP ────────────────────────────────────────────────────────────────────

export type TransportFailure = 'timeout' | 'network' | 'body_too_large';
export type FailureKind = TransportFailure | 'http_status' | 'invalid_json' | 'invalid_shape';

/** `response`: bytes came back (check `status`). `failure`: nothing usable came back. */
export type HttpOutcome =
  | { kind: 'response'; status: number; headers: Headers; text: string; ttfbMs: number; totalMs: number }
  | { kind: 'failure'; failure: TransportFailure; errorCode: string | null; status: number | null; ttfbMs: number | null; totalMs: number };

/** The part of `fetch` this script uses; a test passes a fake. */
export type FetchLike = (url: string, init: RequestInit) => Promise<Response>;

export interface HttpDeps {
  fetchImpl: FetchLike;
  /** Monotonic milliseconds. */
  now: () => number;
}

/** Names an error's class (`ECONNREFUSED`, `AbortError`) without its message, which can carry URLs or provider text. */
export function errorLabel(error: unknown): string | null {
  if (typeof error !== 'object' || error === null) return null;
  const { code, name } = error as { code?: unknown; name?: unknown };
  if (typeof code === 'string' && code !== '') return sanitizeLabel(code);
  if (typeof name === 'string' && name !== '') return sanitizeLabel(name);
  return null;
}

/**
 * POSTs JSON under one hard timeout covering headers and body, and reads at most
 * `maxResponseBytes` of the response (decoded bytes, so a compressed bomb is bounded
 * too). A non-2xx response comes back with an empty body: a failure body is never
 * read into a report. TTFB is the time until the response headers arrive; total is
 * the time until the body is fully read. Redirects are refused so the key is never
 * forwarded.
 */
export async function postJson(
  url: string,
  headers: Record<string, string>,
  body: string,
  limits: { timeoutMs: number; maxResponseBytes: number },
  deps: HttpDeps,
): Promise<HttpOutcome> {
  const started = deps.now();
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, limits.timeoutMs);
  let status: number | null = null;
  let ttfbMs: number | null = null;
  try {
    const response = await deps.fetchImpl(url, { method: 'POST', headers, body, signal: controller.signal, redirect: 'error' });
    status = response.status;
    ttfbMs = round(deps.now() - started);
    if (!response.ok) {
      await response.body?.cancel().catch(() => undefined);
      return { kind: 'response', status, headers: response.headers, text: '', ttfbMs, totalMs: round(deps.now() - started) };
    }
    const chunks: Uint8Array[] = [];
    let received = 0;
    const reader = response.body?.getReader();
    if (reader !== undefined) {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        received += value.byteLength;
        if (received > limits.maxResponseBytes) {
          await reader.cancel().catch(() => undefined);
          return { kind: 'failure', failure: 'body_too_large', errorCode: null, status, ttfbMs, totalMs: round(deps.now() - started) };
        }
        chunks.push(value);
      }
    }
    const text = Buffer.concat(chunks).toString('utf8');
    return { kind: 'response', status, headers: response.headers, text, ttfbMs, totalMs: round(deps.now() - started) };
  } catch (error) {
    return {
      kind: 'failure',
      failure: timedOut ? 'timeout' : 'network',
      errorCode: errorLabel(error),
      status,
      ttfbMs,
      totalMs: round(deps.now() - started),
    };
  } finally {
    clearTimeout(timer);
  }
}

// ── Runs ────────────────────────────────────────────────────────────────────

/** One request/response of one arm. Numbers, ids and codes only: no prompt, answer, header value or error body. */
export interface RunRecord {
  case_id: string;
  arm: Arm;
  run: number;
  session_id: string;
  /** True when a usable chat completion came back. */
  ok: boolean;
  http_status: number | null;
  failure: FailureKind | null;
  /** Error class label for network failures, never a message. */
  error_code: string | null;
  /** Milliseconds until the response headers arrived (non-streaming, so not time to first token). */
  ttfb_ms: number | null;
  /** Milliseconds until the body was fully read; for a failed run, until it failed. */
  total_ms: number | null;
  /** As reported by the response; null when it carried none. Never estimated. */
  usage: UsageReport | null;
  report: ReportHeaders | null;
  finish_reason: FinishReason | null;
  /** Length of the answer in characters; null when the output is unknown. */
  output_chars: number | null;
  quality: Quality;
  warnings: string[];
}

export interface ExecConfig {
  baseUrl: string;
  model: string;
  apiKey: string;
  runs: number;
  maxTokens: number;
  timeoutMs: number;
  maxResponseBytes: number;
  nonce: string;
}

export interface ExecDeps extends HttpDeps {
  progress?: (line: string) => void;
}

function failedRecord(
  identity: Pick<RunRecord, 'case_id' | 'arm' | 'run' | 'session_id'>,
  expect: Pick<Expectations, 'required'>,
  failure: FailureKind,
  details: { status: number | null; errorCode: string | null; ttfbMs: number | null; totalMs: number | null; report: ReportHeaders | null },
): RunRecord {
  return {
    ...identity,
    ok: false,
    http_status: details.status,
    failure,
    error_code: details.errorCode,
    ttfb_ms: details.ttfbMs,
    total_ms: details.totalMs,
    usage: null,
    report: details.report,
    finish_reason: null,
    output_chars: null,
    quality: unknownQuality(expect, `request_failed:${failure}`),
    warnings: [],
  };
}

/** Run-level warning codes: things worth seeing that do not fail the run. */
export function runWarnings(arm: Arm, usage: UsageReport | null, finishReason: FinishReason | null, report: ReportHeaders): string[] {
  const warnings: string[] = [];
  if (usage === null) {
    warnings.push('usage_missing');
  } else if (usage.cached_tokens === null) {
    warnings.push('cached_usage_counter_missing');
  }
  if (finishReason === 'length') warnings.push('truncated_by_max_tokens');
  if (arm === 'baseline' && report.cache === 'hit') warnings.push('baseline_replayed_from_cache');
  return warnings;
}

/** Sends one request for one arm and records exactly what came back. Failures keep the output unknown. */
export async function runOnce(
  testCase: EvalCase,
  arm: Arm,
  run: number,
  bodyText: string,
  config: ExecConfig,
  deps: HttpDeps,
): Promise<RunRecord> {
  const sessionId = makeSessionId(config.nonce, testCase.id, arm);
  const identity = { case_id: testCase.id, arm, run, session_id: sessionId };
  const headers = buildArmHeaders(arm, { apiKey: config.apiKey, sessionId });
  const limits = { timeoutMs: config.timeoutMs, maxResponseBytes: config.maxResponseBytes };
  const http = await postJson(`${config.baseUrl}${ENDPOINT_PATH}`, headers, bodyText, limits, deps);
  if (http.kind === 'failure') {
    const { failure, errorCode, status, ttfbMs, totalMs } = http;
    return failedRecord(identity, testCase.expect, failure, { status, errorCode, ttfbMs, totalMs, report: null });
  }
  const report = readReportHeaders(http.headers);
  const details = { status: http.status, errorCode: null, ttfbMs: http.ttfbMs, totalMs: http.totalMs, report };
  if (http.status < 200 || http.status > 299) return failedRecord(identity, testCase.expect, 'http_status', details);
  let json: unknown;
  try {
    json = JSON.parse(http.text);
  } catch {
    return failedRecord(identity, testCase.expect, 'invalid_json', details);
  }
  const parsed = parseChatResponse(json);
  if (!parsed.ok) return failedRecord(identity, testCase.expect, 'invalid_shape', details);
  return {
    ...identity,
    ok: true,
    http_status: http.status,
    failure: null,
    error_code: null,
    ttfb_ms: http.ttfbMs,
    total_ms: http.totalMs,
    usage: parsed.usage,
    report,
    finish_reason: parsed.finishReason,
    output_chars: parsed.output.length,
    quality: judgeOutput(parsed.output, testCase.expect),
    warnings: runWarnings(arm, parsed.usage, parsed.finishReason, report),
  };
}

/**
 * Runs every case `runs` times per arm, sequentially, alternating which arm goes
 * first. Both arms send the identical body; only the headers differ.
 */
export async function runEvaluation(cases: readonly EvalCase[], config: ExecConfig, deps: ExecDeps): Promise<RunRecord[]> {
  const records: RunRecord[] = [];
  const total = cases.length * config.runs * ARMS.length;
  for (const testCase of cases) {
    const bodyText = JSON.stringify(buildRequestBody(testCase, { model: config.model, maxTokens: config.maxTokens }));
    for (let run = 1; run <= config.runs; run++) {
      for (const arm of armOrder(run)) {
        const record = await runOnce(testCase, arm, run, bodyText, config, deps);
        records.push(record);
        const outcome = record.ok ? 'ok' : `failed:${record.failure}`;
        deps.progress?.(`[${records.length}/${total}] ${record.case_id} ${arm} run ${run}: ${outcome} ${record.total_ms ?? '-'}ms`);
      }
    }
  }
  return records;
}

// ── Paired comparison ───────────────────────────────────────────────────────

export interface Stats {
  n: number;
  min: number;
  median: number;
  mean: number;
  max: number;
}

export function summarizeNumbers(values: readonly number[]): Stats | null {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  const median = sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
  const sum = sorted.reduce((total, value) => total + value, 0);
  return { n: sorted.length, min: sorted[0], median: round(median, 2), mean: round(sum / sorted.length, 2), max: sorted[sorted.length - 1] };
}

/** The baseline and optimized runs of one case and run index. A side is null only if it was never recorded. */
export interface PairedRun {
  case_id: string;
  run: number;
  baseline: RunRecord | null;
  optimized: RunRecord | null;
}

export function pairRuns(records: readonly RunRecord[]): PairedRun[] {
  const pairs = new Map<string, PairedRun>();
  for (const record of records) {
    const key = `${record.case_id}\u0000${record.run}`;
    let pair = pairs.get(key);
    if (pair === undefined) {
      pair = { case_id: record.case_id, run: record.run, baseline: null, optimized: null };
      pairs.set(key, pair);
    }
    pair[record.arm] = record;
  }
  return [...pairs.values()];
}

export type PairVerdict = 'both_pass' | 'regression' | 'improvement' | 'both_fail' | 'unknown';

/** Quality of a pair. Unknown on either side (a failed request) stays unknown: it is not a pass and not a fail. */
export function pairVerdict(pair: Pick<PairedRun, 'baseline' | 'optimized'>): PairVerdict {
  const baseline = pair.baseline?.quality.verdict ?? 'unknown';
  const optimized = pair.optimized?.quality.verdict ?? 'unknown';
  if (baseline === 'unknown' || optimized === 'unknown') return 'unknown';
  if (baseline === 'pass') return optimized === 'pass' ? 'both_pass' : 'regression';
  return optimized === 'pass' ? 'improvement' : 'both_fail';
}

/** True when the gateway said it answered from its response cache: the usage frames then belong to an earlier call. */
export function isReplayed(record: RunRecord | null): boolean {
  return record?.report?.cache === 'hit';
}

export interface UsageComparison {
  /** Pairs where both arms reported this counter and nothing was replayed. */
  pairs_compared: number;
  /** Pairs where an arm failed or did not report this counter. Not counted as zero. */
  pairs_unknown: number;
  /** Pairs with a replayed response; their usage is not new provider usage. */
  pairs_replayed_excluded: number;
  baseline_sum: number | null;
  optimized_sum: number | null;
  /** optimized - baseline over the compared pairs. */
  delta_sum: number | null;
  reduction_pct: number | null;
}

export function compareUsage(pairs: readonly PairedRun[], key: UsageKey): UsageComparison {
  let compared = 0;
  let unknown = 0;
  let replayed = 0;
  let baselineSum = 0;
  let optimizedSum = 0;
  for (const pair of pairs) {
    if (isReplayed(pair.baseline) || isReplayed(pair.optimized)) {
      replayed++;
      continue;
    }
    const before = pair.baseline?.usage?.[key] ?? null;
    const after = pair.optimized?.usage?.[key] ?? null;
    if (before === null || after === null) {
      unknown++;
      continue;
    }
    compared++;
    baselineSum += before;
    optimizedSum += after;
  }
  const known = compared > 0;
  return {
    pairs_compared: compared,
    pairs_unknown: unknown,
    pairs_replayed_excluded: replayed,
    baseline_sum: known ? baselineSum : null,
    optimized_sum: known ? optimizedSum : null,
    delta_sum: known ? optimizedSum - baselineSum : null,
    reduction_pct: known && baselineSum > 0 ? round(((baselineSum - optimizedSum) / baselineSum) * 100, 1) : null,
  };
}

export interface LatencyTriple {
  baseline_ms: Stats | null;
  optimized_ms: Stats | null;
  /** optimized - baseline, per pair. */
  delta_ms: Stats | null;
}
export interface LatencyBucket {
  /** Pairs where both requests produced an answer. */
  pairs: number;
  ttfb: LatencyTriple;
  total: LatencyTriple;
}
export interface LatencySummary {
  /** Neither response replayed: both arms did their own upstream call. */
  like_for_like: LatencyBucket;
  /** The optimized response was replayed from the gateway cache. */
  replayed_optimized: LatencyBucket;
}

function latencyBucket(pairs: readonly PairedRun[]): LatencyBucket {
  const answered = pairs.filter((pair) => pair.baseline?.ok === true && pair.optimized?.ok === true);
  const triple = (field: 'ttfb_ms' | 'total_ms'): LatencyTriple => {
    const baseline: number[] = [];
    const optimized: number[] = [];
    const delta: number[] = [];
    for (const pair of answered) {
      const before = pair.baseline?.[field] ?? null;
      const after = pair.optimized?.[field] ?? null;
      if (before === null || after === null) continue;
      baseline.push(before);
      optimized.push(after);
      delta.push(round(after - before));
    }
    return { baseline_ms: summarizeNumbers(baseline), optimized_ms: summarizeNumbers(optimized), delta_ms: summarizeNumbers(delta) };
  };
  return { pairs: answered.length, ttfb: triple('ttfb_ms'), total: triple('total_ms') };
}

export function compareLatency(pairs: readonly PairedRun[]): LatencySummary {
  return {
    like_for_like: latencyBucket(pairs.filter((pair) => !isReplayed(pair.baseline) && !isReplayed(pair.optimized))),
    replayed_optimized: latencyBucket(pairs.filter((pair) => !isReplayed(pair.baseline) && isReplayed(pair.optimized))),
  };
}

export type Protection = 'not_applicable' | 'ok' | 'violated' | 'unverified';

/**
 * A case that expects `promptTokens: unchanged` (short content, or content that must
 * not be compacted) is checked on its pair: the gateway must not report removing
 * tokens, and the provider-reported prompt tokens of the optimized arm must not fall
 * below the baseline's by more than a small tolerance. When neither signal is
 * available the answer is unverified, never ok.
 */
export function checkProtection(
  expect: Pick<Expectations, 'promptTokens'>,
  pair: Pick<PairedRun, 'baseline' | 'optimized'>,
): { status: Protection; issues: string[] } {
  if (expect.promptTokens !== 'unchanged') return { status: 'not_applicable', issues: [] };
  const { baseline, optimized } = pair;
  if (baseline === null || optimized === null || !baseline.ok || !optimized.ok) return { status: 'unverified', issues: [] };
  const issues: string[] = [];
  if ((optimized.report?.tokens_saved_estimate ?? 0) > 0) issues.push('gateway_reported_tokens_removed');
  const before = baseline.usage?.prompt_tokens ?? null;
  const after = optimized.usage?.prompt_tokens ?? null;
  const comparable = before !== null && after !== null;
  if (before !== null && after !== null) {
    const allowed = Math.max(PROTECTED_TOKEN_TOLERANCE.absolute, Math.ceil(before * PROTECTED_TOKEN_TOLERANCE.ratio));
    if (after < before - allowed) issues.push('prompt_tokens_reduced');
  }
  if (issues.length > 0) return { status: 'violated', issues };
  return { status: comparable ? 'ok' : 'unverified', issues };
}

export interface QualityCounts {
  pass: number;
  fail: number;
  unknown: number;
}
export interface ArmSummary {
  runs: number;
  ok: number;
  failed: number;
  quality: QualityCounts;
  /** Responses the gateway reported as replayed from its cache. */
  replayed_from_cache: number;
  runs_without_usage: number;
  runs_without_cached_counter: number;
}

function summarizeArm(records: readonly RunRecord[]): ArmSummary {
  const quality: QualityCounts = { pass: 0, fail: 0, unknown: 0 };
  let ok = 0;
  let replayed = 0;
  let withoutUsage = 0;
  let withoutCached = 0;
  for (const record of records) {
    quality[record.quality.verdict]++;
    if (record.ok) ok++;
    if (isReplayed(record)) replayed++;
    if (record.warnings.includes('usage_missing')) withoutUsage++;
    if (record.warnings.includes('cached_usage_counter_missing')) withoutCached++;
  }
  return {
    runs: records.length,
    ok,
    failed: records.length - ok,
    quality,
    replayed_from_cache: replayed,
    runs_without_usage: withoutUsage,
    runs_without_cached_counter: withoutCached,
  };
}

export interface PairCounts {
  total: number;
  both_pass: number;
  regression: number;
  improvement: number;
  both_fail: number;
  unknown: number;
}
export type UsageComparisons = Record<UsageKey, UsageComparison>;
export interface PairComparison {
  pairs: PairCounts;
  usage: UsageComparisons;
  latency: LatencySummary;
}

export function comparePairs(pairs: readonly PairedRun[]): PairComparison {
  const counts: PairCounts = { total: pairs.length, both_pass: 0, regression: 0, improvement: 0, both_fail: 0, unknown: 0 };
  for (const pair of pairs) counts[pairVerdict(pair)]++;
  return {
    pairs: counts,
    usage: Object.fromEntries(USAGE_KEYS.map((key) => [key, compareUsage(pairs, key)])) as UsageComparisons,
    latency: compareLatency(pairs),
  };
}

export interface CaseSummary extends PairComparison {
  case_id: string;
  category: Category;
  /** Modes the case needs the server to have opted into to be meaningful. A label, not a finding. */
  designed_for_modes: Mode[];
  /** What the responses showed. `not_observed` / `not_reported` never means the mode is off. */
  mode_evidence: {
    response_cache: 'hit_observed' | 'not_observed';
    request_shrink: 'tokens_saved_reported' | 'not_reported';
  };
  prompt_tokens_expectation: PromptTokensExpectation;
  arms: Record<Arm, ArmSummary>;
  protection: Protection;
  protection_issues: string[];
}

export function summarizeCase(testCase: EvalCase, records: readonly RunRecord[]): CaseSummary {
  const mine = records.filter((record) => record.case_id === testCase.id);
  const pairs = pairRuns(mine);
  const optimized = mine.filter((record) => record.arm === 'optimized');
  const checks = pairs.map((pair) => checkProtection(testCase.expect, pair));
  const statuses = checks.map((check) => check.status);
  let protection: Protection = 'ok';
  if (testCase.expect.promptTokens !== 'unchanged') {
    protection = 'not_applicable';
  } else if (statuses.includes('violated')) {
    protection = 'violated';
  } else if (statuses.length === 0 || statuses.includes('unverified')) {
    protection = 'unverified';
  }
  return {
    case_id: testCase.id,
    category: testCase.category,
    designed_for_modes: testCase.modes,
    mode_evidence: {
      response_cache: optimized.some((record) => record.report?.cache === 'hit') ? 'hit_observed' : 'not_observed',
      request_shrink: optimized.some((record) => (record.report?.tokens_saved_estimate ?? 0) > 0) ? 'tokens_saved_reported' : 'not_reported',
    },
    prompt_tokens_expectation: testCase.expect.promptTokens,
    arms: {
      baseline: summarizeArm(mine.filter((record) => record.arm === 'baseline')),
      optimized: summarizeArm(optimized),
    },
    ...comparePairs(pairs),
    protection,
    protection_issues: [...new Set(checks.flatMap((check) => check.issues))].sort(),
  };
}

export interface Overall extends PairComparison {
  runs: { total: number; ok: number; failed: number };
  quality: Record<Arm, QualityCounts>;
  protection: { violated_cases: number; unverified_cases: number };
  /** Failed runs by failure kind. */
  failures: Record<string, number>;
  /** Run warnings by code (for example `cached_usage_counter_missing`). */
  warnings: Record<string, number>;
}

function tally(codes: readonly string[]): Record<string, number> {
  const counts = new Map<string, number>();
  for (const code of codes) counts.set(code, (counts.get(code) ?? 0) + 1);
  return Object.fromEntries([...counts.entries()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

export function aggregate(cases: readonly EvalCase[], records: readonly RunRecord[]): { cases: CaseSummary[]; overall: Overall } {
  const summaries = cases.map((testCase) => summarizeCase(testCase, records));
  const ok = records.filter((record) => record.ok).length;
  return {
    cases: summaries,
    overall: {
      ...comparePairs(pairRuns(records)),
      runs: { total: records.length, ok, failed: records.length - ok },
      quality: {
        baseline: summarizeArm(records.filter((record) => record.arm === 'baseline')).quality,
        optimized: summarizeArm(records.filter((record) => record.arm === 'optimized')).quality,
      },
      protection: {
        violated_cases: summaries.filter((summary) => summary.protection === 'violated').length,
        unverified_cases: summaries.filter((summary) => summary.protection === 'unverified').length,
      },
      failures: tally(records.flatMap((record) => (record.failure === null ? [] : [record.failure]))),
      warnings: tally(records.flatMap((record) => record.warnings)),
    },
  };
}

/** Passed means: something ran, every request produced an answer, and every quality and protection check held. */
export function evaluationPassed(overall: Overall): boolean {
  return (
    overall.runs.total > 0 &&
    overall.runs.failed === 0 &&
    overall.pairs.unknown === 0 &&
    overall.quality.baseline.fail === 0 &&
    overall.quality.optimized.fail === 0 &&
    overall.protection.violated_cases === 0
  );
}

// ── Report ──────────────────────────────────────────────────────────────────

export interface CasePlan {
  id: string;
  title: string;
  category: Category;
  designed_for_modes: Mode[];
  opt_in: OptIn | null;
  execution: 'would_run' | 'skipped';
  skip_reason: string | null;
  /** Sizes estimated from the fixture alone: never provider usage. */
  request: {
    payload_bytes: number;
    estimated_input_tokens: number;
    messages: number;
    tool_calls: number;
    tool_results: number;
    images: number;
  };
  expect: { prompt_tokens: PromptTokensExpectation; required_facts: number; forbidden_facts: number };
}

export function buildPlan(selection: Selection): CasePlan[] {
  return selection.chosen.map((testCase) => {
    const skip = selection.skipped.find((entry) => entry.id === testCase.id);
    const bytes = requestPayloadBytes(testCase);
    return {
      id: testCase.id,
      title: testCase.title,
      category: testCase.category,
      designed_for_modes: testCase.modes,
      opt_in: testCase.optIn,
      execution: skip === undefined ? 'would_run' : 'skipped',
      skip_reason: skip?.reason ?? null,
      request: {
        payload_bytes: bytes,
        estimated_input_tokens: estimateTokens(bytes),
        messages: testCase.messages.length,
        tool_calls: testCase.messages.reduce((total, message) => total + (message.tool_calls?.length ?? 0), 0),
        tool_results: testCase.messages.filter((message) => message.role === 'tool').length,
        images: countImages(testCase.messages),
      },
      expect: {
        prompt_tokens: testCase.expect.promptTokens,
        required_facts: testCase.expect.required.length,
        forbidden_facts: testCase.expect.forbidden.length,
      },
    };
  });
}

export interface ExecutionInfo {
  gateway: string;
  model: string;
  runs: number;
  max_tokens: number;
  temperature: 0;
  request_mode: 'non_streaming';
  timeout_ms: number;
  max_response_bytes: number;
  arm_order: string;
  session_scope: string;
  baseline_bypass_headers: Record<string, string>;
}

export interface EvalReport {
  schema: typeof REPORT_SCHEMA;
  mode: 'offline' | 'execute';
  status: 'checked' | 'completed' | 'fixtures_invalid';
  /** Exit code 0. */
  passed: boolean;
  claims: { model_quality: string; latency: string; savings: string };
  estimate_method: string;
  fixtures: { schema: string; cases_total: number; cases_chosen: number; skipped: Selection['skipped'] } | null;
  plan: CasePlan[];
  execution: ExecutionInfo | null;
  results: { runs: RunRecord[]; cases: CaseSummary[]; overall: Overall } | null;
  notes: string[];
  problems: string[];
}

const ESTIMATE_METHOD = 'ceil(UTF-8 bytes of messages and tool definitions / 4): an estimate from the fixture, never provider usage';
const OFFLINE_NOTES = [
  'offline: nothing was sent, so this is fixture validity and request size estimates only',
  'no model quality, latency or savings claim can be made from an offline run',
  'to measure, add --execute with --url and --model',
  'designed_for_modes names what a case needs the server to have enabled (opt-in); it is a label, not a finding',
];
const EXECUTED_NOTES = [
  'usage is as each response reported it; a counter a response omits stays null and is never counted as zero',
  'estimates (payload bytes / 4) are separate from reported usage',
  'ttfb_ms is time to response headers on a non-streaming request; time to first token is not measured',
  "a response replayed from the gateway cache carries an earlier call's usage: it is excluded from usage comparisons and counted separately",
  'designed_for_modes names what a case needs the server to have enabled (opt-in); only mode_evidence shows what responses reported',
  'a missing gateway report header does not prove a mode is off',
  'dollar cost is never derived from tokens: this report holds token counts and times only',
  'sequential runs, at most five per arm: latency is indicative, not a benchmark',
];

export function buildOfflineReport(selection: Selection, totalCases: number): EvalReport {
  return {
    schema: REPORT_SCHEMA,
    mode: 'offline',
    status: 'checked',
    passed: true,
    claims: { model_quality: 'not_evaluated', latency: 'not_evaluated', savings: 'not_evaluated' },
    estimate_method: ESTIMATE_METHOD,
    fixtures: { schema: FIXTURE_SCHEMA, cases_total: totalCases, cases_chosen: selection.chosen.length, skipped: selection.skipped },
    plan: buildPlan(selection),
    execution: null,
    results: null,
    notes: OFFLINE_NOTES,
    problems: [],
  };
}

export function buildInvalidFixturesReport(mode: EvalReport['mode'], problems: readonly string[]): EvalReport {
  return {
    schema: REPORT_SCHEMA,
    mode,
    status: 'fixtures_invalid',
    passed: false,
    claims: { model_quality: 'not_evaluated', latency: 'not_evaluated', savings: 'not_evaluated' },
    estimate_method: ESTIMATE_METHOD,
    fixtures: null,
    plan: [],
    execution: null,
    results: null,
    notes: ['the fixtures failed validation, so nothing was sent'],
    problems: [...problems],
  };
}

/** The report of a finished `--execute` run. `config` is read field by field: the key never reaches the report. */
export function buildExecutedReport(input: {
  selection: Selection;
  totalCases: number;
  config: Omit<ExecConfig, 'apiKey' | 'nonce'>;
  records: readonly RunRecord[];
}): EvalReport {
  const { selection, totalCases, config, records } = input;
  const { cases, overall } = aggregate(selection.run, records);
  return {
    schema: REPORT_SCHEMA,
    mode: 'execute',
    status: 'completed',
    passed: evaluationPassed(overall),
    claims: {
      model_quality: 'fixture assertions on this run only: exact-fact checks, not a general quality score',
      latency: 'sequential samples of this run only: indicative, not a benchmark',
      savings: 'reported usage of comparable pairs only: replayed and unknown-usage pairs are excluded',
    },
    estimate_method: ESTIMATE_METHOD,
    fixtures: { schema: FIXTURE_SCHEMA, cases_total: totalCases, cases_chosen: selection.chosen.length, skipped: selection.skipped },
    plan: buildPlan(selection),
    execution: {
      gateway: config.baseUrl,
      model: config.model,
      runs: config.runs,
      max_tokens: config.maxTokens,
      temperature: 0,
      request_mode: 'non_streaming',
      timeout_ms: config.timeoutMs,
      max_response_bytes: config.maxResponseBytes,
      arm_order: 'alternates by run: baseline first on odd runs, optimized first on even runs',
      session_scope: 'one x-session-id per invocation, case and arm; the runs of one case and arm share it',
      baseline_bypass_headers: { ...BASELINE_BYPASS_HEADERS },
    },
    results: { runs: [...records], cases, overall },
    notes: EXECUTED_NOTES,
    problems: [],
  };
}

export function formatReport(report: EvalReport): string {
  return `${JSON.stringify(report, null, 2)}\n`;
}

// ── Entry point ─────────────────────────────────────────────────────────────

export interface MainIo {
  env: Readonly<Record<string, string | undefined>>;
  stdout: (text: string) => void;
  stderr: (text: string) => void;
  fetchImpl: FetchLike;
  now: () => number;
  nonce: () => string;
}

/** Runs the CLI and returns its exit code: 0 passed, 1 failed checks or requests, 2 bad arguments. */
export async function main(argv: readonly string[], io: MainIo): Promise<number> {
  const parsed = parseCliArgs(argv);
  if (!parsed.ok) {
    io.stderr(`error: ${parsed.error}\n`);
    return 2;
  }
  if (parsed.help) {
    io.stdout(HELP);
    return 0;
  }
  const { options } = parsed;
  const fixtures = await loadFixtureFile(options.fixturesPath);
  if (!fixtures.ok) {
    io.stdout(formatReport(buildInvalidFixturesReport(options.execute ? 'execute' : 'offline', fixtures.problems)));
    return 1;
  }
  const selection = selectCases(fixtures.cases, options.cases, options.includeMultimodal);
  if (!selection.ok) {
    io.stderr(`error: ${selection.error}\n`);
    return 2;
  }
  if (!options.execute) {
    io.stdout(formatReport(buildOfflineReport(selection.value, fixtures.cases.length)));
    return 0;
  }
  if (selection.value.run.length === 0) {
    io.stderr('error: no case left to run: opt-in cases are skipped unless requested\n');
    return 2;
  }
  const apiKey = resolveApiKey(io.env, options.keyEnv);
  if (!apiKey.ok) {
    io.stderr(`error: ${apiKey.error}\n`);
    return 2;
  }
  const config: ExecConfig = {
    baseUrl: options.url,
    model: options.model,
    apiKey: apiKey.value,
    runs: options.runs,
    maxTokens: options.maxTokens,
    timeoutMs: options.timeoutMs,
    maxResponseBytes: options.maxResponseBytes,
    nonce: io.nonce(),
  };
  const deps: ExecDeps = { fetchImpl: io.fetchImpl, now: io.now, progress: (line) => io.stderr(`${line}\n`) };
  const records = await runEvaluation(selection.value.run, config, deps);
  const report = buildExecutedReport({ selection: selection.value, totalCases: fixtures.cases.length, config, records });
  io.stdout(formatReport(report));
  for (const [code, count] of Object.entries(report.results?.overall.warnings ?? {})) {
    io.stderr(`warning: ${code} in ${count} run(s)\n`);
  }
  const unverified = report.results?.overall.protection.unverified_cases ?? 0;
  if (unverified > 0) io.stderr(`warning: protection could not be verified for ${unverified} case(s): a request failed or usage was not reported by both arms\n`);
  return report.passed ? 0 : 1;
}

if (import.meta.main) {
  process.exitCode = await main(Bun.argv.slice(2), {
    env: process.env,
    stdout: (text) => {
      process.stdout.write(text);
    },
    stderr: (text) => {
      process.stderr.write(text);
    },
    fetchImpl: fetch,
    now: () => performance.now(),
    nonce: () => crypto.randomUUID().replace(/-/g, '').slice(0, 12),
  });
}
