// @vitest-environment jsdom
// Tests for the Device section of the Create Virtual Machine form with a fake
// CreateVmApi (DEV-03): the admin-only gate, the free-device offer, the
// Full-image narrowing and the empty state.

import type { ReactNode } from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type {
  BuildView,
  CreateVmApi,
  DeviceView,
  FamilyView,
  HostView,
  ShapeSeriesView,
  ShapeView,
  StorageClassView,
  SubnetView,
} from './create-vm-api';
import { CreateVmForm } from './create-vm-form';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

vi.setConfig({ testTimeout: 20_000 });

const SHAPE: ShapeView = {
  id: 's-medium',
  name: 'n1.medium',
  series_code: 'n1',
  size: 'medium',
  sort_order: 1,
  is_default: true,
  vcpu: 2,
  memory_mib: 4096,
};
const SERIES: ShapeSeriesView[] = [{ code: 'n1', description: 'General purpose', sort_order: 1, shapes: [SHAPE] }];
const FAMILIES: FamilyView[] = [
  {
    id: 'f-noble',
    source_id: 'src-1',
    distro: 'ubuntu',
    release: '24.04',
    display_name: 'Ubuntu 24.04 LTS',
    codename: 'noble',
    eol_standard: null,
    offered: true,
    is_default: true,
    login_user: 'ubuntu',
    logo: 'ubuntu',
  },
];
// One Full and one Basic build: a picked device must narrow the offer to Full.
const BUILDS: BuildView[] = [
  {
    id: 'b-full-old',
    release_id: 'f-noble',
    serial: '20261101',
    reason: 'new release',
    test_result: 'full',
    pulled_at: '2026-11-01T10:00:00Z',
    limitations: [],
  },
  {
    id: 'b-basic-new',
    release_id: 'f-noble',
    serial: '20261201',
    reason: 'security update',
    test_result: 'basic',
    pulled_at: '2026-12-01T10:00:00Z',
    limitations: ['Cloud-init was not confirmed to work.'],
  },
];
const SUBNETS: SubnetView[] = [
  {
    id: 'n-ready',
    name: 'web',
    cidr: '172.16.6.0/24',
    vpc_id: 'vpc-1',
    vpc_name: 'main',
    phase: 'ready',
    internet_access: true,
  },
];
const PROJECT = { id: '0190a000-0000-7000-8000-000000000001', name: 'demo' };

/** Two example hosts; the list is the admin signal (VM-10). */
const HOSTS: HostView[] = [
  { id: 'h-1', name: 'node-1', maintenance: false, cpu_threads: 16, memory_mib: 65536 },
  { id: 'h-2', name: 'node-2', maintenance: false, cpu_threads: 16, memory_mib: 65536 },
];

// Two free devices on different hosts and one already attached to a Virtual
// Machine: only the free ones are pickable (DEV-03).
const DEVICES: DeviceView[] = [
  {
    id: 'd-gpu',
    host_id: 'h-1',
    pve_mapping: 'pci_0000_06_00',
    kind: 'gpu',
    name: 'NVIDIA GPU',
    holder_project_id: PROJECT.id,
    holder_project_name: PROJECT.name,
    vm_id: null,
    vm_name: null,
  },
  {
    id: 'd-usb',
    host_id: 'h-2',
    pve_mapping: 'usb0',
    kind: 'usb',
    name: 'USB stick',
    holder_project_id: PROJECT.id,
    holder_project_name: PROJECT.name,
    vm_id: null,
    vm_name: null,
  },
  {
    id: 'd-busy',
    host_id: 'h-1',
    pve_mapping: 'pci_0000_09_00',
    kind: 'pci',
    name: 'NVMe bridge',
    holder_project_id: PROJECT.id,
    holder_project_name: PROJECT.name,
    vm_id: 'vm-9',
    vm_name: 'db-1',
  },
];

const STORAGE_CLASSES: StorageClassView[] = [
  { id: 'sc-bulk', name: 'bulk', is_default: false },
  { id: 'sc-fast', name: 'fast', is_default: true },
];

function fakeApi(over: Partial<CreateVmApi> = {}): CreateVmApi {
  return {
    shapes: vi.fn(async () => ({ data: SERIES, error: null })),
    families: vi.fn(async () => ({ data: FAMILIES, error: null })),
    builds: vi.fn(async () => ({ data: BUILDS, error: null })),
    subnets: vi.fn(async () => ({ data: SUBNETS, error: null })),
    hosts: vi.fn(async () => ({ data: [], error: null })),
    devices: vi.fn(async () => ({ data: [], error: null })),
    storageClasses: vi.fn(async () => ({ data: STORAGE_CLASSES, error: null })),
    savedKeys: vi.fn(async () => ({ data: [], error: null })),
    addons: vi.fn(async () => ({ data: [], error: null })),
    generateKey: vi.fn(async () => ({ data: null, error: { status: 500, message: 'unused' } })),
    create: vi.fn(async () => ({ data: null, error: { status: 500, message: 'unused' } })),
    ...over,
  };
}

