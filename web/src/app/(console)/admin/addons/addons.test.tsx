// @vitest-environment jsdom
// Exercises the add-on catalog: create, manifest edit, enable rule, disable and API errors.
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import AddonsPage from './page';

const manifest = {
  name: 'go', category: 'language',
  version: { static: { versions: [{ version: '1.24.0', tag: 'latest', preferred: true }] } },
  scripts: { debian: { install: 'apt-get install -y golang' } }, requires: [], devices: [],
};
const base = { builtin: false, default_tag: 'latest', description: 'Go', devices: [], requires: [], versions: [{ version: '1.24.0', tag: 'latest' }], name: 'go', manifest };
const goOn = { ...base, id: 'a1', title: 'Go', enabled: true };
const rustOff = { ...base, id: 'a2', title: 'Rust', name: 'rust', enabled: false, manifest: { ...manifest, name: 'rust' } };
const memberPicker = (list: { enabled: boolean; title: string }[]) => list.filter((a) => a.enabled).map((a) => a.title);
afterEach(() => vi.unstubAllGlobals());

async function fillCreate(user: ReturnType<typeof userEvent.setup>) {
  await user.type(screen.getByRole('textbox', { name: 'Title' }), 'Node');
  await user.type(screen.getByRole('textbox', { name: 'Name' }), 'nodejs');
  await user.type(screen.getByRole('textbox', { name: 'Category' }), 'runtime');
  await user.type(screen.getByRole('textbox', { name: 'Versions' }), '22.1.0 lts');
  await user.type(screen.getByRole('textbox', { name: 'Preferred version' }), '22.1.0');
  await user.type(screen.getByRole('textbox', { name: 'Distro 1' }), 'debian');
  await user.type(screen.getByRole('textbox', { name: 'Install script 1' }), 'apt-get install -y nodejs');
}

it('lists every add-on with its source, latest version and state', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => Response.json([goOn, rustOff])));
  render(<AddonsPage />);
  const row = await screen.findByRole('row', { name: /rust/ });
  expect(within(row).getByText('Disabled')).toBeTruthy();
  expect(within(row).getByText('language')).toBeTruthy();
  expect(within(row).getByText('Static list')).toBeTruthy();
  expect(within(row).getByText('1.24.0')).toBeTruthy();
  expect(within(screen.getByRole('row', { name: 'go' })).getByText('Enabled')).toBeTruthy();
});

it('creates an add-on that appears disabled, untested and cannot be enabled', async () => {
  const user = userEvent.setup();
  const created = { ...base, id: 'a3', title: 'Node', name: 'nodejs', enabled: false, manifest: { ...manifest, name: 'nodejs', category: 'runtime' } };
  let list = [goOn];
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(list);
    const body = await request.json();
    expect(body.manifest).toMatchObject({ name: 'nodejs', category: 'runtime', version: { static: { versions: [{ version: '22.1.0', tag: 'lts', preferred: true }] } }, scripts: { debian: { install: 'apt-get install -y nodejs' } } });
    list = [goOn, created];
    return Response.json(created, { status: 201 });
  });
  vi.stubGlobal('fetch', fetch);
  render(<AddonsPage />);
  await screen.findByText('Go');
  await user.click(screen.getByRole('button', { name: 'Create add-on' }));
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(screen.getByText('Enter a title.')).toBeTruthy();
  await fillCreate(user);
  await user.click(screen.getByRole('button', { name: 'Save' }));
  const row = await screen.findByRole('row', { name: /nodejs/ });
  expect(within(row).getByText('Disabled')).toBeTruthy();
  expect(within(row).getByText('Untested')).toBeTruthy();
  expect(within(row).getByRole('button', { name: 'Enable Node' }).hasAttribute('disabled')).toBe(true);
});

