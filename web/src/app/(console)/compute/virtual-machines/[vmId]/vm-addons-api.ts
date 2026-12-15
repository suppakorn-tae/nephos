// Nephos API access for the Virtual Machine add-ons card (#781): the read-only
// add-on list of #924 and the install action of #931. Tests pass a fake; the
// browser uses the generated client.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import type { ApiResult } from '../vm-api';

export type VmAddonView = components['schemas']['VmAddonView'];
export type AddonView = components['schemas']['AddonView'];
export type InstallAddonsView = components['schemas']['InstallAddonsView'];

/** What the add-ons card needs from the API; tests pass a fake. */
export interface AddonsApi {
  addons(projectId: string, vmId: string): Promise<ApiResult<VmAddonView[]>>;
  /** The enabled add-on catalog the install picker offers. */
  catalog(): Promise<ApiResult<AddonView[]>>;
  /** `POST /api/projects/{id}/vm/{vm}/addons` — request an agent install. */
  install(
    projectId: string,
    vmId: string,
    body: { addons: Array<{ id: string; version?: string | null }> },
  ): Promise<ApiResult<InstallAddonsView>>;
}

function ok<T>(data: T): ApiResult<T> {
  return { data, error: null };
}

function failure(status: number, _error: unknown, fallback: string): ApiResult<never> {
  const message =
    typeof _error === 'object' && _error !== null && typeof (_error as { error?: unknown }).error === 'string'
      ? (_error as { error: string }).error
      : fallback;
  return { data: null, error: { status, message } };
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createVmAddonsApi(client = createNephosClient({ baseUrl: '' })): AddonsApi {
  return {
    addons: async (projectId, vmId) => {
      const { data, error: _error, response } = await client.GET('/api/projects/{id}/vm/{vm}/addons', {
        params: { path: { id: projectId, vm: vmId } },
      });
      return data
        ? { data, error: null }
        : {
            data: null,
            error: { status: response.status, message: 'The add-ons could not be loaded.' },
          };
    },
    catalog: async () => {
      const { data, error, response } = await client.GET('/api/addons');
      return data ? ok(data) : failure(response.status, error, 'The add-ons could not be loaded.');
    },
    install: async (projectId, vmId, body) => {
      const { data, error: _error, response } = await client.POST(
        '/api/projects/{id}/vm/{vm}/addons',
        { params: { path: { id: projectId, vm: vmId } }, body },
      );
      return data
        ? ok(data)
        : failure(response.status, _error, 'The add-on install could not be requested.');
    },
  };
}
