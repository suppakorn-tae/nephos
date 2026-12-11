// Profile page: name, time zone, theme, SSH keys (AUTH-07, UX-07, UX-09, KEY-03).

import type { Metadata } from 'next';
import Link from 'next/link';
import { ProfilePageClient } from './profile-client';
import { getCurrentUser } from '@/app/(auth)/sign-in/actions';

export const metadata: Metadata = { title: 'Profile' };

// Profile page must not be prerendered at build time: it reads the session
// cookie and calls the API per request.
export const dynamic = 'force-dynamic';

export default async function ProfilePage() {
  const user = await getCurrentUser();
  if (!user) {
    // The layout's auth middleware will redirect to sign-in, but we handle
    // it here too for defense in depth.
    return null;
  }
  return (
    <div className="flex flex-col gap-4">
      <nav aria-label="Profile">
        <Link href="/profile/tokens" className="rounded-sm text-sm text-accent-text underline">
          API tokens
        </Link>
      </nav>
      <ProfilePageClient initialUser={user} />
    </div>
  );
}
