// Liveness check of the Nephos API through the generated client.

import { createNephosClient, type NephosClient } from './client';

/**
 * Calls `GET /healthz` (process liveness, no dependency checked) and says
 * whether the API answered 2xx. A network failure counts as "not reachable",
 * never as an exception, so callers can render a status line without a
 * try/catch.
 */
export async function isApiAlive(client: NephosClient = createNephosClient()): Promise<boolean> {
  try {
    const { response } = await client.GET('/healthz');
    return response.ok;
  } catch {
    return false;
  }
}
