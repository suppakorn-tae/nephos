// Layout of every console page: top bar, service-first sidebar and live updates.

import { cookies } from 'next/headers';
import type { ReactNode } from 'react';
import { ConsoleShell } from '@/components/shell/console-shell';
import { loadKinds } from '@/components/shell/kinds';
import { loadCurrentUser, loadProjects } from '@/components/shell/shell-data';
import { PROJECT_COOKIE } from '@/components/shell/shell-types';

// The shell depends on the visitor (cookie, session), never on build time.
export const dynamic = 'force-dynamic';

export default async function ConsoleLayout({ children }: { children: ReactNode }) {
  const [kinds, projects, user, cookieStore] = await Promise.all([
    loadKinds(),
    loadProjects(),
    loadCurrentUser(),
    cookies(),
  ]);

  return (
    <ConsoleShell
      kinds={kinds}
      projects={projects}
      user={user}
      initialProjectId={cookieStore.get(PROJECT_COOKIE)?.value}
    >
      {children}
    </ConsoleShell>
  );
}
