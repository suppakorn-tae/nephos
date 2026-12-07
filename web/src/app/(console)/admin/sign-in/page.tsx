// Admin sign-in providers page: list, create, edit, toggle enabled, delete.

import { createNephosClient } from '@/api/client';
import { ProvidersTable } from './providers-table';

export const dynamic = 'force-dynamic';

async function loadProviders() {
  const client = createNephosClient();
  const { data, error } = await client.GET('/api/auth/providers');
  if (error) throw new Error(error.error);
  return data ?? [];
}

export default async function SignInPage() {
  const providers = await loadProviders();
  return <ProvidersTable initialProviders={providers} />;
}
