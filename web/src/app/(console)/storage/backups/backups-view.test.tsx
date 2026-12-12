// @vitest-environment jsdom
// The Backups page (#762, UC-13 / STO-08): one test per action — list,
// back up now, restore as new, the uncovered-volumes warning, and the
// administrator view of the pool backup job.

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { toast } from '@/components/ui/toast';
import { BackupsView } from './backups-view';
import {
  PROJECT,
  VM_DEV_ID,
  backupView,
  dbVmView,
  fakeApi,
  jobView,
  Providers,
  uncoveredView,
  vmView,
} from './test-support';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
}));

afterEach(() => {
  act(() => toast.clear());
  // react-aria leaves live-announcer portals in <body>; drop any whose
  // labelledby target is gone so the next test's axe run sees a clean document.
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
});

/** An older backup of dev-1, for the restore dialog's choice. */
function olderBackup() {
  return backupView({
    id: '0190a000-0000-7000-8000-0000000000b2',
    volid: 'backup-nfs:backup/vzdump-qemu-101-2026_11_28-03_00_00.vma.zst',
    size_bytes: 20 * 1024 ** 3,
    started_at: '2026-11-28T03:00:00Z',
    finished_at: '2026-11-28T03:29:00Z',
  });
}

function rowOf(name: string): HTMLElement | null {
  return screen.getByRole('link', { name }).closest('tr');
}

/**
 * Drop react-aria's live-announcer portals (`role="img"` with a dangling
 * labelledby) so an axe run sees what a person sees — the same cleanup the
 * repo's other tests do in `afterEach`, applied here before an in-test run.
 */
function dropAnnouncerPortals() {
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
}

