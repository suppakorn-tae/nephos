// Project pseudo-public IP operations through the generic resource API.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

export type IpPool = components['schemas']['IpPoolView'];
export type PublicIp = components['schemas']['ResourceView'] & {
  address: string;
  machineId: string | null;
};

const client = () => createNephosClient({ baseUrl: window.location.origin });
const collection = '/api/projects/{id}/{kind}';
const resource = '/api/projects/{id}/{kind}/{resource_id}';
const ipPath = (id: string, resource_id: string) => ({ id, kind: 'ip', resource_id });

export const ipApi = {
  async list(id: string): Promise<PublicIp[]> {
    const api = client();
    const { data, error } = await api.GET(collection, { params: { path: { id, kind: 'ip' } } });
    if (!data) throw new Error(error?.error ?? 'Could not load public IPs.');

    const rows = await Promise.all(data.map(async (row) => {
      const result = await api.GET(resource, { params: { path: ipPath(id, row.id) } });
      if (result.response.status === 404) return null; // Released since the collection read.
      if (!result.data) throw new Error(result.error?.error ?? 'Could not load public IP details.');
      const spec = result.data.spec as { address?: unknown; vm_id?: unknown } | null | undefined;
      if (typeof spec?.address !== 'string' || (spec.vm_id !== null && typeof spec.vm_id !== 'string')) {
        throw new Error('Public IP address or attachment details are unavailable.');
      }
      return { ...result.data, address: spec.address, machineId: spec.vm_id };
    }));
    return rows.filter((row) => row !== null);
  },

  async machines(id: string) {
    const { data, error } = await client().GET(collection, { params: { path: { id, kind: 'vm' } } });
    if (!data) throw new Error(error?.error ?? 'Could not load project Virtual Machines.');
    return data.filter((machine) => !machine.deleting_at && machine.phase !== 'deleting');
  },

  async pools() {
    const result = await client().GET('/api/admin/ip-pools');
    if (result.response.status === 403) return null; // Project users can supply a known pool ID.
    if (!result.data) throw new Error(result.error?.error ?? 'Could not load IP pools.');
    return result.data.filter((pool) => pool.enabled);
  },

  async allocate(id: string, pool_id: string) {
    const { response, error } = await client().POST(collection, {
      params: { path: { id, kind: 'ip' } }, body: { spec: { pool_id } },
    });
    if (!response.ok) throw new Error(error?.error ?? 'Could not allocate a public IP.');
  },

  async attach(id: string, ipId: string, vm_id: string | null) {
    const { response, error } = await client().PATCH(resource, {
      params: { path: ipPath(id, ipId) }, body: { spec: { vm_id } },
    });
    if (!response.ok) throw new Error(error?.error ?? 'Could not change the public IP attachment.');
  },

  async release(id: string, ipId: string) {
    const { response, error } = await client().DELETE(resource, { params: { path: ipPath(id, ipId) } });
    if (!response.ok) throw new Error(error?.error ?? 'Could not release the public IP.');
  },
};
