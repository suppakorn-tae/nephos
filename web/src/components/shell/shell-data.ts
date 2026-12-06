// Projects and the signed-in user for the shell, with the seams that load them.

export interface Project {
  id: string;
  name: string;
}

export interface ShellUser {
  name: string;
  email: string;
  /** Shows the Administration entry in the sidebar. */
  isAdmin: boolean;
}

/** Cookie that remembers the chosen project, so server components can read it too. */
export const PROJECT_COOKIE = 'nephos-project';

/**
 * SEAM: projects the viewer can see. There is no projects endpoint yet, so this
 * is one placeholder project; replace it with the generated client call
 * (`GET /api/projects`) once the endpoint exists.
 */
export async function loadProjects(): Promise<readonly Project[]> {
  return [{ id: 'default', name: 'default' }];
}

/**
 * SEAM: the signed-in user. Sign-in and sessions are not built yet, so this is
 * a placeholder; replace it with the session lookup once auth lands.
 */
export async function loadCurrentUser(): Promise<ShellUser> {
  return { name: 'Nephos user', email: 'user@example.com', isAdmin: true };
}

/** Initials for the avatar: first letters of the first two words, or the first two letters. */
export function initialsOf(name: string): string {
  const words = name.trim().split(/\s+/).filter(Boolean);
  if (words.length === 0) return '?';
  if (words.length === 1) return (words[0] ?? '').slice(0, 2).toUpperCase();
  return `${(words[0] ?? '').charAt(0)}${(words[1] ?? '').charAt(0)}`.toUpperCase();
}
