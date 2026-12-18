// @vitest-environment jsdom
// Tests for the boot disk storage class on the Create Virtual Machine form (#1016):
// the default is preselected, the choice rides in the request and a failed list shows an error.

import type { ReactNode } from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import type { CreateVmApi, StorageClassView } from './create-vm-api';
import { CreateVmForm } from './create-vm-form';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

vi.setConfig({ testTimeout: 20_000 });

const PROJECT = { id: '0190a000-0000-7000-8000-000000000001', name: 'demo' };
const CLASSES: StorageClassView[] = [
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
    families: vi.fn(async () => ({ data: [], error: null })),
    builds: vi.fn(async () => ({ data: [], error: null })),
    subnets: vi.fn(async () => ({ data: [], error: null })),
    hosts: vi.fn(async () => ({ data: [], error: null })),
    devices: vi.fn(async () => ({ data: [], error: null })),
    storageClasses: vi.fn(async () => ({ data: CLASSES, error: null })),
    savedKeys: vi.fn(async () => ({ data: [], error: null })),
    addons: vi.fn(async () => ({ data: [], error: null })),
    generateKey: vi.fn(async () => ({
      data: { fingerprint: 'f', private_key: 'k', public_key: 'ssh-ed25519 AAAA t@n' },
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
    </ProjectProvider>
  );
}

describe('Boot disk storage', () => {
  it('preselects the default class and sends its id when creating', async () => {
    const user = userEvent.setup();
    const create = vi.fn(async () => ({
      data: { resourceId: 'vm-9', operationId: null },
      error: null,
    }));
    render(<CreateVmForm api={fakeApi({ create })} />, { wrapper: Providers });
    const select = await screen.findByRole('button', { name: /Boot disk storage/ });
    expect(select.textContent).toContain('fast');
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
    const calls = create.mock.calls as unknown as [string, { spec: Record<string, unknown> }][];
    expect(calls[0]?.[1].spec.boot_storage_class_id).toBe('sc-fast');
  });

  it('sends the class the person picked', async () => {
    const user = userEvent.setup();
    const create = vi.fn(async () => ({
      data: { resourceId: 'vm-9', operationId: null },
      error: null,
    }));
    render(<CreateVmForm api={fakeApi({ create })} />, { wrapper: Providers });
    await user.click(await screen.findByRole('button', { name: /Boot disk storage/ }));
    await user.click(await screen.findByRole('option', { name: /bulk/ }));
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
    const calls = create.mock.calls as unknown as [string, { spec: Record<string, unknown> }][];
    expect(calls[0]?.[1].spec.boot_storage_class_id).toBe('sc-bulk');
  });

  it('preselects the only class when none is the default', async () => {
    const only = [{ id: 'sc-only', name: 'only', is_default: false }];
    render(
      <CreateVmForm api={fakeApi({ storageClasses: vi.fn(async () => ({ data: only, error: null })) })} />,
      { wrapper: Providers },
    );
    const select = await screen.findByRole('button', { name: /Boot disk storage/ });
    expect(select.textContent).toContain('only');
  });

  it('shows the error with Try again when the storage classes fail to load', async () => {
    const user = userEvent.setup();
    const storageClasses = vi.fn(async () => ({
      data: null,
      error: { status: 500, message: 'The storage classes could not be loaded.' },
    }));
    render(<CreateVmForm api={fakeApi({ storageClasses })} />, { wrapper: Providers });
    expect(await screen.findByText('The storage classes could not be loaded.')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(storageClasses).toHaveBeenCalledTimes(2));
  });

  it('says so when there are no storage classes and does not create', async () => {
    const user = userEvent.setup();
    const create = vi.fn();
    render(
      <CreateVmForm
        api={fakeApi({ create, storageClasses: vi.fn(async () => ({ data: [], error: null })) })}
      />,
      { wrapper: Providers },
    );
    expect(await screen.findByText(/No storage classes are available/)).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Create Virtual Machine' }));
    expect(create).not.toHaveBeenCalled();
  });
});
