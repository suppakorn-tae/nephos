// Shared types and constants for the console shell (usable by both client and server components).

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
export const SESSION_COOKIE = '__Host-nephos';

/** Initials for the avatar: first letters of the first two words, or the first two letters. */
export function initialsOf(name: string): string {
  const words = name.trim().split(/\s+/).filter(Boolean);
  if (words.length === 0) return '?';
  if (words.length === 1) return (words[0] ?? '').slice(0, 2).toUpperCase();
  return `${(words[0] ?? '').charAt(0)}${(words[1] ?? '').charAt(0)}`.toUpperCase();
}