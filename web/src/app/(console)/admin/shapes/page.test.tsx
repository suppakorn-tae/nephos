// @vitest-environment jsdom
// Exercises shape administration and API errors.
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import ShapesPage from './page';

const shape = { id: 'shape-1', name: 'n1.small', series_code: 'n1', size: 'small', vcpu: 2, memory_mib: 2048, sort_order: 0, is_default: false };
const catalog = [{ code: 'n1', description: 'General', sort_order: 0, shapes: [shape] }];
afterEach(() => vi.unstubAllGlobals());

it('lists shapes, sets a default, and displays a delete conflict', async () => {
  const user = userEvent.setup();
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(catalog);
    if (request.method === 'DELETE') return Response.json({ error: 'Shape is in use' }, { status: 409 });
    expect(await request.json()).toEqual({ shape_id: shape.id });
    return Response.json({ ...shape, is_default: true });
  }));
  render(<ShapesPage />);
  const row = await screen.findByRole('row', { name: /n1.small/ });
  expect(within(row).getByText('2048 MiB')).toBeTruthy();
  expect(within(row).getByText('Not included')).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Set n1.small as default' }));
  await user.click(screen.getByRole('button', { name: 'Delete n1.small' }));
  await user.type(screen.getByRole('textbox', { name: 'Type n1.small to confirm' }), 'n1.small');
  await user.click(screen.getByRole('button', { name: 'Delete shape' }));
  expect((await screen.findByRole('alert')).textContent).toBe('Shape is in use');
});

it('validates and creates a shape', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(catalog);
    expect(await request.json()).toEqual({ series_code: 'n1', size: 'large', vcpu: 4, memory_mib: 4096 });
    return new Response(null, { status: 201 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<ShapesPage />);
  await screen.findByText('n1.small');
  await user.click(screen.getByRole('button', { name: 'Create shape' }));
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(screen.getByText('Use lowercase letters and numbers.')).toBeTruthy();
  await user.type(screen.getByRole('textbox', { name: 'Size' }), 'large');
  await user.type(screen.getByRole('textbox', { name: 'vCPU' }), '4');
  await user.type(screen.getByRole('textbox', { name: 'Memory (MiB)' }), '4096');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(await screen.findByRole('button', { name: 'Create shape' })).toBeTruthy();
  expect(fetch.mock.calls.some(([request]) => request.method === 'POST')).toBe(true);
});

it('edits an existing shape and sends its updated values', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(catalog);
    expect(request.method).toBe('PATCH');
    expect(await request.json()).toEqual({ size: 'small', vcpu: 3, memory_mib: 2048 });
    return new Response(null, { status: 200 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<ShapesPage />);
  await user.click(await screen.findByRole('button', { name: 'Edit n1.small' }));
  const vcpu = screen.getByRole('textbox', { name: 'vCPU' });
  await user.clear(vcpu); await user.type(vcpu, '3');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(fetch.mock.calls.some(([request]) => request.method === 'PATCH')).toBe(true);
});
