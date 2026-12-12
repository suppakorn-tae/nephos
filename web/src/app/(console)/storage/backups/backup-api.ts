// Public-API access for the Backups page (#762): the project's Virtual
// Machines, their backups, back up now, restore as new, the uncovered-volumes
// warning (STO-08) and — for administrators — the pool backup job.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

export type ResourceView = components['schemas']['ResourceView'];
export type BackupView = components['schemas']['BackupView'];
export type UncoveredVolumeView = components['schemas']['UncoveredVolumeView'];
export type RestoreView = components['schemas']['RestoreView'];
export type BackupJobView = components['schemas']['BackupJobView'];
export type BackupJobRequest = components['schemas']['BackupJobRequest'];

export interface ApiError {
  readonly status: number;
  readonly message: string;
}

export type ApiResult<T> =
  | { readonly data: T; readonly error: null }
  | { readonly data: null; readonly error: ApiError };

/** The body of the back-up-now route: where to write and an optional mode. */
export interface BackUpNowOptions {
  readonly storage: string;
  /** `snapshot`, `suspend` or `stop`; unset leaves the Proxmox default. */
  readonly mode?: string;
}

/** What the Backups page needs from the API; tests pass a fake. */
export interface BackupPageApi {
  listVms(projectId: string): Promise<ApiResult<readonly ResourceView[]>>;
  listBackups(
    projectId: string,
    vmId: string,
    storage: string,
  ): Promise<ApiResult<readonly BackupView[]>>;
  backUpNow(
    projectId: string,
    vmId: string,
    options: BackUpNowOptions,
  ): Promise<ApiResult<BackupView>>;
  restoreBackup(projectId: string, vmId: string, volid: string): Promise<ApiResult<RestoreView>>;
  listUncoveredVolumes(projectId: string): Promise<ApiResult<readonly UncoveredVolumeView[]>>;
  /** The pool backup job; a `403` means the caller is not an administrator. */
  getBackupJob(): Promise<ApiResult<BackupJobView>>;
  updateBackupJob(job: BackupJobRequest): Promise<ApiResult<BackupJobView>>;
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
export function createBackupApi(client = createNephosClient({ baseUrl: '' })): BackupPageApi {
  return {
    listVms: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/{kind}', {
          params: { path: { id: projectId, kind: 'vm' } },
        });
        return data ? ok(data) : failure(response.status, error, 'The Virtual Machines could not be loaded.');
      }),
    listBackups: (projectId, vmId, storage) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/vm/{vm}/backups', {
          params: { path: { id: projectId, vm: vmId }, query: { storage } },
        });
        return data ? ok(data) : failure(response.status, error, 'The backups could not be loaded.');
      }),
    backUpNow: (projectId, vmId, options) =>
      guard(async () => {
        const { data, error, response } = await client.POST('/api/projects/{id}/vm/{vm}/backups', {
          params: { path: { id: projectId, vm: vmId } },
          body: { storage: options.storage, ...(options.mode ? { mode: options.mode } : {}) },
        });
        return data ? ok(data) : failure(response.status, error, 'The backup failed.');
      }),
    restoreBackup: (projectId, vmId, volid) =>
      guard(async () => {
        const { data, error, response } = await client.POST(
          '/api/projects/{id}/vm/{vm}/backups/restore',
          {
            params: { path: { id: projectId, vm: vmId } },
            body: { volid },
          },
        );
        return data ? ok(data) : failure(response.status, error, 'The restore failed.');
      }),
    listUncoveredVolumes: (projectId) =>
      guard(async () => {
        const { data, error, response } = await client.GET(
          '/api/projects/{id}/backups/uncovered-volumes',
          { params: { path: { id: projectId } } },
        );
        return data ? ok(data) : failure(response.status, error, 'The volume check could not be loaded.');
      }),
    getBackupJob: () =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/admin/backup-job');
        return data ? ok(data) : failure(response.status, error, 'The backup job could not be loaded.');
      }),
    updateBackupJob: (job) =>
      guard(async () => {
        const { data, error, response } = await client.PUT('/api/admin/backup-job', {
          body: job,
        });
        return data ? ok(data) : failure(response.status, error, 'The backup job could not be saved.');
      }),
  };
}