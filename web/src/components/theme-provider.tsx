// React context that holds the chosen theme and keeps the page in sync with it.

'use client';

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useSyncExternalStore,
  type ReactNode,
} from 'react';
import {
  applyTheme,
  isThemePreference,
  readStoredPreference,
  resolveTheme,
  writeStoredPreference,
  type ResolvedTheme,
  type ThemePreference,
} from '@/lib/theme';

const DARK_QUERY = '(prefers-color-scheme: dark)';

/** Fired after a local write so this tab's store snapshot updates. */
const THEME_CHANGE_EVENT = 'nephos:theme-change';

interface ThemeContextValue {
  /** What the person picked (System / Light / Dark). */
  preference: ThemePreference;
  /** What is actually painted right now (Light / Dark). */
  resolvedTheme: ResolvedTheme;
  setPreference: (preference: ThemePreference) => void;
}

const ThemeContext = createContext<ThemeContextValue | null>(null);

function subscribeToPreference(onChange: () => void): () => void {
  window.addEventListener('storage', onChange);
  window.addEventListener(THEME_CHANGE_EVENT, onChange);
  return () => {
    window.removeEventListener('storage', onChange);
    window.removeEventListener(THEME_CHANGE_EVENT, onChange);
  };
}

function subscribeToSystemTheme(onChange: () => void): () => void {
  const media = window.matchMedia(DARK_QUERY);
  media.addEventListener('change', onChange);
  return () => media.removeEventListener('change', onChange);
}

function getSystemPrefersDark(): boolean {
  return window.matchMedia(DARK_QUERY).matches;
}

/**
 * Holds the theme choice for the app (UX-07).
 *
 * The first paint is handled by the inline script in `layout.tsx`, so this
 * provider must not repaint on its first effect: it only takes over the
 * document once the browser (localStorage / `prefers-color-scheme`) reports a
 * value that differs from what the script already applied.
 */
export function ThemeProvider({ children }: { children: ReactNode }) {
  const preference = useSyncExternalStore(
    subscribeToPreference,
    readStoredPreference,
    () => 'system' as ThemePreference,
  );
  const systemPrefersDark = useSyncExternalStore(
    subscribeToSystemTheme,
    getSystemPrefersDark,
    () => false,
  );
  const resolvedTheme = resolveTheme(preference, systemPrefersDark);

  const painted = useRef(false);

  // The document root is an external system; keep it in step with React state.
  useEffect(() => {
    if (!painted.current) {
      // The head script already painted the correct theme; don't fight it.
      painted.current = true;
      return;
    }
    applyTheme(document.documentElement, preference, systemPrefersDark);
  }, [preference, systemPrefersDark]);

  const setPreference = useCallback((next: ThemePreference) => {
    if (!isThemePreference(next)) return;
    writeStoredPreference(next);
    window.dispatchEvent(new Event(THEME_CHANGE_EVENT));
  }, []);

  const value = useMemo(
    () => ({ preference, resolvedTheme, setPreference }),
    [preference, resolvedTheme, setPreference],
  );

  return <ThemeContext.Provider value={value}>{children}</ThemeContext.Provider>;
}

export function useTheme(): ThemeContextValue {
  const context = useContext(ThemeContext);
  if (!context) {
    throw new Error('useTheme must be used inside <ThemeProvider>.');
  }
  return context;
}