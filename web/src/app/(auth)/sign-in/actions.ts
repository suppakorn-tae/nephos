// Server actions for sign-in, sign-out and the current session.
//
// The `__Host-nephos` session cookie is read from the incoming request and
// forwarded to the API on login/me/logout. The API's Set-Cookie is forwarded
// back to the browser on login, and the cookie is cleared on sign-out.

'use server';

import { cookies } from 'next/headers';
import { redirect } from 'next/navigation';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

type UserView = components['schemas']['UserView'];

const SESSION_COOKIE = '__Host-nephos';

async function sessionClient() {
  const cookieStore = await cookies();
  const session = cookieStore.get(SESSION_COOKIE);
  return createNephosClient({
    fetch: async (input, init) => {
      const headers = new Headers(init?.headers);
      if (session) {
        headers.set('Cookie', `${SESSION_COOKIE}=${session.value}`);
      }
      return fetch(input as RequestInfo | URL, { ...init, headers });
    },
  });
}

/** The signed-in user, or null when there is no live session. */
export async function getCurrentUser(): Promise<UserView | null> {
  try {
    const client = await sessionClient();
    const { data, error } = await client.GET('/api/auth/me');
    if (error) return null;
    return (data as UserView) ?? null;
  } catch {
    // API unreachable: treat as not signed in so the sign-in page still loads.
    return null;
  }
}

export interface SignInResult {
  /** Human-readable advice on what to do next (UX-03). */
  error?: string;
}

export async function signIn(
  _prev: SignInResult | null,
  formData: FormData,
): Promise<SignInResult> {
  'use server';
  const username = String(formData.get('username') ?? '');
  const password = String(formData.get('password') ?? '');
  const client = await sessionClient();
  let error;
  let response;
  try {
    const result = await client.POST('/api/auth/login', {
      body: { username, password },
    });
    error = result.error;
    response = result.response;
  } catch {
    // Network failure: the API cannot be reached. Say what to do.
    return { error: 'Cannot reach the sign-in service. Please try again later.' };
  }

  // Forward the API's Set-Cookie (__Host-nephos) to the browser so the session
  // cookie is stored host-only on this origin.
  const setCookie = response?.headers.get('set-cookie');
  if (setCookie) {
    const value = cookieValueFromSetCookie(setCookie, SESSION_COOKIE);
    if (value) {
      const cookieStore = await cookies();
      cookieStore.set(SESSION_COOKIE, value, {
        path: '/',
        httpOnly: true,
        secure: true,
        sameSite: 'strict',
      });
    }
  }

  if (error) {
    const status = response?.status as number | undefined;
    if (status === 403) {
      return {
        error: 'This account is disabled. Contact an administrator to re-enable it.',
      };
    }
    if (status === 429) {
      return { error: 'Too many failed attempts. Please try again later.' };
    }
    return { error: 'Username or password is wrong. Please try again.' };
  }

  redirect('/');
}

/** End the session: call the API logout and clear the local cookie. */
export async function signOut(): Promise<void> {
  'use server';
  const client = await sessionClient();
  // End the session on the API, forwarding the session cookie. Clear the local
  // cookie even if the API is unreachable.
  await client.POST('/api/auth/logout').catch(() => {
    // Swallow: local cookie is cleared regardless.
  });
  const cookieStore = await cookies();
  cookieStore.set(SESSION_COOKIE, '', { path: '/', maxAge: 0 });
  redirect('/sign-in');
}

export interface OidcAuthorizeResult {
  authorizeUrl?: string;
  error?: string;
}

/** Ask the API to start an OIDC authorization for the given provider. */
export async function signInWithOidc(
  providerId: string,
): Promise<OidcAuthorizeResult> {
  'use server';
  try {
    const session = await sessionCookieValue();
    const res = await fetch(
      `${process.env.NEPHOS_API_URL ?? 'http://localhost:8080'}/api/auth/oidc/${encodeURIComponent(
        providerId,
      )}/authorize`,
      {
        method: 'POST',
        cache: 'no-store',
        headers: {
          Accept: 'application/json',
          ...(session ? { Cookie: `${SESSION_COOKIE}=${session}` } : {}),
        },
      },
    );
    if (!res.ok) return { error: `Could not start sign-in with "${providerId}".` };
    const json = await res.json();
    return { authorizeUrl: json?.authorizeUrl ?? json?.url };
  } catch {
    return { error: `Could not start sign-in with "${providerId}".` };
  }
}

async function sessionCookieValue(): Promise<string | undefined> {
  const cookieStore = await cookies();
  return cookieStore.get(SESSION_COOKIE)?.value;
}

/** Extract the cookie value from a `Set-Cookie` header. */
function cookieValueFromSetCookie(setCookie: string, name: string): string | undefined {
  const prefix = `${name}=`;
  const start = setCookie.indexOf(prefix);
  if (start === -1) return undefined;
  const valueStart = start + prefix.length;
  const end = setCookie.indexOf(';', valueStart);
  return end === -1 ? setCookie.slice(valueStart) : setCookie.slice(valueStart, end);
}
