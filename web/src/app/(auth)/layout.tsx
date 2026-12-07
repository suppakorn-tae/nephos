// Auth routes share this minimal layout: no console shell, just the page.
// Fonts and the theme pre-paint script come from the root layout.
// The ThemeProvider is added here so the sign-in page has theme context.

import type { ReactNode } from 'react';
import { ThemeProvider } from '@/components/theme-provider';

export default function AuthLayout({ children }: { children: ReactNode }) {
  return <ThemeProvider>{children}</ThemeProvider>;
}
