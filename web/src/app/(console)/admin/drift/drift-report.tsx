// The admin drift report: drift findings and repairs, loaded from the API.

'use client';

import { useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { DataTable, type DataTableColumn } from '@/components/ui/table';

type Finding = components['schemas']['DriftFindingView'];
type Repair = components['schemas']['DriftRepairView'];

const client = () => createNephosClient({ baseUrl: window.location.origin });

/** Times show in the user's zone (stored in UTC, AD-11). */
function recordedAt(at: string) {
  return new Date(at).toLocaleString();
}

function kindCell(kind: string) {
  const tone =
    kind === 'missing'
      ? 'text-(--ui-danger)'
      : kind === 'changed'
        ? 'text-accent-text'
        : 'text-fg';
  return <span className={`font-medium ${tone}`}>{kind}</span>;
}

const dash = <span className="text-fg-muted">—</span>;

function optionalText(value: string | null | undefined) {
  return value ?? dash;
}

function projectCell(projectId: string | null | undefined) {
  return projectId ? <span className="font-mono text-xs">{projectId}</span> : dash;
}

function findingColumns(): DataTableColumn<Finding>[] {
  return [
    {
      id: 'kind',
      header: 'Kind',
      cell: (row) => kindCell(row.kind),
      sortValue: (row) => row.kind,
    },
    {
      id: 'vmid',
      header: 'Proxmox ID',
      cell: (row) => row.zone_id ?? row.vmid ?? dash,
      sortValue: (row) => row.zone_id ?? row.vmid,
    },
    {
      id: 'name',
      header: 'Resource',
      cell: (row) => (row.zone_id ? 'SDN zone' : optionalText(row.name)),
      sortValue: (row) => (row.zone_id ? 'SDN zone' : row.name ?? ''),
      isRowHeader: true,
    },
    {
      id: 'proxmox_name',
      header: 'Proxmox name',
      cell: (row) => optionalText(row.proxmox_name),
      sortValue: (row) => row.proxmox_name ?? '',
    },
    {
      id: 'node',
      header: 'Node',
      cell: (row) => optionalText(row.node),
      sortValue: (row) => row.node ?? '',
    },
    {
      id: 'differing_fields',
      header: 'Differing fields',
      cell: (row) => row.differing_fields?.join(', ') || dash,
    },
    {
      id: 'project_id',
      header: 'Project',
      cell: (row) => projectCell(row.project_id),
      sortValue: (row) => row.project_id ?? '',
    },
    {
      id: 'at',
      header: 'Recorded',
      cell: (row) => recordedAt(row.at),
      sortValue: (row) => row.at,
    },
  ];
}

function repairColumns(): DataTableColumn<Repair>[] {
  return [
    {
      id: 'kind',
      header: 'Kind',
      cell: (row) => kindCell(row.kind),
      sortValue: (row) => row.kind,
    },
    {
      id: 'vmid',
      header: 'Proxmox ID',
      cell: (row) => row.vmid ?? dash,
      sortValue: (row) => row.vmid,
    },
    {
      id: 'name',
      header: 'Virtual Machine',
      cell: (row) => optionalText(row.name),
      sortValue: (row) => row.name ?? '',
      isRowHeader: true,
    },
    {
      id: 'proxmox_name',
      header: 'Proxmox name',
      cell: (row) => optionalText(row.proxmox_name),
      sortValue: (row) => row.proxmox_name ?? '',
    },
    {
      id: 'repair',
      header: 'Repair',
      cell: (row) => <span className="font-medium">{row.repair}</span>,
      sortValue: (row) => row.repair,
    },
    {
      id: 'project_id',
      header: 'Project',
      cell: (row) => projectCell(row.project_id),
      sortValue: (row) => row.project_id ?? '',
    },
    {
      id: 'at',
      header: 'Recorded',
      cell: (row) => recordedAt(row.at),
      sortValue: (row) => row.at,
    },
  ];
}

export function DriftReport() {
  const [findings, setFindings] = useState<Finding[]>([]);
  const [repairs, setRepairs] = useState<Repair[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    client()
      .GET('/api/admin/drift')
      .then(({ data, response }) => {
        if (!active) return;
        if (!response.ok || !data) {
          setError('The drift report could not be loaded.');
          return;
        }
        setFindings(data.findings);
        setRepairs(data.repairs);
      })
      .catch(() => {
        if (active) setError('The drift report could not be loaded.');
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, []);

  return (
    <div className="flex min-w-0 flex-col gap-6">
      <div>
        <h1 className="text-2xl font-semibold text-fg">Drift</h1>
        <p className="text-sm text-fg-muted">
          Drift findings and repairs the platform recorded in its audit log,
          newest first. This report is read-only: repairs run on the
          engine&apos;s schedule.
        </p>
      </div>
      {error && (
        <p role="alert" className="text-(--ui-danger)">
          {error}
        </p>
      )}
      {!error &&
        (loading ? (
          <p>Loading drift report…</p>
        ) : (
          <>
            <section
              className="flex flex-col gap-3"
              aria-labelledby="drift-findings-heading"
            >
              <h2 id="drift-findings-heading" className="text-lg font-semibold">
                Findings
              </h2>
              <DataTable
                aria-label="Drift findings"
                columns={findingColumns()}
                rows={findings}
                emptyState={{
                  title: 'No drift findings',
                  description:
                    'The drift detector has not recorded any findings in the current audit history.',
                }}
              />
            </section>
            <section
              className="flex flex-col gap-3"
              aria-labelledby="drift-repairs-heading"
            >
              <h2 id="drift-repairs-heading" className="text-lg font-semibold">
                Repairs
              </h2>
              <DataTable
                aria-label="Drift repairs"
                columns={repairColumns()}
                rows={repairs}
                emptyState={{
                  title: 'No repairs recorded',
                  description:
                    'The engine has not recorded a repair for a drift finding yet.',
                }}
              />
            </section>
          </>
        ))}
    </div>
  );
}