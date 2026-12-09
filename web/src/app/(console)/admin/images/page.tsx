// Admin image sources page: list the sources, edit one, see its releases.

import { createNephosClient } from '@/api/client';
import { SourcesTable } from './sources-table';

export const dynamic = 'force-dynamic';

async function loadSources() {
  const client = createNephosClient();
  const { data, error } = await client.GET('/api/images/sources');
  if (error) throw new Error(error.error);
  return data ?? [];
}

export default async function ImageSourcesPage() {
  const sources = await loadSources();
  return <SourcesTable initialSources={sources} />;
}