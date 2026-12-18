// @vitest-environment jsdom
// Admin password reset confirmation (#686): clicking Reset opens a
// confirmation naming the target; cancel sends nothing, confirm sends the
// exact POST /api/admin/users/{id}/password (unchanged endpoint and body).

import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { UsersTable } from './users-table';

type UserView = components['schemas']['UserView'];

const LOCAL_ID = '019a0000-0000-7000-8000-000000000001';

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

/**
 * A fetch stub answering the password reset POST: records every request and
 * answers `options.status` (200 with a generated password by default),
 * optionally with an API ErrorView body.
 */
function stubResetPassword(options: { status?: number; error?: string } = {}) {
  const { status = 200, error } = options;
  const requests: { method: string; url: string; body: string | null }[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string, init?: RequestInit) => {
      // openapi-fetch hands us a constructed Request; fall back to input + init.
      const request = input instanceof Request ? input : new Request(input, init);
      const body = request.body ? await request.clone().text() : null;
      requests.push({ method: request.method, url: request.url, body });
      if (error) return Response.json({ error }, { status });
      return Response.json({ password: 'generated-password' }, { status });
    }),
  );
  return requests;
}

/**
 * Keyboard-open the confirmation from the Reset action with Enter, the key a
 * focused button receives. React Aria's table grid keeps its own focus on the
 * rows in jsdom, so dispatching the Enter key events on the button reaches its
 * press handling directly.
 */
function keyboardOpen() {
  const trigger = screen.getByRole('button', { name: 'Reset' });
  fireEvent.keyDown(trigger, { key: 'Enter', code: 'Enter', keyCode: 13, charCode: 13 });
  fireEvent.keyUp(trigger, { key: 'Enter', code: 'Enter', keyCode: 13, charCode: 13 });
  return screen.findByRole('dialog', { name: 'Reset password' });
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

describe('Password reset confirmation (#686)', () => {
  it('opens a confirmation naming the target and cancels without sending a request', async () => {
    const requests = stubResetPassword();
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[localUser]} />
        <Toaster />
      </>,
    );

    expect(screen.getAllByRole('button', { name: 'Reset' })).toHaveLength(1);

    const dialog = await keyboardOpen();
    // The confirmation names the selected user and says what the reset ends.
    expect(within(dialog).getByText('jane.doe')).toBeTruthy();
    expect(dialog.textContent).toContain('sessions will end');
    expect(dialog.textContent).toContain('change the password at next sign-in');
    // Focus is trapped inside the open dialog.
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true));
    await expectNoA11yViolations();

    // Escape closes without a request.
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(requests).toHaveLength(0);
  });

  it('confirms with the exact POST to /api/admin/users/{id}/password and shows the new password', async () => {
    const requests = stubResetPassword();
    const user = userEvent.setup();
    render(
      <>
        <UsersTable initialUsers={[localUser]} />
        <Toaster />
      </>,
    );

    const dialog = await keyboardOpen();
    await user.click(within(dialog).getByRole('button', { name: 'Reset password' }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]!.method).toBe('POST');
    expect(requests[0]!.url).toBe(`${window.location.origin}/api/admin/users/${LOCAL_ID}/password`);
    expect(requests[0]!.body).toBeNull();
    // Success feedback (a status toast, never an error alert) and the dialog closes.
    const success = await screen.findByText('Password reset. New password: generated-password');
    expect(success.closest('[role="status"]')).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });
});
