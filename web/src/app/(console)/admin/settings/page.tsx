// Administration page for platform settings.
import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { Settings } from './settings';

export const dynamic = 'force-dynamic';

export default async function SettingsPage() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const options = session ? { headers: { Cookie: `${SESSION_COOKIE}=${session.value}` } } : {};
  const result = await createNephosClient().GET('/api/admin/settings', options).catch(() => undefined);
  return <Settings initialSettings={result?.data} />;
}
