// React context for the project the console is showing; remembered in a cookie.

'use client';

import { useRouter } from 'next/navigation';
import { createContext, useCallback, useContext, useMemo, useState, type ReactNode } from 'react';
import { PROJECT_COOKIE, type Project } from './shell-types';

interface ProjectContextValue {
  projects: readonly Project[];
  /** `null` when the viewer has no project yet. */
  project: Project | null;
  setProject: (id: string) => void;
}

const ProjectContext = createContext<ProjectContextValue | null>(null);

const ONE_YEAR_SECONDS = 60 * 60 * 24 * 365;

export interface ProjectProviderProps {
  projects: readonly Project[];
  /** Project id from the cookie (read on the server); falls back to the first project. */
  initialProjectId?: string | undefined;
  children: ReactNode;
}

/**
 * The cookie, not local storage, carries the choice so server components can
 * fetch the right project's data; switching refreshes the server tree.
 */
export function ProjectProvider({ projects, initialProjectId, children }: ProjectProviderProps) {
  const router = useRouter();
  const [selectedId, setSelectedId] = useState(initialProjectId);
  const project = projects.find((p) => p.id === selectedId) ?? projects[0] ?? null;

  const setProject = useCallback(
    (id: string) => {
      setSelectedId(id);
      document.cookie = `${PROJECT_COOKIE}=${encodeURIComponent(id)}; path=/; max-age=${ONE_YEAR_SECONDS}; samesite=lax`;
      router.refresh();
    },
    [router],
  );

  const value = useMemo(() => ({ projects, project, setProject }), [projects, project, setProject]);
  return <ProjectContext.Provider value={value}>{children}</ProjectContext.Provider>;
}

export function useProject(): ProjectContextValue {
  const context = useContext(ProjectContext);
  if (!context) throw new Error('useProject must be used inside <ProjectProvider>.');
  return context;
}
