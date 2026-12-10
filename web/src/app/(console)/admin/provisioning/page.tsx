// Administration route for provisioning timings from the public API.

import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { ProvisioningStats } from './provisioning-stats';

export default async function ProvisioningPage() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const headers = session ? { Cookie: `${SESSION_COOKIE}=${session.value}` } : undefined;
  const result = await createNephosClient()
    .GET('/api/admin/provisioning/stats', { headers })
    .catch(() => undefined);

  return <ProvisioningStats stats={result?.data} />;
}
