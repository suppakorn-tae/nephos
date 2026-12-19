// Client shell: providers, skip link, top bar, sidebar and the main landmark.

'use client';

import { useRouter } from 'next/navigation';
import type { ReactNode } from 'react';
import { RouterProvider } from 'react-aria-components';
import { LiveEventsProvider } from './live-events-provider';
import { buildNav } from './nav';
import { ProjectProvider, useProject } from './project-provider';
import type { KindEntry } from './kinds';
import type { Project, ShellUser } from './shell-types';
import { Sidebar } from './sidebar';
import { TopBar } from './top-bar';
import { ThemeProvider } from '../theme-provider';
import { AnnouncerGuard } from '../ui/dialog';

export interface ConsoleShellProps {
  kinds: readonly KindEntry[];
  projects: readonly Project[];
  user: ShellUser;
  /** Project id from the cookie, if any. */
  initialProjectId?: string | undefined;
  children: ReactNode;
}

function ShellFrame({
  kinds,
  user,
  children,
}: Pick<ConsoleShellProps, 'kinds' | 'user' | 'children'>) {
  const { project } = useProject();
  const groups = buildNav(kinds);

  return (
    <LiveEventsProvider project={project?.id}>
      {/* Sweeps live-announcer nodes react-aria lands after a fast-closing
          dialog; must outlive any single dialog, so it lives in the shell. */}
      <AnnouncerGuard />
      <a
        href="#main-content"
        className="sr-only z-[60] bg-layer px-4 py-2 text-sm font-medium text-accent-text focus:not-sr-only focus:fixed focus:top-2 focus:left-2 focus:outline-2 focus:outline-focus"
      >
        Skip to main content
      </a>
      <div className="flex min-h-dvh flex-col">
        <TopBar groups={groups} user={user} />
        <div className="flex flex-1">
          <Sidebar groups={groups} showAdmin={user.isAdmin} />
          <main id="main-content" tabIndex={-1} className="min-w-0 flex-1 p-6 outline-none lg:p-8">
            {children}
          </main>
        </div>
      </div>
    </LiveEventsProvider>
  );
}

/**
 * Everything around a console page. Landmarks: banner (top bar), navigation
 * (sidebar or drawer) and main; the skip link is the first tab stop.
 */
export function ConsoleShell({
  kinds,
  projects,
  user,
  initialProjectId,
  children,
}: ConsoleShellProps) {
  const router = useRouter();
  return (
    // React Aria links (menu items with `href`) navigate through the Next.js router.
    <RouterProvider navigate={(href) => router.push(href)}>
      <ProjectProvider projects={projects} initialProjectId={initialProjectId}>
        <ThemeProvider serverTheme={user.theme}>
          <ShellFrame kinds={kinds} user={user}>
            {children}
          </ShellFrame>
        </ThemeProvider>
      </ProjectProvider>
    </RouterProvider>
  );
}