function Providers({ children }: { children: ReactNode }) {
  return (
    <ProjectProvider projects={[PROJECT]} initialProjectId={PROJECT.id}>
      {children}
    </ProjectProvider>
  );
}

function summary() {
  return within(screen.getByRole('complementary', { name: 'Summary' }));
}

/** Renders the form and waits until the lookups landed. */
async function renderForm(api: CreateVmApi) {
  render(<CreateVmForm api={api} />, { wrapper: Providers });
  await screen.findByRole('button', { name: 'Create Virtual Machine' });
  await waitFor(() =>
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).not.toBe(''),
  );
}

describe('DeviceSection', () => {
  it('only appears for admins, the same signal as the pinned host (VM-10)', async () => {
    // Non-admin: hosts() answers an empty list, so there is no device pick.
    const nonAdmin = render(
      <CreateVmForm
        api={fakeApi({ devices: vi.fn(async () => ({ data: DEVICES, error: null })) })}
      />,
      { wrapper: Providers },
    );
    await screen.findByRole('button', { name: 'Create Virtual Machine' });
    expect(screen.queryByRole('heading', { name: 'Device' })).toBeNull();
    // Unmount before the second render: two forms would duplicate the
    // landmark ids and the a11y check below would see both.
    nonAdmin.unmount();

    // Admin: the hosts come back, the device pick appears.
    const { unmount } = render(
      <CreateVmForm
        api={fakeApi({
          hosts: vi.fn(async () => ({ data: HOSTS, error: null })),
          devices: vi.fn(async () => ({ data: DEVICES, error: null })),
        })}
      />,
      { wrapper: Providers },
    );
    await screen.findByRole('button', { name: 'Create Virtual Machine' });
    expect(await screen.findByRole('heading', { name: 'Device' })).toBeTruthy();
    await expectNoA11yViolations();
    unmount();
  });

  it('offers only the free devices and picking one shows it in the summary', async () => {
    const user = userEvent.setup();
    await renderForm(
      fakeApi({
        hosts: vi.fn(async () => ({ data: HOSTS, error: null })),
        devices: vi.fn(async () => ({ data: DEVICES, error: null })),
      }),
    );

    await user.click(screen.getByRole('button', { name: /Device/ }));
    expect(await screen.findByRole('option', { name: 'No device' })).toBeTruthy();
    expect(screen.getByRole('option', { name: 'NVIDIA GPU · GPU' })).toBeTruthy();
    expect(screen.getByRole('option', { name: 'USB stick · USB' })).toBeTruthy();
    // The attached device is not offered (DEV-03: only free devices).
    expect(screen.queryByRole('option', { name: /NVMe bridge/ })).toBeNull();

    await user.click(screen.getByRole('option', { name: 'NVIDIA GPU · GPU' }));
    await waitFor(() => expect(summary().getByText('NVIDIA GPU')).toBeTruthy());
    await expectNoA11yViolations();
  });

  it('narrows the build offer to Full when a device is picked (DEV-03)', async () => {
    const user = userEvent.setup();
    await renderForm(
      fakeApi({
        hosts: vi.fn(async () => ({ data: HOSTS, error: null })),
        devices: vi.fn(async () => ({ data: DEVICES, error: null })),
      }),
    );

    // Without a device the Basic build is offered (IMG-17): the "Latest"
    // entry and the build itself.
    await user.click(screen.getByRole('button', { name: /Build/ }));
    expect((await screen.findAllByRole('option', { name: /Basic/ })).length).toBe(2);
    await user.keyboard('{Escape}');

    // With a device only Full builds are offered.
    await user.click(screen.getByRole('button', { name: /Device/ }));
    await user.click(await screen.findByRole('option', { name: 'NVIDIA GPU · GPU' }));
    await user.click(screen.getByRole('button', { name: /Build/ }));
    expect((await screen.findAllByRole('option', { name: /Full/ })).length).toBe(2);
    expect(screen.queryByRole('option', { name: /Basic/ })).toBeNull();
  });

  it('shows the empty state when no device is free', async () => {
    await renderForm(
      fakeApi({
        hosts: vi.fn(async () => ({ data: HOSTS, error: null })),
        devices: vi.fn(async () => ({ data: [DEVICES[2]!], error: null })),
      }),
    );
    expect(
      await screen.findByText('No free devices are granted to this project yet.'),
    ).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Device/ })).toBeNull();
  });
});