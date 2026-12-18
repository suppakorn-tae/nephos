// Host capacity table and selection for the edit panel.
'use client';

import { useRouter } from 'next/navigation';
import { useState } from 'react';
import { ProgressBar } from 'react-aria-components';
import type { components } from '@/api/schema';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { cn } from '@/components/ui/cn';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { HostPanel } from './host-panel';

type Host = components['schemas']['HostCapacityView'];
const number = new Intl.NumberFormat('en-US', { maximumFractionDigits: 3 });

function CapacityBar({ label, used, capacity, memory = false }: {
  label: string; used: number; capacity: number; memory?: boolean;
}) {
  const percent = capacity ? used / capacity * 100 : used > 0 ? 100 : 0;
  const text = memory
    ? `${number.format(used / 1024)} of ${number.format(capacity / 1024)} GiB`
    : `${used} of ${capacity}`;
  const high = percent >= 85;
  return (
    <ProgressBar aria-label={label} value={Math.min(100, percent)}
      valueLabel={high ? `${text}, high usage` : text} className="grid min-w-28 gap-1.5">
      {({ percentage }) => (
        <>
          <span className="whitespace-nowrap tabular-nums">{text}</span>
          <span className="h-1.5 overflow-hidden rounded-full bg-layer-3">
            <span className={cn('block h-full rounded-full', high ? 'bg-(--ui-warning)' : 'bg-(--ui-btn)')}
              style={{ width: `${percentage}%` }} />
          </span>
        </>
      )}
    </ProgressBar>
  );
}

export function HostsTable({ hosts }: { hosts: Host[] }) {
  const router = useRouter();
  const [selected, setSelected] = useState<Host | null>(null);
  const columns: DataTableColumn<Host>[] = [
    { id: 'name', header: 'Host', isRowHeader: true, cell: (host) => host.name },
    { id: 'status', header: 'Status', cell: (host) => (
      <Badge tone={host.maintenance ? 'warning' : 'success'}>
        {host.maintenance ? 'Draining' : 'Accepting'}
      </Badge>
    ) },
    { id: 'exit', header: 'Exit node', cell: (host) => (
      host.exit_priority == null ? 'No' : `Priority ${host.exit_priority}`
    ) },
    { id: 'vcpu', header: 'vCPU given out', cell: (host) => (
      <CapacityBar label={`vCPU for ${host.name}`} used={host.vcpu_used} capacity={host.vcpu_capacity} />
    ) },
    { id: 'ratio', header: 'CPU ratio', cell: (host) => `${host.cpu_overcommit_ratio}×` },
    { id: 'memory', header: 'Memory', cell: (host) => (
      <CapacityBar label={`Memory for ${host.name}`} used={host.memory_used_mib}
        capacity={host.memory_capacity_mib} memory />
    ) },
    { id: 'actions', header: 'Actions', align: 'end', cell: (host) => (
      <Button variant="secondary" size="sm" aria-label={`Edit ${host.name}`} onPress={() => setSelected(host)}>
        Edit
      </Button>
    ) },
  ];
  return (
    <>
      <DataTable aria-label="Hosts" columns={columns} rows={hosts} emptyState={{ title: 'No hosts' }} />
      {selected && <HostPanel host={selected} onClose={() => setSelected(null)} onSaved={() => {
        setSelected(null);
        router.refresh();
      }} />}
    </>
  );
}
