// Nephos API access for the Virtual Machine "Security groups" section (#728):
// read the ordered `security_group_ids` of the spec, list the project's groups
// and PATCH the full ordered list. Tests pass a fake.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import type { ApiError, ApiResult } from '../vm-api';

export type SecurityGroupView = components['schemas']['ResourceView'];

/** The attached groups as the read returns them, plus the apply state. */
export interface AttachedGroups {
  readonly ids: readonly string[];
  /** True while the reconciler has not applied the newest generation yet. */
  readonly pending: boolean;
}

/** What the section needs from the API; tests pass a fake. */
export interface SecurityGroupsApi {
  attached(projectId: string, vmId: string): Promise<ApiResult<AttachedGroups>>;
  groups(projectId: string): Promise<ApiResult<readonly SecurityGroupView[]>>;
  /** PATCH the Virtual Machine spec with the full ordered list. */
  setGroups(projectId: string, vmId: string, ids: readonly string[]): Promise<ApiResult<null>>;
}

const NETWORK: ApiError = { status: 0, message: 'Could not reach the Nephos API.' };

function ok<T>(data: T): ApiResult<T> {
  return { data, error: null };
}

/** The error body is `{ error: "<reason>; <hint>" }` (ErrorView): show it as is. */
function failure(status: number, error: unknown, fallback: string): { data: null; error: ApiError } {
  const message =
    typeof error === 'object' && error !== null && typeof (error as { error?: unknown }).error === 'string'
      ? (error as { error: string }).error
      : fallback;
  return { data: null, error: { status, message } };
}

async function guard<T>(run: () => Promise<ApiResult<T>>): Promise<ApiResult<T>> {
  try {
    return await run();
  } catch {
    return { data: null, error: NETWORK };
  }
}

/** Fail closed: anything but an array of strings is not a list we may PATCH back. */
function idsOf(spec: unknown): string[] | null {
  const ids = (spec as { security_group_ids?: unknown } | null | undefined)?.security_group_ids;
  if (ids === undefined) return [];
  return Array.isArray(ids) && ids.every((id) => typeof id === 'string') ? (ids as string[]) : null;
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createSecurityGroupsApi(client = createNephosClient({ baseUrl: '' })): SecurityGroupsApi {
  return {
    attached: (projectId, vmId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/{kind}/{resource_id}', {
          params: { path: { id: projectId, kind: 'vm', resource_id: vmId } },
        });
        if (!data) return failure(response.status, error, 'The security groups could not be loaded.');
        const ids = idsOf(data.spec);
        if (!ids) {
          return failure(response.status, null, 'The security groups use an unsupported format.');
        }
        return ok({ ids, pending: data.generation > data.observed_generation });
      }),
    groups: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/{kind}', {
          params: { path: { id: projectId, kind: 'secgroup' } },
        });
        return data
          ? ok(data)
          : failure(response.status, error, 'The security groups could not be loaded.');
      }),
    setGroups: (projectId, vmId, ids) =>
      guard(async () => {
        const { data, error, response } = await client.PATCH('/api/projects/{id}/{kind}/{resource_id}', {
          params: { path: { id: projectId, kind: 'vm', resource_id: vmId } },
          body: { spec: { security_group_ids: [...ids] } },
        });
        return data
          ? ok(null)
          : failure(response.status, error, 'The security groups could not be changed.');
      }),
  };
}
