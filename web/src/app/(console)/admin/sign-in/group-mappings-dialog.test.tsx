// @vitest-environment jsdom
// Group mappings dialog: load, edit, save, clear, errors and keyboard operation.
import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { GroupMappingsDialog } from './group-mappings-dialog';

type ProviderView = components['schemas']['ProviderView'];
type ProjectView = components['schemas']['ProjectView'];
type GroupMapping = components['schemas']['GroupMapping'];

const PROVIDER_ID = '019a0000-0000-7000-8000-000000000001';
const PROJECT_ID = '019a0000-0000-7000-8000-000000000002';

function providerView(overrides: Partial<ProviderView> = {}): ProviderView {
  return {
    id: PROVIDER_ID,
    name: 'Google',
    issuer_url: 'https://accounts.google.com',
    client_id: '123456789-abc.apps.googleusercontent.com',
    client_secret_id: '019a0000-0000-7000-8000-000000000003',
    created_at: '2026-01-05T09:00:00Z',
    enabled: true,
    auto_create_users: false,
    scopes: 'openid profile email',
    ...overrides,
  };
}

function projectView(overrides: Partial<ProjectView> = {}): ProjectView {
  return {
    id: PROJECT_ID,
    name: 'Example',
    created_at: '2026-01-05T09:00:00Z',
    created_by: '019a0000-0000-7000-8000-000000000004',
    ...overrides,
  };
}

function mapping(group_name = 'lab-ml', project_id = PROJECT_ID, role = 'member'): GroupMapping {
  return { group_name, project_id, role };
}

/** Stub fetch answering the projects and group-mappings endpoints. Records every request. */
function stubApi(options: {
  mappings?: GroupMapping[];
  putStatus?: number;
  putError?: string;
  getStatus?: number;
  getError?: string;
} = {}) {
  const requests: { method: string; url: string; body: string | null }[] = [];
  const {
    mappings = [],
    putStatus = 200,
    putError,
    getStatus = 200,
    getError,
  } = options;
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string, init?: RequestInit) => {
      // openapi-fetch hands us a constructed Request; fall back to input + init.
      const request = input instanceof Request ? input : new Request(input, init);
      const url = new URL(request.url);
      const body = request.body ? await request.clone().text() : null;
      requests.push({ method: request.method, url: request.url, body });
      if (url.pathname === '/api/projects') {
        return Response.json([projectView()]);
      }
      if (url.pathname === `/api/auth/providers/${PROVIDER_ID}/group-mappings`) {
        if (request.method === 'GET') {
          if (getError) return Response.json({ error: getError }, { status: getStatus });
          return Response.json({ mappings }, { status: getStatus });
        }
        if (request.method === 'PUT') {
          if (putError) return Response.json({ error: putError }, { status: putStatus });
          return Response.json({ mappings }, { status: putStatus });
        }
      }
      return new Response(null, { status: 404 });
    }),
  );
  return requests;
}

async function openDialog(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole('button', { name: 'Manage group mappings' }));
  return screen.findByRole('dialog', { name: 'Group mappings' });
}

/** Open the provider picker and choose the fixture provider. */
async function selectProvider(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole('button', { name: /Provider/ }));
  await user.click(await screen.findByRole('option', { name: 'Google' }));
}

/** Fill one new mapping row with a group name, the fixture project and a role. */
async function fillMapping(
  user: ReturnType<typeof userEvent.setup>,
  { group_name = 'lab-ml', role = 'Owner' }: { group_name?: string; role?: string } = {},
) {
  await user.click(screen.getByRole('button', { name: 'Add mapping' }));
  const nameInput = within(screen.getByRole('dialog')).getByRole('textbox', {
    name: 'Group name',
  });
  await user.type(nameInput, group_name);
  await user.click(screen.getByRole('button', { name: /Project/ }));
  await user.click(await screen.findByRole('option', { name: 'Example' }));
  await user.click(screen.getByRole('button', { name: /Role/ }));
  await user.click(await screen.findByRole('option', { name: role }));
}

function groupNameValue(): string {
  return (screen.getByRole('textbox', { name: 'Group name' }) as HTMLInputElement).value;
}

beforeAll(() => {
  process.env.NEPHOS_API_URL = 'http://api.test';
});

afterEach(() => {
  act(() => toast.clear());
  // react-aria leaves live-announcer portals in <body>; drop any whose
  // labelledby target is gone so the next test's axe run sees a clean document.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
  vi.unstubAllGlobals();
});

