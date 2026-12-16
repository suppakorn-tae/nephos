// Administration page for the update wizard's run view: the unfinished run, if any.
import { cookies } from 'next/headers';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { RunView } from './run-view';

export const dynamic = 'force-dynamic';

export default async function UpdateRunPage() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const options = session ? { headers: { Cookie: `${SESSION_COOKIE}=${session.value}` } } : {};
  // A 404 (no unfinished run) or a failed call both mean "no run to show".
  const result = await createNephosClient()
    .GET('/api/admin/updates/runs/active', options)
    .catch(() => undefined);
  return <RunView initialRun={result?.data ?? null} />;
}
