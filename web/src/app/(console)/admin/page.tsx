// Admin index page: links to users, sign-in providers and image sources.

import Link from 'next/link';
import { UsersIcon, GlobeIcon } from '@/components/ui/icons';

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
      <h1 className="text-2xl font-semibold text-fg">Administration</h1>
      <div className="grid gap-4 sm:grid-cols-2">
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
      </div>
    </div>
  );
}
