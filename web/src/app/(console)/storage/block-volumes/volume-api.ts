// Public API access for independent block volumes.
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

type Detail = components['schemas']['ResourceDetail'];
type Row = components['schemas']['ResourceView'];
type StorageClass = components['schemas']['StorageClassView'];
export type Volume = Detail & { size: number | null; machineId: string | null };

function parse(detail: Detail): Volume {
  const spec = detail.spec && typeof detail.spec === 'object' ? detail.spec as Record<string, unknown> : {};
  return { ...detail, size: typeof spec.size_gib === 'number' ? spec.size_gib : null,
    machineId: typeof spec.vm_id === 'string' ? spec.vm_id : null };
}

export function createVolumeApi(client = createNephosClient({ baseUrl: '' })) {
  async function unwrap<T>(call: Promise<{ data?: T; error?: unknown; response: Response }>): Promise<T> {
    const { data, error, response } = await call;
    if (data !== undefined) return data;
    const message = typeof error === 'object' && error !== null && 'error' in error && typeof error.error === 'string' ? error.error : `Request failed (${response.status}).`;
    throw new Error(message);
  }
  const path = (projectId: string, resourceId: string) => ({ id: projectId, kind: 'volume', resource_id: resourceId });
  return {
    async list(projectId: string): Promise<Volume[]> {
      const rows = await unwrap(client.GET('/api/projects/{id}/{kind}', { params: { path: { id: projectId, kind: 'volume' } } }));
      return Promise.all(rows.map(async (row) => parse(await unwrap(client.GET('/api/projects/{id}/{kind}/{resource_id}', { params: { path: path(projectId, row.id) } })))));
    },
    machines(projectId: string): Promise<Row[]> {
      return unwrap(client.GET('/api/projects/{id}/{kind}', { params: { path: { id: projectId, kind: 'vm' } } }));
    },
    classes(): Promise<StorageClass[]> { return unwrap(client.GET('/api/storage-classes')); },
    async create(projectId: string, name: string, size: number, storageClassId: string) {
      await unwrap(client.POST('/api/projects/{id}/{kind}', { params: { path: { id: projectId, kind: 'volume' } }, body: { name, spec: { size_gib: size, storage_class_id: storageClassId } } }));
    },
    async patch(projectId: string, id: string, spec: { size_gib: number } | { vm_id: string | null }) {
      await unwrap(client.PATCH('/api/projects/{id}/{kind}/{resource_id}', { params: { path: path(projectId, id) }, body: { spec } }));
    },
    async remove(projectId: string, id: string) {
      await unwrap(client.DELETE('/api/projects/{id}/{kind}/{resource_id}', { params: { path: path(projectId, id) } }));
    },
  };
}
export type VolumeApi = ReturnType<typeof createVolumeApi>;
