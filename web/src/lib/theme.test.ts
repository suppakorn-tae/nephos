// Tests for the theme preference model and the pre-paint script.

import { runInNewContext } from 'node:vm';
import { describe, expect, it } from 'vitest';
import {
  applyTheme,
  isThemePreference,
  parseThemePreference,
  readStoredPreference,
  resolveTheme,
  writeStoredPreference,
  THEME_INIT_SCRIPT,
  THEME_STORAGE_KEY,
  type ResolvedTheme,
  type ThemePreference,
} from './theme';

function memoryStorage() {
  const data = new Map<string, string>();
  return {
    data,
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => void data.set(key, value),
  };
}

describe('theme preference', () => {
  it('resolves every preference against the system setting', () => {
    const cases: Array<[ThemePreference, boolean, ResolvedTheme]> = [
      ['light', false, 'light'],
      ['light', true, 'light'],
      ['dark', false, 'dark'],
      ['dark', true, 'dark'],
      ['system', false, 'light'],
      ['system', true, 'dark'],
    ];
    for (const [preference, prefersDark, expected] of cases) {
      expect(resolveTheme(preference, prefersDark)).toBe(expected);
    }
  });

  it('only accepts system, light and dark', () => {
    expect(isThemePreference('dark')).toBe(true);
    expect(isThemePreference('DARK')).toBe(false);
    expect(isThemePreference(42)).toBe(false);
    for (const value of [null, undefined, '', 'blue']) {
      expect(parseThemePreference(value)).toBe('system');
    }
  });

  it('round-trips through storage and survives a broken one', () => {
    const storage = memoryStorage();
    writeStoredPreference('dark', storage);
    expect(storage.data.get(THEME_STORAGE_KEY)).toBe('dark');
    expect(readStoredPreference(storage)).toBe('dark');
    expect(readStoredPreference(null)).toBe('system');
    expect(
      readStoredPreference({
        getItem: () => {
          throw new Error('blocked');
        },
      }),
    ).toBe('system');
    expect(() =>
      writeStoredPreference('light', {
        setItem: () => {
          throw new Error('quota');
        },
      }),
    ).not.toThrow();
  });

  it('applies the resolved theme to the root element', () => {
    const root = { dataset: {} as Record<string, string>, style: {} as Record<string, string> };
    expect(applyTheme(root, 'dark', false)).toBe('dark');
    expect(root).toEqual({ dataset: { theme: 'dark' }, style: { colorScheme: 'dark' } });
    expect(applyTheme(root, 'light', true)).toBe('light');
    expect(root.dataset.theme).toBe('light');
  });
});

describe('THEME_INIT_SCRIPT', () => {
  function run(stored: string | null, prefersDark: boolean, failStorage = false): string | undefined {
    const root = { dataset: {} as Record<string, string>, style: {} as Record<string, string> };
    runInNewContext(THEME_INIT_SCRIPT, {
      window: {
        localStorage: {
          getItem: () => {
            if (failStorage) throw new Error('blocked');
            return stored;
          },
        },
        matchMedia: () => ({ matches: prefersDark }),
      },
      document: { documentElement: root },
    });
    return root.dataset.theme;
  }

  it('paints the saved theme before the first paint', () => {
    expect(run('dark', false)).toBe('dark');
    expect(run('light', true)).toBe('light');
    expect(run('system', true)).toBe('dark');
    expect(run(null, false)).toBe('light');
    expect(run('blue', true)).toBe('dark');
    expect(run(null, true, true)).toBe('dark');
  });
});

describe('blocked storage access', () => {
  it('falls back to System and never throws when window.localStorage is blocked', () => {
    const original = Object.getOwnPropertyDescriptor(globalThis, 'window');
    Object.defineProperty(globalThis, 'window', {
      configurable: true,
      get() {
        throw new Error('SecurityError: storage is blocked');
      },
    });

    try {
      expect(readStoredPreference()).toBe('system');
      expect(() => writeStoredPreference('dark')).not.toThrow();
    } finally {
      if (original) {
        Object.defineProperty(globalThis, 'window', original);
      } else {
        Reflect.deleteProperty(globalThis, 'window');
      }
    }
  });
});