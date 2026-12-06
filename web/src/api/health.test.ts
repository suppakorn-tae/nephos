// Tests for the typed health call: request path and result mapping, with a stub fetch.

import { describe, expect, it } from 'vitest';
import { createNephosClient } from './client';
import { isApiAlive } from './health';

function clientAnswering(respond: (request: Request) => Response | Promise<Response>) {
  const requests: Request[] = [];
  const client = createNephosClient({
    baseUrl: 'http://api.test',
    fetch: async (input) => {
      const request = input as Request;
      requests.push(request);
      return respond(request);
    },
  });
  return { client, requests };
}

describe('isApiAlive', () => {
  it('calls GET /healthz and is true on 200', async () => {
    const { client, requests } = clientAnswering(() => new Response(null, { status: 200 }));
    await expect(isApiAlive(client)).resolves.toBe(true);
    expect(requests).toHaveLength(1);
    expect(requests[0]!.method).toBe('GET');
    expect(new URL(requests[0]!.url).pathname).toBe('/healthz');
  });

  it('is false on a server error', async () => {
    const { client } = clientAnswering(() => new Response(null, { status: 503 }));
    await expect(isApiAlive(client)).resolves.toBe(false);
  });

  it('is false when the API cannot be reached', async () => {
    const { client } = clientAnswering(() => {
      throw new TypeError('fetch failed');
    });
    await expect(isApiAlive(client)).resolves.toBe(false);
  });
});
