// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { toastQueue } from '@/components/ui/toast';
import type { ApiResult } from '../vm-api';
import { detail, fakeApi, Providers } from '../test-support';
import type { RebuildApi } from './rebuild-api';
import { VmDetail } from './vm-detail';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));
vi.mock('./vm-metrics-api', () => ({
  createVmMetricsApi: () => ({
    metrics: vi.fn(async () => ({
      data: { vm: 'vm-1', vmid: 101, timeframe: 'hour', cf: null, points: [] },
      error: null,
    })),
  }),
}));
vi.mock('./vm-addons-api', () => ({
  createVmAddonsApi: () => ({ addons: vi.fn(async () => ({ data: [], error: null })) }),
}));
// The real rebuild client is replaced per test through this mock.
const rebuildMock = vi.fn<RebuildApi>();
vi.mock('./rebuild-api', () => ({
  createRebuildApi: () => (...args: Parameters<RebuildApi>) => rebuildMock(...args),
}));

vi.setConfig({ testTimeout: 20_000 });

const BUILD = { build_id: '0190a000-0000-7000-8000-0000000000b1', serial: '20261203' };
const withBuild = (over = {}) => detail({ rebuild: BUILD, ...over });
const apiWith = (over = {}) =>
  fakeApi({ get: vi.fn(async () => ({ data: withBuild(over), error: null })) });
const accepted: ApiResult<{ operationId: string | null }> = {
  data: { operationId: 'op-9' },
  error: null,
};

beforeEach(() => {
  FakeEventSource.reset();
  toastQueue.clear();
  rebuildMock.mockReset();
});

async function openDialog() {
  await userEvent.click(await screen.findByRole('button', { name: 'Rebuild from build 20261203' }));
  return screen.findByRole('alertdialog');
}

describe('Rebuild action', () => {
  it('is hidden when there is no build to rebuild from', async () => {
    render(<VmDetail api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('button', { name: 'Resize' });
    expect(screen.queryByRole('button', { name: /Rebuild/ })).toBeNull();
  });

  it('is disabled while a rebuild is pending', async () => {
    render(<VmDetail api={apiWith({ rebuild_pending: true })} />, { wrapper: Providers });
    const button = await screen.findByRole('button', { name: 'Rebuild from build 20261203' });
    expect(button.hasAttribute('disabled')).toBe(true);
  });

  it('is disabled while the VM is busy', async () => {
    render(<VmDetail api={apiWith({ phase: 'updating' })} />, { wrapper: Providers });
    const button = await screen.findByRole('button', { name: 'Rebuild from build 20261203' });
    expect(button.hasAttribute('disabled')).toBe(true);
  });

  it('names the build and warns the OS disk is erased', async () => {
    render(<VmDetail api={apiWith()} />, { wrapper: Providers });
    const dialog = await openDialog();
    expect(dialog.textContent).toContain(
      'The OS disk is erased and replaced with a fresh copy of build 20261203. Data volumes, name and IP addresses are kept. Anything stored on the OS disk is lost.',
    );
  });

  it('needs the exact VM name to enable the confirm button', async () => {
    render(<VmDetail api={apiWith()} />, { wrapper: Providers });
    await openDialog();
    const confirmButton = () => screen.getByRole('button', { name: 'Rebuild' });
    expect(confirmButton().hasAttribute('disabled')).toBe(true);
    await userEvent.type(screen.getByRole('textbox'), 'dev-');
    expect(confirmButton().hasAttribute('disabled')).toBe(true);
    await userEvent.type(screen.getByRole('textbox'), '1');
    expect(confirmButton().hasAttribute('disabled')).toBe(false);
  });

  it('posts the name and refreshes the page on 202', async () => {
    rebuildMock.mockResolvedValue(accepted);
    const api = apiWith();
    render(<VmDetail api={api} />, { wrapper: Providers });
    await openDialog();
    await userEvent.type(screen.getByRole('textbox'), 'dev-1');
    const before = vi.mocked(api.get).mock.calls.length;
    await userEvent.click(screen.getByRole('button', { name: 'Rebuild' }));
    await waitFor(() => expect(rebuildMock).toHaveBeenCalledWith(expect.any(String), 'vm-1', 'dev-1'));
    await waitFor(() => expect(vi.mocked(api.get).mock.calls.length).toBeGreaterThan(before));
    await waitFor(() => expect(api.operation).toHaveBeenCalledWith('op-9'));
  });

  it.each([
    [409, 'The Virtual Machine has snapshots; delete them first.'],
    [422, 'The typed name does not match.'],
  ])('shows the %i message inline and keeps the dialog open', async (status, message) => {
    rebuildMock.mockResolvedValue({ data: null, error: { status, message } });
    render(<VmDetail api={apiWith()} />, { wrapper: Providers });
    await openDialog();
    await userEvent.type(screen.getByRole('textbox'), 'dev-1');
    await userEvent.click(screen.getByRole('button', { name: 'Rebuild' }));
    expect((await screen.findByRole('alert')).textContent).toBe(message);
    expect(screen.getByRole('alertdialog')).toBeTruthy();
  });
});
