// Table and CSV download for the 30-day provisioning statistics.

'use client';

import type { components, paths } from '@/api/schema';
import { DataTable, type DataTableColumn } from '@/components/ui/table';

type Stat = components['schemas']['ProvisioningStat'];
type StatRow = Stat & { id: string };

const csvPath = '/api/admin/provisioning/stats.csv' satisfies keyof paths;
const seconds = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
const columns: DataTableColumn<StatRow>[] = [
  { id: 'image', header: 'Image build', isRowHeader: true, cell: (row) => row.image ?? 'Unknown' },
  { id: 'host', header: 'Host', cell: (row) => row.host ?? 'Unknown' },
  { id: 'step', header: 'Step', cell: (row) => row.step },
  { id: 'runs', header: 'Runs', align: 'end', cell: (row) => row.runs },
  { id: 'median', header: 'Median (s)', align: 'end', cell: (row) => seconds.format(row.median_seconds) },
  { id: 'p95', header: 'P95 (s)', align: 'end', cell: (row) => seconds.format(row.p95_seconds) },
];

export function ProvisioningStats({ stats }: { stats?: Stat[] }) {
  return (
    <section className="flex flex-col gap-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold text-fg">Provisioning statistics</h1>
          <p className="mt-1 text-sm text-fg-secondary">
            Successful Virtual Machine creates finished in the last 30 days.
          </p>
        </div>
        {stats && (
          <a
            href={csvPath}
            className="rounded-sm border border-border-strong bg-layer px-3 py-2 text-sm font-medium text-fg hover:bg-hover"
          >
            Download CSV
          </a>
        )}
      </div>
      {stats ? (
        <DataTable
          aria-label="Provisioning statistics"
          columns={columns}
          rows={stats.map((row) => ({
            ...row,
            id: JSON.stringify([row.image_build_id, row.host_id, row.step]),
          }))}
          emptyState={{ title: 'No successful provisioning runs in this period' }}
        />
      ) : (
        <p role="alert" className="text-sm text-fg-secondary">Could not load provisioning statistics.</p>
      )}
    </section>
  );
}
