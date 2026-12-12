// @vitest-environment jsdom
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { ApiResult } from '../vm-api';
import { PROJECT, Providers } from '../test-support';
import type { MetricPointView, MetricsApi, VmMetricsView } from './vm-metrics-api';
import { VmMetricsPanel } from './vm-metrics-panel';

vi.setConfig({ testTimeout: 20_000 });

// The shell's ProjectProvider reads the router; the panel itself never navigates.
vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

const GiB = 1024 ** 3;
const MiB = 1024 ** 2;

/** Plausible Proxmox RRD samples: 5-minute buckets over the last hour. */
function seededPoints(count = 12): MetricPointView[] {
  const now = Math.floor(Date.now() / 300_000) * 300; // Unix seconds, 5-min aligned
  const start = now - (count - 1) * 300;
  return Array.from({ length: count }, (_, i) => ({
    time: start + i * 300,
    cpu: Math.min(1, Math.max(0, 0.25 + 0.15 * Math.sin(i / 2))),
    mem: 2.5 * GiB + i * 32 * MiB,
    maxmem: 8 * GiB,
    disk: 12 * GiB + i * 16 * MiB,
    maxdisk: 40 * GiB,
    netin: 1.2 * MiB * (1 + Math.sin(i)),
    netout: 0.6 * MiB * (1 + Math.cos(i)),
    diskread: 400 * 1024 * (1 + (i % 3)),
    diskwrite: 200 * 1024 * (1 + (i % 4)),
    uptime: 2 * 86_400 + 3 * 3600 + i * 300,
  }));
}

function view(over: Partial<VmMetricsView> = {}): VmMetricsView {
  return { vm: 'vm-1', vmid: 101, timeframe: 'hour', cf: null, points: seededPoints(), ...over };
}

type MetricsResult = ApiResult<VmMetricsView>;

function fakeMetricsApi(metrics?: MetricsApi['metrics']): MetricsApi {
  return {
    metrics:
      metrics ??
      (async (): Promise<MetricsResult> => ({ data: view(), error: null })),
  };
}

function renderPanel(api: MetricsApi) {
  return render(<VmMetricsPanel projectId={PROJECT.id} vmId="vm-1" api={api} />, {
    wrapper: Providers,
  });
}

beforeEach(() => {
  FakeEventSource.reset();
});

describe('VmMetricsPanel', () => {
  it('shows a loading state first, then the charts (loading)', async () => {
    let resolve!: (result: MetricsResult) => void;
    const metrics = vi.fn(
      () =>
        new Promise<MetricsResult>((res) => {
          resolve = res;
        }),
    );
    renderPanel(fakeMetricsApi(metrics));
    expect(screen.getByText('Loading metrics…')).toBeTruthy();
    expect(screen.getByRole('radio', { name: 'Hour' }).hasAttribute('disabled')).toBe(true);

    await act(async () => {
      resolve({ data: view(), error: null });
    });
    expect(await screen.findByRole('img', { name: /CPU usage over the last hour/ })).toBeTruthy();
    expect(metrics).toHaveBeenCalledWith(PROJECT.id, 'vm-1', 'hour');
  });

  it('says so when the time frame has no samples yet (empty)', async () => {
    renderPanel(
      fakeMetricsApi(
        vi.fn(async (): Promise<MetricsResult> => ({ data: view({ points: [] }), error: null })),
      ),
    );
    expect(await screen.findByText(/No metrics for the last hour yet/)).toBeTruthy();
    expect(screen.queryByRole('img')).toBeNull();
    expect(screen.queryByRole('meter')).toBeNull();
  });

  it('shows the error and loads again on Try again (error)', async () => {
    const metrics = vi.fn(async (): Promise<MetricsResult> => ({ data: view(), error: null }));
    metrics.mockResolvedValueOnce({
      data: null,
      error: { status: 502, message: 'the metrics could not be read from Proxmox' },
    });
    renderPanel(fakeMetricsApi(metrics));

    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.getByText('The metrics could not be loaded')).toBeTruthy();
    expect(screen.getByText(/could not be read from Proxmox/)).toBeTruthy();

    await userEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByRole('img', { name: /CPU usage over the last hour/ })).toBeTruthy();
    expect(metrics).toHaveBeenCalledTimes(2);
  });

  it('charts CPU, memory, disk and network with the usage bar and uptime', async () => {
    renderPanel(fakeMetricsApi());
    expect(await screen.findByRole('img', { name: /CPU usage over the last hour/ })).toBeTruthy();
    expect(screen.getByRole('img', { name: /Memory usage over the last hour/ })).toBeTruthy();
    expect(screen.getByRole('img', { name: /Disk read and write throughput over the last hour/ })).toBeTruthy();
    expect(screen.getByRole('img', { name: /Network traffic over the last hour/ })).toBeTruthy();

    // Two-series charts carry a legend; the readouts show the latest values.
    expect(screen.getByText('Read')).toBeTruthy();
    expect(screen.getByText('Write')).toBeTruthy();
    expect(screen.getByText(/In .+\/s · Out .+\/s/)).toBeTruthy();
    expect(screen.getByText(/Read .+\/s · Write .+\/s/)).toBeTruthy();

    // The filesystem usage bar: disk used against maxdisk, as a meter.
    const bar = screen.getByRole('meter', { name: 'Disk usage' });
    expect(bar.getAttribute('aria-valuenow')).toBeTruthy();
    expect(screen.getByText(/of 40 GiB \(\d+%\)/)).toBeTruthy();

    // Liveness: the newest sample and the guest uptime (MON-02).
    expect(screen.getByText(/Sampled/)).toBeTruthy();
    expect(screen.getByText(/Uptime 2 days 3 h/)).toBeTruthy();

    // Conventions: no native select, and the wording is "Virtual Machine(s)".
    expect(document.querySelector('select')).toBeNull();
    expect(document.body.textContent).not.toMatch(/\bVM\b/);
  });

  it('refetches the chosen time frame when the picker changes', async () => {
    const metrics = vi.fn(async (): Promise<MetricsResult> => ({ data: view(), error: null }));
    renderPanel(fakeMetricsApi(metrics));
    await screen.findByRole('img', { name: /CPU usage over the last hour/ });

    await userEvent.click(screen.getByRole('radio', { name: 'Day' }));
    await waitFor(() => expect(metrics).toHaveBeenCalledWith(PROJECT.id, 'vm-1', 'day'));
    expect(await screen.findByRole('img', { name: /CPU usage over the last day/ })).toBeTruthy();
  });

  it('has no a11y violations', async () => {
    renderPanel(fakeMetricsApi());
    await screen.findByRole('img', { name: /CPU usage over the last hour/ });
    await expectNoA11yViolations();
  });
});