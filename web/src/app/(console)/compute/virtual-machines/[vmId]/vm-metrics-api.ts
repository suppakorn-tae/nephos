// Nephos API access for the Virtual Machine metrics panel (MON-01): the
// read-through series endpoint of #763. Tests pass a fake; the browser uses
// the generated client, so a changed endpoint fails `pnpm typecheck` here.

import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import type { ApiError, ApiResult } from '../vm-api';

export type VmMetricsView = components['schemas']['VmMetricsView'];
export type MetricPointView = components['schemas']['MetricPointView'];

/** The time frames the API accepts; `hour` is also the server's default. */
export type MetricsTimeframe = 'hour' | 'day' | 'week' | 'month' | 'year';

/** What the metrics panel needs from the API; tests pass a fake. */
export interface MetricsApi {
  metrics(
    projectId: string,
    vmId: string,
    timeframe: MetricsTimeframe,
  ): Promise<ApiResult<VmMetricsView>>;
}

function ok<T>(data: T): ApiResult<T> {
  return { data, error: null };
}

function failure(status: number, error: unknown, fallback: string): ApiResult<never> {
  const message =
    typeof error === 'object' &&
    error !== null &&
    typeof (error as { error?: unknown }).error === 'string'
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
export function createVmMetricsApi(client = createNephosClient({ baseUrl: '' })): MetricsApi {
  return {
    metrics: (projectId, vmId, timeframe) =>
      guard(async () => {
        const { data, error, response } = await client.GET('/api/projects/{id}/vm/{vm}/metrics', {
          params: { path: { id: projectId, vm: vmId }, query: { timeframe } },
        });
        return data
          ? ok(data)
          : failure(response.status, error, 'The metrics could not be loaded.');
      }),
  };
}