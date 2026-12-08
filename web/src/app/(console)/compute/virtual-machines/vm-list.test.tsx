// @vitest-environment jsdom
import { act, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { fakeApi, Providers, view } from './test-support';
import { VmList } from './vm-list';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

vi.setConfig({ testTimeout: 20_000 });

beforeEach(() => FakeEventSource.reset());

describe('VmList', () => {
  it('lists machines with status and links to the detail page', async () => {
    render(<VmList api={fakeApi()} />, { wrapper: Providers });
    const link = await screen.findByRole('link', { name: 'dev-1' });
    expect(link.getAttribute('href')).toBe('/compute/virtual-machines/vm-1');
    expect(screen.getByText('Ready')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows an empty state with a way to create one', async () => {
    const api = fakeApi({ list: vi.fn(async () => ({ data: [], error: null })) });
    render(<VmList api={api} />, { wrapper: Providers });
    expect(await screen.findByText('This project has no Virtual Machines yet')).toBeTruthy();
  });

  it('updates a row over SSE without a reload', async () => {
    const list = vi
      .fn()
      .mockResolvedValueOnce({ data: [view({ phase: 'provisioning' })], error: null })
      .mockResolvedValue({ data: [view({ phase: 'ready' })], error: null });
    render(<VmList api={fakeApi({ list })} />, { wrapper: Providers });
    expect(await screen.findByText('Provisioning')).toBeTruthy();
    act(() => {
      FakeEventSource.last.open();
      FakeEventSource.last.emit('resource', JSON.stringify({ kind: 'vm' }), '7');
    });
    await waitFor(() => expect(screen.getByText('Ready')).toBeTruthy());
    expect(screen.queryByText('Provisioning')).toBeNull();
  });

  it('says what failed and offers a retry', async () => {
    const api = fakeApi({ list: vi.fn(async () => ({ data: null, error: { status: 500, message: 'Down' } })) });
    render(<VmList api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Down')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeTruthy();
  });
});
