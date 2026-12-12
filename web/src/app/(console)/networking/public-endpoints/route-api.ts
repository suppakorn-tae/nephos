// Public route reads and writes through the generic project resource API.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

type ResourceView = components['schemas']['ResourceView'];
type RouteRow = ResourceView & { hostname?: string; port?: number };
const client = () => createNephosClient({ baseUrl: window.location.origin });
const projectPath = '/api/projects/{id}/{kind}';
const resourcePath = '/api/projects/{id}/{kind}/{resource_id}';

export const routeApi = {
  async publish(id: string, machineId: string, port: number, hostname: string) {
    const { response, error } = await client().POST(projectPath, {
      params: { path: { id, kind: 'route' } },
      body: {
        parent_id: machineId,
        spec: { vm_id: machineId, port, ...(hostname ? { hostname } : {}) },
      },
    });
    if (!response.ok) throw new Error(error?.error ?? 'Could not make the Virtual Machine public.');
  },

  async list(id: string): Promise<RouteRow[]> {
    const api = client();
    const path = { id, kind: 'route' };
    const { data, error } = await api.GET(projectPath, { params: { path } });
    if (!data) throw new Error(error?.error ?? 'Could not load published routes.');

    // The generic collection has lifecycle fields. Hostname and port are in the detail spec.
    const rows = await Promise.all(data.map(async (row): Promise<RouteRow | null> => {
      const detail = await api.GET(resourcePath, {
        params: { path: { ...path, resource_id: row.id } },
      });
      if (detail.response.status === 404) return null; // Removed between list and detail.
      if (!detail.data) throw new Error(detail.error?.error ?? 'Could not load route details.');
      const spec = detail.data.spec as { hostname?: unknown; port?: unknown } | null | undefined;
      return {
        ...detail.data,
        hostname: typeof spec?.hostname === 'string' ? spec.hostname : undefined,
        port: typeof spec?.port === 'number' ? spec.port : undefined,
      };
    }));
    return rows.filter((row) => row !== null);
  },

  async unpublish(id: string, resourceId: string) {
    const { response, error } = await client().DELETE(resourcePath, {
      params: { path: { id, kind: 'route', resource_id: resourceId } },
    });
    if (!response.ok) throw new Error(error?.error ?? 'Could not make the route private.');
  },
};
