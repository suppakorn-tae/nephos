// Administration page for panel and agent versions and the update check.
import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { Updates } from './updates';

export const dynamic = 'force-dynamic';

export default async function UpdatesPage() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const options = session ? { headers: { Cookie: `${SESSION_COOKIE}=${session.value}` } } : {};
  const result = await createNephosClient().GET('/api/admin/updates', options).catch(() => undefined);
  return <Updates initialOverview={result?.data} />;
}
