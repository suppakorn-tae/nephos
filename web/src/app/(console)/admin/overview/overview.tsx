// Platform counts, host capacity, and usage across projects.

'use client';

import { useState } from 'react';
import { Button } from '@/components/ui/button';
import { QuotaDialog } from './quota-dialog';
import { ProgressBar } from 'react-aria-components';
import type { components } from '@/api/schema';
import { Badge } from '@/components/ui/badge';
import { cn } from '@/components/ui/cn';
import { StatusWarningIcon } from '@/components/ui/icons';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { formatGiB, formatMiB } from '@/lib/format/bytes';

type OverviewView = components['schemas']['OverviewView'];
type HostCapacity = components['schemas']['HostCapacityView'];
type ProjectUsage = components['schemas']['ProjectUsageView'];

const capacityNumber = new Intl.NumberFormat('en-US', { maximumFractionDigits: 3 });

function CapacityBar({
  label,
  used,
  capacity,
  memory = false,
}: {
  label: string;
  used: number;
  capacity: number;
  memory?: boolean;
}) {
  const percent = capacity > 0 ? (used / capacity) * 100 : used > 0 ? 100 : 0;
  const warning = percent >= 85;
  const text = memory
    ? `${capacityNumber.format(used / 1024)} of ${capacityNumber.format(capacity / 1024)} GiB`
    : `${used} of ${capacity}`;

  return (
    <ProgressBar
      aria-label={label}
      value={Math.min(percent, 100)}
      valueLabel={warning ? `${text}, high usage` : text}
      className="flex min-w-28 flex-col gap-1.5"
    >
      {({ percentage }) => (
        <>
          <span className="flex items-center justify-end gap-1 whitespace-nowrap">
            {warning && <StatusWarningIcon className="text-(--ui-warning)" />}
            {text}
          </span>
          <div className="h-1.5 overflow-hidden rounded-full bg-layer-3">
            <div
              className={cn('h-full rounded-full', warning ? 'bg-(--ui-warning)' : 'bg-(--ui-btn)')}
              style={{ width: `${percentage}%` }}
            />
          </div>
        </>
      )}
    </ProgressBar>
  );
}

const hostColumns: DataTableColumn<HostCapacity>[] = [
  { id: 'name', header: 'Host', cell: (row) => row.name, isRowHeader: true },
  {
    id: 'status',
    header: 'Status',
    cell: (row) => (
      <Badge tone={row.maintenance ? 'warning' : 'success'}>
        {row.maintenance ? 'Maintenance' : 'Accepting'}
      </Badge>
    ),
  },
  {
    id: 'vcpu',
    header: 'vCPU',
    align: 'end',
    cell: (row) => (
      <CapacityBar label="vCPU" used={row.vcpu_used} capacity={row.vcpu_capacity} />
    ),
  },
  {
    id: 'memory',
    header: 'Memory',
    align: 'end',
    cell: (row) => (
      <CapacityBar
        label="Memory"
        used={row.memory_used_mib}
        capacity={row.memory_capacity_mib}
        memory
      />
    ),
  },
];

function quotaUsage(used: string | number, max: string | number | null | undefined) {
  return <span className="whitespace-nowrap">{max == null ? used : `${used} / ${max}`}</span>;
}

const projectColumns: DataTableColumn<ProjectUsage>[] = [
  { id: 'name', header: 'Project', cell: (row) => row.name, isRowHeader: true },
  { id: 'vms', header: 'Virtual Machines', align: 'end', cell: (row) => row.vms },
  {
    id: 'vcpu',
    header: 'vCPU',
    align: 'end',
    cell: (row) => quotaUsage(row.vcpu, row.quota?.max_vcpu),
  },
  {
    id: 'memory',
    header: 'Memory',
    align: 'end',
    cell: (row) => quotaUsage(
      formatMiB(row.memory_mib),
      row.quota?.max_memory_mib == null ? null : formatMiB(row.quota.max_memory_mib),
    ),
  },
  {
    id: 'disk',
    header: 'Disk',
    align: 'end',
    cell: (row) => quotaUsage(
      formatGiB(row.disk_gib),
      row.quota?.max_disk_gib == null ? null : formatGiB(row.quota.max_disk_gib),
    ),
  },
  {
    id: 'vpcs',
    header: 'VPCs',
    align: 'end',
    cell: (row) => quotaUsage(row.vpcs, row.quota?.max_vpcs),
  },
];

