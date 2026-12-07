// User menu: avatar with the signed-in person's name and account actions.

'use client';

import { Button, MenuTrigger } from 'react-aria-components';
import { Menu, MenuItem, MenuSection, Tooltip, TooltipTrigger } from '@/components/ui';
import { TOP_BAR_FOCUS } from './styles';
import { initialsOf, type ShellUser } from './shell-types';
import { signOut } from '@/app/(auth)/sign-in/actions';

/**
 * Profile is not built yet (kept disabled). Sign out ends the session through
 * the Next.js server action, which clears the `__Host-nephos` cookie and calls
 * POST /api/auth/logout.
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
      <Menu
        disabledKeys={['profile']}
        onAction={(key) => {
          if (key === 'sign-out') {
            signOut();
          }
        }}
      >
        <MenuSection title={user.email}>
          <MenuItem id="profile">Profile</MenuItem>
          <MenuItem id="sign-out">Sign out</MenuItem>
        </MenuSection>
      </Menu>
    </MenuTrigger>
  );
}
