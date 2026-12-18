// Public-API access for Create Virtual Machine: lookups, key generation and create.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

export type ShapeSeriesView = components['schemas']['ShapeSeriesView'];
export type ShapeView = components['schemas']['ShapeView'];
export type FamilyView = components['schemas']['FamilyView'];
export type BuildView = components['schemas']['BuildView'];
export type SubnetView = components['schemas']['SubnetView'];
export type HostView = components['schemas']['HostView'];
export type DeviceView = components['schemas']['DeviceView'];
export type SshKeyView = components['schemas']['SshKeyView'];
export type GenerateSshKeyResponse = components['schemas']['GenerateSshKeyResponse'];
export type AddonView = components['schemas']['AddonView'];
export type StorageClassView = components['schemas']['StorageClassView'];
export type WriteResourceRequest = components['schemas']['WriteResourceRequest'];

export interface ApiError {
  readonly status: number;
  readonly message: string;
}

export type ApiResult<T> =
  | { readonly data: T; readonly error: null }
  | { readonly data: null; readonly error: ApiError };

/** What the page needs from the API; tests pass a fake. */
export interface CreateVmApi {
  shapes(): Promise<ApiResult<ShapeSeriesView[]>>;
  families(): Promise<ApiResult<FamilyView[]>>;
  builds(): Promise<ApiResult<BuildView[]>>;
  subnets(projectId: string): Promise<ApiResult<SubnetView[]>>;
  /** Admin-only; a 403 answers an empty list, so non-admins just get no pin. */
  hosts(): Promise<ApiResult<HostView[]>>;
  /** The devices the project may use for its Virtual Machines (DEV-03). */
  devices(projectId: string): Promise<ApiResult<DeviceView[]>>;
  /** The classes the boot disk can live on; one is the default (VM-01). */
  storageClasses(): Promise<ApiResult<StorageClassView[]>>;
  savedKeys(): Promise<ApiResult<SshKeyView[]>>;
  /** The enabled add-on catalog the picker offers (ADD-02). */
  addons(): Promise<ApiResult<AddonView[]>>;
  /** The private key comes back once (KEY-02); it is never logged or stored. */
  generateKey(): Promise<ApiResult<GenerateSshKeyResponse>>;
  create(
    projectId: string,
    body: WriteResourceRequest,
  ): Promise<ApiResult<{ resourceId: string; operationId: string | null }>>;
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

/** The API client the page uses: same origin, the session cookie rides along. */
export function createCreateVmApi(client = createNephosClient({ baseUrl: '' })): CreateVmApi {
  return {
    shapes: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/shapes');
        return data ? ok(data) : failure(response.status, error, 'The shapes could not be loaded.');
      }),
    families: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/images/families');
        return data
          ? ok(data)
          : failure(response.status, error, 'The image releases could not be loaded.');
      }),
    builds: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/images/builds');
        return data
          ? ok(data)
          : failure(response.status, error, 'The image builds could not be loaded.');
      }),
    subnets: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/subnets', {
          params: { path: { id: projectId } },
        });
        return data ? ok(data) : failure(response.status, error, 'The subnets could not be loaded.');
      }),
    hosts: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/hosts');
        if (data) return ok(data);
        // Not an administrator: pinning is simply not offered (VM-10).
        if (response.status === 403) return ok([]);
        return failure(response.status, error, 'The hosts could not be loaded.');
      }),
    devices: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/devices', {
          params: { path: { id: projectId } },
        });
        return data
          ? ok(data)
          : failure(response.status, error, 'The devices could not be loaded.');
      }),
    storageClasses: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/storage-classes');
        return data
          ? ok(data)
          : failure(response.status, error, 'The storage classes could not be loaded.');
      }),
    savedKeys: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/profile/ssh-keys');
        return data
          ? ok(data)
          : failure(response.status, error, 'The saved keys could not be loaded.');
      }),
    addons: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/addons');
        return data ? ok(data) : failure(response.status, error, 'The add-ons could not be loaded.');
      }),
    generateKey: () =>
      guard(async () => {
        const { data, error, response } = await client.POST('/api/profile/ssh-keys/generate');
        return data
          ? ok(data)
          : failure(response.status, error, 'The key pair could not be generated.');
      }),
    create: (projectId, body) =>
      guard(async () => {
        const { data, error, response } = await client.POST('/api/projects/{id}/{kind}', {
          params: { path: { id: projectId, kind: 'vm' } },
          body,
        });
        return data
          ? ok({ resourceId: data.resource_id, operationId: data.operation_id ?? null })
          : failure(response.status, error, 'The Virtual Machine could not be created.');
      }),
  };
}
