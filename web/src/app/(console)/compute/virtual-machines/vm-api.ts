// Public-API access for Virtual Machines: list, detail, operation steps, power actions and delete.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

export type ResourceView = components['schemas']['ResourceView'];
export type ResourceDetail = components['schemas']['ResourceDetail'];
export type OperationView = components['schemas']['OperationView'];

/** Desired power states the API's Virtual Machine spec accepts (VM-07). */
export type DesiredPower = 'running' | 'stopped' | 'restarting';

export interface ApiError {
  readonly status: number;
  readonly message: string;
}

export type ApiResult<T> =
  | { readonly data: T; readonly error: null }
  | { readonly data: null; readonly error: ApiError };

/** What the pages need from the API; tests pass a fake. */
export interface VmApi {
  list(projectId: string): Promise<ApiResult<readonly ResourceView[]>>;
  get(projectId: string, vmId: string): Promise<ApiResult<ResourceDetail>>;
  operation(operationId: string): Promise<ApiResult<OperationView>>;
  setPower(
    projectId: string,
    vmId: string,
    power: DesiredPower,
  ): Promise<ApiResult<{ operationId: string | null }>>;
  remove(projectId: string, vmId: string): Promise<ApiResult<{ operationId: string | null }>>;
}

function ok<T>(data: T): ApiResult<T> {
  return { data, error: null };
}

function failure(status: number, error: unknown, fallback: string): ApiResult<never> {
  const message =
    typeof error === 'object' && error !== null && typeof (error as { error?: unknown }).error === 'string'
      ? (error as { error: string }).error
      : fallback;
  return { data: null, error: { status, message } };
}

const NETWORK: ApiError = { status: 0, message: 'Could not reach the Nephos API.' };

async function guard<T>(run: () => Promise<ApiResult<T>>): Promise<ApiResult<T>> {
  try {
    return await run();
  } catch {
    return { data: null, error: NETWORK };
  }
}

/** The API client the browser uses: same origin, the session cookie rides along. */
export function createVmApi(client = createNephosClient({ baseUrl: '' })): VmApi {
  return {
    list: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/{kind}', {
          params: { path: { id: projectId, kind: 'vm' } },
        });
        return data
          ? ok(data)
          : failure(response.status, error, 'The list could not be loaded.');
      }),
    get: (projectId, vmId) =>
      guard(async () => {
        const { data, error, response } = await client.GET(
          '/api/projects/{id}/{kind}/{resource_id}',
          { params: { path: { id: projectId, kind: 'vm', resource_id: vmId } } },
        );
        return data
          ? ok(data)
          : failure(response.status, error, 'The Virtual Machine could not be loaded.');
      }),
    operation: (operationId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/operations/{id}', {
          params: { path: { id: operationId } },
        });
        return data
          ? ok(data)
          : failure(response.status, error, 'The steps could not be loaded.');
      }),
    setPower: (projectId, vmId, power) =>
      guard(async () => {
        const { data, error, response } = await client.PATCH(
          '/api/projects/{id}/{kind}/{resource_id}',
          {
            params: { path: { id: projectId, kind: 'vm', resource_id: vmId } },
            body: { spec: { desired_power: power } },
          },
        );
        return data
          ? ok({ operationId: data.operation_id ?? null })
          : failure(response.status, error, 'The power action failed.');
      }),
    remove: (projectId, vmId) =>
      guard(async () => {
        const { data, error, response } = await client.DELETE(
          '/api/projects/{id}/{kind}/{resource_id}',
          { params: { path: { id: projectId, kind: 'vm', resource_id: vmId } } },
        );
        return data
          ? ok({ operationId: data.operation_id ?? null })
          : failure(response.status, error, 'The Virtual Machine could not be deleted.');
      }),
  };
}
