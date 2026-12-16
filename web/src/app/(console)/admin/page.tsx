// Administration overview and links to platform settings.

import { Suspense } from 'react';
import { cookies } from 'next/headers';
import Link from 'next/link';
import { createNephosClient } from '@/api/client';
import { SESSION_COOKIE } from '@/components/shell/shell-types';
import { UsersIcon, GlobeIcon } from '@/components/ui/icons';
import { SkeletonRows } from '@/components/ui/skeleton';
import { Overview } from './overview/overview';

export const dynamic = 'force-dynamic';

async function OverviewData() {
  const session = (await cookies()).get(SESSION_COOKIE);
  const options = session ? { headers: { Cookie: `${SESSION_COOKIE}=${session.value}` } } : {};
  const client = createNephosClient();
  const [overview, projectUsage] = await Promise.allSettled([
    client.GET('/api/admin/overview', options),
    client.GET('/api/admin/project-usage', options),
  ]);

  return (
    <Overview
      overview={overview.status === 'fulfilled' ? overview.value.data : undefined}
      projects={projectUsage.status === 'fulfilled' ? projectUsage.value.data : undefined}
    />
  );
}

/**
 * Package icon for the image-sources card, in the same 16 px line style as
 * `@/components/ui/icons` (kept here because adding a shared icon is outside
 * this issue's Touches; move it there when the icons file is next touched).
 */
function PackageIcon({ className }: { className?: string }) {
  return (
    <svg
      width={16}
      height={16}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
      className={className}
    >
      <path d="M8 1.8 14 5v6l-6 3.2L2 11V5l6-3.2Z" />
      <path d="m2 5 6 3 6-3M8 8v6.2" />
    </svg>
  );
}

export default function AdminPage() {
  return (
    <div className="flex flex-col gap-6">
      <h1 className="text-2xl font-semibold text-fg">Overview</h1>
      <Suspense fallback={<SkeletonRows label="Loading administration overview" />}>
        <OverviewData />
      </Suspense>
      <div className="grid gap-4 sm:grid-cols-2">
        <Link
          href="/admin/hosts"
          className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text"
        >
          <h2 className="font-semibold text-fg transition-colors group-hover:text-accent-text">Hosts</h2>
          <p className="text-sm text-fg-muted">Manage host capacity and maintenance</p>
        </Link>
        <Link
          href="/admin/users"
          className="group flex flex-col gap-3 rounded-sm border border-border bg-layer p-6 hover:border-accent-text transition-colors"
        >
          <div className="flex items-center gap-3">
            <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-sm bg-accent-soft text-accent-text group-hover:bg-accent-text group-hover:text-accent-soft transition-colors">
              <UsersIcon className="size-5" />
            </div>
            <div>
              <h2 className="font-semibold text-fg group-hover:text-accent-text transition-colors">Users</h2>
              <p className="text-sm text-fg-muted">Manage local user accounts</p>
            </div>
          </div>
          <p className="text-sm text-fg-muted ml-10">
            Create, edit, and disable users. Reset passwords.
          </p>
        </Link>
        <Link
          href="/admin/sign-in"
          className="group flex flex-col gap-3 rounded-sm border border-border bg-layer p-6 hover:border-accent-text transition-colors"
        >
          <div className="flex items-center gap-3">
            <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-sm bg-accent-soft text-accent-text group-hover:bg-accent-text group-hover:text-accent-soft transition-colors">
              <GlobeIcon className="size-5" />
            </div>
            <div>
              <h2 className="font-semibold text-fg group-hover:text-accent-text transition-colors">Sign-in providers</h2>
              <p className="text-sm text-fg-muted">Configure OIDC identity providers</p>
            </div>
          </div>
          <p className="text-sm text-fg-muted ml-10">
            Add, edit, enable/disable, and delete OIDC providers.
          </p>
        </Link>
        <Link
          href="/admin/settings"
          className="group flex flex-col gap-3 rounded-sm border border-border bg-layer p-6 hover:border-accent-text transition-colors"
        >
          <div>
            <h2 className="font-semibold text-fg group-hover:text-accent-text transition-colors">Settings</h2>
            <p className="text-sm text-fg-muted">Manage platform defaults and quotas</p>
          </div>
        </Link>
        <Link
          href="/admin/images"
          className="group flex flex-col gap-3 rounded-sm border border-border bg-layer p-6 hover:border-accent-text transition-colors"
        >
          <div className="flex items-center gap-3">
            <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-sm bg-accent-soft text-accent-text group-hover:bg-accent-text group-hover:text-accent-soft transition-colors">
              <PackageIcon className="size-5" />
            </div>
            <div>
              <h2 className="font-semibold text-fg group-hover:text-accent-text transition-colors">Image sources</h2>
              <p className="text-sm text-fg-muted">Upstream release feeds for Virtual Machine images</p>
            </div>
          </div>
          <p className="text-sm text-fg-muted ml-10">
            Edit update rules, tracks and the default release of each source.
          </p>
        </Link>
        <Link href="/admin/adoptions" className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text focus-visible:outline-2 focus-visible:outline-focus">
          <h2 className="font-semibold text-fg group-hover:text-accent-text">Virtual Machine adoption</h2>
          <p className="text-sm text-fg-muted">Adopt Virtual Machines from Proxmox</p>
        </Link>
        <Link href="/admin/connections" className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text">
          <h2 className="font-semibold text-fg group-hover:text-accent-text">Connections</h2>
          <p className="text-sm text-fg-muted">Manage Cloudflare and Tailscale connections</p>
        </Link>
        <Link href="/admin/shapes" className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text">
          <h2 className="font-semibold text-fg group-hover:text-accent-text">Shapes</h2>
          <p className="text-sm text-fg-muted">Manage Virtual Machine size presets</p>
        </Link>
        <Link href="/admin/ip-pools" className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text">
          <h2 className="font-semibold text-fg group-hover:text-accent-text">IP pools</h2>
          <p className="text-sm text-fg-muted">Manage pseudo-public address pools</p>
        </Link>
        <Link href="/admin/updates" className="group rounded-sm border border-border bg-layer p-6 transition-colors hover:border-accent-text">
          <h2 className="font-semibold text-fg group-hover:text-accent-text">Updates</h2>
          <p className="text-sm text-fg-muted">Check versions and update the panel</p>
        </Link>
        <Link
          href="/admin/provisioning"
          className="group flex flex-col gap-3 rounded-sm border border-border bg-layer p-6 hover:border-accent-text transition-colors"
        >
          <div>
            <h2 className="font-semibold text-fg group-hover:text-accent-text transition-colors">Provisioning statistics</h2>
            <p className="text-sm text-fg-muted">Review Virtual Machine provisioning times</p>
          </div>
        </Link>
      </div>
    </div>
  );
}
