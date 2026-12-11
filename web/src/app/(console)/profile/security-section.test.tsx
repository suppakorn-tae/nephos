// @vitest-environment jsdom
// Profile → Security (TOTP, #601): keyboard enrolment with a locally rendered QR
// and manual entry, recovery codes shown once and discarded, disable with the
// exact request plus sign-in redirect, per-status error feedback, and proof the
// TOTP forms never submit the preferences form.

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast, Toaster } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { SecuritySection } from './security-section';
import { ProfilePageClient } from './profile-client';

const STATUS_PATH = '/api/profile/security/totp';
const ENROL_PATH = `${STATUS_PATH}/enrol`;
const CONFIRM_PATH = `${STATUS_PATH}/confirm`;
const DISABLE_PATH = `${STATUS_PATH}/disable`;
const PROFILE_PATCH_PATH = '/api/profile';

const OTAUTH_URI = 'otpauth://totp/Nephos:admin@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Nephos';
const SECRET = 'JBSWY3DPEHPK3PXP';
const ISSUER = 'Nephos';
const ACCOUNT = 'admin@example.com';
const RECOVERY_CODES = [
  '1111-2222', '3333-4444', '5555-6666', '7777-8888', '9999-0000',
  'aaaa-bbbb', 'cccc-dddd', 'eeee-ffff', '1234-5678', '9876-5432',
];

const profileUser: components['schemas']['ProfileView'] = {
  created_at: '2026-01-01T00:00:00Z',
  disabled: false,
  email: 'admin@example.com',
  first_name: 'Admin',
  has_password: true,
  id: '019a0000-0000-7000-8000-000000000001',
  is_admin: true,
  last_login_at: null,
  last_name: 'User',
  must_change: false,
  theme: 'system',
  timezone: 'Asia/Bangkok',
  username: 'admin',
};

interface RecordedRequest { method: string; url: string; body: string | null; }

/** Stub fetch, record every request, and answer it via `handler`. */
function recordFetch(handler: (request: Request) => Response | Promise<Response>): RecordedRequest[] {
  const requests: RecordedRequest[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: Request | string, init?: RequestInit) => {
      // openapi-fetch hands us a constructed Request; fall back to input + init.
      const request = input instanceof Request ? input : new Request(input, init);
      const body = request.body ? await request.clone().text() : null;
      requests.push({ method: request.method, url: request.url, body });
      return handler(request);
    }),
  );
  return requests;
}

function statusResponse(available = true, enabled = false) {
  return Response.json({ available, enabled });
}

function errorResponse(status: number, error: string, headers?: Record<string, string>) {
  return Response.json({ error }, { status, headers });
}

const navigation = vi.hoisted(() => ({ push: vi.fn() }));
vi.mock('next/navigation', () => ({ useRouter: () => ({ push: navigation.push }) }));

