// Project selection handles empty and expired saved selections.
// @vitest-environment jsdom
import { render, screen, cleanup } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ProjectProvider, useProject } from './project-provider';
vi.mock('next/navigation', () => ({ useRouter: () => ({ refresh: vi.fn() }) }));
afterEach(cleanup);
function Selection() { const { project } = useProject(); return <p>{project?.id ?? 'none'}</p>; }
it('uses no project for an empty list', () => {
  render(<ProjectProvider projects={[]} initialProjectId="default"><Selection /></ProjectProvider>);
  expect(screen.getByText('none')).toBeTruthy();
});
it('replaces an expired selection with the first visible project', () => {
  render(<ProjectProvider projects={[{ id: 'current', name: 'Current' }]} initialProjectId="default"><Selection /></ProjectProvider>);
  expect(screen.getByText('current')).toBeTruthy();
});
