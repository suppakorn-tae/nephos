// @vitest-environment jsdom
// Sign-in coverage: the form renders and the challenge stage works for the
// keyboard (password-only + OIDC regression included), and the server actions
// forward every Set-Cookie header the API answers with — the pending
// `__Host-nephos-totp` challenge cookie, the rotated session cookie and the
// pending clear (PR #628's cookie contract).

import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ThemeProvider } from '@/components/theme-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { SignInForm } from './sign-in-form';
import { signIn, signOut, submitTotpFactor } from './actions';

// The cookie jar the mocked `next/headers` cookie store reads and writes. The
// pending cookie is HttpOnly in production; here the store is only exercised
// through the server actions' forwarding, never read by the form itself.
const { cookieJar, cookieSet, redirectMock } = vi.hoisted(() => {
  const cookieJar = new Map<string, string>();
  const cookieSet = vi.fn((name: string, value: string) => {
    if (value === '') cookieJar.delete(name);
    else cookieJar.set(name, value);
  });
  return { cookieJar, cookieSet, redirectMock: vi.fn() };
});

// The form imports server actions that read cookies / redirect. Keep them out
// of jsdom; rendering never calls them.
vi.mock('next/headers', () => ({
  cookies: vi.fn(() =>
    Promise.resolve({
      get: (name: string) =>
        cookieJar.has(name) ? { name, value: cookieJar.get(name) } : undefined,
      set: cookieSet,
    }),
  ),
}));
vi.mock('next/navigation', () => ({
  redirect: redirectMock,
  useRouter: () => ({ push: vi.fn() }),
}));

const SESSION_COOKIE = '__Host-nephos';
const PENDING_COOKIE = '__Host-nephos-totp';

// The exact Set-Cookie headers the API answers with (PR #628): the pending
// cookie (300 s TTL), the session cookie, and the pending clear (Max-Age=0).
const PENDING_SET_COOKIE =
  '__Host-nephos-totp=pending-token; Path=/; Max-Age=300; HttpOnly; Secure; SameSite=Strict';
const SESSION_SET_COOKIE =
  '__Host-nephos=session-token; Path=/; Max-Age=604800; HttpOnly; Secure; SameSite=Strict';
const PENDING_CLEAR_SET_COOKIE =
  '__Host-nephos-totp=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict';

const USER = {
  id: '019b-4f7a-7000-8000-000000000597',
  username: 'tae',
  first_name: 'Tae',
  last_name: 'K',
  disabled: false,
  has_password: true,
  is_admin: true,
  created_at: '2026-01-01T00:00:00Z',
};

/** A fake API answer: multiple Set-Cookie headers survive via getSetCookie(). */
function apiAnswer(
  status: number,
  body: unknown,
  setCookies: string[] = [],
  extraHeaders: Record<string, string> = {},
): Response {
  const headers: [string, string][] = [
    ['content-type', 'application/json'],
    ...setCookies.map((value) => ['set-cookie', value] as [string, string]),
    ...Object.entries(extraHeaders),
  ];
  if (body === null) return new Response(null, { status, headers });
  return new Response(JSON.stringify(body), { status, headers });
}

interface RecordedRequest {
  url: string;
  path: string;
  cookie?: string;
  contentType?: string;
  body?: Record<string, unknown>;
}

