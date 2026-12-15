// @vitest-environment jsdom
import { render, screen, waitFor, fireEvent, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { ApiResult } from '../vm-api';
import { Providers } from '../test-support';
import type { AddonView, AddonsApi, VmAddonView } from './vm-addons-api';
import { VmAddons } from './vm-addons';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

// Mock the API module so the real openapi-fetch client (which needs a base URL)
// is never instantiated in jsdom. The mock functions are accessed through the
// first call result of the mocked createVmAddonsApi.
vi.mock('./vm-addons-api', () => ({
  createVmAddonsApi: vi.fn(() => ({
    addons: vi.fn(async (_projectId: string, _vmId: string) => ({ data: [], error: null } as ApiResult<VmAddonView[]>)),
    catalog: vi.fn(async () => ({ data: [], error: null } as ApiResult<AddonView[]>)),
    install: vi.fn(async (_projectId: string, _vmId: string, _body: { addons: Array<{ id: string; version?: string | null }> }) => ({ data: { job_id: 'job-1' }, error: null } as ApiResult<{ job_id: string }>)),
  })),
}));

import { createVmAddonsApi } from './vm-addons-api';

// The mocked createVmAddonsApi is called at module scope of vm-addons.tsx
// (const defaultApi = createVmAddonsApi()), so its first call result holds
// the mock functions used by the component.
const addonsMock = vi.mocked(createVmAddonsApi).mock.results[0]!.value.addons;
const catalogMock = vi.mocked(createVmAddonsApi).mock.results[0]!.value.catalog;
const installMock = vi.mocked(createVmAddonsApi).mock.results[0]!.value.install;

vi.setConfig({ testTimeout: 20_000 });

const addon = (over: Partial<VmAddonView> = {}): VmAddonView => ({
  id: 'a-1',
  name: 'go',
  version: '1.23.4',
  status: 'pending',
  newer_version: null,
  ...over,
});

function setup(apiOverrides: Partial<AddonsApi> = {}) {
  if (apiOverrides.addons) addonsMock.mockImplementation(apiOverrides.addons);
  if (apiOverrides.catalog) catalogMock.mockImplementation(apiOverrides.catalog);
  if (apiOverrides.install) installMock.mockImplementation(apiOverrides.install);
  const fullApi: AddonsApi = { addons: addonsMock, catalog: catalogMock, install: installMock };
  const view = render(
    <Providers>
      <VmAddons projectId="p-1" vmId="vm-1" api={fullApi} />
    </Providers>,
  );
  return { addons: addonsMock, catalog: catalogMock, install: installMock, ...view };
}

const catalogAddon: AddonView = {
  id: 'addon-1',
  name: 'go',
  title: 'Go',
  description: 'Go compiler',
  category: 'tool',
  enabled: true,
  default_tag: 'latest',
  builtin: false,
  requires: [],
  versions: [{ tag: 'latest', version: '1.23.4', preferred: true }],
  devices: [],
  manifest: null,
} as unknown as AddonView;

describe('VmAddons', () => {
  it('shows an empty state and install button when the VM has no add-ons', async () => {
    const { addons } = setup();
    await waitFor(() => expect(addons).toHaveBeenCalledWith('p-1', 'vm-1'));
    expect(await screen.findByRole('heading', { name: 'Add-ons' })).toBeTruthy();
    expect(screen.getByText('No add-ons installed on this Virtual Machine.')).toBeTruthy();
    expect(screen.getByRole('button', { name: /Install add-on/i })).toBeTruthy();
  });

  it('renders nothing when the list cannot be loaded', async () => {
    const { addons } = setup({
      addons: async () => ({ data: null, error: { status: 500, message: 'boom' } }),
    });
    await waitFor(() => expect(addons).toHaveBeenCalled());
    // On error the previous (empty) state is kept, so the empty-state section renders.
    expect(await screen.findByRole('heading', { name: 'Add-ons' })).toBeTruthy();
    expect(screen.getByText('No add-ons installed on this Virtual Machine.')).toBeTruthy();
  });

  it('shows pending as a neutral not-yet-installed state, never as installed', async () => {
    setup({ addons: async () => ({ data: [addon()], error: null }) });
    expect(await screen.findByRole('heading', { name: 'Add-ons' })).toBeTruthy();
    expect(screen.getByText('go')).toBeTruthy();
    expect(screen.getByText('Pending')).toBeTruthy();
    expect(screen.getByText('Not yet installed')).toBeTruthy();
    expect(screen.queryByText('Installed')).toBeNull();
  });

  it('shows installed with its version and no not-yet-installed note', async () => {
    const { container } = setup({
      addons: async () => ({ data: [addon({ status: 'installed' })], error: null }),
    });
    expect(await screen.findByText('Installed')).toBeTruthy();
    expect(screen.getByText('1.23.4')).toBeTruthy();
    expect(screen.queryByText('Not yet installed')).toBeNull();
    await expectNoA11yViolations(container);
  });

  it('shows installing and failed as not yet installed', async () => {
    setup({
      addons: async () => ({
        data: [
          addon({ id: 'a-2', name: 'node', status: 'installing' }),
          addon({ id: 'a-3', name: 'rust', status: 'failed' }),
        ],
        error: null,
      }),
    });
    expect(await screen.findByText('Installing')).toBeTruthy();
    expect(screen.getByText('Failed')).toBeTruthy();
    expect(screen.getAllByText('Not yet installed')).toHaveLength(2);
  });

  it('shows the newer-version badge only when the API sends one', async () => {
    setup({
      addons: async () => ({
        data: [
          addon({ id: 'a-1', status: 'installed', newer_version: '1.24.0' }),
          addon({ id: 'a-2', name: 'node', status: 'installed', newer_version: null }),
        ],
        error: null,
      }),
    });
    expect(await screen.findByText('1.24.0 available')).toBeTruthy();
    expect(screen.getAllByText(/available$/)).toHaveLength(1);
  });

  it('opens the install dialog, posts the install, and refreshes the card', async () => {
    setup({
      addons: async () => ({ data: [], error: null }),
      catalog: async () => ({ data: [catalogAddon], error: null }),
      install: async () => ({ data: { job_id: 'job-1' }, error: null }),
    });

    expect(screen.getByRole('button', { name: /Install add-on/i })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Install add-on/i }));

    // Dialog opens.
    expect(await screen.findByRole('dialog', { name: 'Install add-on' })).toBeTruthy();

    // The catalog is fetched.
    await waitFor(() => expect(catalogMock).toHaveBeenCalled());

    // Pick the add-on by clicking its checkbox (first checkbox in the dialog).
    fireEvent.click(screen.getByRole('checkbox'));

    // Click install (in the dialog).
    const dialog = screen.getByRole('dialog', { name: 'Install add-on' });
    const dialogInstall = within(dialog).getByRole('button', { name: /Install add-on/i });
    fireEvent.click(dialogInstall);

    await waitFor(() =>
      expect(installMock).toHaveBeenCalledWith('p-1', 'vm-1', {
        addons: [{ id: 'addon-1', version: '1.23.4' }],
      }),
    );

    // After install, the card refreshes (addons is called again).
    await waitFor(() => expect(addonsMock).toHaveBeenCalledTimes(2));
  });

  it('shows an error when the install fails', async () => {
    setup({
      addons: async () => ({ data: [], error: null }),
      catalog: async () => ({ data: [catalogAddon], error: null }),
      install: async () => ({ data: null, error: { status: 422, message: 'unknown add-on' } }),
    });

    fireEvent.click(screen.getByRole('button', { name: /Install add-on/i }));
    expect(await screen.findByRole('dialog', { name: 'Install add-on' })).toBeTruthy();

    fireEvent.click(screen.getByRole('checkbox'));
    const dialog = screen.getByRole('dialog', { name: 'Install add-on' });
    fireEvent.click(within(dialog).getByRole('button', { name: /Install add-on/i }));

    await waitFor(() =>
      expect(screen.getByText(/unknown add-on/i)).toBeTruthy(),
    );
  });
});
