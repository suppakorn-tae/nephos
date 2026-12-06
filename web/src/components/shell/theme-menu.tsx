// Theme button for the top bar: System, Light or Dark (UX-07).

'use client';

import { Button, MenuTrigger } from 'react-aria-components';
import { useTheme } from '@/components/theme-provider';
import { isThemePreference, type ThemePreference } from '@/lib/theme';
import { Menu, MenuItem, Tooltip, TooltipTrigger } from '@/components/ui';
import { CheckIcon } from '@/components/ui/icons';
import { MoonIcon, SunIcon } from './icons';
import { TOP_BAR_ICON_BUTTON } from './styles';

const OPTIONS: ReadonlyArray<{ value: ThemePreference; label: string }> = [
  { value: 'system', label: 'System' },
  { value: 'light', label: 'Light' },
  { value: 'dark', label: 'Dark' },
];

/** The icon shows what is painted now; the menu shows (and sets) what was chosen. */
export function ThemeMenu() {
  const { preference, resolvedTheme, setPreference } = useTheme();

  return (
    <MenuTrigger>
      <TooltipTrigger delay={400}>
        <Button aria-label="Theme" className={TOP_BAR_ICON_BUTTON}>
          {resolvedTheme === 'dark' ? <MoonIcon /> : <SunIcon />}
        </Button>
        <Tooltip>Theme</Tooltip>
      </TooltipTrigger>
      <Menu
        selectionMode="single"
        selectedKeys={[preference]}
        onSelectionChange={(keys) => {
          const [next] = [...keys];
          if (isThemePreference(next)) setPreference(next);
        }}
      >
        {OPTIONS.map((option) => (
          <MenuItem key={option.value} id={option.value}>
            <span className="inline-flex w-4 shrink-0">
              {preference === option.value ? <CheckIcon className="text-accent-text" /> : null}
            </span>
            {option.label}
          </MenuItem>
        ))}
      </Menu>
    </MenuTrigger>
  );
}
