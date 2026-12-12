// Project IP inventory and Virtual Machine attachment controls.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { toast } from '@/components/ui/toast';
import { useLiveRefresh } from '../../compute/virtual-machines/use-live-refresh';
import { AllocateIp } from './allocate-ip';
import { ipApi, type PublicIp } from './ip-api';

const phases: Record<string, string> = {
  pending: 'Pending', provisioning: 'Provisioning', ready: 'Ready',
  updating: 'Updating', error: 'Failed', deleting: 'Releasing',
};
const releasing = (row: PublicIp) => !!row.deleting_at || row.phase === 'deleting';

export function PublicIps({ projectId, machineId, canEdit = true }: {
  projectId: string;
  machineId?: string;
  canEdit?: boolean;
}) {
  const [inventory, setInventory] = useState<{
    rows: PublicIp[];
    machines: Awaited<ReturnType<typeof ipApi.machines>>;
  } | null>(null);
  const [loadError, setLoadError] = useState('');
  const [actionError, setActionError] = useState('');
  const [busy, setBusy] = useState(false);
  const [allocating, setAllocating] = useState(false);
  const [release, setRelease] = useState<PublicIp | null>(null);
  const sequence = useRef(0);

  const load = useCallback(async () => {
    const current = ++sequence.current;
    try {
      const [rows, machines] = await Promise.all([
        ipApi.list(projectId), machineId ? [] : ipApi.machines(projectId),
      ]);
      if (current !== sequence.current) return;
      setInventory({ rows, machines });
      setLoadError('');
    } catch (cause) {
      if (current !== sequence.current) return;
      setLoadError(cause instanceof Error ? cause.message : 'Could not load public IPs.');
    }
  }, [projectId, machineId]);

  useEffect(() => {
    // State is updated after the network request settles.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
    return () => { sequence.current += 1; };
  }, [load]);
  useLiveRefresh(() => void load());

  async function requested(action: () => Promise<void>, message: string) {
    setBusy(true);
    setActionError('');
    try {
      await action();
      toast.success(message);
      await load();
    } finally {
      setBusy(false);
    }
  }

  function changeAttachment(ipId: string, target: string | null) {
    void requested(() => ipApi.attach(projectId, ipId, target),
      target ? 'Attachment requested' : 'Detachment requested').catch((cause) => {
      setActionError(cause instanceof Error ? cause.message : 'Could not change the public IP attachment.');
    });
  }

  const disabled = !canEdit || busy || !!loadError;
  const rows = inventory?.rows ?? [];
  const machines = inventory?.machines ?? [];
  const available = rows.filter((row) => row.machineId === null && !releasing(row));
  const visible = machineId ? rows.filter((row) => row.machineId === machineId) : rows;
  const columns: DataTableColumn<PublicIp>[] = [
    { id: 'address', header: 'Address', isRowHeader: true, sortValue: (row) => row.address,
      cell: (row) => <span className="font-mono">{row.address}</span> },
    { id: 'status', header: 'Status', cell: (row) => <>
      <Badge tone={row.phase === 'error' ? 'danger' : row.phase === 'ready' ? 'success' : 'neutral'}>
        {releasing(row) ? 'Releasing' : phases[row.phase] ?? 'Unknown'}
      </Badge>
      {row.error_reason && <p className="mt-1 text-xs text-fg-secondary">{row.error_reason}</p>}
    </> },
    ...(!machineId ? [{
      id: 'target', header: 'Desired attachment', cell: (row: PublicIp) => row.machineId
        ? machines.find((machine) => machine.id === row.machineId)?.name ?? row.machineId
        : 'Unattached',
    }] : []),
    { id: 'actions', header: 'Actions', cell: (row) => releasing(row) ? null : (
      <div className="flex flex-wrap items-end gap-2">
        {row.machineId ? (
          <Button size="sm" variant="secondary" aria-label={`Detach ${row.address}`}
            isDisabled={disabled} onPress={() => changeAttachment(row.id, null)}>Detach</Button>
        ) : !machineId && machines.length > 0 && (
          <AttachSelect label={`Virtual Machine for ${row.address}`} options={machines}
            disabled={disabled} attach={(target) => changeAttachment(row.id, target)} />
        )}
        {!machineId && <Button size="sm" variant="secondary" aria-label={`Release ${row.address}`}
          isDisabled={disabled || row.machineId !== null} onPress={() => setRelease(row)}>Release</Button>}
      </div>
    ) },
  ];

  const Heading = machineId ? 'h2' : 'h1';
  return (
    <section aria-label="Public IPs" className="flex min-w-0 flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <Heading className={machineId ? 'text-base font-semibold text-fg' : 'text-2xl font-semibold text-fg'}>
          Public IPs
        </Heading>
        {!machineId && <Button isDisabled={disabled || !inventory} onPress={() => setAllocating(true)}>Allocate public IP</Button>}
      </div>
      {loadError ? (
        <div className="flex items-center gap-3">
          <p role="alert" className="text-sm text-(--ui-danger)">{loadError}</p>
          <Button size="sm" variant="secondary" onPress={() => void load()}>Retry</Button>
        </div>
      ) : <>
        {machineId && inventory && (available.length ? (
          <AttachSelect label="Unattached public IP" disabled={disabled}
            options={available.map((row) => ({ id: row.id, name: row.address }))}
            attach={(id) => changeAttachment(id, machineId)} />
        ) : <p className="text-sm text-fg-secondary">No unattached public IPs in this project.</p>)}
        {actionError && <p role="alert" className="text-sm text-(--ui-danger)">{actionError}</p>}
        <DataTable aria-label="Public IPs" columns={columns} rows={visible} isLoading={!inventory}
          emptyState={machineId ? { title: 'No public IPs assigned to this Virtual Machine' } :
            { title: 'No public IPs allocated', description: 'Allocate an address from an enabled IP pool.' }} />
      </>}
      {allocating && <AllocateIp onClose={() => setAllocating(false)}
        allocate={(poolId) => requested(() => ipApi.allocate(projectId, poolId), 'Allocation requested')} />}
      {release && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setRelease(null); }}
        title={`Release ${release.address}?`} description="The address will return to its pool when release completes."
        tone="danger" confirmName={release.address} confirmLabel="Release"
        onConfirm={() => requested(async () => {
          if (loadError || !available.some((row) => row.id === release.id)) {
            throw new Error('This address is no longer available to release.');
          }
          await ipApi.release(projectId, release.id);
        }, 'Release requested')} />}
    </section>
  );
}

function AttachSelect({ label, options, disabled, attach }: {
  label: string;
  options: { id: string; name: string }[];
  disabled: boolean;
  attach: (id: string) => void;
}) {
  const [selected, setSelected] = useState<string | null>(null);
  const target = options.find((option) => option.id === selected);
  return (
    <div className="flex flex-wrap items-end gap-2">
      <Select label={label} items={options} selectedKey={target?.id ?? null} isDisabled={disabled}
        onSelectionChange={(key) => setSelected(key === null ? null : String(key))}>
        {(option) => <SelectItem id={option.id}>{option.name}</SelectItem>}
      </Select>
      <Button size="sm" variant="secondary" isDisabled={disabled || !target}
        onPress={() => { if (target) attach(target.id); }}>Attach</Button>
    </div>
  );
}
