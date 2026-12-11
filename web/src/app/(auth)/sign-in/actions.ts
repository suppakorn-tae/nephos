// Server actions for sign-in, the second-factor challenge, sign-out and the
// current session.
//
// The `__Host-nephos` session cookie and the pending `__Host-nephos-totp`
// challenge cookie are read from the incoming request and forwarded to the
// API. Every Set-Cookie header the API answers with is forwarded back to the
// browser verbatim: the pending cookie is HttpOnly, so the dashboard can only
// echo it, never read it (PR #628's cookie contract).

'use server';

import { cookies } from 'next/headers';
import { redirect } from 'next/navigation';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

type UserView = components['schemas']['UserView'];

const SESSION_COOKIE = '__Host-nephos';
/** The pending second-factor challenge cookie (PR #628); HttpOnly, 300 s TTL. */
const PENDING_COOKIE = '__Host-nephos-totp';
/** Fallback when the API's `202` answer omits `expires_in`; the API wins. */
const DEFAULT_PENDING_TTL_SECONDS = 300;

async function sessionClient() {
  const cookieStore = await cookies();
  const session = cookieStore.get(SESSION_COOKIE);
  const pending = cookieStore.get(PENDING_COOKIE);
  const cookieHeader = [
    session ? `${SESSION_COOKIE}=${session.value}` : undefined,
    pending ? `${PENDING_COOKIE}=${pending.value}` : undefined,
  ]
    .filter(Boolean)
    .join('; ');
  return createNephosClient({
    fetch: async (input, init) => {
      // openapi-fetch calls this wrapper as fetch(request, undefined): the
      // real headers (Content-Type, Accept, …) live on the Request object.
      // Per the fetch spec, init.headers REPLACES that list, so building the
      // headers from init alone would strip them (axum's Json extractor
      // answers 415 without Content-Type). Source the effective headers from
      // the Request when the input is one.
      const headers = new Headers(
        input instanceof Request ? input.headers : init?.headers,
      );
      // Forward the session AND any pending challenge cookie: the pending
      // cookie is the credential of `/api/auth/login/totp`, and logout cancels
      // the pending challenge when the request carries one.
      if (cookieHeader) {
        headers.set('Cookie', cookieHeader);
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
  /** The password verified and the API answered `202`: the factor is next. */
  totpRequired?: boolean;
  /** How long the pending challenge stays valid, in seconds. */
  expiresIn?: number;
  /** Seconds until the next attempt is allowed, when the API answered `429`. */
  retryAfterSeconds?: number;
  /** The pending challenge was stale and the API cleared it: start over. */
  stale?: boolean;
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
  let data;
  try {
    const result = await client.POST('/api/auth/login', {
      body: { username, password },
    });
    error = result.error;
    response = result.response;
    data = result.data;
  } catch {
    // Network failure: the API cannot be reached. Say what to do.
    return { error: 'Cannot reach the sign-in service. Please try again later.' };
  }

  // Forward EVERY Set-Cookie header the API sent, never just the first: the
  // session cookie on a password-only `200`, the pending `__Host-nephos-totp`
  // cookie on a `202`, and the pending clear a password-only `200` answers
  // when the request carried one. The flags (HttpOnly, Secure, host-only,
  // Path=/, SameSite=Strict) and the pending TTL travel with the headers.
  await forwardSetCookies(response?.headers);

  if (response?.status === 202) {
    // Enrolled account: the password checked out, the factor is next. Stay on
    // the sign-in page; the form switches to its challenge stage.
    const challenge = data as components['schemas']['TotpRequired'] | undefined;
    return {
      totpRequired: true,
      expiresIn: challenge?.expires_in ?? DEFAULT_PENDING_TTL_SECONDS,
    };
  }

  if (error) {
    const status = response?.status as number | undefined;
    if (status === 403) {
      return {
        error: 'This account is disabled. Contact an administrator to re-enable it.',
      };
    }
    if (status === 429) {
      const retryAfter = retryAfterSeconds(response);
      return { error: tooManyAttemptsMessage(retryAfter), retryAfterSeconds: retryAfter };
    }
    if (status === 500) {
      // A server error is not a wrong password: say so (N4 on PR #670).
      return {
        error: 'The sign-in service is having problems. Please try again later.',
      };
    }
    return { error: 'Username or password is wrong. Please try again.' };
  }

  redirect('/');
}

/**
 * Complete a pending password sign-in with exactly one factor: the
 * authenticator `code` or a `recovery_code`. The pending cookie is the
 * credential, so `sessionClient` forwards it with the request, and every
 * Set-Cookie header the API answers with is forwarded back: on success the
 * rotated session cookie AND the pending clear (two headers, because the
 * request carried a pending cookie), on a stale challenge the clear alone.
 * Redirects only after a successful sign-in.
 */
export async function submitTotpFactor(
  _prev: SignInResult | null,
  formData: FormData,
): Promise<SignInResult> {
  'use server';
  const code = String(formData.get('code') ?? '');
  const recoveryCode = String(formData.get('recovery_code') ?? '');
  // Exactly one factor per submission: only the matching property is sent.
  const body = recoveryCode !== '' ? { recovery_code: recoveryCode } : { code };
  const client = await sessionClient();
  let error;
  let response;
  try {
    const result = await client.POST('/api/auth/login/totp', { body });
    error = result.error;
    response = result.response;
  } catch {
    return { error: 'Cannot reach the sign-in service. Please try again later.' };
  }

  // Forward every Set-Cookie header before judging the answer, so a completed
  // sign-in stores the rotated session and the pending clear together, and a
  // stale challenge clears the pending cookie even though the answer is 401.
  const clearedPending = await forwardSetCookies(response?.headers);

  if (error) {
    const status = response?.status as number | undefined;
    if (status === 403) {
      return {
        error:
          'A bearer token alone cannot complete a sign-in. ' +
          'Use the code from your authenticator app or a recovery code.',
      };
    }
    if (status === 429) {
      const retryAfter = retryAfterSeconds(response);
      return { error: tooManyAttemptsMessage(retryAfter), retryAfterSeconds: retryAfter };
    }
    if (status === 401 && clearedPending) {
      // The API cleared the pending cookie: the challenge is stale or was
      // replaced. The user must restart from the password step.
      return {
        error:
          'This verification challenge expired or was already used. ' +
          'Start over to sign in again.',
        stale: true,
      };
    }
    if (status === 401 || status === 400) {
      return {
        error: 'That code is not correct. Check your authenticator app and try again.',
      };
    }
    return { error: 'The sign-in could not be completed. Please try again.' };
  }

  redirect('/');
}

/** End the session: call the API logout and clear the local cookies. */
export async function signOut(): Promise<void> {
  'use server';
  const client = await sessionClient();
  // End the session on the API, forwarding the session cookie AND any pending
  // challenge cookie so the API cancels the pending sign-in too. Clear the
  // local cookies even if the API is unreachable.
  let response: Response | undefined;
  try {
    response = (await client.POST('/api/auth/logout')).response;
  } catch {
    // Swallow: local cookies are cleared regardless.
  }
  // Forward the API's clear headers (session clear and pending clear).
  await forwardSetCookies(response?.headers);
  const cookieStore = await cookies();
  cookieStore.set(SESSION_COOKIE, '', { path: '/', maxAge: 0 });
  cookieStore.set(PENDING_COOKIE, '', { path: '/', maxAge: 0 });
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

interface CookieOptions {
  path: string;
  maxAge?: number;
  httpOnly?: boolean;
  secure?: boolean;
  sameSite?: 'strict' | 'lax' | 'none';
}

/**
 * Forward every Set-Cookie header of an API response to the browser. The
 * pending `__Host-nephos-totp` cookie is HttpOnly, so the dashboard never
 * reads it — it only echoes what the API sets or clears. Reads ALL headers
 * (a carried-pending `200` answers two: session set + pending clear) and
 * preserves each flag — Path, Max-Age, HttpOnly, Secure, SameSite — so the
 * `__Host-` host-only rules and the 300 s pending TTL survive the hop.
 * Returns true when a pending-clear header was forwarded.
 */
async function forwardSetCookies(headers: Headers | undefined): Promise<boolean> {
  if (!headers) return false;
  const raw = headers.getSetCookie();
  if (raw.length === 0) return false;
  const cookieStore = await cookies();
  let clearedPending = false;
  for (const header of raw) {
    const cookie = parseSetCookie(header);
    if (!cookie) continue;
    cookieStore.set(cookie.name, cookie.value, cookie.options);
    if (
      cookie.name === PENDING_COOKIE &&
      (cookie.value === '' || cookie.options.maxAge === 0)
    ) {
      clearedPending = true;
    }
  }
  return clearedPending;
}

/**
 * Parse one Set-Cookie header into a name, value and `cookies()` options.
 * `expires` and `domain` are ignored on purpose: Max-Age carries the TTL and
 * the `__Host-` prefix requires host-only cookies (no Domain attribute).
 */
function parseSetCookie(header: string): { name: string; value: string; options: CookieOptions } | undefined {
  const [pair, ...attributes] = header.split(';');
  const separator = pair === undefined ? -1 : pair.indexOf('=');
  if (pair === undefined || separator < 1) return undefined;
  const name = pair.slice(0, separator).trim();
  const value = pair.slice(separator + 1).trim();
  const options: CookieOptions = { path: '/' };
  for (const attribute of attributes) {
    const equals = attribute.indexOf('=');
    const key = (equals === -1 ? attribute : attribute.slice(0, equals)).trim().toLowerCase();
    const val = equals === -1 ? '' : attribute.slice(equals + 1).trim();
    switch (key) {
      case 'path':
        options.path = val === '' ? '/' : val;
        break;
      case 'max-age': {
        const seconds = Number.parseInt(val, 10);
        if (Number.isFinite(seconds)) options.maxAge = seconds;
        break;
      }
      case 'httponly':
        options.httpOnly = true;
        break;
      case 'secure':
        options.secure = true;
        break;
      case 'samesite': {
        const site = val.toLowerCase();
        if (site === 'strict') options.sameSite = 'strict';
        else if (site === 'lax') options.sameSite = 'lax';
        else if (site === 'none') options.sameSite = 'none';
        break;
      }
      default:
        break;
    }
  }
  return { name, value, options };
}

/** The `Retry-After` seconds of a `429` answer, when the API supplied one. */
function retryAfterSeconds(response: Response | undefined): number | undefined {
  const raw = response?.headers.get('retry-after');
  if (!raw) return undefined;
  const seconds = Number.parseInt(raw, 10);
  return Number.isFinite(seconds) && seconds > 0 ? seconds : undefined;
}

function tooManyAttemptsMessage(retryAfter: number | undefined): string {
  if (retryAfter === undefined) {
    return 'Too many failed attempts. Please try again later.';
  }
  const unit = retryAfter === 1 ? 'second' : 'seconds';
  return `Too many failed attempts. Try again in ${retryAfter} ${unit}.`;
}
