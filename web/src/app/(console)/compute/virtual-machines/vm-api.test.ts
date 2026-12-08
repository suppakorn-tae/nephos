import { describe, expect, it, vi } from 'vitest';
import { createNephosClient } from '@/api/client';
import { createVmApi } from './vm-api';

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

function apiWith(handler: (request: Request) => Promise<Response> | Response) {
  const fetchStub = vi.fn(async (input: Request | string | URL, init?: RequestInit) =>
    handler(input instanceof Request ? input : new Request(new URL(String(input), 'http://x'), init)),
  );
  const client = createNephosClient({ baseUrl: 'http://x', fetch: fetchStub as unknown as typeof fetch });
  return { api: createVmApi(client), fetchStub };
}

const VM = {
  id: 'vm-1', project_id: 'p', kind: 'vm', name: 'dev-1', phase: 'ready', generation: 1,
  observed_generation: 1, created_at: '2026-12-08T10:00:00Z', updated_at: '2026-12-08T10:00:00Z',
};

describe('createVmApi', () => {
  it('returns data on 2xx for list, get and operation', async () => {
    const { api, fetchStub } = apiWith((request) =>
      request.url.includes('/operations/')
        ? json(200, { id: 'op-1', steps: [] })
        : request.url.endsWith('/vm')
          ? json(200, [VM])
          : json(200, { ...VM, conditions: [] }),
    );
    const list = await api.list('p');
    expect(list.error).toBeNull();
    expect(list.data?.[0]?.name).toBe('dev-1');
    expect((await api.get('p', 'vm-1')).data?.name).toBe('dev-1');
    expect((await api.operation('op-1')).data?.id).toBe('op-1');
    expect(fetchStub).toHaveBeenCalledTimes(3);
  });

  it('PATCHes desired_power and returns the operation id', async () => {
    let body: unknown;
    const { api } = apiWith(async (request) => {
      expect(request.method).toBe('PATCH');
      body = await request.json();
      return json(202, { resource_id: 'vm-1', operation_id: 'op-9' });
    });
    const result = await api.setPower('p', 'vm-1', 'stopped');
    expect(body).toEqual({ spec: { desired_power: 'stopped' } });
    expect(result.data).toEqual({ operationId: 'op-9' });
  });

  it('deletes and returns the operation id', async () => {
    const { api } = apiWith(() => json(202, { resource_id: 'vm-1', operation_id: 'op-2' }));
    expect((await api.remove('p', 'vm-1')).data).toEqual({ operationId: 'op-2' });
  });

  it('keeps the status and the server message on 404 and 501', async () => {
    const { api } = apiWith(() => json(404, { error: 'No such Virtual Machine.' }));
    const missing = await api.get('p', 'x');
    expect(missing.data).toBeNull();
    expect(missing.error).toEqual({ status: 404, message: 'No such Virtual Machine.' });

    const { api: api501 } = apiWith(() => json(501, { error: 'Not implemented.' }));
    expect((await api501.setPower('p', 'vm-1', 'running')).error?.status).toBe(501);
  });

  it('uses a fallback message when the error body has none', async () => {
    const { api } = apiWith(() => new Response('', { status: 500 }));
    const result = await api.list('p');
    expect(result.error?.status).toBe(500);
    expect(result.error?.message).toBe('The list could not be loaded.');
  });

  it('reports a network failure as status 0', async () => {
    const { api } = apiWith(() => {
      throw new TypeError('network down');
    });
    const result = await api.list('p');
    expect(result.data).toBeNull();
    expect(result.error).toEqual({ status: 0, message: 'Could not reach the Nephos API.' });
  });
});
