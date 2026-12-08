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
  useSearchParams: () => new URLSearchParams('operation=op-1'),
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
      .mockResolvedValueOnce({ data: operation(), error: null })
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
    render(<VmDetail api={fakeApi({ operation: op })} />, { wrapper: Providers });
    expect(await screen.findByText('Clone')).toBeTruthy();
    expect(screen.getByText(/Elapsed/)).toBeTruthy();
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

  it('shows a not-found state for a machine outside the project', async () => {
    const api = fakeApi({ get: vi.fn(async () => ({ data: null, error: { status: 404, message: 'nope' } })) });
    render(<VmDetail api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Virtual Machine not found')).toBeTruthy();
    expect(screen.getByText(/project switcher/)).toBeTruthy();
  });
});
