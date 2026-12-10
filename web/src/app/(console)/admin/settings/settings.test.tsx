// @vitest-environment jsdom
// Verifies setting defaults, edits, resets, and optional quota fields.
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Settings, type Setting } from './settings';

const rows: Setting[] = [
  { key: 'network.gateway_memory_mib', value: null, default: 256, description: 'Gateway memory' },
  { key: 'quota.default', value: null, default: {}, description: 'Default quota' },
];
afterEach(() => { vi.unstubAllGlobals(); });

function mockPut(status = 204) {
  const fetch = vi.fn(async (_request: Request) => status === 204 ? new Response(null, { status }) : Response.json({ error: 'Invalid value' }, { status }));
  vi.stubGlobal('fetch', fetch);
  return fetch;
}
async function body(fetch: ReturnType<typeof mockPut>) {
  return (fetch.mock.calls[0]![0] as Request).clone().json();
}

it('shows defaults and saves a number', async () => {
  const fetch = mockPut();
  const user = userEvent.setup();
  render(<Settings initialSettings={rows} />);
  expect(screen.getByText('Default (256)')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Edit network.gateway_memory_mib' }));
  const input = screen.getByRole('textbox', { name: 'Value' });
  await user.clear(input);
  await user.type(input, '512');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  await waitFor(() => expect(fetch).toHaveBeenCalled());
  expect(await body(fetch)).toEqual({ value: 512 });
  await waitFor(() => expect(screen.getByText('512', { selector: 'p' })).toBeTruthy());
});

it('resets to default with null', async () => {
  const fetch = mockPut();
  const user = userEvent.setup();
  render(<Settings initialSettings={rows} />);
  await user.click(screen.getByRole('button', { name: 'Edit network.gateway_memory_mib' }));
  await user.click(screen.getByRole('button', { name: 'Reset to default' }));
  await waitFor(() => expect(fetch).toHaveBeenCalled());
  expect(await body(fetch)).toEqual({ value: null });
});

it('omits empty quota fields', async () => {
  const fetch = mockPut();
  const user = userEvent.setup();
  render(<Settings initialSettings={rows} />);
  await user.click(screen.getByRole('button', { name: 'Edit quota.default' }));
  await user.type(screen.getByRole('textbox', { name: 'vCPU' }), '4');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  await waitFor(() => expect(fetch).toHaveBeenCalled());
  expect(await body(fetch)).toEqual({ value: { max_vcpu: 4 } });
});

it('shows API validation errors in the dialog', async () => {
  mockPut(400);
  const user = userEvent.setup();
  render(<Settings initialSettings={rows} />);
  await user.click(screen.getByRole('button', { name: 'Edit network.gateway_memory_mib' }));
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect((await screen.findByRole('alert')).textContent).toBe('Invalid value');
});
