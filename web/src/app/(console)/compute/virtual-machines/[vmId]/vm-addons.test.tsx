// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { ApiResult } from '../vm-api';
import { Providers } from '../test-support';
import type { AddonsApi, VmAddonView } from './vm-addons-api';
import { VmAddons } from './vm-addons';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

vi.setConfig({ testTimeout: 20_000 });

const addon = (over: Partial<VmAddonView> = {}): VmAddonView => ({
  id: 'a-1',
  name: 'go',
  version: '1.23.4',
  status: 'pending',
  newer_version: null,
  ...over,
});

function setup(result: ApiResult<VmAddonView[]>) {
  const addons = vi.fn(async () => result);
  const api: AddonsApi = { addons };
  const view = render(
    <Providers>
      <VmAddons projectId="p-1" vmId="vm-1" api={api} />
    </Providers>,
  );
  return { addons, ...view };
}

describe('VmAddons', () => {
  it('renders nothing when the VM has no add-ons', async () => {
    const { addons, container } = setup({ data: [], error: null });
    await waitFor(() => expect(addons).toHaveBeenCalledWith('p-1', 'vm-1'));
    expect(screen.queryByRole('heading', { name: 'Add-ons' })).toBeNull();
    expect(container.querySelector('section')).toBeNull();
  });

  it('renders nothing when the list cannot be loaded', async () => {
    const { addons } = setup({ data: null, error: { status: 500, message: 'boom' } });
    await waitFor(() => expect(addons).toHaveBeenCalled());
    expect(screen.queryByRole('heading', { name: 'Add-ons' })).toBeNull();
  });

  it('shows pending as a neutral not-yet-installed state, never as installed', async () => {
    setup({ data: [addon()], error: null });
    expect(await screen.findByRole('heading', { name: 'Add-ons' })).toBeTruthy();
    expect(screen.getByText('go')).toBeTruthy();
    expect(screen.getByText('Pending')).toBeTruthy();
    expect(screen.getByText('Not yet installed')).toBeTruthy();
    expect(screen.queryByText('Installed')).toBeNull();
  });

  it('shows installed with its version and no not-yet-installed note', async () => {
    const { container } = setup({ data: [addon({ status: 'installed' })], error: null });
    expect(await screen.findByText('Installed')).toBeTruthy();
    expect(screen.getByText('1.23.4')).toBeTruthy();
    expect(screen.queryByText('Not yet installed')).toBeNull();
    await expectNoA11yViolations(container);
  });

  it('shows installing and failed as not yet installed', async () => {
    setup({
      data: [
        addon({ id: 'a-2', name: 'node', status: 'installing' }),
        addon({ id: 'a-3', name: 'rust', status: 'failed' }),
      ],
      error: null,
    });
    expect(await screen.findByText('Installing')).toBeTruthy();
    expect(screen.getByText('Failed')).toBeTruthy();
    expect(screen.getAllByText('Not yet installed')).toHaveLength(2);
  });

  it('shows the newer-version badge only when the API sends one', async () => {
    setup({
      data: [
        addon({ id: 'a-1', status: 'installed', newer_version: '1.24.0' }),
        addon({ id: 'a-2', name: 'node', status: 'installed', newer_version: null }),
      ],
      error: null,
    });
    expect(await screen.findByText('1.24.0 available')).toBeTruthy();
    expect(screen.getAllByText(/available$/)).toHaveLength(1);
  });
});
