// Administrator-only page for Virtual Machine adoption.
import { cookies } from 'next/headers';
import { redirect } from 'next/navigation';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { Adoptions } from './adoptions';

export const dynamic = 'force-dynamic';

export default async function AdoptionsPage() {
  const session = (await cookies()).get(SESSION_COOKIE);
  if (!session) redirect('/');
  let isAdmin = false;
  try {
    const { data, response } = await createNephosClient().GET('/api/auth/me', {
      headers: { Cookie: `${SESSION_COOKIE}=${session.value}` },
    });
    isAdmin = response.ok && !!data?.is_admin;
  } catch {
    // Fail closed when the user's role cannot be verified.
  }
  if (!isAdmin) redirect('/');
  return <Adoptions />;
}
