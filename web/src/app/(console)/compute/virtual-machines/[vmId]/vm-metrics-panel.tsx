// The metrics panel of the Virtual Machine page (MON-01..03): CPU, memory,
// disk and network charts over the chosen time frame, the filesystem usage
// bar, and the time frame picker. Charts are inline SVG, bars are CSS — no
// chart library and no new dependency (web/package.json is a hotspot).

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Radio, RadioGroup } from 'react-aria-components';
import { Button } from '@/components/ui/button';
import { Time } from '@/components/ui/time';
import { formatBytes } from '@/lib/format';
import type { ApiError } from '../vm-api';
import { useLiveRefresh } from '../use-live-refresh';
import {
  createVmMetricsApi,
  type MetricsApi,
  type MetricsTimeframe,
  type VmMetricsView,
} from './vm-metrics-api';
import { SERIES_COLORS, SeriesChart } from './vm-metrics-chart';
import {
  TIMEFRAMES,
  formatPercent,
  formatRate,
  formatUptime,
  fractionOf,
  lastValueOf,
  niceAxis,
  seriesOf,
} from './vm-metrics-model';

const defaultApi = createVmMetricsApi();
/** The panel re-reads the series on this cadence so it stays live (UX-06). */
const REFRESH_MS = 60_000;

/** CPU, memory, disk and network charts, the usage bar and the picker. */
export function VmMetricsPanel({
  projectId,
  vmId,
  api = defaultApi,
}: {
  projectId: string;
  vmId: string;
  api?: MetricsApi;
}) {
  const [timeframe, setTimeframe] = useState<MetricsTimeframe>('hour');
  const [view, setView] = useState<VmMetricsView | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [loading, setLoading] = useState(true);
  /** Ordering guard: only the newest `load` may write state. */
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId || !vmId) {
      setLoading(false);
      return;
    }
    const seq = ++loadSeq.current;
    const result = await api.metrics(projectId, vmId, timeframe);
    if (seq !== loadSeq.current) return;
    if (result.error) {
      setError(result.error);
    } else {
      setView(result.data);
      setError(null);
    }
    setLoading(false);
  }, [api, projectId, vmId, timeframe]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  // A slow cadence keeps the series fresh even with no live event (#763 is a
  // read-through of Proxmox's own statistics, so this never writes anything).
  const latestLoad = useRef(load);
  useEffect(() => {
    latestLoad.current = load;
  });
  useEffect(() => {
    const timer = setInterval(() => void latestLoad.current(), REFRESH_MS);
    return () => clearInterval(timer);
  }, []);

  return (
    <section aria-labelledby="metrics-heading" className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 id="metrics-heading" className="text-base font-semibold text-fg">
          Metrics
        </h2>
        <TimeframePicker value={timeframe} onChange={setTimeframe} disabled={loading && view === null} />
      </div>

      {loading && view === null && !error ? (
        <p role="status" className="text-sm text-fg-secondary">
          Loading metrics…
        </p>
      ) : null}

      {error && view === null ? <MetricsError error={error} onRetry={() => void load()} /> : null}

      {view && view.points.length === 0 ? (
        <p role="status" className="rounded-sm border border-border bg-layer-2 px-4 py-3 text-sm text-fg-secondary">
          No metrics for the last {timeframe} yet. They appear once Proxmox has samples for this
          Virtual Machine.
        </p>
      ) : null}

      {view && view.points.length > 0 ? (
        <MetricsBody view={view} timeframe={timeframe} error={error} onRetry={() => void load()} />
      ) : null}
    </section>
  );
}

