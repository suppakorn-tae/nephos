// The Backups table (wireframe E6): one row per Virtual Machine with its
// latest backup, the schedule and the two row actions — back up now and
// restore as new.

import Link from 'next/link';
import type { BackupView, ResourceView } from './backup-api';
import { Button } from '@/components/ui/button';
import { DataTable, type DataTableColumn, type EmptyStateProps } from '@/components/ui/table';
import { Time } from '@/components/ui/time';
import { formatBytes } from '@/lib/format';

/** One table row: a Virtual Machine and the state of its backups. */
export interface VmBackupRow {
  /** The row key and the Virtual Machine's id (the table sorts by it). */
  readonly id: string;
  readonly vm: ResourceView;
  /** The newest backup, or `null` when the Virtual Machine has none. */
  readonly latest: BackupView | null;
  /** How many backups exist (the restore dialog offers them). */
  readonly backupCount: number;
}

export interface BackupsTableProps {
  rows: readonly VmBackupRow[];
  isLoading: boolean;
  /** Plain words for the pool job's schedule; `null` when unknown. */
  scheduleText: string | null;
  onBackUpNow: (row: VmBackupRow) => void;
  onRestore: (row: VmBackupRow) => void;
}

function vmHref(id: string): string {
  return `/compute/virtual-machines/${encodeURIComponent(id)}`;
}

const dash = <span className="text-fg-muted">—</span>;

export function BackupsTable({
  rows,
  isLoading,
  scheduleText,
  onBackUpNow,
  onRestore,
}: BackupsTableProps) {
  const columns: DataTableColumn<VmBackupRow>[] = [
    {
      id: 'name',
      header: 'Virtual Machine',
      isRowHeader: true,
      cell: (row) => (
        <Link
          href={vmHref(row.vm.id)}
          className="font-medium text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          {row.vm.name}
        </Link>
      ),
      sortValue: (row) => row.vm.name,
    },
    {
      id: 'last',
      header: 'Last backup',
      cell: (row) => {
        const at = row.latest?.started_at ?? row.latest?.finished_at;
        return at ? <Time value={at} /> : dash;
      },
      sortValue: (row) => row.latest?.started_at ?? row.latest?.finished_at ?? null,
    },
    {
      id: 'size',
      header: 'Size',
      align: 'end',
      cell: (row) =>
        row.latest?.size_bytes != null ? formatBytes(row.latest.size_bytes) : dash,
      sortValue: (row) => row.latest?.size_bytes ?? null,
    },
    {
      id: 'schedule',
      header: 'Schedule',
      cell: () => (scheduleText ? scheduleText : dash),
      sortValue: () => scheduleText,
    },
    {
      id: 'actions',
      header: 'Actions',
      cell: (row) => (
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="secondary"
            size="sm"
            aria-label={`Back up now — ${row.vm.name}`}
            onPress={() => onBackUpNow(row)}
          >
            Back up now
          </Button>
          {row.backupCount > 0 ? (
            <Button
              variant="secondary"
              size="sm"
              aria-label={`Restore as new… — ${row.vm.name}`}
              onPress={() => onRestore(row)}
            >
              Restore as new…
            </Button>
          ) : null}
        </div>
      ),
    },
  ];

  const empty: EmptyStateProps = {
    title: 'This project has no Virtual Machines yet',
    description:
      'Backups belong to a Virtual Machine. Create one and its backups will show up here.',
    action: (
      <Link
        href="/compute/virtual-machines/new"
        className="inline-flex items-center rounded-sm border border-border-strong px-3 py-1.5 text-sm font-medium text-fg outline-none hover:bg-layer-2 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
      >
        Create Virtual Machine
      </Link>
    ),
  };

  return (
    <DataTable
      aria-label="Backups of the project's Virtual Machines"
      columns={columns}
      rows={[...rows]}
      isLoading={isLoading}
      emptyState={empty}
    />
  );
}