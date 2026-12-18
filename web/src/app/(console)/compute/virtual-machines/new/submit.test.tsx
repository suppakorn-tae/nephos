// @vitest-environment jsdom
// Tests for the Create Virtual Machine submit flow with a fake CreateVmApi (#211):
// three clicks with defaults, the one-time key dialog, error handling and navigation.

import type { ReactNode } from 'react';
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type {
  ApiResult,
  BuildView,
  CreateVmApi,
  DeviceView,
  FamilyView,
  HostView,
  ShapeSeriesView,
  ShapeView,
  SshKeyView,
  StorageClassView,
  SubnetView,
  WriteResourceRequest,
} from './create-vm-api';
import { CreateVmForm } from './create-vm-form';

const { push } = vi.hoisted(() => ({ push: vi.fn() }));
vi.mock('next/navigation', () => ({
  useRouter: () => ({ push, refresh: vi.fn() }),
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

const KEY = {
  fingerprint: 'SHA256:testfingerprint',
  private_key: '-----BEGIN OPENSSH PRIVATE KEY-----\nSECRET-KEY-MATERIAL\n-----END OPENSSH PRIVATE KEY-----',
  public_key: 'ssh-ed25519 AAAAnephos test@nephos',
};
const SAVED_KEYS: SshKeyView[] = [
  {
    id: 'k1',
    name: 'work laptop',
    fingerprint: 'SHA256:aaa',
    public_key: 'ssh-ed25519 AAAA work',
    created_at: '2026-11-01T00:00:00Z',
  },
];

/** The admin signal (VM-10) and one free device on host `h-1` (DEV-03). */
const HOSTS: HostView[] = [
  { id: 'h-1', name: 'node-1', maintenance: false, cpu_threads: 16, memory_mib: 65536 },
];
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
];

type Created = { resourceId: string; operationId: null };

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
    generateKey: vi.fn(async () => ({ data: KEY, error: null })),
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

/** Renders the form and waits until the lookups landed and the button is live. */
async function renderForm(api: CreateVmApi) {
  render(<CreateVmForm api={api} />, { wrapper: Providers });
  const button = await screen.findByRole('button', { name: 'Create Virtual Machine' });
  await waitFor(() =>
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).not.toBe(''),
  );
  return button;
}

function nameInput(): HTMLInputElement {
  return screen.getByLabelText('Name') as HTMLInputElement;
}

beforeEach(() => {
  push.mockClear();
  act(() => toast.clear());
});

afterEach(() => {
  act(() => toast.clear());
});

describe('Create Virtual Machine submit', () => {
  it('three clicks with defaults: create, see the key dialog, close, navigate to the new Virtual Machine', async () => {
    const user = userEvent.setup();
    let finishCreate: (value: ApiResult<Created>) => void = () => {};
    const create = vi.fn(
      (_projectId: string, _body: WriteResourceRequest) =>
        new Promise<ApiResult<Created>>((resolve) => {
          finishCreate = resolve;
        }),
    );
    const api = fakeApi({ create });
    const button = (await renderForm(api)) as HTMLButtonElement;
    // The suggestion keeps the three-click path working (UX-01).
    expect(nameInput().value).toMatch(/^noble-[a-z]{4}$/);

    await user.click(button);
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
    // The button shows a spinner and is disabled while submitting.
    expect(button.disabled).toBe(true);
    expect(button.getAttribute('data-pending')).toBe('true');
    finishCreate({ data: { resourceId: 'vm-9', operationId: null }, error: null });

    const dialog = await screen.findByRole('dialog', { name: 'Your private key' });
    const keyBox = within(dialog).getByRole('textbox', { name: 'Private key' }) as HTMLTextAreaElement;
    expect(keyBox.readOnly).toBe(true);
    expect(keyBox.value).toContain('SECRET-KEY-MATERIAL');
    await expectNoA11yViolations();

    await user.click(within(dialog).getByRole('button', { name: 'I saved the key' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(push).toHaveBeenCalledWith('/compute/virtual-machines/vm-9');

    expect(api.generateKey).toHaveBeenCalledTimes(1);
    const body = create.mock.calls[0]![1] as { name: string; spec: Record<string, unknown> };
    expect(body.name).toMatch(/^noble-[a-z]{4}$/);
    expect(body.spec.ssh_public_keys).toEqual([KEY.public_key]);
  });

  it('private key dialog cannot be dismissed by Escape or outside click', async () => {
    const user = userEvent.setup();
    await renderForm(fakeApi());
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    const dialog = await screen.findByRole('dialog', { name: 'Your private key' });

    await user.keyboard('{Escape}');
    expect(screen.getByRole('dialog', { name: 'Your private key' })).toBeTruthy();
    // The overlay behind the dialog refuses the press too.
    await user.click(dialog.parentElement as HTMLElement);
    expect(screen.getByRole('dialog', { name: 'Your private key' })).toBeTruthy();

    await user.click(within(dialog).getByRole('button', { name: 'I saved the key' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(push).toHaveBeenCalledWith('/compute/virtual-machines/vm-9');
  });

  it('download offers <name>.pem', async () => {
    const user = userEvent.setup();
    const createObjectURL = vi.fn((_blob: Blob) => 'blob:nephos-test');
    const revokeObjectURL = vi.fn((_url: string) => {});
    URL.createObjectURL = createObjectURL;
    URL.revokeObjectURL = revokeObjectURL;
    let downloadName = '';
    const clickSpy = vi
      .spyOn(HTMLAnchorElement.prototype, 'click')
      .mockImplementation(function (this: HTMLAnchorElement) {
        downloadName = this.download;
      });
    try {
      await renderForm(fakeApi());
      const name = nameInput().value;
      await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
      const dialog = await screen.findByRole('dialog', { name: 'Your private key' });
      await user.click(within(dialog).getByRole('button', { name: 'Download' }));

      expect(downloadName).toBe(`${name}.pem`);
      expect(createObjectURL).toHaveBeenCalledTimes(1);
      const blob = createObjectURL.mock.calls[0]![0];
      expect(blob.type).toBe('text/plain');
      expect(await blob.text()).toContain('SECRET-KEY-MATERIAL');
      expect(revokeObjectURL).toHaveBeenCalledWith('blob:nephos-test');
    } finally {
      clickSpy.mockRestore();
    }
  });

  it('409 marks the name field', async () => {
    const user = userEvent.setup();
    const api = fakeApi({
      create: vi.fn(async () => ({
        data: null,
        error: { status: 409, message: 'a resource with this name already exists' },
      })),
    });
    await renderForm(api);
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));

    expect(await screen.findByText('That name is taken in this project.')).toBeTruthy();
    expect(nameInput().getAttribute('aria-invalid')).toBe('true');
    // The toast carries the API message.
    expect(await screen.findByText('a resource with this name already exists')).toBeTruthy();
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(push).not.toHaveBeenCalled();
  });

  it('failed create never shows a generated key', async () => {
    const user = userEvent.setup();
    const api = fakeApi({
      create: vi.fn(async () => ({
        data: null,
        error: { status: 500, message: 'the hypervisor refused' },
      })),
    });
    await renderForm(api);
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));

    expect(await screen.findByText('the hypervisor refused')).toBeTruthy();
    expect(api.generateKey).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(screen.queryByText(/SECRET-KEY-MATERIAL/)).toBeNull();
    expect(push).not.toHaveBeenCalled();
  });

  it('saved keys mode sends ssh_key_ids and does not generate', async () => {
    const user = userEvent.setup();
    const create = vi.fn(
      async (
        _projectId: string,
        _body: WriteResourceRequest,
      ): Promise<ApiResult<Created>> => ({
        data: { resourceId: 'vm-9', operationId: null },
        error: null,
      }),
    );
    const api = fakeApi({
      create,
      savedKeys: vi.fn(async () => ({ data: SAVED_KEYS, error: null })),
    });
    await renderForm(api);
    await user.click(screen.getByRole('tab', { name: 'Saved keys' }));
    const row = screen.getByText('work laptop').closest('label');
    expect(row).toBeTruthy();
    await user.click(row as HTMLElement);
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));

    await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
    const body = create.mock.calls[0]![1] as { spec: Record<string, unknown> };
    expect(body.spec.ssh_key_ids).toEqual(['k1']);
    expect(body.spec.ssh_public_keys).toBeUndefined();
    expect(api.generateKey).not.toHaveBeenCalled();
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(push).toHaveBeenCalledWith('/compute/virtual-machines/vm-9');
  });

  it('picking a device places the Virtual Machine on the device host (DEV-03)', async () => {
    const user = userEvent.setup();
    const create = vi.fn(
      async (
        _projectId: string,
        _body: WriteResourceRequest,
      ): Promise<ApiResult<Created>> => ({
        data: { resourceId: 'vm-9', operationId: null },
        error: null,
      }),
    );
    const api = fakeApi({
      create,
      hosts: vi.fn(async () => ({ data: HOSTS, error: null })),
      devices: vi.fn(async () => ({ data: DEVICES, error: null })),
    });
    await renderForm(api);
    await user.click(screen.getByRole('button', { name: /Device/ }));
    await user.click(await screen.findByRole('option', { name: 'NVIDIA GPU · GPU' }));
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));

    await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
    const body = create.mock.calls[0]![1] as { spec: Record<string, unknown> };
    // The create body carries the device's host as the pin (DEV-03).
    expect(body.spec.pinned_host_id).toBe('h-1');
  });

  it('password shorter than 8 is refused before submit', async () => {
    const user = userEvent.setup();
    const api = fakeApi();
    await renderForm(api);
    await user.type(screen.getByLabelText('Password'), 'short1');
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));

    expect(await screen.findByText('The password must be 8–128 characters long.')).toBeTruthy();
    expect(api.create).not.toHaveBeenCalled();
    expect(api.generateKey).not.toHaveBeenCalled();
    expect(push).not.toHaveBeenCalled();
  });
});