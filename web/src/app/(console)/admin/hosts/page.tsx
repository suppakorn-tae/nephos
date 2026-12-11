// Administration page for host capacity and placement settings.

import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { HostsTable } from './hosts-table';

export const dynamic = 'force-dynamic';

async function loadHosts() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const options = session ? { headers: { Cookie: `${SESSION_COOKIE}=${session.value}` } } : {};
  const { data } = await createNephosClient().GET('/api/admin/overview', options);
  return data?.hosts;
}

export default async function HostsPage() {
  const hosts = await loadHosts().catch(() => undefined);
  return (
    <div className="flex min-w-0 flex-col gap-4">
      <h1 className="text-2xl font-semibold text-fg">Hosts</h1>
      {hosts ? <HostsTable hosts={hosts} /> : (
        <p role="alert" className="rounded-sm border border-border bg-layer-2 px-4 py-3 text-sm">
          Host capacity could not be loaded.
        </p>
      )}
    </div>
  );
}
