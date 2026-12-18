// @vitest-environment jsdom
// Tests for the Create Virtual Machine form shell with a fake CreateVmApi:
// defaults, shape picking, the memory slider and the load error.

import type { ReactNode } from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type {
  BuildView,
  CreateVmApi,
  FamilyView,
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

// One `n1` series with the three shapes the page offers; `medium` is the default (VM-02).
const SMALL: ShapeView = {
  id: 's-small',
  name: 'n1.small',
  series_code: 'n1',
  size: 'small',
  sort_order: 1,
  is_default: false,
  vcpu: 1,
  memory_mib: 1024,
};
const MEDIUM: ShapeView = {
  id: 's-medium',
  name: 'n1.medium',
  series_code: 'n1',
  size: 'medium',
  sort_order: 2,
  is_default: true,
  vcpu: 2,
  memory_mib: 4096,
};
const FLEX: ShapeView = {
  id: 's-flex',
  name: 'n1.flex',
  series_code: 'n1',
  size: 'flex',
  sort_order: 3,
  is_default: false,
  vcpu: null,
  memory_mib: null,
};
const SERIES: ShapeSeriesView[] = [
  { code: 'n1', description: 'General purpose', sort_order: 1, shapes: [SMALL, MEDIUM, FLEX] },
];

const FAMILIES: FamilyView[] = [
  {
    id: 'f-2604',
    source_id: 'src-1',
    distro: 'ubuntu',
    release: '26.04',
    display_name: 'Ubuntu 26.04 LTS',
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

const STORAGE_CLASSES: StorageClassView[] = [
  { id: 'sc-bulk', name: 'bulk', is_default: false },
  { id: 'sc-fast', name: 'fast', is_default: true },
];

/** The same fake-API shape as ../test-support.tsx, for the Create VM lookups. */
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

function radio(name: RegExp): HTMLElement {
  return screen.getByRole('radio', { name });
}

function isChecked(el: HTMLElement): boolean {
  return el instanceof HTMLInputElement ? el.checked : el.getAttribute('aria-checked') === 'true';
}

describe('CreateVmForm', () => {
  it('renders the default shape selected and its sizes in the summary', async () => {
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    const medium = await screen.findByRole('radio', { name: /n1\.medium/ });
    expect(isChecked(medium)).toBe(true);
    expect(isChecked(radio(/n1\.small/))).toBe(false);
    await waitFor(() => expect(summary().getByText('n1.medium')).toBeTruthy());
    expect(summary().getByText('4 GiB')).toBeTruthy();
    expect(summary().getByText('20 GiB')).toBeTruthy();
    expect(summary().getByText('2')).toBeTruthy();
    // The Image and Subnet lines (#210): the default release and first subnet.
    expect(summary().getByText('Ubuntu 26.04 LTS')).toBeTruthy();
    expect(summary().getByText('web')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('has no axe violations with Advanced open and on every login tab', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('radio', { name: /n1\.medium/ });
    await user.click(screen.getByRole('button', { name: 'Advanced' }));
    await expectNoA11yViolations();
    await user.click(screen.getByRole('tab', { name: 'Saved keys' }));
    await expectNoA11yViolations();
    await user.click(screen.getByRole('tab', { name: 'Paste a public key' }));
    await expectNoA11yViolations();
  });

  it('choosing another shape updates the summary', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    const small = await screen.findByRole('radio', { name: /n1\.small/ });
    await user.click(small.closest('label') ?? small);
    await waitFor(() => expect(summary().getByText('n1.small')).toBeTruthy());
    expect(summary().getByText('1 GiB')).toBeTruthy();
    expect(isChecked(radio(/n1\.small/))).toBe(true);
  });

  it('moving the memory slider shows Custom and the new size in GiB', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    const memory = await screen.findByRole('slider', { name: 'Memory' });
    await user.click(memory);
    await user.keyboard('{ArrowRight}');
    await waitFor(() => expect(summary().getByText('Custom')).toBeTruthy());
    // 4096 MiB + one 256 MiB step = 4352 MiB = 4.25 GiB.
    expect(summary().getByText('4.25 GiB')).toBeTruthy();
    expect(isChecked(radio(/Custom/))).toBe(true);
  });

  it('shows an error with Retry when shapes fail to load', async () => {
    const user = userEvent.setup();
    const shapes = vi.fn(async () => ({
      data: null,
      error: { status: 500, message: 'The shapes could not be loaded.' },
    }));
    render(<CreateVmForm api={fakeApi({ shapes })} />, { wrapper: Providers });
    expect(await screen.findByText('The shapes could not be loaded.')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(shapes).toHaveBeenCalledTimes(2));
    expect(await screen.findByText('The shapes could not be loaded.')).toBeTruthy();
  });

  it('shape cards are reachable by keyboard', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    const medium = await screen.findByRole('radio', { name: /n1\.medium/ });
    medium.focus();
    expect(document.activeElement).toBe(medium);
    await user.keyboard('{ArrowUp}');
    await waitFor(() => expect(summary().getByText('n1.small')).toBeTruthy());
    expect(isChecked(radio(/n1\.small/))).toBe(true);
  });
});