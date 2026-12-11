// The console's top bar: logo, services, project switcher, live status, notifications, theme, user.

import Image from 'next/image';
import Link from 'next/link';
import { CommandPalette } from './command-palette';
import { LiveStatus } from './live-status';
import { NavDrawer } from './nav-drawer';
import type { NavGroup } from './nav';
import { NotificationsButton } from './notifications-button';
import { ProjectSwitcher } from './project-switcher';
import { ServicesMenu } from './services-menu';
import type { ShellUser } from './shell-types';
import { TOP_BAR_FOCUS } from './styles';
import { ThemeMenu } from './theme-menu';
import { UserMenu } from './user-menu';

/** 48 px, #0B1020 in every theme (hi-fi Global page). */
export function TopBar({ groups, user }: { groups: readonly NavGroup[]; user: ShellUser }) {
  return (
    <header className="sticky top-0 z-40 flex h-12 shrink-0 items-center border-b border-[#2a3350] bg-[#0b1020] text-[#f2f4f8]">
      <NavDrawer groups={groups} showAdmin={user.isAdmin} />
      <Link
        href="/"
        className={`flex h-12 items-center px-4 ${TOP_BAR_FOCUS}`}
      >
        <Image
          src="/brand/nephos-logo.svg"
          alt="Nephos"
          width={89}
          height={20}
          priority
          unoptimized
        />
      </Link>
      <ServicesMenu groups={groups} />
      <ProjectSwitcher />
      <div className="flex-1" />
      <CommandPalette groups={groups} showAdmin={user.isAdmin} />
      <LiveStatus />
      <NotificationsButton />
      <ThemeMenu />
      <UserMenu user={user} />
    </header>
  );
}
