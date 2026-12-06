// OIDC sign-in providers: fetched from the API and rendered as sign-in buttons.
//
// OPEN QUESTION: there is no providers endpoint in openapi/nephos.json yet
// (only /api/auth/login, /api/auth/me, /api/auth/logout). The contract below
// (GET /api/auth/providers -> { providers: OidcProvider[] }) is the natural
// shape; confirm the exact path/body with the auth API before wiring production
// traffic. Until then, a missing or failing endpoint degrades gracefully to no
// OIDC buttons instead of breaking sign-in.

export interface OidcProvider {
  id: string;
  /** Displayed on the button, e.g. "Kanidm". */
  name: string;
  /** OIDC discovery URL (issuer). */
  issuer: string;
  /** OAuth/OIDC client id. */
  clientId: string;
}

const PROVIDERS_PATH = '/api/auth/providers';

function providersUrl(): string {
  return `${process.env.NEPHOS_API_URL ?? 'http://localhost:8080'}${PROVIDERS_PATH}`;
}

/** Fetch the configured OIDC providers. Never throws: any failure returns []. */
export async function loadOidcProviders(): Promise<readonly OidcProvider[]> {
  try {
    const res = await fetch(providersUrl(), {
      cache: 'no-store',
      headers: { Accept: 'application/json' },
    });
    if (!res.ok) return [];
    const json = await res.json();
    const providers = json?.providers ?? json ?? [];
    return Array.isArray(providers) ? providers : [];
  } catch {
    return [];
  }
}