function MetricsBody({
  view,
  timeframe,
  error,
  onRetry,
}: {
  view: VmMetricsView;
  timeframe: MetricsTimeframe;
  error: ApiError | null;
  onRetry: () => void;
}) {
  const points = view.points;
  const latestTime = points[points.length - 1]?.time ?? null;
  const uptime = lastValueOf(points, 'uptime');

  const cpu = seriesOf(points, 'cpu');
  const mem = seriesOf(points, 'mem');
  const diskRead = seriesOf(points, 'diskread');
  const diskWrite = seriesOf(points, 'diskwrite');
  const netIn = seriesOf(points, 'netin');
  const netOut = seriesOf(points, 'netout');

  const cpuLatest = lastValueOf(points, 'cpu');
  const memLatest = lastValueOf(points, 'mem');
  const maxmem = lastValueOf(points, 'maxmem');
  const diskReadLatest = lastValueOf(points, 'diskread');
  const diskWriteLatest = lastValueOf(points, 'diskwrite');
  const netInLatest = lastValueOf(points, 'netin');
  const netOutLatest = lastValueOf(points, 'netout');
  const diskUsed = lastValueOf(points, 'disk');
  const diskMax = lastValueOf(points, 'maxdisk');

  const cpuAxis = niceAxis(Math.max(...cpu.map((p) => p.value ?? 0), 0.05));
  const memAxis = niceAxis(Math.max(...mem.map((p) => p.value ?? 0), maxmem ?? 0));
  const diskAxis = niceAxis(
    Math.max(...diskRead.map((p) => p.value ?? 0), ...diskWrite.map((p) => p.value ?? 0)),
  );
  const netAxis = niceAxis(
    Math.max(...netIn.map((p) => p.value ?? 0), ...netOut.map((p) => p.value ?? 0)),
  );

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-fg-muted">
        {latestTime != null ? (
          <span>
            Sampled <Time value={latestTime * 1000} relative />
          </span>
        ) : null}
        {uptime != null ? <span>Uptime {formatUptime(uptime)}</span> : null}
      </div>

      {error ? (
        <p role="alert" className="text-sm text-fg-secondary">
          The last refresh failed: {error.message}{' '}
          <Button variant="secondary" size="sm" onPress={onRetry}>
            Try again
          </Button>
        </p>
      ) : null}

      <div className="grid grid-cols-1 gap-3 xl:grid-cols-2">
        <SeriesChart
          title="CPU"
          readout={formatPercent(cpuLatest)}
          timeframe={timeframe}
          series={[{ name: 'CPU', color: SERIES_COLORS.primary, points: cpu }]}
          axis={cpuAxis}
          yFormat={formatPercent}
          ariaLabel={`CPU usage over the last ${timeframe}. Latest ${formatPercent(cpuLatest)}.`}
        />
        <SeriesChart
          title="Memory"
          readout={
            memLatest == null
              ? '-'
              : maxmem != null
                ? `${formatBytes(memLatest)} of ${formatBytes(maxmem)}`
                : formatBytes(memLatest)
          }
          timeframe={timeframe}
          series={[{ name: 'Memory used', color: SERIES_COLORS.primary, points: mem }]}
          axis={memAxis}
          yFormat={(value) => formatBytes(value)}
          ariaLabel={`Memory usage over the last ${timeframe}. Latest ${
            memLatest == null ? 'no value' : formatBytes(memLatest)
          }${maxmem != null ? ` of ${formatBytes(maxmem)} assigned` : ''}.`}
        />
        <SeriesChart
          title="Disk"
          readout={`Read ${formatRate(diskReadLatest)} · Write ${formatRate(diskWriteLatest)}`}
          timeframe={timeframe}
          series={[
            { name: 'Read', color: SERIES_COLORS.primary, points: diskRead },
            { name: 'Write', color: SERIES_COLORS.secondary, points: diskWrite },
          ]}
          axis={diskAxis}
          yFormat={formatRate}
          ariaLabel={`Disk read and write throughput over the last ${timeframe}. Latest read ${formatRate(
            diskReadLatest,
          )}, write ${formatRate(diskWriteLatest)}.`}
        />
        <SeriesChart
          title="Network"
          readout={`In ${formatRate(netInLatest)} · Out ${formatRate(netOutLatest)}`}
          timeframe={timeframe}
          series={[
            { name: 'In', color: SERIES_COLORS.primary, points: netIn },
            { name: 'Out', color: SERIES_COLORS.secondary, points: netOut },
          ]}
          axis={netAxis}
          yFormat={formatRate}
          ariaLabel={`Network traffic over the last ${timeframe}. Latest ${formatRate(
            netInLatest,
          )} in, ${formatRate(netOutLatest)} out.`}
        />
      </div>

      <div className="flex flex-col gap-3 rounded-sm border border-border bg-layer p-4">
        <h3 className="text-sm font-semibold text-fg">Filesystem usage</h3>
        {diskUsed != null && diskMax != null ? (
          <UsageBar label="Disk" used={diskUsed} max={diskMax} />
        ) : (
          <p className="text-sm text-fg-muted">
            No disk usage reported for this Virtual Machine in this time frame.
          </p>
        )}
      </div>
    </div>
  );
}

