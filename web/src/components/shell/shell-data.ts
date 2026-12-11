// Projects and the signed-in user for the shell, with the seams that load them.
// Server-only module: uses next/headers cookies.

import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import { cookies } from 'next/headers';
import type { components } from '@/api/schema';
import { SESSION_COOKIE, type Project, type ShellUser } from './shell-types';

// Re-export for server components that import from this module
export { PROJECT_COOKIE, SESSION_COOKIE, type Project, type ShellUser } from './shell-types';

/**
 * SEAM: projects the viewer can see. There is no projects endpoint yet, so this
 * is one placeholder project; replace it with the generated client call
 * (`GET /api/projects`) once the endpoint exists.
 */
export async function loadProjects(): Promise<readonly Project[]> {
  return [{ id: 'default', name: 'default' }];
}

/**
 * Loads the current user from the API using the session cookie.
 * Returns a fallback user if the API is unreachable or no session exists.
 */
export async function loadCurrentUser(): Promise<ShellUser> {
  try {
    const cookieStore = await cookies();
    const session = cookieStore.get(SESSION_COOKIE);
    const client = createNephosClient({
      baseUrl: DEFAULT_API_URL,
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
        if (session) {
          headers.set('Cookie', `${SESSION_COOKIE}=${session.value}`);
        }
        return fetch(input as RequestInfo | URL, { ...init, headers });
      },
    });
    const { data, error } = await client.GET('/api/auth/me');
    if (error || !data) {
      return { name: 'Nephos user', email: 'user@example.com', isAdmin: true };
    }
    // The /api/auth/me endpoint returns UserView which now includes timezone and theme
    const user = data as components['schemas']['UserView'];
    return {
      name: `${user.first_name} ${user.last_name}`.trim(),
      email: user.email ?? 'user@example.com',
      isAdmin: user.is_admin,
      timezone: user.timezone ?? undefined,
      theme: user.theme ?? 'system',
    };
  } catch {
    // API unreachable: return a fallback so the shell still renders.
    return { name: 'Nephos user', email: 'user@example.com', isAdmin: true };
  }
}