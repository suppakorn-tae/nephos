// Server-side data loading functions for the shell.

import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import type { Project, ShellUser, PROJECT_COOKIE } from './shell-types';

/**
 * SEAM: projects the viewer can see. Calls `GET /api/projects`.
 */
export async function loadProjects(): Promise<readonly Project[]> {
  const cookieStore = await cookies();
  const client = createNephosClient({
    fetch: async (input, init) => {
      const res = await fetch(input, {
        ...init,
        headers: {
          ...init?.headers,
          cookie: cookieStore.toString(),
        },
        cache: 'no-store',
      });
      return res;
    },
  });

  const { data, error } = await client.GET('/api/projects');
  if (error) {
    console.error('Failed to load projects:', error);
    return [];
  }
  return (data ?? []).map((p) => ({ id: p.id, name: p.name }));
}

/**
 * SEAM: the signed-in user. Sign-in and sessions are not built yet, so this is
 * a placeholder; replace it with the session lookup once auth lands.
 */
export async function loadCurrentUser(): Promise<ShellUser> {
  return { name: 'Nephos user', email: 'user@example.com', isAdmin: true };
}

// Re-export shared types and constants
export type { Project, ShellUser } from './shell-types';
export { PROJECT_COOKIE, initialsOf } from './shell-types';