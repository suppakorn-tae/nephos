// Usage and quota for the project selected in the console.

'use client';

import { useEffect, useState } from 'react';
import { ProgressBar } from 'react-aria-components';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import type { Project } from '@/components/shell/shell-types';
import { Badge } from '@/components/ui/badge';

type Usage = components['schemas']['ProjectUsageView'];

const number = new Intl.NumberFormat('en');
const nearLimitPercent = 85;

function QuotaMetric({ label, used, limit, unit = '' }: {
  label: string;
  used: number;
  limit: number | null | undefined;
  unit?: string;
}) {
  if (limit == null) {
    return (
      <div className="flex flex-col gap-2">
        <p className="font-medium">{label}</p>
        <p className="text-fg-secondary tabular-nums">{number.format(used)}{unit} used · Unlimited</p>
      </div>
    );
  }

  const percent = limit === 0 ? 100 : (used / limit) * 100;
  const status = used > limit ? 'Over limit' : used === limit ? 'At limit' :
    percent >= nearLimitPercent ? 'Near limit' : null;
  const fill = used > limit ? 'bg-(--ui-danger)' : status ? 'bg-(--ui-warning)' : 'bg-(--ui-btn)';
  const amount = `${number.format(used)} / ${number.format(limit)}${unit}`;

  return (
    <ProgressBar
      aria-label={label}
      value={Math.min(percent, 100)}
      valueLabel={status ? `${amount}, ${status}` : amount}
      className="flex flex-col gap-2"
    >
      {({ percentage }) => (
        <>
          <p className="font-medium">{label}</p>
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-fg-secondary">
            <span className="tabular-nums">{amount}</span>
            {status && <Badge tone={used > limit ? 'danger' : 'warning'}>{status}</Badge>}
          </div>
          <div className="h-1.5 overflow-hidden rounded-full bg-layer-3">
            <div className={`h-full rounded-full ${fill}`} style={{ width: `${percentage}%` }} />
          </div>
        </>
      )}
    </ProgressBar>
  );
}

export function ProjectUsage({ project }: { project: Project }) {
  const [usage, setUsage] = useState<Usage | null>();

  useEffect(() => {
    const request = new AbortController();
    const client = createNephosClient({ baseUrl: window.location.origin });
    client.GET('/api/projects/{id}/usage', {
      params: { path: { id: project.id } },
      cache: 'no-store',
      signal: request.signal,
    }).then(({ data }) => {
      if (!request.signal.aborted) setUsage(data ?? null);
    }).catch(() => {
      if (!request.signal.aborted) setUsage(null);
    });
    return () => request.abort();
  }, [project.id]);

  return (
    <section aria-labelledby="project-usage-title" className="rounded-lg border border-border bg-layer p-4">
      <h2 id="project-usage-title" className="font-semibold text-fg">Usage versus quota</h2>
      <p className="mt-0.5 text-sm text-fg-secondary">{project.name}</p>
      {usage === undefined && <p role="status" className="mt-4 text-sm text-fg-secondary">Loading usage…</p>}
      {usage === null && <p role="alert" className="mt-4 text-sm text-(--ui-danger)">Project usage is unavailable.</p>}
      {usage && (
        <div className="mt-4 grid gap-5 text-sm text-fg sm:grid-cols-2 xl:grid-cols-4">
          <QuotaMetric label="vCPU" used={usage.vcpu} limit={usage.quota?.max_vcpu} />
          <QuotaMetric label="Memory" used={usage.memory_mib} limit={usage.quota?.max_memory_mib} unit=" MiB" />
          <QuotaMetric label="Disk" used={usage.disk_gib} limit={usage.quota?.max_disk_gib} unit=" GiB" />
          <QuotaMetric label="Pseudo-public IPs" used={usage.pseudo_public_ips} limit={usage.quota?.max_pseudo_public_ips} />
        </div>
      )}
    </section>
  );
}
