// @vitest-environment jsdom
// Admin TOTP reset action (#602): local-only row action, keyboard-open the
// confirmation with target and revocation text, cancel without a request,
// confirm with the exact body-less POST, and error feedback per status.

import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { UsersTable } from './users-table';

type UserView = components['schemas']['UserView'];

const LOCAL_ID = '019a0000-0000-7000-8000-000000000001';
const OIDC_ID = '019a0000-0000-7000-8000-000000000002';

function userView(overrides: Partial<UserView> = {}): UserView {
  return {
    created_at: '2026-01-05T09:00:00Z',
    disabled: false,
    email: 'jane@example.com',
    first_name: 'Jane',
    has_password: true,
    id: LOCAL_ID,
    is_admin: false,
    last_login_at: null,
    last_name: 'Doe',
    must_change: false,
    theme: 'system',
    timezone: 'Asia/Bangkok',
    username: 'jane.doe',
    ...overrides,
  };
}

const localUser = userView();
/** An OIDC-only account: no local password, so no local factor to reset. */
const oidcUser = userView({
  id: OIDC_ID,
  username: 'oidc.user',
  first_name: 'Ola',
  last_name: 'Nordmann',
  email: null,
  has_password: false,
});

/**
 * A fetch stub answering the TOTP reset POST: records every request and
 * answers `options.status` (204 by default), optionally with an API
 * ErrorView body.
 */
function stubReset(options: { status?: number; error?: string } = {}) {
  const { status = 204, error } = options;
  const requests: { method: string; url: string; body: string | null }[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string, init?: RequestInit) => {
      // openapi-fetch hands us a constructed Request; fall back to input + init.
      const request = input instanceof Request ? input : new Request(input, init);
      const body = request.body ? await request.clone().text() : null;
      requests.push({ method: request.method, url: request.url, body });
      if (error) return Response.json({ error }, { status });
      return new Response(null, { status });
    }),
  );
  return requests;
}

/**
 * Keyboard-open the confirmation from the row action with Enter, the key a
 * focused button receives. React Aria's table grid keeps its own focus on the
 * rows in jsdom, so a programmatic `.focus()` on the in-cell button does not
 * stick there; dispatching the Enter key events on the button reaches its
 * press handling directly.
 */
function keyboardOpen() {
  const trigger = screen.getByRole('button', { name: 'Reset TOTP' });
  fireEvent.keyDown(trigger, { key: 'Enter', code: 'Enter', keyCode: 13, charCode: 13 });
  fireEvent.keyUp(trigger, { key: 'Enter', code: 'Enter', keyCode: 13, charCode: 13 });
  return screen.findByRole('dialog', { name: 'Reset TOTP' });
}

/** Open the confirmation the way an administrator with a mouse would. */
async function clickOpen(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole('button', { name: 'Reset TOTP' }));
  return screen.findByRole('dialog', { name: 'Reset TOTP' });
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

describe('Reset TOTP action (#602)', () => {
  it('offers the action only on local accounts, keyboard-opens naming the target and the revocations, and cancels without a request', async () => {
    const requests = stubReset();
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[oidcUser, localUser]} />
        <Toaster />
      </>,
    );

    // The row action exists only for the local account; the OIDC-only row
    // (has_password: false) has no local factor to reset.
    expect(screen.getAllByRole('button', { name: 'Reset TOTP' })).toHaveLength(1);
    expect(
      screen.getByRole('button', { name: 'Reset TOTP' }).closest('tr')?.textContent,
    ).toContain('jane.doe');
    // The password reset stays a distinct action on both rows.
    expect(screen.getAllByRole('button', { name: 'Reset' })).toHaveLength(2);

    const dialog = await keyboardOpen();
    // The confirmation names the selected user and says what the reset ends.
    expect(within(dialog).getByText('jane.doe')).toBeTruthy();
    expect(dialog.textContent).toContain('active sessions');
    expect(dialog.textContent).toContain('personal API tokens');
    // Focus is trapped inside the open dialog.
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true));
    await expectNoA11yViolations();

    // Escape and the Cancel button both close without a request.
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await keyboardOpen();
    await user.click(await screen.findByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(requests).toHaveLength(0);
  });

  it('confirms with the exact body-less POST to the selected user and shows success feedback on 204', async () => {
    const requests = stubReset();
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[localUser]} />
        <Toaster />
      </>,
    );

    const dialog = await clickOpen(user);
    await user.click(within(dialog).getByRole('button', { name: 'Reset TOTP' }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]!.method).toBe('POST');
    expect(requests[0]!.url).toBe(`http://api.test/api/admin/users/${LOCAL_ID}/totp/reset`);
    expect(requests[0]!.body).toBeNull();
    // Success feedback (a status toast, never an error alert) and the dialog closes.
    const success = await screen.findByText('TOTP reset for jane.doe');
    expect(success.closest('[role="status"]')).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it.each([
    [401, 'sign in to use this API'],
    [403, 'only an administrator can do this'],
    [404, 'no user has this id'],
    [409, 'an OIDC-only account has no local factor to reset'],
  ] as const)('answers %i with error feedback and no success toast', async (status, message) => {
    stubReset({ status, error: message });
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[localUser]} />
        <Toaster />
      </>,
    );

    const dialog = await clickOpen(user);
    await user.click(within(dialog).getByRole('button', { name: 'Reset TOTP' }));

    // The API's reason shows in the dialog; no success toast appears.
    expect((await within(dialog).findByRole('alert')).textContent).toContain(message);
    expect(screen.queryByText(/TOTP reset for/)).toBeNull();
    // The dialog stays open so the administrator can retry or cancel.
    expect(screen.getByRole('dialog', { name: 'Reset TOTP' })).toBeTruthy();
  });

  it('keeps the password reset a separate, untouched action', async () => {
    const requests: { method: string; url: string }[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: Request | string, init?: RequestInit) => {
        const request = input instanceof Request ? input : new Request(input, init);
        requests.push({ method: request.method, url: request.url });
        if (new URL(request.url).pathname.endsWith('/password')) {
          return Response.json({ password: 'one-time-password' }, { status: 200 });
        }
        return new Response(null, { status: 204 });
      }),
    );
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[localUser]} />
        <Toaster />
      </>,
    );

    // The password action resets directly (its existing flow) and never opens
    // the TOTP confirmation or touches its endpoint.
    await user.click(screen.getByRole('button', { name: 'Reset' }));
    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]!.method).toBe('POST');
    expect(requests[0]!.url).toBe(`http://api.test/api/admin/users/${LOCAL_ID}/password`);
    expect(screen.queryByRole('dialog')).toBeNull();

    // The TOTP action remains available and opens its own confirmation,
    // which makes no request until it is confirmed.
    const dialog = await clickOpen(user);
    expect(within(dialog).getByText('jane.doe')).toBeTruthy();
    expect(requests).toHaveLength(1);
  });
});