afterEach(() => {
  act(() => toast.clear());
  // react-aria leaves live-announcer portals behind; drop the orphaned ones.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
  navigation.push.mockClear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

/** Answer the status endpoint plus the enrol/confirm/disable endpoints. */
function stubTotpApi(overrides: {
  status?: () => Response;
  enrol?: () => Response;
  confirm?: () => Response;
  disable?: () => Response;
} = {}) {
  return recordFetch((request) => {
    const { pathname } = new URL(request.url);
    if (pathname === STATUS_PATH) return overrides.status ? overrides.status() : statusResponse();
    if (pathname === ENROL_PATH) return overrides.enrol ? overrides.enrol() : errorResponse(404, 'not stubbed');
    if (pathname === CONFIRM_PATH) return overrides.confirm ? overrides.confirm() : errorResponse(404, 'not stubbed');
    if (pathname === DISABLE_PATH) return overrides.disable ? overrides.disable() : errorResponse(404, 'not stubbed');
    return new Response(null, { status: 404 });
  });
}

const enrolOk = () => Response.json({ otpauth_uri: OTAUTH_URI, expires_in: 600 }, { status: 201 });
const confirmOk = () => Response.json({ recovery_codes: RECOVERY_CODES }, { status: 200 });

/** Open the enrolment dialog from the keyboard and return it. */
async function openEnrolDialog(user: ReturnType<typeof userEvent.setup>) {
  const trigger = await screen.findByRole('button', { name: 'Set up authenticator…' });
  trigger.focus();
  await user.keyboard('{Enter}');
  return screen.findByRole('dialog', { name: 'Set up authenticator app' });
}

describe('web_profile_totp_enrolment', () => {
  it('starts from the keyboard, renders the QR locally, shows manual entry, and makes no external requests', async () => {
    const user = userEvent.setup();
    const requests = stubTotpApi({ enrol: enrolOk });
    render(<><SecuritySection /><Toaster /></>);

    // The factor is available and off: offer to enrol.
    const trigger = await screen.findByRole('button', { name: 'Set up authenticator…' });

    // A keyboard user opens the dialog with Enter.
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Set up authenticator app' });

    // Type the password and start with Enter (implicit form submission).
    await user.type(within(dialog).getByLabelText('Current password'), 'hunter2');
    await user.keyboard('{Enter}');

    // The verify step shows the QR and the manual-entry details.
    const verify = await screen.findByRole('dialog', { name: 'Scan the QR code' });
    expect(within(verify).getByRole('img', { name: /QR code/ })).toBeTruthy();
    expect(within(verify).getByText(SECRET)).toBeTruthy();
    expect(within(verify).getByText(ISSUER)).toBeTruthy();
    expect(within(verify).getByText(ACCOUNT)).toBeTruthy();

    // The QR is a local <canvas>: no external image, and every request is a
    // same-origin API call (no QR service, no third-party origin at all).
    expect(verify.querySelector('canvas')).toBeTruthy();
    expect(document.querySelectorAll('img[src^="http"]').length).toBe(0);
    expect(requests.length).toBeGreaterThan(0);
    for (const r of requests) {
      const u = new URL(r.url);
      expect(u.origin).toBe(window.location.origin);
      expect(u.pathname.startsWith('/api/')).toBe(true);
    }
    expect(requests.filter((r) => r.url.endsWith('/totp/enrol'))).toHaveLength(1);

    await expectNoA11yViolations();
  });

  it('confirms the code, shows recovery codes once, and discards them on dismiss and reopen', async () => {
    const user = userEvent.setup();
    // Status stays "available, off" so the section can be re-opened after the
    // codes are dismissed (the discard is what matters here, not the state flip).
    stubTotpApi({ enrol: enrolOk, confirm: confirmOk });
    render(<><SecuritySection /><Toaster /></>);

    const dialog = await openEnrolDialog(user);
    await user.type(within(dialog).getByLabelText('Current password'), 'hunter2');
    await user.keyboard('{Enter}');

    const verify = await screen.findByRole('dialog', { name: 'Scan the QR code' });
    await user.type(within(verify).getByLabelText('Code from your authenticator app'), '123456');
    await user.keyboard('{Enter}');

    // Recovery codes appear on success, with the sign-in-only note.
    const recovery = await screen.findByRole('dialog', { name: 'Save your recovery codes' });
    for (const code of RECOVERY_CODES) {
      expect(within(recovery).getByText(code)).toBeTruthy();
    }
    expect(recovery.textContent).toMatch(/signing in only/i);
    await expectNoA11yViolations();

    // Dismissal removes them from the DOM.
    await user.click(within(recovery).getByRole('button', { name: /saved my codes/ }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    for (const code of RECOVERY_CODES) {
      expect(screen.queryByText(code)).toBeNull();
    }

    // Re-opening the section never brings them back: the dialog restarts at the
    // password step and no code is anywhere in the DOM.
    await user.click(await screen.findByRole('button', { name: 'Set up authenticator…' }));
    const reopened = await screen.findByRole('dialog', { name: 'Set up authenticator app' });
    for (const code of RECOVERY_CODES) {
      expect(within(reopened).queryByText(code)).toBeNull();
    }
    expect(screen.queryByText(RECOVERY_CODES[0]!)).toBeNull();
  });
});

describe('web_profile_totp_disable_and_errors', () => {
  it('offers enrolment when the authenticator is off', async () => {
    stubTotpApi({ status: () => statusResponse(true, false) });
    render(<><SecuritySection /><Toaster /></>);
    expect(await screen.findByRole('button', { name: 'Set up authenticator…' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Disable authenticator…' })).toBeNull();
    expect(screen.getByText('Authenticator off')).toBeTruthy();
  });

  it('offers disable when the authenticator is on', async () => {
    stubTotpApi({ status: () => statusResponse(true, true) });
    render(<><SecuritySection /><Toaster /></>);
    expect(await screen.findByRole('button', { name: 'Disable authenticator…' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Set up authenticator…' })).toBeNull();
    expect(screen.getByText('Authenticator on')).toBeTruthy();
  });

  it('explains that the factor is unavailable for accounts without a local password', async () => {
    stubTotpApi({ status: () => statusResponse(false, false) });
    render(<><SecuritySection /><Toaster /></>);
    expect(await screen.findByText(/not available/i)).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Set up authenticator…' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Disable authenticator…' })).toBeNull();
  });

  it.each([
    [401, 'not correct'],
    [409, 'already disabled'],
    [429, 'Too many attempts'],
  ] as const)('reports %i on disable as feedback, with no success toast and no redirect', async (status, fragment) => {
    const user = userEvent.setup();
    const successSpy = vi.spyOn(toast, 'success');
    stubTotpApi({
      status: () => statusResponse(true, true),
      disable: () => status === 429
        ? errorResponse(429, 'rate limited', { 'Retry-After': '30' })
        : errorResponse(status, 'nope'),
    });
    render(<><SecuritySection /><Toaster /></>);

    const trigger = await screen.findByRole('button', { name: 'Disable authenticator…' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Disable authenticator app' });
    await user.type(within(dialog).getByLabelText('Current password'), 'hunter2');
    await user.type(within(dialog).getByLabelText('Code from your authenticator app'), '654321');
    await user.keyboard('{Enter}');

    // The failure is announced, the dialog stays open, nothing is signed out.
    const alert = await within(dialog).findByRole('alert');
    expect(alert.textContent).toContain(fragment);
    expect(screen.getByRole('dialog', { name: 'Disable authenticator app' })).toBeTruthy();
    expect(successSpy).not.toHaveBeenCalled();
    expect(navigation.push).not.toHaveBeenCalled();
  });

  it('sends the exact disable request and redirects to sign-in after 204', async () => {
    const user = userEvent.setup();
    const requests = stubTotpApi({
      status: () => statusResponse(true, true),
      disable: () => new Response(null, { status: 204 }),
    });
    render(<><SecuritySection /><Toaster /></>);

    const trigger = await screen.findByRole('button', { name: 'Disable authenticator…' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Disable authenticator app' });
    await user.type(within(dialog).getByLabelText('Current password'), 'hunter2');
    await user.type(within(dialog).getByLabelText('Code from your authenticator app'), '654321');
    await user.keyboard('{Enter}');

    const disable = requests.find((r) => r.method === 'POST' && new URL(r.url).pathname === DISABLE_PATH);
    expect(disable).toBeTruthy();
    // Exact URL: the app origin (same-origin so the session cookie is sent and
    // the API's Set-Cookie clear is accepted) plus the exact disable path.
    expect(disable!.url).toBe(`${window.location.origin}${DISABLE_PATH}`);
    // Exact body: only the password and a fresh authenticator code.
    expect(JSON.parse(disable!.body!)).toEqual({ password: 'hunter2', code: '654321' });

    // After 204 the dialog closes and the user is sent to sign-in.
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(navigation.push).toHaveBeenCalledWith('/sign-in');
  });

  it('never submits the preferences form when a TOTP form is submitted', async () => {
    const user = userEvent.setup();
    const requests = stubTotpApi({ enrol: enrolOk });
    const { container } = render(<ProfilePageClient initialUser={profileUser} />);

    // Structural proof: the Security section is mounted OUTSIDE any <form>.
    const security = container.querySelector('section[aria-labelledby="security-heading"]');
    expect(security).toBeTruthy();
    expect(security!.closest('form')).toBeNull();
    // The preferences form is still present and separate.
    expect(screen.getByRole('button', { name: 'Save changes' })).toBeTruthy();

    // Drive the TOTP enrol form to a submission.
    const trigger = await screen.findByRole('button', { name: 'Set up authenticator…' });
    trigger.focus();
    await user.keyboard('{Enter}');
    const dialog = await screen.findByRole('dialog', { name: 'Set up authenticator app' });
    await user.type(within(dialog).getByLabelText('Current password'), 'hunter2');
    await user.keyboard('{Enter}');

    // The enrol request fired ...
    await waitFor(() => expect(requests.some((r) => r.url.endsWith('/totp/enrol'))).toBe(true));
    // ... but the preferences form was never submitted (no PATCH /api/profile).
    expect(requests.some((r) => r.method === 'PATCH' && new URL(r.url).pathname === PROFILE_PATCH_PATH)).toBe(false);
  });
});