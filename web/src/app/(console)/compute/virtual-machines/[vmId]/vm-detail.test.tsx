// @vitest-environment jsdom
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { toastQueue } from '@/components/ui/toast';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { OperationView } from '../vm-api';
import { detail, fakeApi, Providers } from '../test-support';
import { VmDetail } from './vm-detail';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

// The metrics panel is tested in vm-metrics-panel.test.tsx; here it just needs
// to stay quiet so these tests keep focusing on the detail page itself.
vi.mock('./vm-metrics-api', () => ({
  createVmMetricsApi: () => ({
    metrics: vi.fn(async () => ({
      data: { vm: 'vm-1', vmid: 101, timeframe: 'hour', cf: null, points: [] },
      error: null,
    })),
  }),
}));

// The add-ons card is tested in vm-addons.test.tsx; here it stays empty.
vi.mock('./vm-addons-api', () => ({
  createVmAddonsApi: () => ({ addons: vi.fn(async () => ({ data: [], error: null })) }),
}));

// The security groups section is tested in security-groups-section.test.tsx.
vi.mock('./security-groups-api', () => ({
  createSecurityGroupsApi: () => ({
    attached: vi.fn(async () => ({ data: { ids: [], pending: false }, error: null })),
    groups: vi.fn(async () => ({ data: [], error: null })),
    setGroups: vi.fn(async () => ({ data: null, error: null })),
  }),
}));

const operation = (over: Partial<OperationView> = {}): OperationView => ({
  id: 'op-1',
  resource_kind: 'vm',
  resource_name: 'dev-1',
  action: 'create',
  status: 'running',
  created_at: new Date(Date.now() - 20_000).toISOString(),
  steps: [
    { seq: 0, name: 'clone', started_at: new Date(Date.now() - 20_000).toISOString(), finished_at: new Date(Date.now() - 10_000).toISOString(), outcome: 'ok' },
    { seq: 1, name: 'start', started_at: new Date(Date.now() - 10_000).toISOString(), outcome: null },
  ],
  ...over,
});

vi.setConfig({ testTimeout: 20_000 });

beforeEach(() => {
  FakeEventSource.reset();
  toastQueue.clear();
});

