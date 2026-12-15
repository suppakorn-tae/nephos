// Nephos API access for the Virtual Machine add-ons card (#781): the read-only
// add-on list of #924. Tests pass a fake; the browser uses the generated client.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import type { ApiResult } from '../vm-api';

export type VmAddonView = components['schemas']['VmAddonView'];

/** What the add-ons card needs from the API; tests pass a fake. */
export interface AddonsApi {
  addons(projectId: string, vmId: string): Promise<ApiResult<VmAddonView[]>>;
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createVmAddonsApi(client = createNephosClient({ baseUrl: '' })): AddonsApi {
  return {
    addons: async (projectId, vmId) => {
      try {
        const { data, response } = await client.GET('/api/projects/{id}/vm/{vm}/addons', {
          params: { path: { id: projectId, vm: vmId } },
        });
        return data
          ? { data, error: null }
          : {
              data: null,
              error: { status: response.status, message: 'The add-ons could not be loaded.' },
            };
      } catch {
        return { data: null, error: { status: 0, message: 'Could not reach the Nephos API.' } };
      }
    },
  };
}
