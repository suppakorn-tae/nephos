// Volume page guards project selection and reports mutation failures.
// @vitest-environment jsdom
import { cleanup, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
import { Volumes } from './volumes';
import type { VolumeApi } from './volume-api';
const selection = vi.hoisted(() => ({ project: null as { id: string; name: string } | null }));
vi.mock('@/components/shell/project-provider', () => ({ useProject: () => selection }));
afterEach(() => { cleanup(); selection.project = null; });
function fakeApi(): VolumeApi { return {
  list: vi.fn().mockResolvedValue([]), machines: vi.fn().mockResolvedValue([]),
  classes: vi.fn().mockResolvedValue([{ id: 'class', name: 'Default', is_default: true }]),
  create: vi.fn().mockRejectedValue(new Error('No capacity')), patch: vi.fn(), remove: vi.fn(),
}; }
it('does not call the API without a project', () => {
  const api = fakeApi(); render(<Volumes api={api} />);
  expect(screen.getByText('Select a project to view volumes.')).toBeTruthy();
  expect(api.list).not.toHaveBeenCalled();
});
it('shows a create error and keeps the form available', async () => {
  selection.project = { id: 'project', name: 'Project' };
  const api = fakeApi(); const user = userEvent.setup(); render(<Volumes api={api} />);
  await waitFor(() => expect(api.classes).toHaveBeenCalled());
  await user.type(screen.getByLabelText('Volume name'), 'data');
  await waitFor(() => expect(screen.getByRole('button', { name: 'Create volume' })).not.toHaveProperty('disabled', true));
  await user.click(screen.getByRole('button', { name: 'Create volume' }));
  expect((await screen.findByRole('alert')).textContent).toContain('No capacity');
  expect(api.create).toHaveBeenCalledWith('project', 'data', 1, 'class');
});
