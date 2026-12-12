// VPC detail page: the VPC's subnets (CIDR, gateway, SNAT), the add-subnet action, and the address map.

'use client';

import { useEffect, useState } from 'react';
import Link from 'next/link';
import { useParams } from 'next/navigation';
import type { NetworkApiError, SubnetView, VpcDetailView } from '@/api/networking';
import { getVpc } from '@/api/networking';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { DataTable, type DataTableColumn, type EmptyStateProps } from '@/components/ui/table';
import { Time } from '@/components/ui/time';
import { StatusCheckIcon, StatusHollowIcon } from '@/components/ui/icons';
import { useProject } from '@/components/shell/project-provider';
import { parseCidr, subnetAddressing } from '@/lib/net/cidr';
import { AddressMap } from './address-map';
import { AddSubnetDialog } from './add-subnet-dialog';
import { FirewallEditor } from './firewall-editor';
import { TailscaleButton } from '../../../compute/virtual-machines/[vmId]/tailscale';

interface DetailState {
  readonly loading: boolean;
  readonly vpc: VpcDetailView | null;
  readonly error: NetworkApiError | null;
}

/**
 * The detail view of one VPC. It lists the subnets with their CIDR, gateway and
 * SNAT flag, offers *Add subnet* (which suggests the next free /24), and shows
 * the colour-independent address map of the whole range.
 */
export function VpcDetail() {
  const { project } = useProject();
  const projectId = project?.id ?? '';
  const params = useParams<{ vpcId: string }>();
  const vpcId = params.vpcId ?? '';
  const [state, setState] = useState<DetailState>({ loading: true, vpc: null, error: null });
  const [version, setVersion] = useState(0);

  useEffect(() => {
    if (!projectId || !vpcId) {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setState({ loading: false, vpc: null, error: null });
      return;
    }
    let live = true;
    getVpc(projectId, vpcId).then((result) => {
      if (live) setState({ loading: false, vpc: result.data, error: result.error });
    });
    return () => {
      live = false;
    };
  }, [projectId, vpcId, version]);

  const vpc = state.vpc;

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-col gap-1">
        <Link
          href="/networking/vpc"
          className="text-sm text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          ← All VPC networks
        </Link>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-col">
            <h1 className="text-2xl font-semibold text-fg">{vpc?.name ?? 'VPC network'}</h1>
            <p className="text-sm text-fg-secondary">
              {vpc ? (
                <>
                  Range <code className="font-mono">{vpc.cidr || '—'}</code>
                  <span className="text-fg-muted">
                    {' '}· {vpc.subnets.length} subnet{vpc.subnets.length === 1 ? '' : 's'}
                  </span>
                  {vpc.created_at ? (
                    <span className="text-fg-muted">
                      {' '}· created <Time value={vpc.created_at} relative />
                    </span>
                  ) : null}
                </>
              ) : (
                'Loading this network…'
              )}
            </p>
          </div>
          {vpc ? (
            <div className="flex flex-wrap gap-2">
            <TailscaleButton key={`${projectId}:${vpcId}`} projectId={projectId} targetId={vpcId} target="network" />
            <AddSubnetDialog
              projectId={projectId}
              vpcId={vpcId}
              vpcCidr={vpc.cidr}
              subnets={vpc.subnets}
              onCreated={() => setVersion((v) => v + 1)}
            />
            </div>
          ) : null}
        </div>
      </div>

      {state.error ? <ErrorPanel error={state.error} onRetry={() => setVersion((v) => v + 1)} /> : null}

      {!state.error && !state.loading && !vpc ? (
        <p className="text-sm text-fg-secondary" role="status">
          No VPC network with that id was found in this project.{' '}
          <Link href="/networking/vpc" className="text-accent-text hover:underline">
            Go back to the list
          </Link>
          .
        </p>
      ) : null}

      {vpc ? (
        <>
          <section aria-label="Subnets" className="flex flex-col gap-3">
            <h2 className="text-lg font-semibold text-fg">Subnets</h2>
            <SubnetTable subnets={vpc.subnets} loading={state.loading} />
          </section>

          <section aria-label="Address map" className="flex flex-col gap-3">
            <AddressMap vpcCidr={vpc.cidr} subnets={vpc.subnets} />
          </section>
          <FirewallEditor key={`${projectId}:${vpcId}`} projectId={projectId} vpcId={vpcId} />
        </>
      ) : null}
    </div>
  );
}

