// The Backups page (#762, UC-13 / STO-08): back up now, list the backups of
// every Virtual Machine, restore as new, the uncovered-volumes warning, and
// the administrator view of the pool backup job.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { TextField } from '@/components/ui/text-field';
import { Toaster, toast } from '@/components/ui/toast';
import { BackUpNowDialog } from './back-up-now-dialog';
import { BackupJobCard } from './backup-job-card';
import { BackupsTable, type VmBackupRow } from './backups-table';
import { RestoreDialog } from './restore-dialog';
import { UncoveredVolumesWarning } from './uncovered-volumes';
import { cronToText } from './cron-text';
import {
  createBackupApi,
  type BackUpNowOptions,
  type BackupJobRequest,
  type BackupJobView,
  type BackupPageApi,
  type BackupView,
  type ResourceView,
  type UncoveredVolumeView,
} from './backup-api';

const defaultApi = createBackupApi();

export function BackupsView({ api = defaultApi }: { api?: BackupPageApi }) {
  const { project } = useProject();
  const projectId = project?.id ?? '';

  const [vms, setVms] = useState<readonly ResourceView[] | null>(null);
  const [vmsError, setVmsError] = useState<string | null>(null);
  const [shellLoading, setShellLoading] = useState(true);
  const [backupsByVm, setBackupsByVm] = useState<
    Record<string, readonly BackupView[]> | null
  >(null);
  const [backupsError, setBackupsError] = useState<string | null>(null);
  const [uncovered, setUncovered] = useState<readonly UncoveredVolumeView[] | null>(null);
  const [job, setJob] = useState<BackupJobView | null>(null);
  const [jobError, setJobError] = useState<string | null>(null);
  const [storage, setStorage] = useState('');
  const [loadingBackups, setLoadingBackups] = useState(false);
  const [backUpTarget, setBackUpTarget] = useState<VmBackupRow | null>(null);
  const [restoreTarget, setRestoreTarget] = useState<VmBackupRow | null>(null);

  // Guards against a slow load answering after a newer one.
  const loadSeq = useRef(0);

  /** The Virtual Machines, the uncovered-volume check and the pool job. */
  const loadShell = useCallback(async () => {
    if (!projectId) return;
    setShellLoading(true);
    const [vmResult, uncoveredResult, jobResult] = await Promise.all([
      api.listVms(projectId),
      api.listUncoveredVolumes(projectId),
      api.getBackupJob(),
    ]);
    setVms(vmResult.error ? null : vmResult.data);
    setVmsError(vmResult.error ? vmResult.error.message : null);
    setUncovered(uncoveredResult.error ? null : uncoveredResult.data);
    if (jobResult.error) {
      setJob(null);
      // A 403 means "not an administrator": the section stays out of the way.
      setJobError(jobResult.error.status === 403 ? null : jobResult.error.message);
    } else {
      setJob(jobResult.data);
      setJobError(null);
      // Prefill the storage from the job, unless a storage is already set.
      const fromJob = jobResult.data.storage;
      if (fromJob) setStorage((current) => current || fromJob);
    }
    setShellLoading(false);
  }, [api, projectId]);

  /** The backups of every Virtual Machine, on the storage named above. */
  const loadBackupLists = useCallback(async () => {
    const seq = ++loadSeq.current;
    const storageName = storage.trim();
    if (!projectId || !storageName || vms === null) {
      setBackupsByVm(null);
      setBackupsError(null);
      setLoadingBackups(false);
      return;
    }
    setLoadingBackups(true);
    const results = await Promise.all(
      vms.map(async (vm) => ({ vm, result: await api.listBackups(projectId, vm.id, storageName) })),
    );
    if (seq !== loadSeq.current) return;
    const map: Record<string, readonly BackupView[]> = {};
    let error: string | null = null;
    for (const { vm, result } of results) {
      if (result.error) error = result.error.message;
      else map[vm.id] = result.data;
    }
    setBackupsByVm(map);
    setBackupsError(error);
    setLoadingBackups(false);
  }, [api, projectId, storage, vms]);

  useEffect(() => {
    // The load-on-mount pattern every console page uses; the loading flags
    // are set synchronously at the start of the async load (see vm-list.tsx).
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void loadShell();
  }, [loadShell]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void loadBackupLists();
  }, [loadBackupLists]);

  const rows: readonly VmBackupRow[] = (vms ?? []).map((vm) => {
    const backups = backupsByVm?.[vm.id];
    // The API lists newest first, so the first record is the latest backup.
    return {
      id: vm.id,
      vm,
      latest: backups && backups.length > 0 ? (backups[0] ?? null) : null,
      backupCount: backups?.length ?? 0,
    };
  });

  async function handleBackUpNow(options: BackUpNowOptions) {
    if (!backUpTarget || !projectId) return;
    const result = await api.backUpNow(projectId, backUpTarget.vm.id, options);
    if (result.error) {
      if (result.error.status === 504) {
        toast.info(
          'The backup is still running',
          `Proxmox has not finished backing up ${backUpTarget.vm.name} yet; the list refreshes when it does.`,
        );
      } else {
        toast.error('The backup failed', result.error.message);
        return; // Keep the dialog open so the action can be retried.
      }
    } else {
      toast.success('Backup finished', `${backUpTarget.vm.name} is backed up.`);
    }
    setBackUpTarget(null);
    await loadBackupLists();
  }

  async function handleRestore(volid: string) {
    if (!restoreTarget || !projectId) return;
    const result = await api.restoreBackup(projectId, restoreTarget.vm.id, volid);
    if (result.error) {
      if (result.error.status === 504) {
        toast.info(
          'The restore is still running',
          'The new Virtual Machine appears once Proxmox finishes.',
        );
      } else {
        toast.error('The restore failed', result.error.message);
        return; // Keep the dialog open so the action can be retried.
      }
    } else {
      toast.success('Restored as a new Virtual Machine', result.data.message);
    }
    setRestoreTarget(null);
    // A restore creates a Virtual Machine: reload the list and the backups.
    await loadShell();
  }

  async function handleSaveJob(request: BackupJobRequest): Promise<string | null> {
    const previousStorage = job?.storage ?? '';
    const result = await api.updateBackupJob(request);
    if (result.error) return result.error.message;
    setJob(result.data);
    toast.success('Backup job saved', 'The pool backup job is updated.');
    const fromJob = result.data.storage;
    // Follow the job's storage unless a different one was typed by hand.
    setStorage((current) =>
      current === previousStorage || current === '' ? fromJob ?? '' : current,
    );
    return null;
  }

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold text-fg">Backups</h1>
        <p className="text-sm text-fg-secondary">
          Backups of this project&apos;s Virtual Machines. Restore creates a new Virtual Machine;
          the original is never touched.
        </p>
      </div>

      <BackupJobCard job={job} loadError={jobError} loading={shellLoading} onSave={handleSaveJob} />

      <UncoveredVolumesWarning volumes={uncovered ?? []} />

      <TextField
        label="Backup storage"
        value={storage}
        onChange={setStorage}
        description="The Proxmox storage that holds backup files, e.g. backup-nfs. The backups load once it is set."
        className="max-w-sm"
      />

      {vmsError ? (
        <div
          role="alert"
          className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3"
        >
          <p className="text-sm font-medium text-fg">The Virtual Machines could not be loaded</p>
          <p className="text-sm text-fg-secondary">{vmsError}</p>
          <div>
            <Button variant="secondary" size="sm" onPress={() => void loadShell()}>
              Try again
            </Button>
          </div>
        </div>
      ) : (
        <>
          <BackupsTable
            rows={rows}
            isLoading={shellLoading || (loadingBackups && backupsByVm === null)}
            scheduleText={job ? cronToText(job.schedule) : null}
            onBackUpNow={setBackUpTarget}
            onRestore={setRestoreTarget}
          />
          {backupsError ? (
            <p role="alert" className="text-sm text-(--ui-danger)">
              Some backups could not be loaded: {backupsError}
            </p>
          ) : null}
        </>
      )}

      {backUpTarget ? (
        <BackUpNowDialog
          vmName={backUpTarget.vm.name}
          storage={storage}
          onClose={() => setBackUpTarget(null)}
          onSubmit={handleBackUpNow}
        />
      ) : null}
      {restoreTarget ? (
        <RestoreDialog
          vmName={restoreTarget.vm.name}
          backups={backupsByVm?.[restoreTarget.vm.id] ?? []}
          onClose={() => setRestoreTarget(null)}
          onSubmit={handleRestore}
        />
      ) : null}

      <Toaster />
    </div>
  );
}