/** The time frame picker: a segmented control on React Aria radios (never a native select). */
function TimeframePicker({
  value,
  onChange,
  disabled,
}: {
  value: MetricsTimeframe;
  onChange: (timeframe: MetricsTimeframe) => void;
  disabled?: boolean;
}) {
  return (
    <RadioGroup
      aria-label="Time frame"
      orientation="horizontal"
      value={value}
      isDisabled={disabled}
      onChange={(next) => {
        if (typeof next === 'string') onChange(next as MetricsTimeframe);
      }}
      className="inline-flex w-fit gap-1 rounded-sm border border-border-2 bg-bg p-1"
    >
      {TIMEFRAMES.map((option) => (
        <Radio
          key={option.value}
          value={option.value}
          className={({ isSelected, isHovered, isFocusVisible }) =>
            [
              'cursor-pointer rounded-sm px-3 py-1 text-sm outline-none transition-colors duration-150',
              isSelected ? 'bg-accent-soft font-medium text-accent-text' : 'text-fg-secondary',
              !isSelected && isHovered ? 'bg-hover text-fg' : '',
              isFocusVisible ? 'outline-2 outline-offset-2 outline-focus' : '',
            ]
              .filter(Boolean)
              .join(' ')
          }
        >
          {option.label}
        </Radio>
      ))}
    </RadioGroup>
  );
}

/** One usage bar: CSS width over a track, with the meter semantics for screen readers. */
function UsageBar({ label, used, max }: { label: string; used: number; max: number }) {
  const fraction = fractionOf(used, max) ?? 0;
  const percent = Math.round(fraction * 100);
  // Over 90% is the alert threshold MON-05 names; 75% is the "getting full" tone.
  const tone =
    fraction >= 0.9 ? 'var(--ui-danger)' : fraction >= 0.75 ? 'var(--ui-warning)' : 'var(--accent)';
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex flex-wrap items-baseline justify-between gap-2 text-sm">
        <span className="text-fg">{label}</span>
        <span className="text-fg-secondary">
          {formatBytes(used)} of {formatBytes(max)} ({percent}%)
        </span>
      </div>
      <div
        role="meter"
        aria-label={`${label} usage`}
        aria-valuemin={0}
        aria-valuemax={max}
        aria-valuenow={Math.min(Math.max(used, 0), max)}
        aria-valuetext={`${formatBytes(used)} of ${formatBytes(max)}, ${percent} percent`}
        className="h-2.5 w-full overflow-hidden rounded-full bg-layer-3"
      >
        <div
          className="h-full rounded-full"
          style={{
            width: `${Math.min(100, Math.max(0, fraction * 100))}%`,
            background: tone,
          }}
        />
      </div>
    </div>
  );
}

function MetricsError({ error, onRetry }: { error: ApiError; onRetry: () => void }) {
  return (
    <div
      role="alert"
      className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3"
    >
      <p className="text-sm font-medium text-fg">The metrics could not be loaded</p>
      <p className="text-sm text-fg-secondary">{error.message}</p>
      <div>
        <Button variant="secondary" size="sm" onPress={onRetry}>
          Try again
        </Button>
      </div>
    </div>
  );
}