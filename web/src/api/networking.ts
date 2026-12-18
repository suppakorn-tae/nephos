// Public-API data access for the networking pages: VPCs, their subnets, and creating a subnet.

/**
 * ARC-01: the dashboard only ever reads through the public HTTP API. These
 * calls go to the very same base URL as the generated client in `./client.ts`
 * and send the session cookie, so swapping them onto the generated client is a
 * one-file change.
 *
 * They are written with `fetch` rather than the typed `openapi-fetch` client
 * because the VPC and subnet routes do not exist in `openapi/nephos.json` yet —
 * they land with the VPC provider (#33) and the subnet provider (#34). A path
 * the generated types do not know would fail `pnpm typecheck`, so until those
 * issues merge, the contract is declared here. When the endpoints reach the
 * document, delete the hand-written routes below and call the generated
 * `client.GET('/api/projects/{id}/vpcs', …)` instead; the field shapes are kept
 * in the document's snake_case so that switch is mechanical.
 */

import { DEFAULT_API_URL } from './client';

function baseUrl(): string {
  // In the browser the requests go same-origin (the dashboard proxies /api); the
  // absolute API URL is for the server side only. Otherwise mirror `./client.ts`.
  if (typeof window !== 'undefined') return '';
  return process.env.NEPHOS_API_URL ?? DEFAULT_API_URL;
}

// — Contract (assumed, pending #33 / #34) ---------------------------------------------------

/** One VPC in a project. `cidr` is the VPC's primary range. */
export interface VpcView {
  readonly id: string;
  readonly name: string;
  readonly cidr: string;
  readonly subnet_count: number;
  readonly created_at: string;
}

/** One subnet of a VPC. `gateway_ip` is `null` when the SDN has not set one. */
export interface SubnetView {
  readonly id: string;
  readonly name: string;
  readonly cidr: string;
  readonly gateway_ip: string | null;
  readonly snat: boolean;
  readonly created_at: string;
}

/** A VPC with its subnets, as the detail page reads it. */
export interface VpcDetailView extends VpcView {
  readonly subnets: readonly SubnetView[];
}

/** Body the "Add subnet" dialog sends. */
export interface CreateSubnetRequest {
  readonly name: string;
  readonly cidr: string;
  readonly gateway_ip: string | null;
  readonly snat: boolean;
}

/**
 * How a call failed. `unavailable` marks the cases the UI should render as
 * "the data is not here right now" (route not deployed yet, or the API is
 * unreachable) rather than as a real, dismissable error — the endpoints behind
 * this page ship with #33/#34, so this is the expected state until then.
 */
export interface NetworkApiError {
  readonly message: string;
  readonly status: number;
  readonly unavailable: boolean;
}

export interface NetworkResult<T> {
  readonly data: T | null;
  readonly error: NetworkApiError | null;
  readonly status: number;
}

// — Normalising helpers ----------------------------------------------------------------------
// The server is not written yet; parse defensively so a half-filled payload or a
// missing field yields a sensible row instead of throwing on the reader.

function asString(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value : fallback;
}

function asCount(value: unknown, fallback = 0): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
}

function asBool(value: unknown): boolean {
  return value === true;
}

function asNullableString(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null;
}

function normaliseVpc(raw: unknown): VpcView | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const record = raw as Record<string, unknown>;
  const id = asString(record.id ?? record.vpc_id);
  if (!id) return null;
  return {
    id,
    name: asString(record.name, id),
    cidr: asString(record.cidr ?? record.range ?? record.cidr_block),
    subnet_count: asCount(record.subnet_count ?? record.subnets_count),
    created_at: asString(record.created_at),
  };
}

function normaliseSubnet(raw: unknown): SubnetView | null {
  if (typeof raw === 'string') {
    // Some back-ends first ship subnets as bare CIDR strings.
    return { id: raw, name: raw, cidr: raw, gateway_ip: null, snat: false, created_at: '' };
  }
  if (typeof raw !== 'object' || raw === null) return null;
  const record = raw as Record<string, unknown>;
  const cidr = asString(record.cidr ?? record.cidr_block);
  const id = asString(record.id ?? record.subnet_id, cidr);
  if (!id && !cidr) return null;
  return {
    id: id || cidr,
    name: asString(record.name, cidr || id),
    cidr,
    gateway_ip: asNullableString(record.gateway_ip ?? record.gateway),
    snat: asBool(record.snat ?? record.enable_snat),
    created_at: asString(record.created_at),
  };
}

function listOf(raw: unknown): unknown[] {
  if (Array.isArray(raw)) return raw;
  // A `{ items: [...] }` or `{ vpcs: [...] }` envelope is common too.
  if (typeof raw === 'object' && raw !== null) {
    const record = raw as Record<string, unknown>;
    for (const key of ['items', 'vpcs', 'subnets', 'results']) {
      const value = record[key];
      if (Array.isArray(value)) return value;
    }
  }
  return [];
}

