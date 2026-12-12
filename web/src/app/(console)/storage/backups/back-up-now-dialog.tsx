// The "Back up now" dialog (wireframe E6): where to write the backup and
// which vzdump mode to use, for one Virtual Machine. The parent mounts it
// only while it is open, so its fields start from the page's current values.

'use client';

import { useId, useState, type FormEvent } from 'react';
import type { BackUpNowOptions } from './backup-api';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';

/** The modes Proxmox accepts (the API refuses anything else with a 422). */
const MODES = [
  { value: 'default', label: 'Proxmox default', description: 'Let Proxmox choose the mode.' },
  {
    value: 'snapshot',
    label: 'snapshot',
    description: 'The Virtual Machine keeps running during the backup.',
  },
  {
    value: 'suspend',
    label: 'suspend',
    description: 'The Virtual Machine is suspended (paused) during the backup.',
  },
  {
    value: 'stop',
    label: 'stop',
    description: 'The Virtual Machine is stopped during the backup, then started again.',
  },
] as const;

export interface BackUpNowDialogProps {
  vmName: string;
  /** The storage to prefill, from the page's storage field or the job. */
  storage: string;
  onClose: () => void;
  /** Sends the request; the parent unmounts the dialog when it is done. */
  onSubmit: (options: BackUpNowOptions) => Promise<void>;
}

export function BackUpNowDialog({ vmName, storage, onClose, onSubmit }: BackUpNowDialogProps) {
  const formId = useId();
  const [storageValue, setStorageValue] = useState(storage);
  const [mode, setMode] = useState<string>('default');
  const [pending, setPending] = useState(false);
  const [storageError, setStorageError] = useState<string | undefined>(undefined);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (pending) return;
    const trimmed = storageValue.trim();
    if (!trimmed) {
      setStorageError('Enter the backup storage to write to, e.g. backup-nfs.');
      return;
    }
    setStorageError(undefined);
    setPending(true);
    try {
      await onSubmit({ storage: trimmed, ...(mode !== 'default' ? { mode } : {}) });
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
        title={`Back up ${vmName} now`}
        hideCloseButton
        footer={
          <>
            <Button variant="ghost" onPress={onClose} isDisabled={pending}>
              Cancel
            </Button>
            <Button type="submit" form={formId} variant="primary" isPending={pending}>
              Back up now
            </Button>
          </>
        }
      >
        <form id={formId} onSubmit={handleSubmit} className="flex flex-col gap-4">
          <p>
            Proxmox runs one backup task for {vmName}; Nephos records the file when the task
            finishes. The Virtual Machine itself is not changed.
          </p>
          <TextField
            label="Backup storage"
            value={storageValue}
            onChange={setStorageValue}
            description="The Proxmox storage that holds backup files, e.g. backup-nfs."
            isInvalid={storageError !== undefined}
            errorMessage={storageError}
            autoFocus
          />
          <Select
            label="Backup mode"
            description="How the backup runs. The default leaves the choice to Proxmox."
            selectedKey={mode}
            onSelectionChange={(key) => setMode(typeof key === 'string' ? key : 'default')}
            items={MODES}
          >
            {(item) => (
              <SelectItem id={item.value} textValue={item.label} description={item.description}>
                {item.label}
              </SelectItem>
            )}
          </Select>
        </form>
      </Dialog>
    </Modal>
  );
}