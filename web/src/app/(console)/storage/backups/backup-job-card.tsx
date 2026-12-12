// The administrator view of the pool backup job (wireframe E6 + note 1):
// the schedule summary, and an edit dialog for the job's four fields.
// Members (403 from the API) see only that the schedule is set by admins.

'use client';

import { useId, useState, type FormEvent } from 'react';
import { Checkbox } from 'react-aria-components';
import type { BackupJobRequest, BackupJobView } from './backup-api';
import { cronToText, jobSummary } from './cron-text';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { cn, focusRing } from '@/components/ui/cn';
import { Dialog, Modal } from '@/components/ui/dialog';
import { CheckIcon } from '@/components/ui/icons';
import { NumberField, TextField } from '@/components/ui/text-field';

export interface BackupJobCardProps {
  /** The job as the API returned it; `null` when the caller is not an admin. */
  job: BackupJobView | null;
  /** A load error that is not a 403, in user words; `null` when none. */
  loadError: string | null;
  /** True until the first answer arrives, so admins do not see the member note. */
  loading: boolean;
  /** Sends the edit; resolves to an error message to show, or `null` on success. */
  onSave: (job: BackupJobRequest) => Promise<string | null>;
}

export function BackupJobCard({ job, loadError, loading, onSave }: BackupJobCardProps) {
  const [editing, setEditing] = useState(false);

  if (loading) {
    return <p className="text-sm text-fg-muted">Loading the backup job…</p>;
  }
  if (loadError) {
    return (
      <p role="alert" className="text-sm text-(--ui-danger)">
        The backup job could not be loaded: {loadError}
      </p>
    );
  }
  if (!job) {
    return (
      <p className="text-sm text-fg-muted">
        The backup schedule is set by administrators; you can back up now and restore.
      </p>
    );
  }

  return (
    <section
      aria-label="Pool backup job"
      className="flex flex-wrap items-center justify-between gap-3 rounded-sm border border-border bg-layer px-4 py-3"
    >
      <div className="flex flex-col gap-1">
        <div className="flex items-center gap-2">
          <h2 className="text-sm font-semibold text-fg">Pool backup job</h2>
          {job.is_default ? <Badge tone="neutral">Default</Badge> : null}
          {job.enabled ? null : <Badge tone="warning">Paused</Badge>}
        </div>
        <p className="text-sm text-fg-secondary">
          {jobSummary(job.schedule, job.retention, job.storage)}
        </p>
      </div>
      <Button variant="secondary" size="sm" onPress={() => setEditing(true)}>
        Edit job
      </Button>
      {editing ? (
        <BackupJobDialog
          job={job}
          onClose={() => setEditing(false)}
          onSave={onSave}
        />
      ) : null}
    </section>
  );
}

interface BackupJobDialogProps {
  job: BackupJobView;
  onClose: () => void;
  onSave: (job: BackupJobRequest) => Promise<string | null>;
}

function BackupJobDialog({ job, onClose, onSave }: BackupJobDialogProps) {
  const formId = useId();
  const [schedule, setSchedule] = useState(job.schedule);
  const [retention, setRetention] = useState<number>(job.retention);
  const [storage, setStorage] = useState(job.storage ?? '');
  const [enabled, setEnabled] = useState(job.enabled);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (pending) return;
    // Validate here, not with native `required`: the message stays in the
    // console's words and shows in the dialog, not the browser's tooltip.
    const trimmedSchedule = schedule.trim();
    const trimmedStorage = storage.trim();
    if (!trimmedSchedule) {
      setError('Enter the schedule as a cron expression, e.g. 0 3 * * 0.');
      return;
    }
    if (!trimmedStorage) {
      setError('Enter the storage the job writes to, e.g. backup-nfs.');
      return;
    }
    if (!Number.isFinite(retention) || retention < 1) {
      setError('Keep at least one backup.');
      return;
    }
    setPending(true);
    setError(null);
    const message = await onSave({
      schedule: trimmedSchedule,
      retention: Math.round(retention),
      storage: trimmedStorage,
      enabled,
    });
    setPending(false);
    if (message) setError(message);
    else onClose();
  }

  const scheduleText = cronToText(schedule.trim());

  return (
    <Modal
      isOpen
      onOpenChange={(next) => {
        if (!next && !pending) onClose();
      }}
      isDismissable={!pending}
      isKeyboardDismissDisabled={pending}
    >
      <Dialog
        title="Edit the pool backup job"
        hideCloseButton
        footer={
          <>
            <Button variant="ghost" onPress={onClose} isDisabled={pending}>
              Cancel
            </Button>
            <Button type="submit" form={formId} variant="primary" isPending={pending}>
              Save job
            </Button>
          </>
        }
      >
        <form id={formId} onSubmit={handleSubmit} className="flex flex-col gap-4">
          <p>
            The job backs up every Virtual Machine in the pool on its schedule. Saving applies the
            job to Proxmox once; the schedule keeps Nephos&apos; record of it.
          </p>
          <TextField
            label="Schedule"
            value={schedule}
            onChange={setSchedule}
            description={
              scheduleText !== schedule.trim()
                ? scheduleText
                : 'Five-field cron expression, e.g. 0 3 * * 0 — weekly on Sunday at 03:00.'
            }
          />
          <NumberField
            label="Keep"
            description="How many backups to keep, at least one."
            value={retention}
            onChange={(value) => setRetention(value)}
            minValue={1}
            step={1}
          />
          <TextField
            label="Storage"
            value={storage}
            onChange={setStorage}
            description="The Proxmox storage the job writes to, e.g. backup-nfs."
          />
          <Checkbox
            isSelected={enabled}
            onChange={setEnabled}
            className={cn(
              'group flex cursor-pointer items-center gap-3 text-sm text-fg',
              focusRing,
            )}
          >
            <span
              aria-hidden="true"
              className={cn(
                'flex size-4 shrink-0 items-center justify-center rounded-[3px] border-2 border-border-strong',
                'group-data-[selected]:border-accent-text group-data-[selected]:bg-accent-text',
              )}
            >
              <CheckIcon className="size-3 text-layer opacity-0 group-data-[selected]:opacity-100" />
            </span>
            Run the job on its schedule
          </Checkbox>
          {error ? (
            <p role="alert" className="text-sm text-(--ui-danger)">
              {error}
            </p>
          ) : null}
        </form>
      </Dialog>
    </Modal>
  );
}