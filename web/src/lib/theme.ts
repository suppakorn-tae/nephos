/**
 * Theme preference model, shared by the inline pre-paint script and the React
 * provider. Keep the constants here so the two can never drift apart.
 *
 * UX-07: System (default) / Light / Dark, remembered in the browser.
 */

export const THEME_STORAGE_KEY = 'nephos-theme';

export const THEME_PREFERENCES = ['system', 'light', 'dark'] as const;

export type ThemePreference = (typeof THEME_PREFERENCES)[number];
export type ResolvedTheme = 'light' | 'dark';

const THEME_PREFERENCE_SET: ReadonlySet<string> = new Set(THEME_PREFERENCES);

/** True when `value` is one of the three supported theme preferences. */
export function isThemePreference(value: unknown): value is ThemePreference {
  return typeof value === 'string' && THEME_PREFERENCE_SET.has(value);
}

/** Parse a stored/unknown value, falling back to System (the UX-07 default). */
export function parseThemePreference(value: string | null | undefined): ThemePreference {
  return isThemePreference(value) ? value : 'system';
}

/** Resolve a preference to the theme that is actually painted. */
export function resolveTheme(
  preference: ThemePreference,
  systemPrefersDark: boolean,
): ResolvedTheme {
  if (preference === 'dark') return 'dark';
  if (preference === 'light') return 'light';
  return systemPrefersDark ? 'dark' : 'light';
}

/** The small subset of `HTMLElement` the theme code touches, so it is testable. */
export interface ThemeRoot {
  dataset: { theme?: string };
  style: { colorScheme?: string };
}

/**
 * Apply a preference to the document root and return the resolved theme.
 * Setting `color-scheme` keeps scrollbars and native form UI in step.
 */
export function applyTheme(
  root: ThemeRoot,
  preference: ThemePreference,
  systemPrefersDark: boolean,
): ResolvedTheme {
  const resolved = resolveTheme(preference, systemPrefersDark);
  root.dataset.theme = resolved;
  root.style.colorScheme = resolved;
  return resolved;
}

/**
 * Resolve `window.localStorage`. Reading the property itself can throw a
 * SecurityError in browsers that block storage (private mode, cookies off),
 * so the access happens inside the `try`.
 */
function getLocalStorage(): Storage | null {
  try {
    return typeof window === 'undefined' ? null : window.localStorage;
  } catch {
    return null;
  }
}

/** Read the saved preference. Never throws: blocked storage falls back to System. */
export function readStoredPreference(
  storage: Pick<Storage, 'getItem'> | null = getLocalStorage(),
): ThemePreference {
  if (!storage) return 'system';
  try {
    return parseThemePreference(storage.getItem(THEME_STORAGE_KEY));
  } catch {
    return 'system';
  }
}

/** Persist the preference. Never throws: a failed write only affects the next visit. */
export function writeStoredPreference(
  preference: ThemePreference,
  storage: Pick<Storage, 'setItem'> | null = getLocalStorage(),
): void {
  try {
    storage?.setItem(THEME_STORAGE_KEY, preference);
  } catch {
    // Blocked storage or a full quota: the choice still applies on this page.
  }
}

/**
 * Inline script for the document head. It runs before the first paint, so a
 * person who picked Dark never sees a light flash.
 */
export const THEME_INIT_SCRIPT = `(function(){try{var key=${JSON.stringify(
  THEME_STORAGE_KEY,
)};var stored=null;try{stored=window.localStorage.getItem(key)}catch(error){}var preference=stored==='light'||stored==='dark'||stored==='system'?stored:'system';var prefersDark=window.matchMedia('(prefers-color-scheme: dark)').matches;var resolved=preference==='dark'||(preference!=='light'&&prefersDark)?'dark':'light';var root=document.documentElement;root.dataset.theme=resolved;root.style.colorScheme=resolved}catch(error){}})();`;