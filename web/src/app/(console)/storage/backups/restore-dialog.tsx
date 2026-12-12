// The "Restore as new" dialog (wireframe E7): pick one backup of the
// Virtual Machine and restore it as a NEW Virtual Machine. The API never
// overwrites the original, and the dialog says so.

'use client';

import { useId, useState, type FormEvent } from 'react';
import { Radio, RadioGroup } from 'react-aria-components';
import type { BackupView } from './backup-api';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Time } from '@/components/ui/time';
import { cn } from '@/components/ui/cn';
import { formatBytes } from '@/lib/format';

export interface RestoreDialogProps {
  vmName: string;
  /** The Virtual Machine's backups, newest first (the API's order). */
  backups: readonly BackupView[];
  onClose: () => void;
  /** Sends the restore; the parent unmounts the dialog when it is done. */
  onSubmit: (volid: string) => Promise<void>;
}

export function RestoreDialog({ vmName, backups, onClose, onSubmit }: RestoreDialogProps) {
  const formId = useId();
  // The API lists newest first; offer the newest one preselected.
  const [selected, setSelected] = useState(backups[0]?.volid ?? '');
  const [pending, setPending] = useState(false);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (pending || !selected) return;
    setPending(true);
    try {
      await onSubmit(selected);
    } finally {
      setPending(false);
    }
  }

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
        title={`Restore ${vmName}`}
        hideCloseButton
        footer={
          <>
            <Button variant="ghost" onPress={onClose} isDisabled={pending}>
              Cancel
            </Button>
            <Button type="submit" form={formId} variant="primary" isPending={pending}>
              Restore
            </Button>
          </>
        }
      >
        <form id={formId} onSubmit={handleSubmit} className="flex flex-col gap-4">
          <p>
            Restore never overwrites the original. This creates a new Virtual Machine from the
            backup, at its own Virtual Machine ID; {vmName} keeps running.
          </p>
          <RadioGroup
            aria-label="Backup to restore"
            value={selected}
            onChange={(key) => {
              if (typeof key === 'string') setSelected(key);
            }}
            className="flex flex-col gap-2"
          >
            {backups.map((backup) => {
              const at = backup.started_at ?? backup.finished_at;
              return (
                <Radio
                  key={backup.volid}
                  value={backup.volid}
                  className={cn(
                    'flex cursor-pointer items-start gap-3 rounded-sm border border-border px-3 py-2.5 text-sm text-fg outline-none',
                    'data-[selected]:border-accent-text data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
                  )}
                >
                  {({ isSelected }) => (
                    <>
                      <span
                        aria-hidden="true"
                        className={cn(
                          'mt-0.5 flex size-4 shrink-0 items-center justify-center rounded-full border-2',
                          isSelected ? 'border-accent-text' : 'border-border-strong',
                        )}
                      >
                        {isSelected ? (
                          <span className="size-2 rounded-full bg-accent-text" />
                        ) : null}
                      </span>
                      <span className="flex min-w-0 flex-col gap-0.5">
                        <span className="font-medium">
                          {at ? <Time value={at} /> : 'Unknown time'}
                          {backup.size_bytes != null ? (
                            <span className="text-fg-muted"> · {formatBytes(backup.size_bytes)}</span>
                          ) : null}
                        </span>
                        <span className="truncate font-mono text-xs text-fg-muted">
                          {backup.volid}
                        </span>
                      </span>
                    </>
                  )}
                </Radio>
              );
            })}
          </RadioGroup>
        </form>
      </Dialog>
    </Modal>
  );
}