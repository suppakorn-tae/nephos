// User menu: avatar with the signed-in person's name and account actions.

'use client';

import { Button, MenuTrigger } from 'react-aria-components';
import { Menu, MenuItem, MenuSection, Tooltip, TooltipTrigger } from '@/components/ui';
import { TOP_BAR_FOCUS } from './styles';
import { initialsOf, type ShellUser } from './shell-data';

/**
 * Profile and Sign out are listed but disabled: sign-in and sessions are not
 * built yet. Enable them (with `href`) when the auth pages exist.
 */
export function UserMenu({ user }: { user: ShellUser }) {
  return (
    <MenuTrigger>
      <TooltipTrigger delay={400}>
        <Button
          aria-label={`Account: ${user.name}`}
          className={`ml-2 mr-2 inline-flex size-8 cursor-pointer items-center justify-center bg-[#3d4fe0] text-xs font-semibold text-white data-[hovered]:bg-[#3040c8] ${TOP_BAR_FOCUS}`}
        >
          {initialsOf(user.name)}
        </Button>
        <Tooltip>{user.name}</Tooltip>
      </TooltipTrigger>
      <Menu disabledKeys={['profile', 'sign-out']}>
        <MenuSection title={user.email}>
          <MenuItem id="profile">Profile</MenuItem>
          <MenuItem id="sign-out">Sign out</MenuItem>
        </MenuSection>
      </Menu>
    </MenuTrigger>
  );
}
