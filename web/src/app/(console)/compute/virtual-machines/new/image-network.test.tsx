// @vitest-environment jsdom
// Tests for the Image and Network sections of the Create Virtual Machine form
// with a fake CreateVmApi: release/build defaults, the Basic-image warning,
// hidden failed builds, the subnet badge and the empty subnet state (#210).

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

function family(
  id: string,
  distro: string,
  release: string,
  displayName: string,
  over: Partial<FamilyView> = {},
): FamilyView {
  return {
    id,
    source_id: `src-${distro}`,
    distro,
    release,
    display_name: displayName,
    eol_standard: null,
    offered: true,
    is_default: false,
    login_user: 'root',
    logo: distro,
    ...over,
  };
}

// The default release is Ubuntu 26.04; 22.04 is not offered; Debian 13 is.
const FAMILIES: FamilyView[] = [
  family('f-2604', 'ubuntu', '26.04', 'Ubuntu 26.04 LTS', { is_default: true }),
  family('f-2404', 'ubuntu', '24.04', 'Ubuntu 24.04 LTS'),
  family('f-d13', 'debian', '13', 'Debian 13'),
  family('f-2204', 'ubuntu', '22.04', 'Ubuntu 22.04 LTS', { offered: false }),
];

function build(
  id: string,
  releaseId: string,
  pulledAt: string,
  testResult: string,
  limitations: string[] = [],
): BuildView {
  return {
    id,
    release_id: releaseId,
    serial: `${id}-1`,
    pulled_at: pulledAt,
    reason: 'test-boot',
    test_result: testResult,
    limitations,
  };
}

// Ubuntu 26.04: two full builds (newest first) and one failed build; the
// failed one must never be offered (IMG-17). Ubuntu 24.04: one basic build.
const BUILDS: BuildView[] = [
  build('b-old', 'f-2604', '2026-10-01T08:00:00Z', 'full'),
  build('b-new', 'f-2604', '2026-11-20T08:00:00Z', 'full'),
  build('b-failed', 'f-2604', '2026-11-25T08:00:00Z', 'failed'),
  build('b-basic', 'f-2404', '2026-11-10T08:00:00Z', 'basic', [
    'SSH keys are not applied',
    'Password login is not applied',
  ]),
];

const SUBNETS: SubnetView[] = [
  {
    id: 'n-web',
    name: 'web',
    cidr: '172.16.6.0/24',
    vpc_id: 'vpc-1',
    vpc_name: 'main',
    phase: 'ready',
    internet_access: true,
  },
  {
    id: 'n-iso',
    name: 'isolated',
    cidr: '172.16.7.0/24',
    vpc_id: 'vpc-1',
    vpc_name: 'main',
    phase: 'ready',
    internet_access: false,
  },
];

const PROJECT = { id: '0190a000-0000-7000-8000-000000000001', name: 'demo' };

const STORAGE_CLASSES: StorageClassView[] = [
  { id: 'sc-bulk', name: 'bulk', is_default: false },
  { id: 'sc-fast', name: 'fast', is_default: true },
];

/** The same fake-API shape as create-vm-form.test.tsx, for the Create VM lookups. */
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

function isChecked(el: HTMLElement): boolean {
  return el instanceof HTMLInputElement ? el.checked : el.getAttribute('aria-checked') === 'true';
}

/** Opens a Select and returns its listbox's options. */
async function openSelect(user: ReturnType<typeof userEvent.setup>, label: RegExp) {
  await user.click(screen.getByRole('button', { name: label }));
  const listbox = await screen.findByRole('listbox');
  return within(listbox).getAllByRole('option');
}

