// The rebuild write: POST /api/projects/{id}/vm/{vm}/rebuild with the typed VM name (IMG-12).
// 202 starts an operation; 409 and 422 carry the reason in `error`, which the dialog shows inline.

import { createNephosClient } from '@/api/client';
import type { ApiError, ApiResult } from '../vm-api';

/** Sends one rebuild request; tests pass a fake. */
export type RebuildApi = (
  projectId: string,
  vmId: string,
  confirmName: string,
) => Promise<ApiResult<{ operationId: string | null }>>;

const NETWORK: ApiError = { status: 0, message: 'Could not reach the Nephos API.' };

function errorOf(status: number, error: unknown, fallback: string): ApiError {
  const message =
    typeof error === 'object' && error !== null && typeof (error as { error?: unknown }).error === 'string'
      ? (error as { error: string }).error
      : fallback;
  return { status, message };
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createRebuildApi(client = createNephosClient({ baseUrl: '' })): RebuildApi {
  return async (projectId, vmId, confirmName) => {
    try {
      const { data, error, response } = await client.POST('/api/projects/{id}/vm/{vm}/rebuild', {
        params: { path: { id: projectId, vm: vmId } },
        body: { confirm_name: confirmName },
      });
      return data
        ? { data: { operationId: data.operation_id ?? null }, error: null }
        : { data: null, error: errorOf(response.status, error, 'The rebuild was refused.') };
    } catch {
      return { data: null, error: NETWORK };
    }
  };
}
