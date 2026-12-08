import { describe, expect, it, vi } from 'vitest';
import { createNephosClient } from '@/api/client';
import { createCreateVmApi } from './create-vm-api';

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

function apiWith(handler: (request: Request) => Promise<Response> | Response) {
  const fetchStub = vi.fn(async (input: Request | string | URL, init?: RequestInit) =>
    handler(input instanceof Request ? input : new Request(new URL(String(input), 'http://x'), init)),
  );
  const client = createNephosClient({ baseUrl: 'http://x', fetch: fetchStub as unknown as typeof fetch });
  return { api: createCreateVmApi(client), fetchStub };
}

describe('createCreateVmApi', () => {
  it('hosts treats 403 as an empty list', async () => {
    const { api } = apiWith(() => json(403, { error: 'administrators only' }));
    const result = await api.hosts();
    expect(result.error).toBeNull();
    expect(result.data).toEqual([]);
  });

  it('create posts to /api/projects/{id}/vm', async () => {
    let method: string | undefined;
    let url: string | undefined;
    let body: unknown;
    const { api } = apiWith(async (request) => {
      method = request.method;
      url = request.url;
      body = await request.json();
      return json(202, { resource_id: 'vm-9', operation_id: 'op-9' });
    });
    const bodyToSend = { name: 'web-1', spec: { vcpu: 2, memory_mib: 4096 } };
    const result = await api.create('p-1', bodyToSend);
    expect(method).toBe('POST');
    expect(url).toBe('http://x/api/projects/p-1/vm');
    expect(body).toEqual(bodyToSend);
    expect(result.data).toEqual({ resourceId: 'vm-9', operationId: 'op-9' });
  });
});
