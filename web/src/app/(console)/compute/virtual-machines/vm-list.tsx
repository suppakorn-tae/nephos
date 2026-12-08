// Virtual Machines list: every machine in the project with live status, updated over SSE.

'use client';

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import Link from 'next/link';
import { useRouter } from 'next/navigation';
import { useProject } from '@/components/shell/project-provider';
import { DataTable, type DataTableColumn, type EmptyStateProps } from '@/components/ui/table';
import { TextField } from '@/components/ui/text-field';
import { Time } from '@/components/ui/time';
import { createVmApi, type ApiError, type ResourceView, type VmApi } from './vm-api';
import { LoadError, VmStatusBadge } from './vm-status';
import { useLiveRefresh } from './use-live-refresh';

const defaultApi = createVmApi();

export function vmHref(id: string): string {
  return `/compute/virtual-machines/${encodeURIComponent(id)}`;
}

/**
 * The project comes from the shell's selector. Rows refresh whenever the live
 * stream reports a change (UX-06), so a machine moves from Provisioning to
 * Ready without a reload.
 */
export function VmList({ api = defaultApi }: { api?: VmApi }) {
  const { project } = useProject();
  const projectId = project?.id ?? '';
  const router = useRouter();
  const [query, setQuery] = useState('');
  const [loading, setLoading] = useState(true);
  const [vms, setVms] = useState<readonly ResourceView[]>([]);
  const [error, setError] = useState<ApiError | null>(null);

  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId) {
      setLoading(false);
      return;
    }
    const seq = ++loadSeq.current;
    const result = await api.list(projectId);
    if (seq !== loadSeq.current) return;
    setVms(result.data ?? []);
    setError(result.error);
    setLoading(false);
  }, [api, projectId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  const rows = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return needle ? vms.filter((vm) => vm.name.toLowerCase().includes(needle)) : vms;
  }, [vms, query]);

  const columns: DataTableColumn<ResourceView>[] = [
    {
      id: 'name',
      header: 'Name',
      isRowHeader: true,
      cell: (row) => (
        <Link
          href={vmHref(row.id)}
          className="font-medium text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          {row.name}
        </Link>
      ),
      sortValue: (row) => row.name,
    },
    {
      id: 'status',
      header: 'Status',
      cell: (row) => <VmStatusBadge phase={row.phase} />,
      sortValue: (row) => row.phase,
    },
    {
      id: 'created',
      header: 'Created',
      cell: (row) => <Time value={row.created_at} relative />,
      sortValue: (row) => row.created_at,
    },
  ];

  const empty: EmptyStateProps = {
    title: 'This project has no Virtual Machines yet',
    description:
      'A Virtual Machine is a computer in your project. Create one and it will appear here with its progress.',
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
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex flex-col gap-1">
          <h1 className="text-2xl font-semibold text-fg">Virtual Machines</h1>
          <p className="text-sm text-fg-secondary">
            Computers in this project. Status updates here as soon as it changes.
          </p>
        </div>
        <Link
          href="/compute/virtual-machines/new"
          className="inline-flex items-center rounded-sm bg-(--ui-btn) px-3 py-2 text-sm font-medium text-(--ui-btn-fg) outline-none hover:bg-(--ui-btn-hover) focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          Create Virtual Machine
        </Link>
      </div>

      {project ? null : (
        <p className="text-sm text-fg-secondary">
          Pick a project from the switcher above, or{' '}
          <Link href="/projects" className="text-accent-text hover:underline">
            create one
          </Link>
          .
        </p>
      )}

      {error ? <LoadError error={error} onRetry={() => void load()} /> : null}

      {!error && vms.length > 0 ? (
        <div className="flex justify-end">
          <div className="w-full max-w-sm">
            <TextField
              label="Search Virtual Machines"
              placeholder="Filter by name"
              value={query}
              onChange={setQuery}
              autoComplete="off"
              className="w-full"
            />
          </div>
        </div>
      ) : null}

      {!error ? (
        <DataTable<ResourceView>
          aria-label="Virtual Machines"
          columns={columns}
          rows={[...rows]}
          emptyState={empty}
          isLoading={loading}
          defaultSort={{ column: 'name', direction: 'ascending' }}
          onRowAction={(row) => router.push(vmHref(row.id))}
        />
      ) : null}
    </div>
  );
}
