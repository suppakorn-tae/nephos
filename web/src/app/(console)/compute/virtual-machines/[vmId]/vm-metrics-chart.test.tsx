// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import type { ComponentProps } from 'react';
import { describe, expect, it } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { SeriesChart, type ChartSeries } from './vm-metrics-chart';

const axis = { max: 1, ticks: [0, 0.25, 0.5, 0.75, 1] };
const percent = (value: number) => `${Math.round(value * 100)}%`;

function series(name: string, values: Array<number | null>): ChartSeries {
  return {
    name,
    color: 'var(--accent)',
    points: values.map((value, i) => ({ time: 1_765_489_200 + i * 300, value })),
  };
}

function chart(
  seriesList: ChartSeries[],
  over: Partial<ComponentProps<typeof SeriesChart>> = {},
) {
  return (
    <SeriesChart
      title="Network"
      timeframe="hour"
      axis={axis}
      yFormat={percent}
      ariaLabel="Network traffic over the last hour. Latest 50% in, 25% out."
      series={seriesList}
      {...over}
    />
  );
}

describe('SeriesChart', () => {
  it('draws one line and one latest dot per series, with a legend', () => {
    const { container } = render(
      chart([series('In', [0.1, 0.3, 0.5]), series('Out', [0.05, 0.2, 0.25])]),
    );
    expect(screen.getByRole('img', { name: /Network traffic over the last hour/ })).toBeTruthy();
    expect(container.querySelectorAll('path')).toHaveLength(2);
    expect(container.querySelectorAll('circle')).toHaveLength(2);
    expect(screen.getByText('In')).toBeTruthy();
    expect(screen.getByText('Out')).toBeTruthy();
  });

  it('breaks the line where a sample reported nothing (null)', () => {
    const { container } = render(chart([series('CPU', [0.1, null, 0.5])]));
    const path = container.querySelector('path');
    // Two runs of samples -> two subpath starts, no line drawn through the gap.
    expect(path?.getAttribute('d')?.match(/M/g)).toHaveLength(2);
  });

  it('draws no line and says so when the series has no values at all', () => {
    const { container } = render(chart([series('CPU', [null, null])]));
    expect(container.querySelectorAll('path')).toHaveLength(0);
    expect(screen.getByText('No data for this time frame.')).toBeTruthy();
  });

  it('handles a single sample without NaN coordinates', () => {
    const { container } = render(chart([series('CPU', [null, 0.5])]));
    expect(container.querySelector('circle')).toBeTruthy();
    expect(container.innerHTML).not.toContain('NaN');
  });

  it('labels the y axis with the formatter and the x axis with zone times', () => {
    render(chart([series('In', [0.1, 0.3, 0.5])]));
    expect(screen.getByText('50%')).toBeTruthy();
    // Hour frame: time-of-day ticks in the fallback zone (Asia/Bangkok).
    expect(screen.getAllByText(/^\d{2}:\d{2}$/).length).toBeGreaterThanOrEqual(2);
  });

  it('shows the latest-values readout beside the title', () => {
    render(chart([series('In', [0.5])], { title: 'CPU', readout: '42%' }));
    expect(screen.getByText('42%')).toBeTruthy();
  });

  it('has no a11y violations', async () => {
    render(chart([series('In', [0.1, 0.3, 0.5]), series('Out', [0.05, 0.2, 0.25])], { readout: '50% in' }));
    await expectNoA11yViolations();
  });
});