function SubnetTable({ subnets, loading }: { subnets: readonly SubnetView[]; loading: boolean }) {
  const columns: DataTableColumn<SubnetView>[] = [
    {
      id: 'name',
      header: 'Name',
      isRowHeader: true,
      cell: (row) => <span className="font-medium">{row.name}</span>,
      sortValue: (row) => row.name,
    },
    {
      id: 'cidr',
      header: 'CIDR',
      cell: (row) => <code className="font-mono text-sm">{row.cidr || '—'}</code>,
      sortValue: (row) => parseCidr(row.cidr)?.network ?? 0,
    },
    {
      id: 'gateway',
      header: 'Gateway',
      cell: (row) => <GatewayCell subnet={row} />,
    },
    {
      id: 'snat',
      header: 'SNAT',
      cell: (row) => <SnatFlag snat={row.snat} />,
      sortValue: (row) => (row.snat ? 1 : 0),
      align: 'start',
    },
    {
      id: 'created',
      header: 'Created',
      cell: (row) => (row.created_at ? <Time value={row.created_at} relative /> : <span>—</span>),
      sortValue: (row) => row.created_at,
    },
  ];

  const empty: EmptyStateProps = {
    title: 'No subnets yet',
    description: 'Add the first /24 block to this VPC so machines can get addresses.',
    action: null,
  };

  return (
    <DataTable<SubnetView>
      aria-label="Subnets"
      columns={columns}
      rows={subnets.map((subnet, index) => ({ ...subnet, id: subnet.id || `${subnet.cidr}-${index}` }))}
      emptyState={empty}
      isLoading={loading}
      defaultSort={{ column: 'cidr', direction: 'ascending' }}
    />
  );
}

function GatewayCell({ subnet }: { subnet: SubnetView }) {
  const parsed = parseCidr(subnet.cidr);
  const auto = parsed ? subnetAddressing(parsed, null).gateway : null;
  const shown = subnet.gateway_ip ?? auto;
  if (!shown) return <span className="text-fg-muted">—</span>;
  const derived = subnet.gateway_ip === null;
  return (
    <span className="inline-flex items-center gap-1.5">
      <code className="font-mono text-sm">{shown}</code>
      {derived ? <span className="text-xs text-fg-muted">(auto)</span> : null}
    </span>
  );
}

/** The SNAT state as word + glyph, so it never rests on colour alone. */
export function SnatFlag({ snat }: { snat: boolean }) {
  return snat ? (
    <Badge tone="success" icon={<StatusCheckIcon />}>
      SNAT on
    </Badge>
  ) : (
    <Badge tone="neutral" icon={<StatusHollowIcon />}>
      SNAT off
    </Badge>
  );
}

function ErrorPanel({ error, onRetry }: { error: NetworkApiError; onRetry: () => void }) {
  return (
    <div
      role="alert"
      className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3"
    >
      <p className="text-sm font-medium text-fg">
        {error.unavailable ? 'This view is not available yet' : 'The network could not be loaded'}
      </p>
      <p className="text-sm text-fg-secondary">
        {error.unavailable
          ? 'VPCs and subnets are served by the network API, which arrives with the VPC and subnet providers (#33, #34).'
          : error.message}
      </p>
      <div className="flex gap-2">
        <Button variant="secondary" size="sm" onPress={onRetry}>
          Try again
        </Button>
      </div>
    </div>
  );
}
