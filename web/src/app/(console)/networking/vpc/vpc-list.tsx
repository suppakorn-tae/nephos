// VPC Networks page: every VPC in the current project, with a jump to its subnets.

'use client';

import { useEffect, useMemo, useState } from 'react';
import Link from 'next/link';
import { useRouter } from 'next/navigation';
import type { NetworkApiError, VpcView } from '@/api/networking';
import { listVpcs } from '@/api/networking';
import { Button } from '@/components/ui/button';
import { DataTable, type DataTableColumn, type EmptyStateProps } from '@/components/ui/table';
import { TextField } from '@/components/ui/text-field';
import { Time } from '@/components/ui/time';
import { useProject } from '@/components/shell/project-provider';

interface ListState {
  readonly loading: boolean;
  readonly vpcs: readonly VpcView[];
  readonly error: NetworkApiError | null;
}

/**
 * Lists the project's VPC networks. The project comes from the shell's project
 * selector (cookie-backed), not the URL, matching the rest of the console
 * (issue #47). Selecting a row opens its detail, which holds the subnets and the
 * address map.
 */
export function VpcList() {
  const { project } = useProject();
  const projectId = project?.id ?? '';
  const router = useRouter();
  const [query, setQuery] = useState('');
  const [state, setState] = useState<ListState>({ loading: true, vpcs: [], error: null });
  const [version, setVersion] = useState(0);

  useEffect(() => {
    if (!projectId) {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setState({ loading: false, vpcs: [], error: null });
      return;
    }
    let live = true;
    listVpcs(projectId).then((result) => {
      if (live) setState({ loading: false, vpcs: result.data ?? [], error: result.error });
    });
    return () => {
      live = false;
    };
  }, [projectId, version]);

  const rows = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return state.vpcs;
    return state.vpcs.filter(
      (vpc) => vpc.name.toLowerCase().includes(needle) || vpc.cidr.toLowerCase().includes(needle),
    );
  }, [state.vpcs, query]);

  const columns: DataTableColumn<VpcView>[] = [
    {
      id: 'name',
      header: 'Name',
      isRowHeader: true,
      cell: (row) => (
        <Link
          href={`/networking/vpc/${encodeURIComponent(row.id)}`}
          className="font-medium text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          {row.name}
        </Link>
      ),
      sortValue: (row) => row.name,
    },
    {
      id: 'cidr',
      header: 'Range',
      cell: (row) => <code className="font-mono text-sm">{row.cidr || '—'}</code>,
      sortValue: (row) => row.cidr,
    },
    {
      id: 'subnets',
      header: 'Subnets',
      cell: (row) => <span>{row.subnet_count}</span>,
      sortValue: (row) => row.subnet_count,
    },
    {
      id: 'created',
      header: 'Created',
      cell: (row) =>
        row.created_at ? <Time value={row.created_at} relative /> : <span>—</span>,
      sortValue: (row) => row.created_at,
    },
  ];

  const empty: EmptyStateProps = {
    title: 'This project has no VPC yet',
    description:
      'The first Virtual Machine creates vpc-main. A VPC is a private network — machines in different VPCs cannot see each other.',
    action: (
      <Link href="/virtual-machines">
        <Button variant="secondary" size="sm">
          Go to Virtual Machines
        </Button>
      </Link>
    ),
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold text-fg">VPC Networks</h1>
        <p className="text-sm text-fg-secondary">
          Private networks for this project. Machines in different VPCs can’t see each other.
        </p>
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

      {state.error ? <ErrorPanel error={state.error} onRetry={() => setVersion((v) => v + 1)} /> : null}

      {!state.error && state.vpcs.length > 0 ? (
        <div className="flex justify-end">
          <div className="w-full max-w-sm">
            <TextField
              label="Search VPC networks"
              placeholder="Filter by name or range"
              value={query}
              onChange={setQuery}
              autoComplete="off"
              className="w-full"
            />
          </div>
        </div>
      ) : null}

      {!state.error ? (
        <DataTable<VpcView>
          aria-label="VPC networks"
          columns={columns}
          rows={rows.map((vpc, index) => ({ ...vpc, id: vpc.id || `${vpc.cidr}-${index}` }))}
          emptyState={empty}
          isLoading={state.loading}
          defaultSort={{ column: 'name', direction: 'ascending' }}
          onRowAction={(row) => router.push(`/networking/vpc/${encodeURIComponent(row.id)}`)}
        />
      ) : null}
    </div>
  );
}

function ErrorPanel({ error, onRetry }: { error: NetworkApiError; onRetry: () => void }) {
  return (
    <div
      role="alert"
      className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3"
    >
      <p className="text-sm font-medium text-fg">
        {error.unavailable ? 'VPC networks are not available yet' : 'The list could not be loaded'}
      </p>
      <p className="text-sm text-fg-secondary">
        {error.unavailable
          ? 'VPCs are served by the network API, which arrives with the VPC provider (#33).'
          : error.message}
      </p>
      <div>
        <Button variant="secondary" size="sm" onPress={onRetry}>
          Try again
        </Button>
      </div>
    </div>
  );
}
