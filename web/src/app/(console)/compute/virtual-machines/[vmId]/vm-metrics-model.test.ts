import { describe, expect, it } from 'vitest';
import type { MetricPointView } from './vm-metrics-api';
import {
  TIMEFRAMES,
  formatPercent,
  formatRate,
  formatTimeTick,
  formatUptime,
  fractionOf,
  lastValueOf,
  niceAxis,
  seriesOf,
  timeTicks,
} from './vm-metrics-model';

const MiB = 1024 ** 2;

const point = (over: Partial<MetricPointView> = {}): MetricPointView => ({
  time: 1_765_489_200,
  cpu: null,
  mem: null,
  maxmem: null,
  disk: null,
  maxdisk: null,
  netin: null,
  netout: null,
  diskread: null,
  diskwrite: null,
  uptime: null,
  ...over,
});

describe('TIMEFRAMES', () => {
  it('offers the five frames the API accepts, oldest range first', () => {
    expect(TIMEFRAMES.map((tf) => tf.value)).toEqual(['hour', 'day', 'week', 'month', 'year']);
    expect(TIMEFRAMES.map((tf) => tf.label)).toEqual(['Hour', 'Day', 'Week', 'Month', 'Year']);
  });
});

describe('seriesOf', () => {
  it('extracts one field over the samples, oldest first, keeping gaps', () => {
    const points = [
      point({ time: 10, cpu: 0.1 }),
      point({ time: 20, cpu: null }),
      point({ time: 30, cpu: 0.5 }),
    ];
    expect(seriesOf(points, 'cpu')).toEqual([
      { time: 10, value: 0.1 },
      { time: 20, value: null },
      { time: 30, value: 0.5 },
    ]);
  });

  it('maps an empty sample list to an empty series', () => {
    expect(seriesOf([], 'mem')).toEqual([]);
  });
});

describe('lastValueOf', () => {
  it('finds the last sample that reported the field', () => {
    const points = [point({ disk: 1 }), point({ disk: null }), point({ disk: 3 }), point({ disk: null })];
    expect(lastValueOf(points, 'disk')).toBe(3);
  });

  it('is null when no sample reported the field, or there are none', () => {
    expect(lastValueOf([point({ cpu: null })], 'cpu')).toBeNull();
    expect(lastValueOf([], 'cpu')).toBeNull();
  });
});

describe('fractionOf', () => {
  it('divides used by max, clamped at zero', () => {
    expect(fractionOf(10, 40)).toBeCloseTo(0.25);
    expect(fractionOf(-5, 40)).toBe(0);
  });

  it('is null when either side is missing or max is not positive', () => {
    expect(fractionOf(null, 40)).toBeNull();
    expect(fractionOf(10, null)).toBeNull();
    expect(fractionOf(10, 0)).toBeNull();
  });
});

describe('formatRate', () => {
  it('formats in binary units per second', () => {
    expect(formatRate(1.5 * MiB)).toBe('1.5 MiB/s');
    expect(formatRate(0)).toBe('0 B/s');
  });

  it('is a dash for missing or impossible values', () => {
    expect(formatRate(null)).toBe('-');
    expect(formatRate(Number.NaN)).toBe('-');
  });
});

describe('formatPercent', () => {
  it('formats a CPU fraction as a percent', () => {
    expect(formatPercent(0.42)).toBe('42%');
    expect(formatPercent(1)).toBe('100%');
    expect(formatPercent(0.035)).toBe('3.5%');
    expect(formatPercent(0)).toBe('0.0%');
  });

  it('is a dash when there is no value', () => {
    expect(formatPercent(null)).toBe('-');
  });
});

describe('formatUptime', () => {
  it('reads in words at every scale', () => {
    expect(formatUptime(38)).toBe('38 s');
    expect(formatUptime(2520)).toBe('42 min');
    expect(formatUptime(5 * 3600 + 12 * 60)).toBe('5 h 12 min');
    expect(formatUptime(5 * 3600)).toBe('5 h');
    expect(formatUptime(3 * 86_400 + 4 * 3600)).toBe('3 days 4 h');
    expect(formatUptime(2 * 86_400)).toBe('2 days');
  });

  it('is a dash for missing or negative values', () => {
    expect(formatUptime(null)).toBe('-');
    expect(formatUptime(-1)).toBe('-');
  });
});

describe('niceAxis', () => {
  it('picks round ticks that cover the data', () => {
    const axis = niceAxis(0.42);
    expect(axis.max).toBeGreaterThanOrEqual(0.42);
    expect(axis.ticks).toHaveLength(5);
    expect(axis.ticks[0]).toBe(0);
    expect(axis.ticks[axis.ticks.length - 1]).toBe(axis.max);
  });

  it('gives whole ticks for a round maximum', () => {
    expect(niceAxis(100).ticks).toEqual([0, 25, 50, 75, 100]);
  });

  it('collapses to a single zero tick for empty data', () => {
    expect(niceAxis(0)).toEqual({ max: 0, ticks: [0] });
  });

  it('never lets a tick fall below the previous one', () => {
    const axis = niceAxis(1.5 * MiB);
    let previous = axis.ticks[0] ?? 0;
    for (const tick of axis.ticks.slice(1)) {
      expect(tick).toBeGreaterThan(previous);
      previous = tick;
    }
  });
});

describe('timeTicks', () => {
  it('spreads evenly across the sample range', () => {
    const points = [0, 10, 20, 30].map((offset) => ({ time: 1000 + offset, value: null }));
    expect(timeTicks(points)).toEqual([1000, 1010, 1020, 1030]);
  });

  it('handles a single sample and an empty series', () => {
    expect(timeTicks([{ time: 5, value: 1 }])).toEqual([5]);
    expect(timeTicks([])).toEqual([]);
  });
});

describe('formatTimeTick', () => {
  // 2026-12-12T10:00:00Z is 17:00 in Asia/Bangkok (GMT+7).
  const at = Date.parse('2026-12-12T10:00:00Z') / 1000;

  it('shows the time of day in the viewer zone for hour and day', () => {
    expect(formatTimeTick(at, 'hour', 'Asia/Bangkok')).toBe('17:00');
    expect(formatTimeTick(at, 'day', 'Asia/Bangkok')).toBe('17:00');
  });

  it('adds the date for week, month and year', () => {
    expect(formatTimeTick(at, 'week', 'Asia/Bangkok')).toContain('12 Dec');
    expect(formatTimeTick(at, 'month', 'Asia/Bangkok')).toContain('12 Dec');
    expect(formatTimeTick(at, 'year', 'Asia/Bangkok')).toContain('2026');
  });
});