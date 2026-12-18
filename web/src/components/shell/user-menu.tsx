// User menu: avatar with the signed-in person's name and account actions.

'use client';

import { Button, MenuTrigger } from 'react-aria-components';
import { Menu, MenuItem, MenuSection, Tooltip, TooltipTrigger } from '@/components/ui';
import { TOP_BAR_FOCUS } from './styles';
import { initialsOf, type ShellUser } from './shell-types';
import { signOut } from '@/app/(auth)/sign-in/actions';
import { useRouter } from 'next/navigation';

export function UserMenu({ user }: { user: ShellUser }) {
  const router = useRouter();

  return (
    <MenuTrigger>
      <TooltipTrigger delay={400}>
        <Button
          aria-label={`Account: ${user.name}`}
          className={`ml-2 mr-2 inline-flex size-8 cursor-pointer items-center justify-center bg-[#3d4fe0] text-xs font-semibold text-white data-[hovered]:bg-[#3040c8] ${TOP_BAR_FOCUS}`}
        >
          {/* Initials are drawn by CSS so the name need not repeat them (axe: label-content-name-mismatch). */}
          <span
            aria-hidden="true"
            data-initials={initialsOf(user.name)}
            className="after:content-[attr(data-initials)]"
          />
        </Button>
        <Tooltip>{user.name}</Tooltip>
      </TooltipTrigger>
      <Menu
        onAction={(key) => {
          if (key === 'profile') {
            router.push('/profile');
          } else if (key === 'sign-out') {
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
