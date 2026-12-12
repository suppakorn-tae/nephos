// Shell data coverage: the loadCurrentUser fetch wrapper must carry the
// Request's headers (issue #674, mirroring PR #670's fix for the sign-in
// wrapper) and keep forwarding the session cookie.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { SESSION_COOKIE } from './shell-types';
import { loadCurrentUser } from './shell-data';

// The cookie jar the mocked `next/headers` cookie store reads, and the
// options (including the fetch wrapper) shell-data hands to the client
// factory. The test drives the captured wrapper directly, the way
// openapi-fetch does.
const { cookieJar, capturedOptions } = vi.hoisted(() => {
  const cookieJar = new Map<string, string>();
  const capturedOptions: {
    current?: { baseUrl?: string; fetch?: typeof fetch };
  } = {};
  return { cookieJar, capturedOptions };
});

vi.mock('next/headers', () => ({
  cookies: vi.fn(() =>
    Promise.resolve({
      get: (name: string) =>
        cookieJar.has(name) ? { name, value: cookieJar.get(name) } : undefined,
    }),
  ),
}));

// Stand-in for the generated client: captures the wrapper shell-data passes
// and answers GET by calling it the way openapi-fetch 0.17 does —
// fetch(request, undefined), headers on the Request object, init unset.
vi.mock('@/api/client', () => ({
  DEFAULT_API_URL: 'http://api.test',
  createNephosClient: (options: { baseUrl?: string; fetch?: typeof fetch }) => {
    capturedOptions.current = options;
    return {
      GET: async (path: string) => {
        const response = await options.fetch!(
          new Request(`http://api.test${path}`, { method: 'GET' }),
          undefined,
        );
        if (!response.ok) {
          return { data: undefined, error: await response.text() };
        }
        return { data: await response.json(), error: undefined };
      },
    };
  },
}));

// A UserView answer shaped like the generated schema (web/src/api/schema.d.ts).
const USER = {
  id: '019b-4f7a-7000-8000-000000000674',
  created_at: '2026-01-01T00:00:00Z',
  disabled: false,
  email: 'tae@example.com',
  first_name: 'Tae',
  has_password: true,
  is_admin: true,
  last_name: 'K',
  must_change: false,
  theme: 'system',
  timezone: 'Asia/Bangkok',
  username: 'tae',
};

interface RecordedRequest {
  url: string;
  method: string;
  contentType?: string;
  cookie?: string;
}

/** Stub the global fetch and record every request the wrapper forwards. */
function stubFetch() {
  const requests: RecordedRequest[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      // Model the real fetch the way the spec (and Next's patched fetch)
      // behaves: when init.headers IS set, it REPLACES the Request's header
      // list — it never merges (WHATWG fetch). openapi-fetch calls
      // fetch(request, undefined), so the headers live on the Request.
      const headers =
        input instanceof Request
          ? init?.headers !== undefined
            ? new Headers(init.headers)
            : new Headers(input.headers)
          : new Headers(init?.headers);
      requests.push({
        url: input instanceof Request ? input.url : String(input),
        method:
          input instanceof Request ? input.method : (init?.method ?? 'GET'),
        contentType: headers.get('content-type') ?? undefined,
        cookie: headers.get('cookie') ?? undefined,
      });
      return new Response(JSON.stringify(USER), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }),
  );
  return requests;
}

describe('shell data fetch wrapper', () => {
  beforeEach(() => {
    cookieJar.clear();
    capturedOptions.current = undefined;
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('keeps Content-Type on a POST through the wrapper', async () => {
    // Issue #674 regression (B1 pattern from PR #670): openapi-fetch calls
    // the wrapper as fetch(request, undefined) — the Content-Type of a
    // body-carrying POST lives on the Request. The wrapper must source its
    // headers from there: init.headers REPLACES the Request's list per the
    // fetch spec, and a list rebuilt from init alone strips Content-Type,
    // which makes axum's Json extractor answer 415. shell-data is GET-only
    // today; this closes the latent trap before a mutating call uses it.
    cookieJar.set(SESSION_COOKIE, 'session-token');
    const requests = stubFetch();
    // Instantiating the shell client (via loadCurrentUser) hands the wrapper
    // to the factory; drive it afterwards with a POST, the way openapi-fetch
    // would: headers on the Request, init unset.
    await loadCurrentUser();
    const wrapper = capturedOptions.current?.fetch;
    expect(wrapper).toBeTypeOf('function');
    const post = new Request('http://api.test/api/projects', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: 'default' }),
    });
    await wrapper!(post, undefined);
    const posted = requests.find((request) => request.method === 'POST');
    expect(posted?.contentType).toBe('application/json');
    expect(posted?.cookie).toContain(`${SESSION_COOKIE}=session-token`);
  });

  it('forwards the session cookie on the shell GET and maps the user', async () => {
    cookieJar.set(SESSION_COOKIE, 'session-token');
    const requests = stubFetch();

    const user = await loadCurrentUser();

    expect(requests).toHaveLength(1);
    expect(requests[0]?.url).toBe('http://api.test/api/auth/me');
    expect(requests[0]?.cookie).toContain(`${SESSION_COOKIE}=session-token`);
    expect(user).toEqual({
      name: 'Tae K',
      email: 'tae@example.com',
      isAdmin: true,
      timezone: 'Asia/Bangkok',
      theme: 'system',
    });
  });

  it('sends no Cookie header when there is no session', async () => {
    const requests = stubFetch();

    await loadCurrentUser();

    expect(requests[0]?.cookie).toBeUndefined();
  });
});
describe('project loading', () => {
  afterEach(() => vi.unstubAllGlobals());
  it('loads visible projects with the session cookie', async () => {
    cookieJar.set(SESSION_COOKIE, 'session-token');
    vi.stubGlobal('fetch', vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      expect(new Headers(init?.headers).get('cookie')).toBe(`${SESSION_COOKIE}=session-token`);
      return Response.json([{ id: '01953e66-7a14-7088-9a3c-2f4b6d8e0a12', name: 'Project' }, { id: 'old', name: 'Old', deleting_at: '2026-01-01' }]);
    }));
    const { loadProjects } = await import('./shell-data');
    expect(await loadProjects()).toEqual([{ id: '01953e66-7a14-7088-9a3c-2f4b6d8e0a12', name: 'Project' }]);
  });
  it('returns no projects when access expires', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 401 })));
    const { loadProjects } = await import('./shell-data');
    expect(await loadProjects()).toEqual([]);
  });
});
