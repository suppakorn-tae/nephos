// Collects the name and options for taking or restoring a snapshot.

import { useId, useState, type FormEvent } from 'react';
import { Checkbox } from 'react-aria-components';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import type { CreateSnapshot } from './snapshot-api';

export function SnapshotNameDialog({ snapshotName, canIncludeMemory, onClose, onSubmit }: {
  snapshotName?: string;
  canIncludeMemory: boolean;
  onClose: () => void;
  onSubmit: (options: CreateSnapshot) => Promise<void>;
}) {
  const formId = useId();
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [memory, setMemory] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const restoring = snapshotName !== undefined;
  const valid = restoring
    ? /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(name)
    : /^[a-zA-Z][a-zA-Z0-9_-]{1,39}$/.test(name);

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!valid || pending) return;
    setPending(true);
    setError(null);
    try {
      await onSubmit({ name, description: description.trim() || null, vmstate: canIncludeMemory && memory });
      onClose();
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : 'The snapshot action failed.');
    } finally {
      setPending(false);
    }
  }

  return (
    <Modal isOpen size="sm" isDismissable={!pending} isKeyboardDismissDisabled={pending}
      onOpenChange={(open) => { if (!open && !pending) onClose(); }}
    >
      <Dialog title={restoring ? 'Restore as new' : 'Take snapshot'} hideCloseButton footer={
        <>
          <Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button>
          <Button variant="primary" type="submit" form={formId} isDisabled={!valid} isPending={pending}>
            {restoring ? 'Restore' : 'Take snapshot'}
          </Button>
        </>
      }>
        <form id={formId} onSubmit={submit} className="flex flex-col gap-4">
          {restoring ? <p>Create a new, stopped Virtual Machine from {snapshotName}. The source Virtual Machine stays unchanged.</p> : null}
          <TextField
            autoFocus
            autoComplete="off"
            isDisabled={pending}
            label={restoring ? 'New Virtual Machine name' : 'Snapshot name'}
            value={name}
            onChange={setName}
            description={restoring
              ? 'Up to 63 lowercase letters, digits or hyphens. Start and end with a letter or digit.'
              : '2–40 characters. Start with a letter, followed by letters, digits, hyphens or underscores.'}
          />
          {!restoring ? <TextField label="Description (optional)" value={description} onChange={setDescription} isDisabled={pending} /> : null}
          {!restoring && canIncludeMemory ? (
            <Checkbox isSelected={memory} onChange={setMemory} isDisabled={pending}
              className="group flex items-center gap-2 rounded-sm text-fg outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-2 data-[focus-visible]:outline-focus"
            >
              <span aria-hidden="true" className="flex size-4 items-center justify-center rounded-sm border border-border-strong group-data-[selected]:border-accent-text group-data-[selected]:text-accent-text">
                {memory ? '✓' : null}
              </span>
              Include memory (RAM)
            </Checkbox>
          ) : null}
          {error ? <p role="alert" className="text-(--ui-danger)">{error}</p> : null}
        </form>
      </Dialog>
    </Modal>
  );
}