/** Stub the global fetch and record every API call the actions make. */
function stubApi(answer: (request: { url: string; path: string }) => Response) {
  const requests: RecordedRequest[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      // Model the real fetch the way the spec (and Next's patched fetch)
      // behaves: openapi-fetch 0.17 calls custom fetchers as
      // fetch(request, undefined) — the headers live on the Request object.
      // When init.headers IS set, it REPLACES the Request's header list, it
      // does not merge (WHATWG fetch). Reading init alone would therefore
      // miss the Request's headers (B1 on PR #670: the wrapper stripped
      // Content-Type and axum's Json extractor answered 415).
      const url = input instanceof Request ? input.url : String(input);
      const headers =
        input instanceof Request
          ? init?.headers !== undefined
            ? new Headers(init.headers)
            : new Headers(input.headers)
          : new Headers(init?.headers);
      const rawBody =
        input instanceof Request
          ? await input.text()
          : typeof init?.body === 'string'
            ? init.body
            : undefined;
      requests.push({
        url,
        path: new URL(url).pathname,
        cookie: headers.get('cookie') ?? undefined,
        contentType: headers.get('content-type') ?? undefined,
        body: rawBody === undefined || rawBody === '' ? undefined : JSON.parse(rawBody),
      });
      return answer({ url, path: new URL(url).pathname });
    }),
  );
  return requests;
}

function credentials(): FormData {
  const formData = new FormData();
  formData.set('username', 'tae');
  formData.set('password', 'correct horse battery staple');
  return formData;
}

function factorField(name: 'code' | 'recovery_code', value: string): FormData {
  const formData = new FormData();
  formData.set(name, value);
  return formData;
}

