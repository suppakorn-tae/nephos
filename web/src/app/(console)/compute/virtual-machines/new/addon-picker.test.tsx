// @vitest-environment jsdom
// Tests for the add-on picker on Create Virtual Machine with a fake CreateVmApi
// (#780): requires prompt, version tags, inline 422 and the create payload.

import type { ReactNode } from 'react';
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { Toaster } from '@/components/ui/toast';
import type {
  AddonView,
  ApiResult,
  CreateVmApi,
  StorageClassView,
  WriteResourceRequest,
} from './create-vm-api';
import { CreateVmForm } from './create-vm-form';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

vi.setConfig({ testTimeout: 20_000 });

const PROJECT = { id: '0190a000-0000-7000-8000-000000000001', name: 'demo' };

function addon(over: Partial<AddonView> & Pick<AddonView, 'id' | 'name' | 'title'>): AddonView {
  return {
    builtin: false,
    default_tag: 'latest',
    description: `${over.title} description`,
    devices: [],
    enabled: true,
    requires: [],
    versions: [],
    ...over,
  };
}

const PYTHON = addon({
  id: 'a-python',
  name: 'python',
  title: 'Python',
  manifest: { category: 'language', name: 'python', version: { kind: 'list', versions: [] } } as never,
  versions: [
    { tag: 'latest', version: '3.13.1' },
    { tag: 'stable', version: '3.12.8' },
    { tag: '3.13.1', version: '3.13.1' },
    { tag: '3.12.8', version: '3.12.8' },
  ],
});
const DJANGO = addon({
  id: 'a-django',
  name: 'django',
  title: 'Django',
  requires: [{ addon: 'python', version: '>= 3.11' }],
  versions: [{ tag: 'latest', version: '5.1.0' }],
});
const FLASK = addon({
  id: 'a-flask',
  name: 'flask',
  title: 'Flask',
  requires: [{ addon: 'python' }],
  versions: [{ tag: 'latest', version: '3.1.0' }],
});
const NODE = addon({
  id: 'a-node',
  name: 'nodejs',
  title: 'Node.js',
  default_tag: 'LTS',
  versions: [
    { tag: 'LTS', version: '22.11.0' },
    { tag: 'latest', version: '23.3.0' },
  ],
});

const CATALOG = [PYTHON, DJANGO, FLASK, NODE];

const STORAGE_CLASSES: StorageClassView[] = [
  { id: 'sc-bulk', name: 'bulk', is_default: false },
  { id: 'sc-fast', name: 'fast', is_default: true },
];

function fakeApi(over: Partial<CreateVmApi> = {}): CreateVmApi {
  return {
    shapes: vi.fn(async () => ({
      data: [
        {
          code: 'n1',
          description: 'General purpose',
          sort_order: 1,
          shapes: [
            {
              id: 's-medium',
              name: 'n1.medium',
              series_code: 'n1',
              size: 'medium',
              sort_order: 1,
              is_default: true,
              vcpu: 2,
              memory_mib: 4096,
            },
          ],
        },
      ],
      error: null,
    })),
    families: vi.fn(async () => ({
      data: [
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
      ],
      error: null,
    })),
    builds: vi.fn(async () => ({ data: [], error: null })),
    subnets: vi.fn(async () => ({
      data: [
        {
          id: 'n-ready',
          name: 'web',
          cidr: '172.16.6.0/24',
          vpc_id: 'vpc-1',
          vpc_name: 'main',
          phase: 'ready' as const,
          internet_access: true,
        },
      ],
      error: null,
    })),
    hosts: vi.fn(async () => ({ data: [], error: null })),
    devices: vi.fn(async () => ({ data: [], error: null })),
    storageClasses: vi.fn(async () => ({ data: STORAGE_CLASSES, error: null })),
    savedKeys: vi.fn(async () => ({ data: [], error: null })),
    addons: vi.fn(async () => ({ data: CATALOG, error: null })),
    generateKey: vi.fn(async () => ({
      data: { fingerprint: 'SHA256:x', private_key: 'PRIVATE', public_key: 'ssh-ed25519 AAAA t' },
      error: null,
    })),
    create: vi.fn(async () => ({ data: { resourceId: 'vm-9', operationId: null }, error: null })),
    ...over,
  };
}

function Providers({ children }: { children: ReactNode }) {
  return (
    <ProjectProvider projects={[PROJECT]} initialProjectId={PROJECT.id}>
      {children}
      <Toaster />
    </ProjectProvider>
  );
}

async function renderForm(api: CreateVmApi) {
  render(<CreateVmForm api={api} />, { wrapper: Providers });
  await screen.findByRole('heading', { name: 'Add-ons' });
}

function check(title: string): HTMLElement {
  return screen.getByRole('checkbox', { name: new RegExp(title) });
}