describe('Backups page — list', () => {
  it('lists the Virtual Machines with their latest backup on the job storage', async () => {
    const api = fakeApi({
      listVms: async () => ({ data: [vmView(), dbVmView()], error: null }),
      listBackups: vi.fn(async (_project, vmId) =>
        vmId === VM_DEV_ID ? { data: [backupView()], error: null } : { data: [], error: null },
      ),
    });
    render(<BackupsView api={api} />, { wrapper: Providers });

    // The job's storage prefills the field, and the backups load on it.
    await waitFor(() =>
      expect(api.listBackups).toHaveBeenCalledWith(PROJECT.id, VM_DEV_ID, 'backup-nfs'),
    );
    expect(await screen.findByRole('link', { name: 'dev-1' })).toBeTruthy();
    expect(screen.getByRole('link', { name: 'db-1' })).toBeTruthy();
    // dev-1's latest backup: the size in binary units and the time in the
    // user's zone; db-1 was never backed up.
    expect(rowOf('dev-1')?.textContent).toContain('22 GiB');
    expect(rowOf('dev-1')?.textContent).toContain('5 Dec 2026');
    expect(rowOf('db-1')?.textContent).toContain('—');
    // The schedule column comes from the pool job.
    expect(rowOf('dev-1')?.textContent).toContain('Weekly · Sunday 03:00');
    // No uncovered volumes: no warning.
    expect(screen.queryByRole('status', { name: 'Volumes not covered by backups' })).toBeNull();
    await expectNoA11yViolations();
  });

  it('shows an empty state when the project has no Virtual Machines', async () => {
    const api = fakeApi({ listVms: async () => ({ data: [], error: null }) });
    render(<BackupsView api={api} />, { wrapper: Providers });
    expect(
      await screen.findByText('This project has no Virtual Machines yet'),
    ).toBeTruthy();
  });

  it('says what failed and offers a retry when the Virtual Machines fail to load', async () => {
    const api = fakeApi({
      listVms: async () => ({ data: null, error: { status: 500, message: 'Down' } }),
    });
    render(<BackupsView api={api} />, { wrapper: Providers });
    expect(await screen.findByText('Down')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeTruthy();
  });
});

describe('Backups page — uncovered-volumes warning (STO-08)', () => {
  it('warns about the volumes no backup covers', async () => {
    const api = fakeApi({
      listUncoveredVolumes: async () => ({ data: [uncoveredView()], error: null }),
    });
    render(<BackupsView api={api} />, { wrapper: Providers });
    const warning = await screen.findByRole('status', { name: 'Volumes not covered by backups' });
    expect(warning.textContent).toContain('1 block volume is not covered by any backup');
    expect(warning.textContent).toContain('scratch');
    expect(warning.textContent).toContain('20 GiB');
  });
});

describe('Backups page — the pool backup job', () => {
  it('shows the administrator the job summary', async () => {
    render(<BackupsView api={fakeApi()} />, { wrapper: Providers });
    expect(await screen.findByText('Pool backup job')).toBeTruthy();
    expect(
      screen.getByText('Weekly · Sunday 03:00 · keep 2 · storage backup-nfs'),
    ).toBeTruthy();
  });

  it('hides the job from members and says the schedule is set by administrators', async () => {
    const api = fakeApi({
      getBackupJob: async () => ({
        data: null,
        error: { status: 403, message: 'only an administrator can do this' },
      }),
    });
    render(<BackupsView api={api} />, { wrapper: Providers });
    expect(
      await screen.findByText(/The backup schedule is set by administrators/),
    ).toBeTruthy();
    expect(screen.queryByText('Pool backup job')).toBeNull();
    // Without a job storage, no backup list loads until a storage is set.
    expect(api.listBackups).not.toHaveBeenCalled();
  });

  it('edits the job with the exact request and refreshes the page', async () => {
    const api = fakeApi({
      updateBackupJob: vi.fn(async (job) => ({ data: jobView(job), error: null })),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Edit job' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit the pool backup job' });
    // The fields start from the current job.
    const schedule = within(dialog).getByRole('textbox', { name: 'Schedule' }) as HTMLInputElement;
    expect(schedule.value).toBe('0 3 * * 0');
    await user.clear(schedule);
    await user.type(schedule, '0 4 * * *');
    // NumberField renders a text input (RAC overrides the spinbutton role),
    // labelled "Keep".
    const keep = within(dialog).getByRole('textbox', { name: 'Keep' }) as HTMLInputElement;
    await user.clear(keep);
    await user.type(keep, '7');
    await user.click(within(dialog).getByRole('button', { name: 'Save job' }));

    await waitFor(() =>
      expect(api.updateBackupJob).toHaveBeenCalledWith({
        schedule: '0 4 * * *',
        retention: 7,
        storage: 'backup-nfs',
        enabled: true,
      }),
    );
    expect(await screen.findByText('Backup job saved')).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('shows a refused job edit inline and keeps the dialog open', async () => {
    const api = fakeApi({
      updateBackupJob: async () => ({
        data: null,
        error: { status: 400, message: 'the schedule is not a valid cron expression' },
      }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Edit job' }));
    const dialog = await screen.findByRole('dialog', { name: 'Edit the pool backup job' });
    await user.click(within(dialog).getByRole('button', { name: 'Save job' }));

    const alert = await within(dialog).findByRole('alert');
    expect(alert.textContent).toContain('the schedule is not a valid cron expression');
    expect(screen.getByRole('dialog')).toBeTruthy();
  });
});

describe('Backups page — back up now', () => {
  it('backs a Virtual Machine up now with the exact storage and mode', async () => {
    const api = fakeApi();
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Back up now — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Back up dev-1 now' });
    // The storage prefills from the page field (the job's storage).
    const storageField = within(dialog).getByRole('textbox', {
      name: 'Backup storage',
    }) as HTMLInputElement;
    expect(storageField.value).toBe('backup-nfs');

    // Choose the snapshot mode from the custom listbox, then submit.
    const modeButton = within(dialog).getByRole('button', { name: /Backup mode/ });
    await user.click(modeButton);
    const listbox = await screen.findByRole('listbox');
    await user.click(within(listbox).getByRole('option', { name: /snapshot/ }));
    expect(modeButton.textContent).toContain('snapshot');

    await user.click(within(dialog).getByRole('button', { name: 'Back up now' }));
    await waitFor(() =>
      expect(api.backUpNow).toHaveBeenCalledWith(PROJECT.id, VM_DEV_ID, {
        storage: 'backup-nfs',
        mode: 'snapshot',
      }),
    );
    expect(await screen.findByText('Backup finished')).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('sends no mode when the Proxmox default is kept', async () => {
    const api = fakeApi();
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Back up now — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Back up dev-1 now' });
    await user.click(within(dialog).getByRole('button', { name: 'Back up now' }));

    await waitFor(() =>
      expect(api.backUpNow).toHaveBeenCalledWith(PROJECT.id, VM_DEV_ID, {
        storage: 'backup-nfs',
      }),
    );
  });

  it('refuses to send without a storage and says why', async () => {
    const api = fakeApi({
      getBackupJob: async () => ({ data: jobView({ storage: null }), error: null }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Back up now — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Back up dev-1 now' });
    await user.click(within(dialog).getByRole('button', { name: 'Back up now' }));

    expect(await within(dialog).findByText(/Enter the backup storage/)).toBeTruthy();
    expect(api.backUpNow).not.toHaveBeenCalled();
  });

  it('reports a backup that is still running without failing the page', async () => {
    const api = fakeApi({
      backUpNow: async () => ({
        data: null,
        error: { status: 504, message: 'The backup task is still running on Proxmox' },
      }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Back up now — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Back up dev-1 now' });
    await user.click(within(dialog).getByRole('button', { name: 'Back up now' }));

    expect(await screen.findByText('The backup is still running')).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('keeps the dialog open on a failure so the action can be retried', async () => {
    const api = fakeApi({
      backUpNow: async () => ({
        data: null,
        error: { status: 502, message: 'Proxmox refused the backup' },
      }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Back up now — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Back up dev-1 now' });
    await user.click(within(dialog).getByRole('button', { name: 'Back up now' }));

    expect(await screen.findByText('The backup failed')).toBeTruthy();
    expect(screen.getByRole('dialog', { name: 'Back up dev-1 now' })).toBeTruthy();
  });
});

describe('Backups page — restore as new', () => {
  it('restores the chosen backup as a new Virtual Machine and reports what happened', async () => {
    const api = fakeApi({
      listBackups: async () => ({ data: [backupView(), olderBackup()], error: null }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Restore as new… — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Restore dev-1' });
    // The dialog says the original is never touched.
    expect(dialog.textContent).toContain('Restore never overwrites the original');
    // Both backups are offered, newest first, the newest preselected. The
    // radio input carries no text; the label next to it names the backup.
    const radios = within(dialog).getAllByRole('radio');
    expect(radios).toHaveLength(2);
    expect((radios[0] as HTMLInputElement).checked).toBe(true);
    expect(radios[1]?.closest('label')?.textContent).toContain(olderBackup().volid);

    // Pick the older backup and restore it.
    await user.click(radios[1]!);
    await user.click(within(dialog).getByRole('button', { name: 'Restore' }));
    await waitFor(() =>
      expect(api.restoreBackup).toHaveBeenCalledWith(PROJECT.id, VM_DEV_ID, olderBackup().volid),
    );
    expect(await screen.findByText('Restored as a new Virtual Machine')).toBeTruthy();
    // The toast carries the API's user-words message.
    expect(screen.getByText(/VMID 201/)).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    dropAnnouncerPortals();
    await expectNoA11yViolations();
  });

  it('keeps the dialog open on a failure so the action can be retried', async () => {
    const api = fakeApi({
      restoreBackup: async () => ({
        data: null,
        error: { status: 409, message: 'The Virtual Machine is busy' },
      }),
    });
    const user = userEvent.setup();
    render(<BackupsView api={api} />, { wrapper: Providers });

    await user.click(await screen.findByRole('button', { name: 'Restore as new… — dev-1' }));
    const dialog = await screen.findByRole('dialog', { name: 'Restore dev-1' });
    await user.click(within(dialog).getByRole('button', { name: 'Restore' }));

    expect(await screen.findByText('The restore failed')).toBeTruthy();
    expect(screen.getByRole('dialog', { name: 'Restore dev-1' })).toBeTruthy();
  });
});