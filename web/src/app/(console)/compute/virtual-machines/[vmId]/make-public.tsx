// Dialog for publishing one port on a Virtual Machine.

'use client';

import { useId, useState, type FormEvent } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import { routeApi } from '../../../networking/public-endpoints/route-api';

interface Props {
  projectId: string;
  projectName: string;
  machineId: string;
  machineName: string;
  disabled: boolean;
}

export function MakePublic(props: Props) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button variant="secondary" size="sm" isDisabled={props.disabled} onPress={() => setOpen(true)}>
        Make public
      </Button>
      {open ? <PublishDialog {...props} close={() => setOpen(false)} /> : null}
    </>
  );
}

function PublishDialog({ projectId, projectName, machineId, machineName, disabled, close }: Props & { close: () => void }) {
  const formId = useId();
  const [port, setPort] = useState('');
  const [hostname, setHostname] = useState('');
  const [portError, setPortError] = useState(false);
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (pending || disabled) return;
    const number = Number(port);
    if (!/^\d+$/.test(port) || number < 1 || number > 65535) {
      setPortError(true);
      return;
    }
    setPending(true);
    setError('');
    try {
      await routeApi.publish(projectId, machineId, number, hostname.trim());
      toast.success('Publication requested', 'Check Networking → Public Endpoints for status.');
      close();
    } catch (cause) {
      setError(cause instanceof Error && !(cause instanceof TypeError) ? cause.message : 'Could not reach the Nephos API.');
    } finally {
      setPending(false);
    }
  }

  return (
    <Modal
      isOpen
      onOpenChange={(open) => { if (!open && !pending) close(); }}
      isDismissable={!pending}
      isKeyboardDismissDisabled={pending}
      size="sm"
    >
      <Dialog
        title="Make public"
        hideCloseButton
        footer={
          <>
            <Button variant="secondary" onPress={close} isDisabled={pending}>Cancel</Button>
            <Button type="submit" form={formId} isPending={pending} isDisabled={disabled}>Publish route</Button>
          </>
        }
      >
        <form id={formId} onSubmit={submit} noValidate className="flex flex-col gap-4">
          <p>Expose a port on {machineName} to the internet.</p>
          <TextField
            label="Port"
            inputMode="numeric"
            value={port}
            onChange={(value) => { setPort(value); setPortError(false); setError(''); }}
            isRequired
            isDisabled={pending}
            isInvalid={portError}
            errorMessage="Enter a whole number from 1 to 65535."
            placeholder="8080"
            autoFocus
          />
          <TextField
            label="Hostname (optional)"
            description={`Leave blank to use ${machineName}-${projectName}.<apps-domain>.`}
            value={hostname}
            onChange={(value) => { setHostname(value); setError(''); }}
            autoComplete="off"
            isDisabled={pending}
          />
          {error ? <p role="alert" className="text-(--ui-danger)">{error}</p> : null}
        </form>
      </Dialog>
    </Modal>
  );
}
