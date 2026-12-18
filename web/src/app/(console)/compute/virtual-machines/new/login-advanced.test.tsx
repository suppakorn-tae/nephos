// @vitest-environment jsdom
// Tests for the Login and Advanced sections of the Create Virtual Machine form
// with a fake CreateVmApi (#211): the three login ways, the password rule, the
// collapsed disclosure and the admin-only pinned host Select (VM-10).

import type { ReactNode } from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type {
  BuildView,
  CreateVmApi,
  FamilyView,
  HostView,
  ShapeSeriesView,
  ShapeView,
  SshKeyView,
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
const SERIES: ShapeSeriesView[] = [
  { code: 'n1', description: 'General purpose', sort_order: 1, shapes: [SHAPE] },
];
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
const BUILDS: BuildView[] = [];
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

/** Two example hosts: node-2 is in maintenance and takes no new Virtual Machines. */
const HOSTS: HostView[] = [
  { id: 'h-1', name: 'node-1', maintenance: false, cpu_threads: 16, memory_mib: 65536 },
  { id: 'h-2', name: 'node-2', maintenance: true, cpu_threads: 16, memory_mib: 65536 },
];

const SAVED_KEYS: SshKeyView[] = [
  {
    id: 'k1',
    name: 'work laptop',
    fingerprint: 'SHA256:aaa',
    public_key: 'ssh-ed25519 AAAA work',
    created_at: '2026-11-01T00:00:00Z',
  },
  {
    id: 'k2',
    name: 'ops station',
    fingerprint: 'SHA256:bbb',
    public_key: 'ssh-ed25519 BBBB ops',
    created_at: '2026-11-02T00:00:00Z',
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

/** Renders the form and waits until the lookups landed. */
async function renderForm(api: CreateVmApi) {
  render(<CreateVmForm api={api} />, { wrapper: Providers });
  await screen.findByRole('button', { name: 'Create Virtual Machine' });
  await waitFor(() =>
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).not.toBe(''),
  );
}

describe('LoginSection', () => {
  it('offers the three login ways with the generate copy and the password rule', async () => {
    await renderForm(fakeApi());
    const generate = screen.getByRole('tab', { name: 'Generate a key' });
    expect(generate.getAttribute('aria-selected')).toBe('true');
    expect(screen.getByRole('tab', { name: 'Saved keys' })).toBeTruthy();
    expect(screen.getByRole('tab', { name: 'Paste a public key' })).toBeTruthy();
    expect(
      screen.getByText("A new key pair is made when you create. You'll download the private key once."),
    ).toBeTruthy();
    // The optional password states its rule (KEY-04).
    expect(screen.getByLabelText('Password')).toBeTruthy();
    expect(
      screen.getByText('8–128 characters. Leave empty for no password login.'),
    ).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('saved keys mode lists the profile keys, with a profile link when empty', async () => {
    const user = userEvent.setup();
    // Empty state links to /profile.
    await renderForm(fakeApi());
    await user.click(screen.getByRole('tab', { name: 'Saved keys' }));
    const emptyLink = await screen.findByRole('link', { name: 'Add a key in your profile' });
    expect(emptyLink.getAttribute('href')).toBe('/profile');

    // With saved keys, the checkbox list shows name and fingerprint.
    const { unmount } = render(
      <CreateVmForm
        api={fakeApi({ savedKeys: vi.fn(async () => ({ data: SAVED_KEYS, error: null })) })}
      />,
      { wrapper: Providers },
    );
    await screen.findByRole('button', { name: 'Create Virtual Machine' });
    await waitFor(() =>
      expect((screen.getAllByLabelText('Name')[1] as HTMLInputElement).value).not.toBe(''),
    );
    await user.click(screen.getAllByRole('tab', { name: 'Saved keys' })[1]!);
    expect(await screen.findByText('work laptop')).toBeTruthy();
    expect(screen.getByText('SHA256:aaa')).toBeTruthy();
    expect(screen.getByText('ops station')).toBeTruthy();
    unmount();
  });

  it('paste mode takes one key per line, up to 20', async () => {
    const user = userEvent.setup();
    await renderForm(fakeApi());
    await user.click(screen.getByRole('tab', { name: 'Paste a public key' }));
    expect(await screen.findByRole('textbox', { name: 'Public keys' })).toBeTruthy();
    expect(screen.getByText('One key per line, up to 20 keys.')).toBeTruthy();
  });
});

describe('AdvancedSection', () => {
  it('is collapsed by default and offers the CPU types when opened', async () => {
    const user = userEvent.setup();
    await renderForm(fakeApi());
    expect(screen.queryByText('CPU type')).toBeNull();

    await user.click(screen.getByRole('button', { name: 'Advanced' }));
    expect(await screen.findByText('CPU type')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: /CPU type/ }));
    expect(
      await screen.findByRole('option', { name: 'x86-64-v3 (portable, default)' }),
    ).toBeTruthy();
    expect(
      screen.getByRole('option', {
        name: 'Host CPU (fastest, ties the Virtual Machine to matching hosts)',
      }),
    ).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('pinned host select only appears for admins', async () => {
    const user = userEvent.setup();
    // Non-admin: hosts() answers an empty list, so there is no pin at all.
    await renderForm(fakeApi());
    await user.click(screen.getByRole('button', { name: 'Advanced' }));
    expect(await screen.findByText('CPU type')).toBeTruthy();
    expect(screen.queryByText('Pinned host')).toBeNull();

    // Admin: the hosts come back, the pin Select appears, maintenance hosts are disabled.
    const { unmount } = render(
      <CreateVmForm
        api={fakeApi({ hosts: vi.fn(async () => ({ data: HOSTS, error: null })) })}
      />,
      { wrapper: Providers },
    );
    await screen.findByRole('button', { name: 'Create Virtual Machine' });
    await waitFor(() =>
      expect((screen.getAllByLabelText('Name')[1] as HTMLInputElement).value).not.toBe(''),
    );
    await user.click(screen.getAllByRole('button', { name: 'Advanced' })[1]!);
    expect(await screen.findByText('Pinned host')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: /Pinned host/ }));
    expect(await screen.findByRole('option', { name: 'No preference' })).toBeTruthy();
    expect(screen.getByRole('option', { name: 'node-1' })).toBeTruthy();
    const maintenance = screen.getByRole('option', { name: 'node-2' });
    expect(maintenance.getAttribute('aria-disabled')).toBe('true');
    unmount();
  });
});