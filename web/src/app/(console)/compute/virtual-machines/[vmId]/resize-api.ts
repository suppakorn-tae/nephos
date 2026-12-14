// The resize write: PATCH the Virtual Machine's spec — the same generic
// resource route the power action uses. #748 extended it with the room
// check: a growth the host cannot fit comes back 422 with the reason in
// `error`, which the panel surfaces as the room error.

import { createNephosClient } from '@/api/client';
import type { ApiError, ApiResult } from '../vm-api';
import type { ResizeSpec } from './resize-model';

export type { ResizeSpec } from './resize-model';

/** Sends one resize request; tests pass a fake. */
export type ResizeApi = (
  projectId: string,
  vmId: string,
  spec: ResizeSpec,
) => Promise<ApiResult<{ operationId: string | null }>>;

const NETWORK: ApiError = { status: 0, message: 'Could not reach the Nephos API.' };

/** The 422/4xx body is `{ error: "<reason>; <hint>" }` (ErrorView). */
function errorOf(status: number, error: unknown, fallback: string): ApiError {
  const message =
    typeof error === 'object' && error !== null && typeof (error as { error?: unknown }).error === 'string'
      ? (error as { error: string }).error
      : fallback;
  return { status, message };
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createResizeApi(client = createNephosClient({ baseUrl: '' })): ResizeApi {
  return async (projectId, vmId, spec) => {
    try {
      const { data, error, response } = await client.PATCH(
        '/api/projects/{id}/{kind}/{resource_id}',
        {
          params: { path: { id: projectId, kind: 'vm', resource_id: vmId } },
          body: { spec: { ...spec } },
        },
      );
      return data
        ? { data: { operationId: data.operation_id ?? null }, error: null }
        : { data: null, error: errorOf(response.status, error, 'The resize was refused.') };
    } catch {
      return { data: null, error: NETWORK };
    }
  };
}