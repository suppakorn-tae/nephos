// Control for picking the theme (light, dark or system).

'use client';

import { Radio, RadioGroup } from 'react-aria-components';
import { useTheme } from '@/components/theme-provider';
import { isThemePreference, type ThemePreference } from '@/lib/theme';

const THEME_OPTIONS: ReadonlyArray<{ value: ThemePreference; label: string }> = [
  { value: 'system', label: 'System' },
  { value: 'light', label: 'Light' },
  { value: 'dark', label: 'Dark' },
];

/**
 * UX-07: a small segmented control built on React Aria Components (never a
 * native <select>). Arrow keys move between options; the visible label is the
 * group's accessible name.
 */
export function ThemeSwitcher() {
  const { preference, setPreference } = useTheme();

  return (
    <div className="flex flex-col gap-3">
      <span
        id="theme-switcher-label"
        className="text-xs font-medium tracking-wider text-fg-muted uppercase"
      >
        Theme
      </span>
      <RadioGroup
        aria-labelledby="theme-switcher-label"
        orientation="horizontal"
        value={preference}
        onChange={(value) => {
          if (isThemePreference(value)) setPreference(value);
        }}
        className="inline-flex w-fit gap-1 rounded-sm border border-border-2 bg-bg p-1"
      >
        {THEME_OPTIONS.map((option) => (
          <Radio
            key={option.value}
            value={option.value}
            className={({ isSelected, isHovered, isFocusVisible }) =>
              [
                'cursor-pointer rounded-sm px-3 py-1.5 text-sm outline-none transition-colors duration-150',
                isSelected
                  ? 'bg-accent-soft font-medium text-accent-text ring-1 ring-accent'
                  : 'text-fg-secondary',
                !isSelected && isHovered ? 'bg-hover text-fg' : '',
                isFocusVisible ? 'outline-2 outline-offset-2 outline-focus' : '',
              ]
                .filter(Boolean)
                .join(' ')
            }
          >
            {option.label}
          </Radio>
        ))}
      </RadioGroup>
    </div>
  );
}