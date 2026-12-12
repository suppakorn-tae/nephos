// Typed access to the Virtual Machine snapshot endpoints.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { createVmApi, type ApiResult } from '../../compute/virtual-machines/vm-api';

export type Snapshot = components['schemas']['SnapshotView'];
export type CreateSnapshot = components['schemas']['CreateSnapshotRequest'];

async function request<T>(send: () => Promise<{
  data?: T;
  error?: { error: string };
  response: Response;
}>, fallback: string): Promise<ApiResult<T>> {
  try {
    const { data, error, response } = await send();
    if (response.ok && data !== undefined) return { data, error: null };
    return { data: null, error: { status: response.status, message: error?.error ?? fallback } };
  } catch {
    return { data: null, error: { status: 0, message: 'Could not reach the Nephos API.' } };
  }
}

export function createSnapshotApi(client = createNephosClient({ baseUrl: '' })) {
  const collection = '/api/projects/{id}/vm/{vm}/snapshots';
  const item = '/api/projects/{id}/vm/{vm}/snapshots/{snapshot}';
  const scope = (id: string, vm: string) => ({ path: { id, vm } });
  return {
    list: (id: string, vm: string) =>
      request(() => client.GET(collection, { params: scope(id, vm) }), 'Could not load snapshots.'),
    take: (id: string, vm: string, body: CreateSnapshot) =>
      request(() => client.POST(collection, { params: scope(id, vm), body }), 'Could not take the snapshot.'),
    rollback: (id: string, vm: string, snapshot: string) =>
      request(() => client.POST(`${item}/rollback`, { params: { path: { id, vm, snapshot } } }),
        'Could not roll back the Virtual Machine.'),
    delete: (id: string, vm: string, snapshot: string) =>
      request(async () => {
        const { response, error } = await client.DELETE(item, { params: { path: { id, vm, snapshot } } });
        return { response, error, data: response.status === 204 ? true : undefined };
      }, 'Could not delete the snapshot.'),
    restore: (id: string, vm: string, snapshot: string, name: string) =>
      request(() => client.POST(`${item}/restore`, { params: { path: { id, vm, snapshot } }, body: { name } }),
        'Could not restore the snapshot.'),
    operation: createVmApi(client).operation,
  };
}