it('shows the API error inline and keeps the form open', async () => {
  const user = userEvent.setup();
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => request.method === 'GET'
    ? Response.json([]) : Response.json({ error: 'An add-on already uses this name' }, { status: 409 })));
  render(<AddonsPage />);
  await user.click(await screen.findByRole('button', { name: 'Create add-on' }));
  await fillCreate(user);
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect((await screen.findByRole('alert')).textContent).toBe('An add-on already uses this name');
  expect(screen.getByRole('textbox', { name: 'Title' })).toBeTruthy();
});

it('validates the manifest before sending a request', async () => {
  const user = userEvent.setup();
  const fetch = vi.fn(async () => Response.json([]));
  vi.stubGlobal('fetch', fetch);
  render(<AddonsPage />);
  await user.click(await screen.findByRole('button', { name: 'Create add-on' }));
  await user.type(screen.getByRole('textbox', { name: 'Title' }), 'Bad');
  await user.type(screen.getByRole('textbox', { name: 'Name' }), 'Bad Name');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(screen.getByText(/Use 1-63 lowercase letters/)).toBeTruthy();
  expect(screen.getByText(/Add at least one version/)).toBeTruthy();
  expect(fetch).toHaveBeenCalledTimes(1);
});

it('editing a manifest marks the add-on untested and keeps Enable disabled; a title edit does not', async () => {
  const user = userEvent.setup();
  const bodies: unknown[] = [];
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json([rustOff]);
    const body = await request.json();
    bodies.push(body);
    return Response.json(rustOff);
  }));
  render(<AddonsPage />);
  await user.click(await screen.findByRole('button', { name: 'Edit Rust' }));
  const title = screen.getByRole('textbox', { name: 'Title' });
  await user.clear(title); await user.type(title, 'Rust lang');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  await screen.findByRole('button', { name: 'Edit Rust' });
  expect(bodies[0]).toEqual({ title: 'Rust lang', description: 'Go' });
  expect(screen.queryByText('Untested')).toBeNull();
  expect(screen.getByRole('button', { name: 'Enable Rust' }).hasAttribute('disabled')).toBe(false);

  await user.click(screen.getByRole('button', { name: 'Edit Rust' }));
  await user.type(screen.getByRole('textbox', { name: 'Install script 1' }), ' -y');
  await user.click(screen.getByRole('button', { name: 'Save' }));
  expect(await screen.findByText('Untested')).toBeTruthy();
  expect((bodies[1] as { manifest: { scripts: { debian: { install: string } } } }).manifest.scripts.debian.install).toBe('apt-get install -y golang -y');
  expect(screen.getByRole('button', { name: 'Enable Rust' }).hasAttribute('disabled')).toBe(true);
});

it('shows the scratch-test refusal when enabling is rejected', async () => {
  const user = userEvent.setup();
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => request.method === 'GET'
    ? Response.json([rustOff]) : Response.json({ error: 'Run a scratch test first' }, { status: 400 })));
  render(<AddonsPage />);
  await user.click(await screen.findByRole('button', { name: 'Enable Rust' }));
  await user.click(screen.getByRole('button', { name: 'Enable add-on' }));
  expect((await screen.findByText('Run a scratch test first'))).toBeTruthy();
});

it('disabling after confirmation removes the add-on from the member picker', async () => {
  const user = userEvent.setup();
  let list = [goOn, rustOff];
  vi.stubGlobal('fetch', vi.fn(async (request: Request) => {
    if (request.method === 'GET') return Response.json(list);
    expect(await request.json()).toEqual({ enabled: false });
    list = list.map((a) => (a.id === 'a1' ? { ...a, enabled: false } : a));
    return Response.json(list[0]);
  }));
  render(<AddonsPage />);
  expect(memberPicker(list)).toEqual(['Go']);
  await user.click(await screen.findByRole('button', { name: 'Disable Go' }));
  expect(screen.getByText(/removes it from the add-on picker/)).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Disable add-on' }));
  expect(await screen.findByRole('button', { name: 'Enable Go' })).toBeTruthy();
  expect(memberPicker(list)).toEqual([]);
});