// — Transport --------------------------------------------------------------------------------

type FetchLike = typeof fetch;

interface RequestOptions {
  readonly fetch?: FetchLike;
  readonly signal?: AbortSignal;
}

interface CallOptions extends RequestOptions {
  readonly method?: 'GET' | 'POST';
  readonly body?: unknown;
}

function errorFrom(status: number, fallback: string, payload: unknown): NetworkApiError {
  let message = fallback;
  if (typeof payload === 'object' && payload !== null) {
    const record = payload as Record<string, unknown>;
    const detail = record.error ?? record.message ?? record.detail;
    if (typeof detail === 'string' && detail.length > 0) message = detail;
    else if (typeof record.error === 'object' && record.error !== null) {
      const inner = (record.error as Record<string, unknown>).message;
      if (typeof inner === 'string' && inner.length > 0) message = inner;
    }
  }
  // 404/405: the route is not in the shipped server yet. 5xx and network
  // failures (status 0): the API could not be reached. Both are "unavailable".
  const unavailable = status === 0 || status === 404 || status === 405 || status >= 500;
  return { message, status, unavailable };
}

async function call<T>(
  path: string,
  { fetch: fetchImpl, signal, method = 'GET', body }: CallOptions,
): Promise<NetworkResult<T>> {
  const doFetch = fetchImpl ?? fetch;
  let response: Awaited<ReturnType<FetchLike>>;
  try {
    response = await doFetch(`${baseUrl()}${path}`, {
      method,
      credentials: 'include',
      headers: {
        accept: 'application/json',
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      ...(signal ? { signal } : {}),
    });
  } catch {
    // DNS / connection refused / aborted: nothing came back at all.
    return {
      data: null,
      status: 0,
      error: { message: 'Could not reach the Nephos API.', status: 0, unavailable: true },
    };
  }

  let payload: unknown = null;
  const text = await response.text().catch(() => '');
  if (text) {
    try {
      payload = JSON.parse(text);
    } catch {
      payload = null;
    }
  }

  if (!response.ok) {
    const fallback =
      response.status === 401
        ? 'Please sign in again.'
        : response.status === 403
          ? 'You do not have access to this project.'
          : response.status === 404
            ? 'This page is not available yet.'
            : 'The request failed.';
    return { data: null, status: response.status, error: errorFrom(response.status, fallback, payload) };
  }

  return { data: payload as T, status: response.status, error: null };
}

function enc(value: string): string {
  return encodeURIComponent(value);
}

// — Public API -------------------------------------------------------------------------------

/** `GET /api/projects/{id}/vpcs` — every VPC in one project. */
export async function listVpcs(
  projectId: string,
  options: RequestOptions = {},
): Promise<NetworkResult<readonly VpcView[]>> {
  const result = await call<unknown>(`/api/projects/${enc(projectId)}/vpcs`, options);
  if (result.error) return { data: null, status: result.status, error: result.error };
  const rows = listOf(result.data)
    .map(normaliseVpc)
    .filter((row): row is VpcView => row !== null);
  return { data: rows, status: result.status, error: null };
}

/** `GET /api/projects/{id}/vpcs/{vpcId}` — one VPC with its subnets. */
export async function getVpc(
  projectId: string,
  vpcId: string,
  options: RequestOptions = {},
): Promise<NetworkResult<VpcDetailView | null>> {
  const result = await call<unknown>(
    `/api/projects/${enc(projectId)}/vpcs/${enc(vpcId)}`,
    options,
  );
  if (result.error) return { data: null, status: result.status, error: result.error };
  const raw = result.data;
  if (typeof raw !== 'object' || raw === null) {
    return { data: null, status: result.status, error: null };
  }
  const base = normaliseVpc(raw);
  if (!base) return { data: null, status: result.status, error: null };
  const record = raw as Record<string, unknown>;
  const subnets = listOf(record.subnets ?? record.subnet_list)
    .map(normaliseSubnet)
    .filter((row): row is SubnetView => row !== null);
  return { data: { ...base, subnets }, status: result.status, error: null };
}

/** `POST /api/projects/{id}/vpcs/{vpcId}/subnets` — add a subnet to a VPC. */
export async function createSubnet(
  projectId: string,
  vpcId: string,
  body: CreateSubnetRequest,
  options: RequestOptions = {},
): Promise<NetworkResult<SubnetView | null>> {
  const result = await call<unknown>(
    `/api/projects/${enc(projectId)}/vpcs/${enc(vpcId)}/subnets`,
    { ...options, method: 'POST', body },
  );
  if (result.error) return { data: null, status: result.status, error: result.error };
  return { data: normaliseSubnet(result.data), status: result.status, error: null };
}
