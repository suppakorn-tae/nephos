// Resource-kind registry as the shell sees it, plus the one seam that loads it.

/**
 * One registered kind, shaped like a row of the `resource_kinds` table
 * (migrations/0001_init.sql) so the future `GET /api/kinds` response (#21) can
 * replace the static list below without touching anything that reads it.
 */
export interface KindEntry {
  /** Stable machine name, e.g. `vm`. */
  kind: string;
  /** The service the kind belongs to, e.g. `compute`. Drives the sidebar groups. */
  service: string;
  /** What people read in the UI, e.g. `Virtual Machines`. */
  display_name: string;
  /** Owned kinds (a VPC's gateway) never get a page of their own (ARC-08). */
  owned_only: boolean;
  enabled: boolean;
}

/**
 * Kinds registered in v0.1 (crates/core/nephos-core `Kind::ALL`), with the names
 * from the hi-fi sidebar. Replaced by the API response once `/api/kinds`
 * exists; see `loadKinds`.
 */
export const STATIC_KINDS: readonly KindEntry[] = [
  { kind: 'vm', service: 'compute', display_name: 'Virtual Machines', owned_only: false, enabled: true },
  { kind: 'volume', service: 'storage', display_name: 'Block Volumes', owned_only: false, enabled: true },
  { kind: 'vpc', service: 'networking', display_name: 'VPC Networks', owned_only: false, enabled: true },
  { kind: 'subnet', service: 'networking', display_name: 'Subnets', owned_only: false, enabled: true },
  { kind: 'secgroup', service: 'networking', display_name: 'Security Groups', owned_only: false, enabled: true },
  { kind: 'ip', service: 'networking', display_name: 'Pseudo-public IPs', owned_only: false, enabled: true },
  { kind: 'route', service: 'networking', display_name: 'Public Endpoints', owned_only: false, enabled: true },
  { kind: 'tsnode', service: 'networking', display_name: 'Tailscale', owned_only: false, enabled: true },
  { kind: 'gateway', service: 'networking', display_name: 'Gateways', owned_only: true, enabled: true },
];

/**
 * SEAM: the single place the navigation gets its kinds.
 *
 * Today it returns `STATIC_KINDS`. When `GET /api/kinds` (#21) lands, replace
 * the body with the generated client, e.g.
 * `const { data } = await createNephosClient().GET('/api/kinds'); return data ?? []`,
 * forwarding the session cookie. Nothing else in the shell needs to change.
 */
export async function loadKinds(): Promise<readonly KindEntry[]> {
  return STATIC_KINDS;
}
