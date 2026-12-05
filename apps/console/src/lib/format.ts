/**
 * Locale-aware number/date formatting, keyed to the active Paraglide locale
 * instead of the browser/server default. Use these everywhere the console
 * renders a number or date — never call `toLocaleString`/`Intl.*Format`
 * with an implicit locale.
 */
import { getLocale } from './paraglide/runtime.js';
import { scaleBytes } from './efficiency.js';

/** Integer/decimal formatting, e.g. account credits, token counts. */
export function formatNumber(value: number): string {
  return new Intl.NumberFormat(getLocale()).format(value);
}

/** Short date+time, e.g. account expiry. */
export function formatDateTime(input: string | number | Date): string {
  return new Intl.DateTimeFormat(getLocale(), {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  }).format(new Date(input));
}

/** Short date only, e.g. credits period end. */
export function formatDate(input: string | number | Date): string {
  return new Intl.DateTimeFormat(getLocale(), {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  }).format(new Date(input));
}

/** Clock time only (HH:MM:SS), e.g. "updated at" / request timestamps. */
export function formatTime(input: string | number | Date): string {
  return new Intl.DateTimeFormat(getLocale(), {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  }).format(new Date(input));
}

/** Relative time ("in 3 minutes", "2 hours ago"). */
export function formatRelativeTime(seconds: number, unit: Intl.RelativeTimeFormatUnit): string {
  return new Intl.RelativeTimeFormat(getLocale(), { numeric: 'auto' }).format(seconds, unit);
}

/** "in 5 minutes" / "2 hours ago" for an ISO instant, picking the coarsest fitting unit; unparsable → `fallback`. */
export function formatRelativeFrom(iso: string, fallback: string, now = Date.now()): string {
  const t = new Date(iso).getTime();
  if (!Number.isFinite(t)) return fallback;
  const seconds = Math.round((t - now) / 1000);
  if (Math.abs(seconds) < 60) return formatRelativeTime(seconds, 'second');
  const minutes = Math.round(seconds / 60);
  if (Math.abs(minutes) < 60) return formatRelativeTime(minutes, 'minute');
  const hours = Math.round(minutes / 60);
  if (Math.abs(hours) < 24) return formatRelativeTime(hours, 'hour');
  return formatRelativeTime(Math.round(hours / 24), 'day');
}

/** Short count for a dense cell ("1.2M", "340K"); keep the exact figure in a title. */
export function formatCompact(value: number): string {
  return new Intl.NumberFormat(getLocale(), { notation: 'compact', maximumFractionDigits: 1 }).format(value);
}

/**
 * US dollars from microdollars. A sub-cent amount keeps four decimals so a
 * cheap request reads as its real size, not "$0.00".
 */
export function formatUsd(microdollars: number): string {
  const dollars = microdollars / 1_000_000;
  return new Intl.NumberFormat(getLocale(), {
    style: 'currency',
    currency: 'USD',
    maximumFractionDigits: dollars > 0 && dollars < 0.01 ? 4 : 2,
  }).format(dollars);
}

/** A 0-1 share as a percentage, e.g. `0.625` → "62.5%". */
export function formatPercent(share: number): string {
  return new Intl.NumberFormat(getLocale(), { style: 'percent', maximumFractionDigits: 1 }).format(share);
}

/** A signed 0-1 share as a percentage, e.g. `-0.184` → "-18.4%". A change keeps its sign; zero has none. */
export function formatSignedPercent(share: number): string {
  return new Intl.NumberFormat(getLocale(), {
    style: 'percent',
    maximumFractionDigits: 1,
    signDisplay: 'exceptZero',
  }).format(share);
}

/** A signed count, e.g. `3200` → "+3,200", `-8` → "-8". For a change, where the direction is the point. */
export function formatSigned(value: number): string {
  return new Intl.NumberFormat(getLocale(), { signDisplay: 'exceptZero' }).format(value);
}

/** A ratio to two decimals, e.g. `1.1834` → "1.18". */
export function formatDecimal(value: number): string {
  return new Intl.NumberFormat(getLocale(), { maximumFractionDigits: 2 }).format(value);
}

/**
 * A price in US dollars, e.g. `3` → "$3.00", `0.1875` → "$0.1875". Whole cents unless the price needs
 * more digits, down to the microdollar the gateway prices in: a rate is never rounded to cents.
 */
export function formatUsdRate(dollars: number): string {
  return new Intl.NumberFormat(getLocale(), {
    style: 'currency',
    currency: 'USD',
    minimumFractionDigits: 2,
    maximumFractionDigits: 6,
  }).format(dollars);
}

/** A size in binary units, e.g. `36000` → "35.2 KiB". */
export function formatBytes(bytes: number): string {
  const { value, unit } = scaleBytes(bytes);
  const digits = unit === 'B' ? 0 : 1;
  return `${new Intl.NumberFormat(getLocale(), { maximumFractionDigits: digits }).format(value)} ${unit}`;
}
