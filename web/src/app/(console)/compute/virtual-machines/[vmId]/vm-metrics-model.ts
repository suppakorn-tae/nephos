// Pure helpers for the metrics charts and usage bars (MON-01..03): series
// extraction, axis scales, and the binary-unit / uptime formatting the panel
// shows. No React here, so every rule is unit-testable.

import { formatBytes, formatDateTime } from '@/lib/format';
import type { MetricPointView, MetricsTimeframe } from './vm-metrics-api';

/** The time frames the picker offers, oldest range first (the API's order). */
export const TIMEFRAMES: readonly { value: MetricsTimeframe; label: string }[] = [
  { value: 'hour', label: 'Hour' },
  { value: 'day', label: 'Day' },
  { value: 'week', label: 'Week' },
  { value: 'month', label: 'Month' },
  { value: 'year', label: 'Year' },
];

/** A metric sample field the charts and bars can read (see vm_metrics.rs). */
export type MetricField =
  | 'cpu'
  | 'mem'
  | 'maxmem'
  | 'disk'
  | 'maxdisk'
  | 'netin'
  | 'netout'
  | 'diskread'
  | 'diskwrite'
  | 'uptime';

export interface ChartPoint {
  /** The sample time, Unix seconds (UTC). */
  time: number;
  /** The sample's value; `null` when Proxmox reported nothing for it. */
  value: number | null;
}

/** One field's series over the samples, oldest first, gaps kept as `null`. */
export function seriesOf(points: readonly MetricPointView[], field: MetricField): ChartPoint[] {
  return points.map((point) => ({ time: point.time, value: point[field] ?? null }));
}

/** The last sample that reported the field; `null` when none did. */
export function lastValueOf(points: readonly MetricPointView[], field: MetricField): number | null {
  for (let i = points.length - 1; i >= 0; i -= 1) {
    const point = points[i];
    if (point == null) continue;
    const value = point[field];
    if (value != null) return value;
  }
  return null;
}

/** `used` over `max` as a fraction, or `null` when either is missing or `max` is not positive. */
export function fractionOf(used: number | null, max: number | null): number | null {
  if (used == null || max == null || max <= 0) return null;
  return Math.max(0, used / max);
}

/** A rate in binary units per second: "1.5 MiB/s"; "-" when there is no value. */
export function formatRate(bytesPerSecond: number | null): string {
  if (bytesPerSecond == null || !Number.isFinite(bytesPerSecond)) return '-';
  return `${formatBytes(Math.max(0, bytesPerSecond))}/s`;
}

/** A CPU fraction (0..1) as a percent: "42%" or "3.5%"; "-" when missing. */
export function formatPercent(fraction: number | null): string {
  if (fraction == null || !Number.isFinite(fraction)) return '-';
  const percent = fraction * 100;
  const text = percent >= 10 ? percent.toFixed(0) : percent.toFixed(1);
  return `${text}%`;
}

/** Guest uptime in words: "3 days 4 h", "5 h 12 min", "42 min", "38 s". */
export function formatUptime(seconds: number | null): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return '-';
  const total = Math.floor(seconds);
  const days = Math.floor(total / 86_400);
  const hours = Math.floor((total % 86_400) / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (days > 0) return hours > 0 ? `${days} days ${hours} h` : `${days} days`;
  if (hours > 0) return minutes > 0 ? `${hours} h ${minutes} min` : `${hours} h`;
  if (minutes > 0) return `${minutes} min`;
  return `${secs} s`;
}

const NICE_STEPS = [1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10] as const;

/**
 * A readable y axis for values up to `max`: `count` evenly spaced ticks from
 * 0 and a top bound that is a round multiple of the step, so labels like
 * "12%" appear instead of "12.499999%".
 */
export function niceAxis(max: number, count = 4): { max: number; ticks: number[] } {
  if (!Number.isFinite(max) || max <= 0) return { max: 0, ticks: [0] };
  const rawStep = max / count;
  const exponent = Math.floor(Math.log10(rawStep));
  const mantissa = rawStep / 10 ** exponent;
  const step = (NICE_STEPS.find((candidate) => candidate >= mantissa - 1e-9) ?? 10) * 10 ** exponent;
  const ticks = Array.from({ length: count + 1 }, (_, i) =>
    Number((step * i).toPrecision(12)),
  );
  return { max: step * count, ticks };
}

/** About `count` evenly spaced sample times for the chart's x axis. */
export function timeTicks(points: readonly ChartPoint[], count = 4): number[] {
  const firstPoint = points[0];
  const lastPoint = points[points.length - 1];
  if (firstPoint == null || lastPoint == null) return [];
  const first = firstPoint.time;
  const last = lastPoint.time;
  if (first === last) return [first];
  return Array.from(
    { length: count },
    (_, i) => Math.round(first + ((last - first) * i) / (count - 1)),
  );
}

/**
 * An x-axis tick label in the viewer's zone: time of day for the hour and day
 * frames, the date too for week, month and year (the range spans days).
 */
export function formatTimeTick(
  time: number,
  timeframe: MetricsTimeframe,
  timeZone: string,
): string {
  return formatDateTime(time * 1000, {
    timeZone,
    date: timeframe === 'week' || timeframe === 'month' || timeframe === 'year',
    zone: false,
  });
}