describe('VmDetail', () => {
  it('shows the overview in binary units and has no a11y violations', async () => {
    render(<VmDetail api={fakeApi()} />, { wrapper: Providers });
    expect(await screen.findByText('2048 MiB')).toBeTruthy();
    expect(screen.getByText('20 GiB')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows live steps with elapsed time and advances them over SSE', async () => {
    const op = vi
      .fn()
      .mockResolvedValueOnce({ data: operation({ typical_seconds: 90 }), error: null })
      .mockResolvedValue({
        data: operation({
          status: 'succeeded',
          finished_at: new Date().toISOString(),
          steps: [
            { seq: 0, name: 'clone', started_at: '2026-12-08T10:00:00Z', finished_at: '2026-12-08T10:00:10Z', outcome: 'ok' },
            { seq: 1, name: 'start', started_at: '2026-12-08T10:00:10Z', finished_at: '2026-12-08T10:00:15Z', outcome: 'ok' },
          ],
        }),
        error: null,
      });
    const api = fakeApi({
      get: vi.fn(async () => ({ data: detail({ current_operation_id: 'op-1' }), error: null })),
      operation: op,
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Clone')).toBeTruthy();
    expect(screen.getByText(/Elapsed .*Usually about 1 min 30 s/)).toBeTruthy();
    expect(screen.getByText('1 of 2')).toBeTruthy();
    act(() => {
      FakeEventSource.last.open();
      FakeEventSource.last.emit('step', '{}', '9');
    });
    await waitFor(() => expect(screen.getByText('2 of 2')).toBeTruthy());
    expect(screen.getByText(/Took/)).toBeTruthy();
  });

  it('shows the error reason and what to do next', async () => {
    const api = fakeApi({
      get: vi.fn(async () => ({
        data: detail({ phase: 'error', error_reason: 'No host has enough memory.', error_hint: 'Stop another machine or pick a smaller shape.' }),
        error: null,
      })),
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText('No host has enough memory.')).toBeTruthy();
    expect(screen.getByText(/Stop another machine/)).toBeTruthy();
  });

  it('stops the machine through PATCH desired_power', async () => {
    const api = fakeApi();
    render(<VmDetail api={api} />, { wrapper: Providers });
    await userEvent.click(await screen.findByRole('button', { name: 'Stop' }));
    expect(api.setPower).toHaveBeenCalledWith(expect.any(String), 'vm-1', 'stopped');
  });

  it('says power actions are not available yet on 501', async () => {
    const api = fakeApi({
      setPower: vi.fn(async () => ({ data: null, error: { status: 501, message: 'no' } })),
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    await userEvent.click(await screen.findByRole('button', { name: 'Restart' }));
    expect(await screen.findAllByText(/not available yet/)).not.toHaveLength(0);
  });

  it('deletes only after the name is typed', async () => {
    const api = fakeApi();
    render(<VmDetail api={api} />, { wrapper: Providers });
    await userEvent.click(await screen.findByRole('button', { name: 'Delete' }));
    expect(screen.getAllByRole('button', { name: 'Delete' }).at(-1)?.hasAttribute('disabled')).toBe(true);
    await userEvent.type(screen.getByRole('textbox'), 'dev-1');
    await userEvent.click(screen.getAllByRole('button', { name: 'Delete' }).at(-1) as HTMLElement);
    await waitFor(() => expect(api.remove).toHaveBeenCalledWith(expect.any(String), 'vm-1'));
  });

  it('says live steps are not available when no operation is known', async () => {
    const api = fakeApi({
      get: vi.fn(async () => ({ data: detail({ phase: 'provisioning' }), error: null })),
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText(/Live steps are not available in this view yet/)).toBeTruthy();
    expect(screen.queryByText(/177/)).toBeNull();
  });

  it('shows steps from current_operation_id without a URL param', async () => {
    const api = fakeApi({
      get: vi.fn(async () => ({ data: detail({ current_operation_id: 'op-1' }), error: null })),
      operation: vi.fn(async () => ({ data: operation(), error: null })),
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Clone')).toBeTruthy();
    expect(screen.getByText(/Elapsed/)).toBeTruthy();
    expect(api.operation).toHaveBeenCalledWith('op-1');
  });

  it('an action started on the page wins over current_operation_id', async () => {
    const api = fakeApi({
      get: vi.fn(async () => ({ data: detail({ current_operation_id: 'op-old' }), error: null })),
      setPower: vi.fn(async () => ({ data: { operationId: 'op-new' }, error: null })),
      operation: vi.fn(async (id: string) => ({
        data: operation({
          id,
          action: id === 'op-new' ? 'update' : 'create',
          steps: [
            {
              seq: 0,
              name: id === 'op-new' ? 'resize_disk' : 'clone_disk',
              started_at: new Date().toISOString(),
              outcome: null,
            },
          ],
        }),
        error: null,
      })),
    });
    render(<VmDetail api={api} />, { wrapper: Providers });
    // The detail's current operation shows first.
    expect(await screen.findByText('Clone disk')).toBeTruthy();
    await userEvent.click(screen.getByRole('button', { name: 'Stop' }));
    // The action started on the page replaces it.
    await waitFor(() => expect(screen.getByText('Resize disk')).toBeTruthy());
    expect(screen.queryByText('Clone disk')).toBeNull();
    expect(api.operation).toHaveBeenLastCalledWith('op-new');
  });

  it('shows a not-found state for a machine outside the project', async () => {
    const api = fakeApi({ get: vi.fn(async () => ({ data: null, error: { status: 404, message: 'nope' } })) });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Virtual Machine not found')).toBeTruthy();
    expect(screen.getByText(/project switcher/)).toBeTruthy();
  });

  it('opens the resize panel with the current size', async () => {
    render(<VmDetail api={fakeApi()} />, { wrapper: Providers });
    await userEvent.click(await screen.findByRole('button', { name: 'Resize' }));
    expect(await screen.findByRole('dialog', { name: 'Resize dev-1' })).toBeTruthy();
    expect(screen.getByText('2 vCPU · 2 GiB · 20 GiB')).toBeTruthy();
  });
});
