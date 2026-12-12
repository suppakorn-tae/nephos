// Volume API requests and errors use the resource contract.
import { afterEach, expect, it, vi } from 'vitest';
import { createNephosClient } from '@/api/client';
import { createVolumeApi } from './volume-api';

afterEach(() => vi.unstubAllGlobals());
it('creates, attaches, grows, detaches and deletes with the expected payloads', async () => {
  const requests: { method: string; body: unknown }[] = [];
  const fetcher = vi.fn(async (input: RequestInfo | URL) => {
    const request = input as Request;
    requests.push({ method: request.method, body: request.method === 'DELETE' ? null : await request.json() });
    return Response.json({ resource_id: 'volume', operation_id: 'operation' }, { status: 202 });
  });
  const api = createVolumeApi(createNephosClient({ baseUrl: 'http://api.test', fetch: fetcher }));
  await api.create('project', 'data', 10, 'class');
  await api.patch('project', 'volume', { vm_id: 'machine' });
  await api.patch('project', 'volume', { size_gib: 20 });
  await api.patch('project', 'volume', { vm_id: null });
  await api.remove('project', 'volume');
  expect(requests).toEqual([
    { method: 'POST', body: { name: 'data', spec: { size_gib: 10, storage_class_id: 'class' } } },
    { method: 'PATCH', body: { spec: { vm_id: 'machine' } } },
    { method: 'PATCH', body: { spec: { size_gib: 20 } } },
    { method: 'PATCH', body: { spec: { vm_id: null } } },
    { method: 'DELETE', body: null },
  ]);
});
it('surfaces API errors', async () => {
  const api = createVolumeApi(createNephosClient({ baseUrl: 'http://api.test', fetch: vi.fn(async () => Response.json({ error: 'no capacity' }, { status: 409 })) }));
  await expect(api.create('project', 'data', 10, 'class')).rejects.toThrow('no capacity');
});
