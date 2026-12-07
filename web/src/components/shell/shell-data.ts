// Projects and the signed-in user for the shell, with the seams that load them.

import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import { cookies } from 'next/headers';
import type { components } from '@/api/schema';

export interface Project {
  id: string;
  name: string;
}

export interface ShellUser {
  name: string;
  email: string;
  /** Shows the Administration entry in the sidebar. */
  isAdmin: boolean;
  /** User's preferred time zone (IANA name). */
  timezone?: string;
  /** User's theme preference: system, light, or dark. */
  theme?: 'system' | 'light' | 'dark';
}

/** Cookie that remembers the chosen project, so server components can read it too. */
export const PROJECT_COOKIE = 'nephos-project';
/** Session cookie name. */
const SESSION_COOKIE = '__Host-nephos';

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
        const headers = new Headers(init?.headers);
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

/** Initials for the avatar: first letters of the first two words, or the first two letters. */
export function initialsOf(name: string): string {
  const words = name.trim().split(/\s+/).filter(Boolean);
  if (words.length === 0) return '?';
  if (words.length === 1) return (words[0] ?? '').slice(0, 2).toUpperCase();
  return `${(words[0] ?? '').charAt(0)}${(words[1] ?? '').charAt(0)}`.toUpperCase();
}
