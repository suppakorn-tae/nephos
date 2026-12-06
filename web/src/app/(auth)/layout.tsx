// Auth routes share this minimal layout: no console shell, just the page.
// Fonts, the theme provider and the theme pre-paint script come from the
// root layout, so the sign-in page gets them too.

import type { ReactNode } from 'react';

export default function AuthLayout({ children }: { children: ReactNode }) {
  return <>{children}</>;
}