describe('ImageSection', () => {
  it('marks past end of life releases while keeping them selectable and updates the summary', async () => {
    const user = userEvent.setup();
    const families = [
      family('past', 'ubuntu', 'old', 'Past release', { eol_standard: '2025-05-31T00:00:00Z' }),
      family('future', 'ubuntu', 'new', 'Future release', { eol_standard: '2999-01-01T00:00:00Z', is_default: true }),
      family('unknown', 'ubuntu', 'unknown', 'Unknown release'),
    ];
    render(<CreateVmForm api={fakeApi({ families: vi.fn(async () => ({ data: families, error: null })) })} />, { wrapper: Providers });
    const past = await screen.findByRole('radio', { name: /Past release/ });
    const future = screen.getByRole('radio', { name: /Future release/ });
    const unknown = screen.getByRole('radio', { name: /Unknown release/ });
    expect(past.closest('label')?.textContent).toContain('End of life');
    expect(future.closest('label')?.textContent).not.toContain('End of life');
    expect(unknown.closest('label')?.textContent).not.toContain('End of life');
    expect(summary().queryByText(/This release is past its end of life/)).toBeNull();
    await user.click(past.closest('label') ?? past);
    expect(isChecked(past)).toBe(true);
    expect(summary().getByText('This release is past its end of life (31 May 2025). It still works but gets no security updates.')).toBeTruthy();
    await user.click(unknown.closest('label') ?? unknown);
    expect(summary().queryByText(/This release is past its end of life/)).toBeNull();
  });

  it('default release and latest build are selected', async () => {
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });

    const default2604 = await screen.findByRole('radio', { name: /Ubuntu 26\.04 LTS/ });
    expect(isChecked(default2604)).toBe(true);
    expect(isChecked(screen.getByRole('radio', { name: /Ubuntu 24\.04 LTS/ }))).toBe(false);
    expect(isChecked(screen.getByRole('radio', { name: /Debian 13/ }))).toBe(false);
    // A release that is not offered never appears (IMG-17).
    expect(screen.queryByRole('radio', { name: /22\.04/ })).toBeNull();

    // The build picker starts on "Latest (<date>, Full|Basic)".
    const buildButton = screen.getByRole('button', { name: /Build/ });
    expect(buildButton.textContent).toMatch(/Latest \(.*Full\)/);

    // The summary shows the picked release and the default subnet.
    expect(summary().getByText('Ubuntu 26.04 LTS')).toBeTruthy();
    expect(summary().getByText('web')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('a basic build shows the warning with its limitations', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });

    const card = await screen.findByRole('radio', { name: /Ubuntu 24\.04 LTS/ });
    await user.click(card.closest('label') ?? card);

    // Picking the release resets the build to latest, which is the basic one.
    await waitFor(() =>
      expect(screen.getByRole('button', { name: /Build/ }).textContent).toMatch(
        /Latest \(.*Basic\)/,
      ),
    );
    // The slider outputs carry an implicit role=status, so find the callout by
    // its title and check it sits in a role=status container (IMG-09).
    const title = await screen.findByText('Basic image');
    expect(title.closest('[role="status"]')).not.toBeNull();
    const warning = title.closest('[role="status"]') as HTMLElement;
    expect(within(warning).getByText('SSH keys are not applied')).toBeTruthy();
    expect(within(warning).getByText('Password login is not applied')).toBeTruthy();
  });

  it('a full build shows no warning', async () => {
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('radio', { name: /Ubuntu 26\.04 LTS/ });
    // The default release resolves to a full build: no Basic-image callout.
    expect(screen.queryByText('Basic image')).toBeNull();
    expect(screen.queryByText(/cloud-init and the guest agent/)).toBeNull();
  });

  it('failed builds are not offered', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('radio', { name: /Ubuntu 26\.04 LTS/ });

    const options = await openSelect(user, /Build/);
    // Latest + the two full builds; the failed build (pulled 25 Nov) is hidden.
    expect(options).toHaveLength(3);
    for (const option of options) {
      expect(option.textContent).not.toMatch(/25 Nov/);
      expect(option.textContent).not.toMatch(/failed/i);
    }
  });
});

describe('NetworkSection', () => {
  it('subnet without internet shows the badge', async () => {
    const user = userEvent.setup();
    render(<CreateVmForm api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('radio', { name: /Ubuntu 26\.04 LTS/ });

    const options = await openSelect(user, /Subnet/);
    expect(options).toHaveLength(2);
    const isolated = options.find((option) => option.textContent?.includes('isolated'));
    expect(isolated?.textContent).toContain('172.16.7.0/24');
    expect(within(isolated!).getByText('No internet')).toBeTruthy();
    const web = options.find((option) => option.textContent?.includes('web ·'));
    expect(web?.textContent).toContain('172.16.6.0/24 · main');
    expect(web?.textContent).not.toContain('No internet');
  });

  it('no subnets shows the empty state link', async () => {
    render(
      <CreateVmForm
        api={fakeApi({ subnets: vi.fn(async () => ({ data: [], error: null })) })}
      />,
      { wrapper: Providers },
    );
    await screen.findByRole('radio', { name: /Ubuntu 26\.04 LTS/ });
    const link = await screen.findByRole('link', { name: 'Create a subnet' });
    expect(link.getAttribute('href')).toBe('/networking/subnets');
  });
});