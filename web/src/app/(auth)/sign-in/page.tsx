// Sign-in page: local password sign-in plus OIDC provider buttons from the API.
// Redirects to the dashboard when a session already exists.

import type { Metadata } from 'next';
import { redirect } from 'next/navigation';
import { Toaster } from '@/components/ui/toast';
import { getCurrentUser } from './actions';
import { loadOidcProviders } from '../providers';
import { SignInForm } from './sign-in-form';

export const metadata: Metadata = { title: 'Sign in' };

// Auth pages must not be prerendered at build time: they read the session
// cookie and call the API per request.
export const dynamic = 'force-dynamic';

export default async function SignInPage() {
  const user = await getCurrentUser();
  if (user) redirect('/');
  const providers = await loadOidcProviders();
  return (
    <>
      <Toaster />
      <SignInForm providers={providers} />
    </>
  );
}