function CountsAndHosts({ overview }: { overview: OverviewView }) {
  const { hosts, vms, subnet_slots: slots } = overview;
  const stats = [
    { label: 'Projects', value: overview.projects },
    {
      label: 'Virtual Machines',
      value: vms.total,
      detail: `${vms.running} running · ${vms.stopped} stopped · ${vms.other} other`,
    },
    { label: 'VPCs', value: overview.vpcs },
    { label: 'Subnets', value: `${slots.used} of ${slots.total}`, detail: `${slots.free} /24s left` },
    { label: 'Gateways', value: overview.gateways },
  ];

  return (
    <>
      <p className="-mt-4 text-sm text-fg-muted">
        {hosts.length} hosts · {overview.projects} projects · {vms.total} Virtual Machines
      </p>
      <dl className="grid gap-4 sm:grid-cols-2 lg:grid-cols-5">
        {stats.map(({ label, value, detail }) => (
          <div key={label} className="rounded-sm border border-border bg-layer p-4">
            <dt className="text-sm font-medium text-fg-secondary">{label}</dt>
            <dd className="mt-1 text-xl font-semibold tabular-nums text-fg">{value}</dd>
            {detail && <dd className="mt-1 text-xs text-fg-muted">{detail}</dd>}
          </div>
        ))}
      </dl>
      <section aria-labelledby="admin-hosts" className="flex min-w-0 flex-col gap-3">
        <h2 id="admin-hosts" className="text-lg font-semibold text-fg">Hosts</h2>
        <DataTable
          aria-label="Hosts"
          columns={hostColumns}
          rows={hosts}
          emptyState={{ title: 'No hosts' }}
        />
      </section>
    </>
  );
}

function OverviewError({ message }: { message: string }) {
  return (
    <p role="alert" className="rounded-sm border border-border bg-layer-2 px-4 py-3 text-sm text-fg">
      {message}
    </p>
  );
}

export function Overview({
  overview,
  projects,
}: {
  overview: OverviewView | undefined;
  projects: ProjectUsage[] | undefined;
}) {
  const [selected, setSelected] = useState<ProjectUsage | null>(null);
  const [updates, setUpdates] = useState<Record<string, ProjectUsage>>({});
  const columns: DataTableColumn<ProjectUsage>[] = [...projectColumns, {
    id: 'actions', header: 'Actions', cell: (row) => (
      <Button variant="secondary" onPress={() => setSelected(row)} aria-label={`Edit quota for ${row.name}`}>Edit quota</Button>
    ),
  }];
  return (
    <>
      {selected && <QuotaDialog project={selected} onClose={() => setSelected(null)} onSaved={(updated) => setUpdates((previous) => ({ ...previous, [updated.id]: updated }))} />}
      {overview ? (
        <CountsAndHosts overview={overview} />
      ) : (
        <OverviewError message="Platform counts and host capacity could not be loaded." />
      )}
      <section aria-labelledby="admin-projects" className="flex min-w-0 flex-col gap-3">
        <h2 id="admin-projects" className="text-lg font-semibold text-fg">Projects</h2>
        {projects ? (
          <DataTable
            aria-label="Projects"
            columns={columns}
            rows={projects.map((project) => updates[project.id] ?? project)}
            emptyState={{ title: 'No projects' }}
          />
        ) : (
          <OverviewError message="Project usage could not be loaded." />
        )}
      </section>
    </>
  );
}
