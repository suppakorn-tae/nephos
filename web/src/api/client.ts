// Typed Nephos API client: openapi-fetch over the types generated from openapi/nephos.json.

import createClient from 'openapi-fetch';
import type { paths } from './schema';

/** Where `nephos-web` reaches the API on the internal network (docs/architecture.md, Configuration). */
export const DEFAULT_API_URL = 'http://localhost:8080';

/**
 * `''` means same-origin: the dashboard proxies `/api` to the API, so a client
 * component must never call the absolute API URL (the browser blocks it
 * cross-origin, #1019). In the browser `''` becomes the page's own origin, so
 * the request URL is absolute for `Request` even where there is no document base.
 */
function resolveBaseUrl(baseUrl: string | undefined): string {
  if (baseUrl === '' && typeof window !== 'undefined') return window.location.origin;
  return baseUrl ?? process.env.NEPHOS_API_URL ?? DEFAULT_API_URL;
}

export type NephosClient = ReturnType<typeof createNephosClient>;

/**
 * Creates a client for the public API. Server components and route handlers
 * use it with the internal `NEPHOS_API_URL`; the paths and types come from the
 * OpenAPI document, so a changed endpoint fails `pnpm typecheck` here.
 *
 * `fetch` can be replaced, for tests.
 */
export function createNephosClient(options: { baseUrl?: string; fetch?: typeof fetch } = {}) {
  return createClient<paths>({
    baseUrl: resolveBaseUrl(options.baseUrl),
    ...(options.fetch ? { fetch: options.fetch } : {}),
  });
}