describe('GroupMappingsDialog', () => {
  it('loads a provider\'s mappings via GET and shows the next-login message', async () => {
    const requests = stubApi({ mappings: [mapping('lab-ml', PROJECT_ID, 'owner')] });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    await openDialog(user);
    await selectProvider(user);
    await waitFor(() => expect(groupNameValue()).toBe('lab-ml'));
    expect(
      requests.some(
        (r) =>
          r.method === 'GET' &&
          r.url === `${window.location.origin}/api/auth/providers/${PROVIDER_ID}/group-mappings`,
      ),
    ).toBe(true);
    expect(
      within(screen.getByRole('dialog')).getByText(/next successful login/),
    ).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('adds and edits a mapping, then saves the complete set including Owner with the provider id', async () => {
    const requests = stubApi({ mappings: [] });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    await openDialog(user);
    await selectProvider(user);
    await waitFor(() => expect(screen.getByText(/No mappings/)).toBeTruthy());

    await fillMapping(user, { group_name: 'lab-ml', role: 'Owner' });

    await user.click(screen.getByRole('button', { name: 'Save' }));

    const put = requests.find((r) => r.method === 'PUT')!;
    await waitFor(() => expect(put.body).toBeTruthy());
    expect(JSON.parse(put.body!)).toEqual({
      mappings: [{ group_name: 'lab-ml', project_id: PROJECT_ID, role: 'owner' }],
    });
    expect(put.url).toBe(`${window.location.origin}/api/auth/providers/${PROVIDER_ID}/group-mappings`);
    const success = await screen.findByText('Group mappings saved');
    expect(success.closest('[role="status"]')).toBeTruthy();
    expect(screen.getByRole('dialog', { name: 'Group mappings' })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('clears with an empty mappings array and shows success feedback', async () => {
    const requests = stubApi({ mappings: [mapping('lab-ml', PROJECT_ID, 'owner')] });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    await openDialog(user);
    await selectProvider(user);
    await waitFor(() => expect(groupNameValue()).toBe('lab-ml'));

    await user.click(screen.getByRole('button', { name: 'Clear' }));

    const put = requests.find((r) => r.method === 'PUT')!;
    await waitFor(() => expect(put.body).toBeTruthy());
    expect(JSON.parse(put.body!)).toEqual({ mappings: [] });
    const success = await screen.findByText('Group mappings cleared');
    expect(success.closest('[role="status"]')).toBeTruthy();
  });

  it.each([
    [400, 'duplicate group mapping'],
    [403, 'only an administrator can do this'],
    [404, 'no provider or project has this id'],
  ] as const)('shows actionable error feedback on %i and keeps the dialog open', async (status, message) => {
    stubApi({ mappings: [], putStatus: status, putError: message });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    await openDialog(user);
    await selectProvider(user);
    await fillMapping(user, { group_name: 'lab-ml', role: 'Owner' });

    await user.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(screen.getByText(message)).toBeTruthy());
    expect(screen.queryByText('Group mappings saved')).toBeNull();
    // The dialog stays open so the administrator can retry.
    expect(screen.getByRole('dialog', { name: 'Group mappings' })).toBeTruthy();
  });

  it('fails to load mappings with error feedback', async () => {
    stubApi({ mappings: [], getStatus: 404, getError: 'no provider has this id' });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    await openDialog(user);
    await selectProvider(user);
    await waitFor(() => expect(screen.getByText('no provider has this id')).toBeTruthy());
  });

  it('opens with Enter, picks a provider and saves with the keyboard, closes with Esc and restores focus', async () => {
    const requests = stubApi({ mappings: [] });
    const user = userEvent.setup();
    render(
      <>
        <GroupMappingsDialog providers={[providerView()]} />
        <Toaster />
      </>,
    );

    const trigger = screen.getByRole('button', { name: 'Manage group mappings' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Group mappings' });
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true));

    // Pick the provider with the keyboard.
    const providerButton = screen.getByRole('button', { name: /Provider/ });
    providerButton.focus();
    await user.keyboard('{Enter}');
    await screen.findByRole('listbox');
    await user.keyboard('{ArrowDown}{Enter}');
    await waitFor(() => expect(screen.getByText(/No mappings/)).toBeTruthy());

    // Save the empty set with Enter on the Save button.
    const save = screen.getByRole('button', { name: 'Save' });
    save.focus();
    await user.keyboard('{Enter}');
    await waitFor(() => expect(screen.getByText('Group mappings saved')).toBeTruthy());
    const put = requests.find((r) => r.method === 'PUT')!;
    expect(JSON.parse(put.body!)).toEqual({ mappings: [] });

    // Escape closes the dialog and returns focus to the trigger.
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });
});