function sentAddons(create: { mock: { calls: unknown[][] } }, call = 0): unknown {
  const body = create.mock.calls[call]![1] as WriteResourceRequest;
  return (body.spec as Record<string, unknown>).addons;
}

describe('add-on picker', () => {
  it('selects nothing by default and sends no addons key', async () => {
    const user = userEvent.setup();
    const create = vi.fn(async (_id: string, _body: WriteResourceRequest) => ({
      data: { resourceId: 'vm-9', operationId: null },
      error: null,
    }));
    await renderForm(fakeApi({ create }));
    expect(screen.getAllByRole('checkbox').every((c) => !(c as HTMLInputElement).checked)).toBe(true);
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalled());
    const body = create.mock.calls[0]![1] as WriteResourceRequest;
    expect(body.spec).not.toHaveProperty('addons');
  });

  it('groups by category and filters by search', async () => {
    const user = userEvent.setup();
    await renderForm(fakeApi());
    expect(screen.getByRole('heading', { name: 'Language' })).toBeTruthy();
    expect(screen.getByRole('heading', { name: 'Other' })).toBeTruthy();
    await user.type(screen.getByLabelText('Search add-ons'), 'node');
    expect(screen.queryByRole('checkbox', { name: /Python/ })).toBeNull();
    expect(check('Node.js')).toBeTruthy();
  });

  it('shows what is missing, never preselects it, and add-all resolves two dependents', async () => {
    const user = userEvent.setup();
    const create = vi.fn(async (_id: string, _body: WriteResourceRequest) => ({
      data: { resourceId: 'vm-9', operationId: null },
      error: null,
    }));
    await renderForm(fakeApi({ create }));
    await user.click(check('Django'));
    await user.click(check('Flask'));
    // Python is named as missing but is not picked for the person.
    const djangoPrompt = screen.getByRole('group', { name: 'Django requirements' });
    expect(within(djangoPrompt).getByText(/requires python >= 3\.11/)).toBeTruthy();
    expect(screen.getByRole('group', { name: 'Flask requirements' })).toBeTruthy();
    expect((check('Python') as HTMLInputElement).checked).toBe(false);

    await user.click(within(djangoPrompt).getByRole('button', { name: 'Add all required' }));
    expect((check('Python') as HTMLInputElement).checked).toBe(true);
    expect(screen.queryByRole('group', { name: 'Django requirements' })).toBeNull();
    expect(screen.queryByRole('group', { name: 'Flask requirements' })).toBeNull();

    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalled());
    // The order is the person's: no re-ordering of dependencies.
    expect(sentAddons(create)).toEqual([{ id: 'a-django' }, { id: 'a-flask' }, { id: 'a-python' }]);
  });

  it('tag buttons pin the exact version, shown in the summary and sent', async () => {
    const user = userEvent.setup();
    const create = vi.fn(async (_id: string, _body: WriteResourceRequest) => ({
      data: { resourceId: 'vm-9', operationId: null },
      error: null,
    }));
    await renderForm(fakeApi({ create }));
    await user.click(check('Python'));
    const summary = within(screen.getByRole('complementary', { name: 'Summary' }));
    expect(summary.getByText('Python 3.13.1')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'stable 3.12.8' }));
    expect(summary.getByText('Python 3.12.8')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalled());
    expect(sentAddons(create)).toEqual([{ id: 'a-python', version: '3.12.8' }]);
  });

  it('renders a 422 inline, keeps the form, and a retry resends it', async () => {
    const user = userEvent.setup();
    let calls = 0;
    const create = vi.fn(
      async (): Promise<ApiResult<{ resourceId: string; operationId: string | null }>> => {
        calls += 1;
        return calls === 1
          ? { data: null, error: { status: 422, message: 'add-on django requires python' } }
          : { data: { resourceId: 'vm-9', operationId: null }, error: null };
      },
    );
    await renderForm(fakeApi({ create }));
    await user.click(check('Django'));
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toBe('add-on django requires python');
    // Not a toast, and the selection survives.
    expect(screen.queryByText('The Virtual Machine could not be created')).toBeNull();
    expect((check('Django') as HTMLInputElement).checked).toBe(true);

    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
    expect(sentAddons(create, 1)).toEqual([{ id: 'a-django' }]);
    await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
  });

  it('hides the step when the catalog is empty or fails to load', async () => {
    render(<CreateVmForm api={fakeApi({ addons: vi.fn(async () => ({ data: null, error: { status: 500, message: 'x' } })) })} />, {
      wrapper: Providers,
    });
    await screen.findByRole('button', { name: 'Create Virtual Machine' });
    expect(screen.queryByRole('heading', { name: 'Add-ons' })).toBeNull();
  });
});
