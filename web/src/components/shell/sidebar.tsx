// Service-first sidebar: Dashboard, one group per service, then project sections and Administration.

'use client';

import Link from 'next/link';
import { usePathname } from 'next/navigation';
import type { ReactNode } from 'react';
import { GearIcon } from './icons';
import { ADMIN_ITEM, DASHBOARD_ITEM, isActivePath, type NavGroup, type NavItem } from './nav';

const ITEM_BASE =
  'relative flex items-center text-sm text-fg-secondary outline-none motion-safe:transition-colors hover:bg-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus';
const ITEM_ACTIVE =
  'bg-accent-soft font-semibold text-fg shadow-[inset_3px_0_0_var(--accent)] hover:bg-accent-soft';

interface SidebarNavProps {
  groups: readonly NavGroup[];
  showAdmin: boolean;
  /** Called after a link is chosen (the mobile drawer closes itself with it). */
  onNavigate?: () => void;
}

function NavLink({
  item,
  pathname,
  className,
  onNavigate,
  children,
}: {
  item: NavItem;
  pathname: string;
  className: string;
  onNavigate: (() => void) | undefined;
  children?: ReactNode;
}) {
  const active = isActivePath(pathname, item.href);
  return (
    <Link
      href={item.href}
      aria-current={active ? 'page' : undefined}
      onClick={onNavigate}
      className={`${ITEM_BASE} ${className} ${active ? ITEM_ACTIVE : ''}`}
    >
      {children ?? item.label}
    </Link>
  );
}

/** The links themselves; used by the fixed sidebar and by the drawer on narrow screens. */
export function SidebarNav({ groups, showAdmin, onNavigate }: SidebarNavProps) {
  const pathname = usePathname();

  return (
    <nav aria-label="Services" className="flex h-full min-h-0 flex-col">
      <div className="min-h-0 flex-1 overflow-y-auto py-2">
        <NavLink
          item={DASHBOARD_ITEM}
          pathname={pathname}
          className="h-9 px-6 font-semibold text-fg"
          onNavigate={onNavigate}
        />
        {groups.map((group) => {
          const headingId = `nav-group-${group.id}`;
          return (
            <div key={group.id} className="mt-4">
              <div
                id={headingId}
                className="flex h-7 items-center px-4 text-xs font-semibold text-fg-muted"
              >
                {group.title}
              </div>
              <ul aria-labelledby={headingId}>
                {group.items.map((item) => (
                  <li key={item.id}>
                    <NavLink
                      item={item}
                      pathname={pathname}
                      className="h-8 px-6"
                      onNavigate={onNavigate}
                    />
                  </li>
                ))}
              </ul>
            </div>
          );
        })}
      </div>
      {showAdmin ? (
        <div className="border-t border-border">
          <NavLink
            item={ADMIN_ITEM}
            pathname={pathname}
            className="h-12 gap-3 px-4 text-fg-secondary"
            onNavigate={onNavigate}
          >
            <GearIcon className="shrink-0" />
            {ADMIN_ITEM.label}
          </NavLink>
        </div>
      ) : null}
    </nav>
  );
}

/** Persistent sidebar from 1280 px up; below that the drawer takes over. */
export function Sidebar(props: SidebarNavProps) {
  return (
    <aside className="sticky top-12 hidden h-[calc(100dvh-3rem)] w-64 shrink-0 border-r border-border bg-layer xl:block">
      <SidebarNav {...props} />
    </aside>
  );
}
