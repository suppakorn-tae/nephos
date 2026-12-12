// Projects and the signed-in user for the shell, with the seams that load them.
// Server-only module: uses next/headers cookies.

import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import { cookies } from 'next/headers';
import type { components } from '@/api/schema';
import { SESSION_COOKIE, type Project, type ShellUser } from './shell-types';

// Re-export for server components that import from this module
export { PROJECT_COOKIE, SESSION_COOKIE, type Project, type ShellUser } from './shell-types';

/** Load only projects visible to the authenticated viewer. */
export async function loadProjects(): Promise<readonly Project[]> {
  try {
    const client = await shellClient();
    const { data, error } = await client.GET('/api/projects');
    return error || !data ? [] : data.filter((project) => !project.deleting_at && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(project.id)).map(({ id, name }) => ({ id, name }));
  } catch {
    return [];
  }
}

async function shellClient() {
  const cookieStore = await cookies();
  const session = cookieStore.get(SESSION_COOKIE);
  return createNephosClient({
    baseUrl: DEFAULT_API_URL,
    fetch: async (input, init) => {
      const headers = new Headers(input instanceof Request ? input.headers : init?.headers);
      if (session) headers.set('Cookie', `${SESSION_COOKIE}=${session.value}`);
      return fetch(input as RequestInfo | URL, { ...init, headers });
    },
  });
}

/**
 * Loads the current user from the API using the session cookie.
 * Returns a fallback user if the API is unreachable or no session exists.
 */
export async function loadCurrentUser(): Promise<ShellUser> {
  try {
    const client = await shellClient();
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