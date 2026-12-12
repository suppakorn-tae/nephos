// Builds the service-first sidebar (ARC-11) from the kind registry.

import type { KindEntry } from './kinds';

export interface NavItem {
  id: string;
  label: string;
  href: string;
}

export interface NavGroup {
  id: string;
  title: string;
  items: NavItem[];
}

/** The page every project lands on. */
export const DASHBOARD_ITEM: NavItem = { id: 'dashboard', label: 'Dashboard', href: '/' };

/** Administration sits at the foot of the sidebar, apart from the project's services. */
export const ADMIN_ITEM: NavItem = { id: 'admin', label: 'Administration', href: '/admin' };

const SERVICE_TITLES: Record<string, string> = {
  compute: 'Compute',
  storage: 'Storage',
  networking: 'Networking',
};

/** Order of the services in the sidebar; services this app does not know yet follow, A to Z. */
const SERVICE_ORDER = ['compute', 'storage', 'networking'];

/** Order of the kinds inside a service (hi-fi sidebar); unknown kinds follow, A to Z. */
const KIND_ORDER = ['vm', 'volume', 'vpc', 'subnet', 'secgroup', 'ip', 'route', 'tsnode'];

/** Page of each known kind. A kind added later falls back to `/<kind>`. */
const KIND_ROUTES: Record<string, string> = {
  vm: '/compute/virtual-machines',
  volume: '/storage/block-volumes',
  vpc: '/networking/vpc',
  subnet: '/networking/subnets',
  secgroup: '/networking/security-groups',
  ip: '/networking/pseudo-public-ips',
  route: '/networking/public-endpoints',
  tsnode: '/networking/tailscale',
};

/** Pages of a service that are not a resource kind (images, snapshots, backups, ...). */
const SERVICE_EXTRAS: Record<string, NavItem[]> = {
  compute: [
    { id: 'images', label: 'Images', href: '/compute/images' },
    { id: 'devices', label: 'Devices', href: '/compute/devices' },
  ],
  storage: [
    { id: 'snapshots', label: 'Snapshots', href: '/storage/snapshots' },
    { id: 'backups', label: 'Backups', href: '/storage/backups' },
  ],
};

/** Sections that belong to the project itself, after the services (hi-fi Global page). */
const PROJECT_GROUPS: NavGroup[] = [
  {
    id: 'identity',
    title: 'Identity & Access',
    items: [{ id: 'members', label: 'Members & Roles', href: '/members' }],
  },
  {
    id: 'observability',
    title: 'Observability',
    items: [
      { id: 'monitoring', label: 'Monitoring', href: '/monitoring' },
      { id: 'alerts', label: 'Alerts', href: '/alerts' },
      { id: 'activity', label: 'Activity Log', href: '/activity' },
    ],
  },
  {
    id: 'project',
    title: 'Project',
    items: [
      { id: 'quotas', label: 'Quotas', href: '/projects' },
      { id: 'settings', label: 'Settings', href: '/settings' },
    ],
  },
];

function rank(order: readonly string[], key: string): number {
  const index = order.indexOf(key);
  return index === -1 ? order.length : index;
}

function titleCase(id: string): string {
  return id.charAt(0).toUpperCase() + id.slice(1);
}

/**
 * Groups the registered kinds by service. Disabled and owned-only kinds are
 * left out: they have no page. A new kind therefore adds a sidebar entry
 * without any change here (ARC-11).
 */
export function buildServiceGroups(kinds: readonly KindEntry[]): NavGroup[] {
  const visible = kinds.filter((entry) => entry.enabled && !entry.owned_only);
  const services = new Set<string>([...SERVICE_ORDER, ...visible.map((entry) => entry.service)]);

  const groups: NavGroup[] = [];
  const sorted = [...services].sort(
    (a, b) => rank(SERVICE_ORDER, a) - rank(SERVICE_ORDER, b) || a.localeCompare(b),
  );
  for (const service of sorted) {
    const items: NavItem[] = visible
      .filter((entry) => entry.service === service)
      .sort(
        (a, b) =>
          rank(KIND_ORDER, a.kind) - rank(KIND_ORDER, b.kind) ||
          a.display_name.localeCompare(b.display_name),
      )
      .map((entry) => ({
        id: entry.kind,
        label: entry.display_name,
        href: KIND_ROUTES[entry.kind] ?? `/${entry.kind}`,
      }));
    items.push(...(SERVICE_EXTRAS[service] ?? []));
    if (items.length > 0) {
      groups.push({ id: service, title: SERVICE_TITLES[service] ?? titleCase(service), items });
    }
  }
  return groups;
}

/** The whole sidebar below the Dashboard entry: services first, then the project's own sections. */
export function buildNav(kinds: readonly KindEntry[]): NavGroup[] {
  return [...buildServiceGroups(kinds), ...PROJECT_GROUPS];
}

/** Every page the shell links to, flattened (used to tell a not-yet-built page from a wrong URL). */
export function allNavItems(groups: readonly NavGroup[]): NavItem[] {
  return [DASHBOARD_ITEM, ...groups.flatMap((group) => group.items), ADMIN_ITEM];
}

/** True when `pathname` is the item's page or below it. The Dashboard only matches `/`. */
export function isActivePath(pathname: string, href: string): boolean {
  if (href === '/') return pathname === '/';
  return pathname === href || pathname.startsWith(`${href}/`);
}
