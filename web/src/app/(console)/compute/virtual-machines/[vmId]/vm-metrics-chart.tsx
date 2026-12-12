// The inline-SVG series chart of the metrics panel (MON-01): hand-drawn, no
// chart library — `web/package.json` is a hotspot, so no dependency is added.

'use client';

import { useTimeZone } from '@/components/ui/time';
import { formatTimeTick, timeTicks, type ChartPoint } from './vm-metrics-model';
import type { MetricsTimeframe } from './vm-metrics-api';

/**
 * Line colours: the brand accent and the brand gradient's blue. Both tokens
 * swap with the theme and both keep the 3:1 contrast graphics need (WCAG 2.2).
 */
export const SERIES_COLORS = {
  primary: 'var(--accent)',
  secondary: 'var(--gradient-from)',
} as const;

export interface ChartSeries {
  name: string;
  color: string;
  points: ChartPoint[];
}

const WIDTH = 640;
const HEIGHT = 200;
// The left pad fits the widest y label ("1.5 MiB/s") without clipping.
const PAD = { top: 10, right: 12, bottom: 22, left: 66 };

/**
 * One series chart: a grid, y labels from `axis`, x labels in the viewer's
 * zone, and one line per series. A sample whose value is `null` breaks the
 * line instead of drawing through a gap Proxmox never filled (MON-01).
 */
export function SeriesChart({
  title,
  readout,
  timeframe,
  series,
  axis,
  yFormat,
  ariaLabel,
}: {
  title: string;
  /** The latest values, shown beside the title ("42%", "1.2 MiB/s in"). */
  readout?: string;
  timeframe: MetricsTimeframe;
  series: readonly ChartSeries[];
  axis: { max: number; ticks: number[] };
  yFormat: (value: number) => string;
  /** The chart's text alternative, including its latest values (WCAG). */
  ariaLabel: string;
}) {
  const timeZone = useTimeZone();
  const allPoints = series.flatMap((s) => s.points);
  const times = allPoints.map((p) => p.time);
  const tMin = times.length > 0 ? Math.min(...times) : 0;
  const tMax = times.length > 0 ? Math.max(...times) : 1;
  const plotW = WIDTH - PAD.left - PAD.right;
  const plotH = HEIGHT - PAD.top - PAD.bottom;
  const xOf = (time: number) =>
    tMax === tMin
      ? PAD.left + plotW / 2
      : PAD.left + ((time - tMin) / (tMax - tMin)) * plotW;
  const yOf = (value: number) =>
    PAD.top + plotH - (Math.min(Math.max(value, 0), axis.max) / (axis.max || 1)) * plotH;

  const hasData = series.some((s) => s.points.some((p) => p.value != null));
  const xTickTimes = timeTicks(series[0]?.points ?? []);
  const dots = series.map((s) => {
    for (let i = s.points.length - 1; i >= 0; i -= 1) {
      const point = s.points[i];
      if (point != null && point.value != null) {
        return { name: s.name, color: s.color, x: xOf(point.time), y: yOf(point.value) };
      }
    }
    return null;
  });

  return (
    <figure className="flex min-w-0 flex-col gap-2 rounded-sm border border-border bg-layer p-3">
      <figcaption className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
        <span className="flex flex-wrap items-baseline gap-2">
          <span className="text-sm font-medium text-fg">{title}</span>
          {readout ? <span className="text-xs text-fg-secondary">{readout}</span> : null}
        </span>
        {series.length > 1 ? <Legend series={series} /> : null}
      </figcaption>
      <svg
        viewBox={`0 0 ${WIDTH} ${HEIGHT}`}
        role="img"
        aria-label={ariaLabel}
        className="h-auto w-full"
      >
        {axis.ticks.map((tick) => (
          <g key={tick}>
            <line
              x1={PAD.left}
              x2={WIDTH - PAD.right}
              y1={yOf(tick)}
              y2={yOf(tick)}
              stroke="var(--border)"
              strokeWidth={1}
            />
            <text
              x={PAD.left - 6}
              y={yOf(tick) + 3.5}
              textAnchor="end"
              fontSize={10}
              fill="var(--text-muted)"
            >
              {yFormat(tick)}
            </text>
          </g>
        ))}
        {xTickTimes.map((time, i) => (
          <text
            key={time}
            x={xOf(time)}
            y={HEIGHT - 6}
            textAnchor={i === 0 ? 'start' : i === xTickTimes.length - 1 ? 'end' : 'middle'}
            fontSize={10}
            fill="var(--text-muted)"
          >
            {formatTimeTick(time, timeframe, timeZone)}
          </text>
        ))}
        {hasData ? (
          <>
            {series.map((s) => {
              const d = linePath(s.points, xOf, yOf);
              return d ? (
                <path
                  key={s.name}
                  d={d}
                  fill="none"
                  stroke={s.color}
                  strokeWidth={2}
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              ) : null;
            })}
            {dots.map(
              (dot) =>
                dot && (
                  <circle key={dot.name} cx={dot.x} cy={dot.y} r={3} fill={dot.color} />
                ),
            )}
          </>
        ) : (
          <text
            x={WIDTH / 2}
            y={HEIGHT / 2}
            textAnchor="middle"
            fontSize={11}
            fill="var(--text-muted)"
          >
            No data for this time frame.
          </text>
        )}
      </svg>
    </figure>
  );
}

/** The `d` of one series: a subpath per run of samples that reported a value. */
function linePath(
  points: readonly ChartPoint[],
  xOf: (time: number) => number,
  yOf: (value: number) => number,
): string {
  let d = '';
  let open = false;
  for (const point of points) {
    if (point.value == null) {
      open = false;
      continue;
    }
    d += `${open ? 'L' : 'M'}${xOf(point.time).toFixed(1)},${yOf(point.value).toFixed(1)}`;
    open = true;
  }
  return d;
}

function Legend({ series }: { series: readonly ChartSeries[] }) {
  return (
    <span className="flex items-center gap-3">
      {series.map((s) => (
        <span key={s.name} className="flex items-center gap-1.5 text-xs text-fg-secondary">
          <span
            aria-hidden="true"
            className="h-0.5 w-4 shrink-0 rounded-full"
            style={{ background: s.color }}
          />
          {s.name}
        </span>
      ))}
    </span>
  );
}