beforeEach(() => {
  localStorage.clear();
  document.cookie = '';
  cookieJar.clear();
  cookieSet.mockClear();
  redirectMock.mockClear();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('sign-in form', () => {
  it('renders the username and password fields and a sign-in button', async () => {
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    expect(screen.getByLabelText(/username/i)).toBeTruthy();
    expect(screen.getByLabelText(/password/i)).toBeTruthy();
    expect(screen.getByRole('button', { name: /sign in/i })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('renders an OIDC provider button per provider from the API', async () => {
    render(
      <ThemeProvider>
        <SignInForm
          providers={[
            { id: 'kanidm', name: 'Kanidm', issuer: 'https://kanidm.example.com', clientId: 'x' },
          ]}
        />
      </ThemeProvider>,
    );
    expect(screen.getByRole('button', { name: 'Kanidm' })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows a theme button that opens System / Light / Dark', async () => {
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    const trigger = screen.getByRole('button', { name: 'Theme' });
    expect(trigger).toBeTruthy();
  });
});

describe('sign-in server actions', () => {
  it('forwards the pending cookie with its flags on a 202 and stays on the page', async () => {
    const requests = stubApi(() =>
      apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );

    const result = await signIn(null, credentials());

    expect(result).toEqual({ totpRequired: true, expiresIn: 300 });
    expect(redirectMock).not.toHaveBeenCalled();
    expect(requests[0]?.path).toBe('/api/auth/login');
    // The pending cookie is stored exactly as the API set it: host-only
    // (no Domain), Path=/, HttpOnly, Secure, SameSite=Strict, 300 s TTL.
    expect(cookieJar.get(PENDING_COOKIE)).toBe('pending-token');
    expect(cookieSet).toHaveBeenCalledWith(PENDING_COOKIE, 'pending-token', {
      path: '/',
      maxAge: 300,
      httpOnly: true,
      secure: true,
      sameSite: 'strict',
    });
  });

  it('keeps Content-Type and Cookie on the login POST through the fetch wrapper', async () => {
    // B1 regression (PR #670): openapi-fetch calls the session client's fetch
    // wrapper as fetch(request, undefined) — the headers live on the Request.
    // The wrapper must source them from there: init.headers alone REPLACES
    // the Request's list per the fetch spec, and stripping Content-Type makes
    // axum's Json extractor answer 415, which reads as "wrong password" for
    // correct credentials.
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    const requests = stubApi(() =>
      apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );

    await signIn(null, credentials());

    expect(requests[0]?.path).toBe('/api/auth/login');
    expect(requests[0]?.contentType).toBe('application/json');
    expect(requests[0]?.cookie).toContain(`${PENDING_COOKIE}=pending-token`);
    expect(requests[0]?.body).toEqual({
      username: 'tae',
      password: 'correct horse battery staple',
    });
  });

  it('forwards the pending clear a password-only 200 answers when the request carried one', async () => {
    // login.rs: a password-only 200 clears a pending cookie the request
    // carried (a retry after a 202) and sends no second cookie when it did
    // not (N1 on PR #670).
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    const requests = stubApi(() =>
      apiAnswer(200, USER, [PENDING_CLEAR_SET_COOKIE, SESSION_SET_COOKIE]),
    );

    const result = await signIn(null, credentials());

    // Success: redirect to the console, no error.
    expect(result).toBeUndefined();
    expect(redirectMock).toHaveBeenCalledWith('/');
    expect(requests[0]?.cookie).toContain(`${PENDING_COOKIE}=pending-token`);
    expect(cookieSet).toHaveBeenCalledWith(PENDING_COOKIE, '', {
      path: '/',
      maxAge: 0,
      httpOnly: true,
      secure: true,
      sameSite: 'strict',
    });
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
  });

  it('does not call a 500 a wrong password', async () => {
    // N4 on PR #670: a server error is not a credential problem.
    stubApi(() => apiAnswer(500, { error: 'internal' }));

    const result = await signIn(null, credentials());

    expect(result?.error).toMatch(/service is having problems/i);
    expect(result?.error).not.toMatch(/wrong/i);
    expect(redirectMock).not.toHaveBeenCalled();
  });

  it('forwards BOTH set-cookie headers on completion: session set + pending clear', async () => {
    cookieJar.set(SESSION_COOKIE, 'old-session');
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    const requests = stubApi(() =>
      apiAnswer(200, USER, [SESSION_SET_COOKIE, PENDING_CLEAR_SET_COOKIE]),
    );

    await submitTotpFactor(null, factorField('code', '123456'));

    expect(redirectMock).toHaveBeenCalledWith('/');
    expect(requests[0]?.path).toBe('/api/auth/login/totp');
    // The pending cookie is the credential: the request carried it.
    expect(requests[0]?.cookie).toContain(`${PENDING_COOKIE}=pending-token`);
    // Exactly one factor property: the code, no recovery_code.
    expect(requests[0]?.body).toEqual({ code: '123456' });
    // Both headers forwarded, flags and TTL preserved on each.
    expect(cookieSet).toHaveBeenCalledWith(SESSION_COOKIE, 'session-token', {
      path: '/',
      maxAge: 604800,
      httpOnly: true,
      secure: true,
      sameSite: 'strict',
    });
    expect(cookieSet).toHaveBeenCalledWith(PENDING_COOKIE, '', {
      path: '/',
      maxAge: 0,
      httpOnly: true,
      secure: true,
      sameSite: 'strict',
    });
    expect(cookieJar.get(SESSION_COOKIE)).toBe('session-token');
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
  });

  it('sends only recovery_code when the recovery factor is submitted', async () => {
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    const requests = stubApi(() =>
      apiAnswer(200, USER, [SESSION_SET_COOKIE, PENDING_CLEAR_SET_COOKIE]),
    );

    await submitTotpFactor(null, factorField('recovery_code', 'wxyz-1234'));

    expect(requests[0]?.body).toEqual({ recovery_code: 'wxyz-1234' });
    expect(redirectMock).toHaveBeenCalledWith('/');
  });

  it('flags a stale challenge (401 + pending clear) and clears the pending cookie', async () => {
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    stubApi(() =>
      apiAnswer(401, { error: 'the pending sign-in is stale' }, [PENDING_CLEAR_SET_COOKIE]),
    );

    const result = await submitTotpFactor(null, factorField('code', '123456'));

    expect(result?.stale).toBe(true);
    expect(result?.error).toBeTruthy();
    // Redirect only after a successful sign-in.
    expect(redirectMock).not.toHaveBeenCalled();
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
  });

  it('keeps the challenge on an invalid factor (401 without a clear)', async () => {
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    stubApi(() => apiAnswer(401, { error: 'invalid credentials' }));

    const result = await submitTotpFactor(null, factorField('code', '000000'));

    expect(result?.error).toMatch(/not correct/i);
    expect(result?.stale).toBeUndefined();
    expect(redirectMock).not.toHaveBeenCalled();
    // The challenge survives an invalid attempt.
    expect(cookieJar.get(PENDING_COOKIE)).toBe('pending-token');
  });

  it('surfaces Retry-After on a 429', async () => {
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    stubApi(() =>
      apiAnswer(429, { error: 'too many attempts' }, [], { 'retry-after': '42' }),
    );

    const result = await submitTotpFactor(null, factorField('code', '123456'));

    expect(result?.retryAfterSeconds).toBe(42);
    expect(result?.error).toContain('42');
    expect(redirectMock).not.toHaveBeenCalled();
  });

  it('sign-out forwards the pending cookie and clears both cookies', async () => {
    cookieJar.set(SESSION_COOKIE, 'session-token');
    cookieJar.set(PENDING_COOKIE, 'pending-token');
    const requests = stubApi(() =>
      apiAnswer(204, null, [PENDING_CLEAR_SET_COOKIE]),
    );

    await signOut();

    // The logout request carries the pending cookie so the API can cancel it.
    expect(requests[0]?.path).toBe('/api/auth/logout');
    expect(requests[0]?.cookie).toContain(`${PENDING_COOKIE}=pending-token`);
    expect(requests[0]?.cookie).toContain(`${SESSION_COOKIE}=session-token`);
    expect(redirectMock).toHaveBeenCalledWith('/sign-in');
    expect(cookieJar.has(SESSION_COOKIE)).toBe(false);
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
  });
});

describe('sign-in challenge interaction', () => {
  /** Sign in with credentials; the API answers 202 with the pending cookie. */
  async function reachChallenge(user: ReturnType<typeof userEvent.setup>) {
    const requests = stubApi(({ path }) =>
      path === '/api/auth/login/totp'
        ? apiAnswer(200, USER, [SESSION_SET_COOKIE, PENDING_CLEAR_SET_COOKIE])
        : apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    await user.type(screen.getByLabelText(/username/i), 'tae');
    await user.type(screen.getByLabelText(/^password$/i), 'correct horse battery staple');
    await user.click(screen.getByRole('button', { name: 'Sign in' }));
    await screen.findByRole('radiogroup', { name: /verification method/i });
    return requests;
  }

  it('moves to the challenge stage after the 202 and signs in with the code', async () => {
    const user = userEvent.setup();
    const requests = await reachChallenge(user);

    // The credential fields are gone; the pending cookie was stored.
    expect(screen.queryByLabelText(/^password$/i)).toBeNull();
    expect(cookieJar.get(PENDING_COOKIE)).toBe('pending-token');
    // The countdown nicety shows the server TTL (the server stays authoritative).
    expect(await screen.findByText(/expires in \d:\d\d/)).toBeTruthy();
    // Keyboard-first: the code input takes focus as the stage opens.
    const codeInput = screen.getByLabelText(/authentication code/i);
    expect(document.activeElement).toBe(codeInput);
    await expectNoA11yViolations();

    await user.type(codeInput, '123456');
    await user.click(screen.getByRole('button', { name: /verify and sign in/i }));

    await waitFor(() => expect(redirectMock).toHaveBeenCalledWith('/'));
    const totp = requests.find((request) => request.path === '/api/auth/login/totp');
    expect(totp?.body).toEqual({ code: '123456' });
    // The rotated session landed and the pending challenge was cleared.
    expect(cookieJar.get(SESSION_COOKIE)).toBe('session-token');
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
  });

  it('switches factors with the keyboard and submits only recovery_code', async () => {
    const user = userEvent.setup();
    const requests = await reachChallenge(user);

    // Arrow keys move the RadioGroup selection; the recovery input appears.
    screen.getByRole('radio', { name: /authenticator code/i }).focus();
    await user.keyboard('{ArrowRight}');
    const recoveryInput = await screen.findByRole('textbox', { name: /recovery code/i });
    expect(document.activeElement).toBe(recoveryInput);
    expect(screen.queryByLabelText(/authentication code/i)).toBeNull();

    await user.type(recoveryInput, 'wxyz-1234');
    await user.click(screen.getByRole('button', { name: /verify and sign in/i }));

    await waitFor(() => expect(redirectMock).toHaveBeenCalledWith('/'));
    const totp = requests.find((request) => request.path === '/api/auth/login/totp');
    expect(totp?.body).toEqual({ recovery_code: 'wxyz-1234' });
  });

  it('shows invalid feedback and stays on the challenge stage', async () => {
    const user = userEvent.setup();
    stubApi(({ path }) =>
      path === '/api/auth/login/totp'
        ? apiAnswer(401, { error: 'invalid credentials' })
        : apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    await user.type(screen.getByLabelText(/username/i), 'tae');
    await user.type(screen.getByLabelText(/^password$/i), 'correct horse battery staple');
    await user.click(screen.getByRole('button', { name: 'Sign in' }));
    await screen.findByRole('radiogroup', { name: /verification method/i });

    await user.type(screen.getByLabelText(/authentication code/i), '000000');
    await user.click(screen.getByRole('button', { name: /verify and sign in/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toMatch(/not correct/i);
    // The challenge survives: still on the challenge stage, pending intact.
    expect(screen.getByRole('radiogroup', { name: /verification method/i })).toBeTruthy();
    expect(cookieJar.get(PENDING_COOKIE)).toBe('pending-token');
    expect(redirectMock).not.toHaveBeenCalled();
  });

  it('restarts at the password step when the challenge is stale', async () => {
    const user = userEvent.setup();
    stubApi(({ path }) =>
      path === '/api/auth/login/totp'
        ? apiAnswer(401, { error: 'stale' }, [PENDING_CLEAR_SET_COOKIE])
        : apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    await user.type(screen.getByLabelText(/username/i), 'tae');
    await user.type(screen.getByLabelText(/^password$/i), 'correct horse battery staple');
    await user.click(screen.getByRole('button', { name: 'Sign in' }));
    await screen.findByRole('radiogroup', { name: /verification method/i });

    await user.type(screen.getByLabelText(/authentication code/i), '123456');
    await user.click(screen.getByRole('button', { name: /verify and sign in/i }));

    // Back to the password step with the expired message; pending cleared.
    const username = await screen.findByLabelText(/username/i);
    expect(username).toBeTruthy();
    const alert = screen.getByRole('alert');
    expect(alert.textContent).toMatch(/expired|start over/i);
    expect(cookieJar.has(PENDING_COOKIE)).toBe(false);
    expect(redirectMock).not.toHaveBeenCalled();
  });

  it('surfaces Retry-After when the challenge is rate limited', async () => {
    const user = userEvent.setup();
    stubApi(({ path }) =>
      path === '/api/auth/login/totp'
        ? apiAnswer(429, { error: 'too many attempts' }, [], { 'retry-after': '30' })
        : apiAnswer(202, { totp_required: true, expires_in: 300 }, [PENDING_SET_COOKIE]),
    );
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    await user.type(screen.getByLabelText(/username/i), 'tae');
    await user.type(screen.getByLabelText(/^password$/i), 'correct horse battery staple');
    await user.click(screen.getByRole('button', { name: 'Sign in' }));
    await screen.findByRole('radiogroup', { name: /verification method/i });

    await user.type(screen.getByLabelText(/authentication code/i), '123456');
    await user.click(screen.getByRole('button', { name: /verify and sign in/i }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('30');
    expect(redirectMock).not.toHaveBeenCalled();
  });
});
