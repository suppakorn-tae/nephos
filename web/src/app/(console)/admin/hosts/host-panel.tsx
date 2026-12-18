// Side panel for editing a host's placement limits, maintenance state and exit-node priority.
'use client';

import { useId, useState, type FormEvent } from 'react';
import { Modal, ModalOverlay, Switch } from 'react-aria-components';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Dialog } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { formatMiB } from '@/lib/format/bytes';
import { ExitNodeFields, parseExitPriority } from './exit-node-fields';

type Host = components['schemas']['HostCapacityView'];

export function HostPanel({ host, onClose, onSaved }: {
  host: Host; onClose: () => void; onSaved: () => void;
}) {
  const formId = useId();
  const [ratio, setRatio] = useState(String(host.cpu_overcommit_ratio));
  const [threads, setThreads] = useState(String(host.cpu_thread_limit));
  const [memory, setMemory] = useState(String(host.memory_capacity_mib / 1024));
  const [maintenance, setMaintenance] = useState(host.maintenance);
  const marked = host.exit_priority ?? null;
  const [exitNode, setExitNode] = useState(marked !== null);
  const [priority, setPriority] = useState(String(marked ?? 100));
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const threadLimit = Number(threads);
  const cpuRatio = Number(ratio);
  const memoryLimit = Math.round(Number(memory) * 1024);
  const validThreads = Number.isInteger(threadLimit);
  const validRatio = Number.isFinite(cpuRatio);
  const exitPriority = exitNode ? parseExitPriority(priority) : null;
  const exitChanged = exitNode ? exitPriority !== marked : marked !== null;
  const valid = ratio.trim() && threads.trim() && memory.trim() &&
    validThreads && validRatio && Number.isFinite(memoryLimit) && (!exitNode || exitPriority !== null);
  const lowest = validThreads && threadLimit > 0
    ? Math.max(100, Math.ceil(host.vcpu_used * 100 / threadLimit)) / 100
    : null;
  const preview = lowest !== null && ratio.trim() && validRatio
    ? Math.floor(threadLimit * Math.round(cpuRatio * 100) / 100)
    : null;
  const changed = cpuRatio !== host.cpu_overcommit_ratio || threadLimit !== host.cpu_thread_limit ||
    memoryLimit !== host.memory_capacity_mib || maintenance !== host.maintenance || exitChanged;

  async function save(event: FormEvent) {
    event.preventDefault();
    if (!valid || !changed || pending) return;
    const body: components['schemas']['UpdateHostRequest'] = {};
    if (cpuRatio !== host.cpu_overcommit_ratio) body.cpu_overcommit_ratio = cpuRatio;
    if (threadLimit !== host.cpu_thread_limit) body.cpu_thread_limit = threadLimit;
    if (memoryLimit !== host.memory_capacity_mib) body.memory_limit_mib = memoryLimit;
    if (maintenance !== host.maintenance) body.maintenance = maintenance;
    setPending(true);
    setError('');
    try {
      const client = createNephosClient({ baseUrl: window.location.origin });
      const params = { params: { path: { id: host.id } } };
      if (Object.keys(body).length > 0) {
        const { error, response } = await client.PATCH('/api/admin/hosts/{id}', { ...params, body });
        if (!response.ok) {
          setError(error?.error ?? 'Could not save host settings.');
          return;
        }
      }
      if (exitChanged) {
        const { error, response } = exitPriority === null
          ? await client.DELETE('/api/admin/hosts/{id}/exit-priority', params)
          : await client.PUT('/api/admin/hosts/{id}/exit-priority', { ...params, body: { exit_priority: exitPriority } });
        if (!response.ok) {
          setError(error?.error ?? 'Could not save the exit node setting.');
          return;
        }
      }
      onSaved();
    } catch {
      setError('Could not save host settings. Try again.');
    } finally {
      setPending(false);
    }
  }

  return (
    <ModalOverlay isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }}
      isDismissable={!pending} isKeyboardDismissDisabled={pending}
      className="fixed inset-0 z-50 flex justify-end bg-(--ui-overlay)">
      <Modal className="h-full w-full max-w-lg overflow-y-auto border-l border-border-2 bg-layer text-fg shadow-(--ui-shadow)">
        <Dialog title={`Host ${host.name}`} hideCloseButton={pending} footer={
          <>
            <Button variant="secondary" isDisabled={pending} onPress={onClose}>Cancel</Button>
            <Button type="submit" form={formId} isDisabled={!valid || !changed} isPending={pending}>Save</Button>
          </>
        }>
          <form id={formId} onSubmit={save} className="flex flex-col gap-5">
            <div>
              <TextField label="CPU overcommit ratio" value={ratio} onChange={setRatio} inputMode="decimal"
                isDisabled={pending} />
              <div aria-live="polite" className="mt-2 grid gap-1 text-sm text-fg-muted">
                {preview !== null && <p>{threadLimit} threads × {cpuRatio} = {preview} vCPU</p>}
                <p>{host.vcpu_used} vCPU given out</p>
                {lowest !== null && <p>Lowest allowed now: {lowest.toFixed(2)}×</p>}
              </div>
            </div>
            <TextField label="Nephos may use (threads)" value={threads} onChange={setThreads} inputMode="numeric"
              description={`Of ${host.cpu_threads} hardware threads. Defaults to all threads.`} isDisabled={pending} />
            <div className="grid gap-2">
              <TextField label="Nephos may use (GiB memory)" value={memory} onChange={setMemory} inputMode="decimal"
                description={`Of ${formatMiB(host.memory_mib, { unit: 'GiB', maxFractionDigits: 3 })} total. Defaults to total minus 4 GiB.`}
                isDisabled={pending} />
              <p className="text-fg-muted">The rest is left to Proxmox, ZFS/Ceph and Virtual Machines Nephos does not manage.</p>
            </div>
            <div className="grid gap-2 border-t border-border pt-4">
              <Switch isSelected={!maintenance} onChange={(enabled) => setMaintenance(!enabled)}
                aria-label="Accept new Virtual Machines" aria-describedby={`${formId}-maintenance`} isDisabled={pending}
                className="group flex w-fit items-center gap-3 rounded-sm font-medium text-fg outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-4 data-[focus-visible]:outline-(--ui-btn) data-[disabled]:opacity-50">
                <span aria-hidden="true"
                  className="flex h-6 w-11 items-center rounded-full border border-border-strong bg-layer-3 px-0.5 group-data-[selected]:border-transparent group-data-[selected]:bg-(--ui-btn)">
                  <span className="size-4 rounded-full bg-fg-muted group-data-[selected]:translate-x-5 group-data-[selected]:bg-white" />
                </span>
                {maintenance ? 'Draining' : 'Accepting'}
              </Switch>
              <p id={`${formId}-maintenance`} className="text-fg-muted">Existing machines keep running.</p>
            </div>
            <ExitNodeFields id={formId} enabled={exitNode} onEnabledChange={setExitNode} priority={priority}
              onPriorityChange={setPriority} isDisabled={pending} />
            {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
          </form>
        </Dialog>
      </Modal>
    </ModalOverlay>
  );
}
