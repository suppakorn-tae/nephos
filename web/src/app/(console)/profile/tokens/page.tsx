// Profile page for managing personal API tokens.

import type { Metadata } from 'next';
import { getCurrentUser } from '@/app/(auth)/sign-in/actions';
import { TimeZoneProvider } from '@/components/ui/time';
import { TokensClient } from './tokens-client';

export const metadata: Metadata = { title: 'API tokens' };

export default async function TokensPage() {
  const user = await getCurrentUser();
  return (
    <TimeZoneProvider timeZone={user?.timezone ?? process.env.NEPHOS_DEFAULT_TZ ?? 'Asia/Bangkok'}>
      <TokensClient />
    </TimeZoneProvider>
  );
}
