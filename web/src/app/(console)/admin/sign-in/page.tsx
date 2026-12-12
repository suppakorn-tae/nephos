// Admin sign-in providers page: list, create, edit, toggle enabled, delete, and manage OIDC group mappings.

import { createNephosClient } from '@/api/client';
import { ProvidersTable } from './providers-table';
import { GroupMappingsDialog } from './group-mappings-dialog';

export const dynamic = 'force-dynamic';

async function loadProviders() {
  const client = createNephosClient();
  const { data, error } = await client.GET('/api/auth/providers');
  if (error) throw new Error(error.error);
  return data ?? [];
}

export default async function SignInPage() {
  const providers = await loadProviders();
  return (
    <div className="flex flex-col gap-4">
      <ProvidersTable initialProviders={providers} />
      <GroupMappingsDialog providers={providers} />
    </div>
  );
}
