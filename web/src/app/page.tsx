// Home page.

import { ThemeSwitcher } from '@/components/theme-switcher';

/**
 * Placeholder page for the web scaffold (issue #7). Later issues replace it
 * with the dashboard shell, navigation and real data. It exists to prove the
 * Nephos theme tokens, the IBM Plex type and the System/Light/Dark switcher.
 */
export default function HomePage() {
  return (
    <main className="flex min-h-dvh flex-col items-center justify-center gap-10 px-6 py-16">
      <section className="flex w-full max-w-md flex-col overflow-hidden border border-border bg-layer">
        {/* Logo gradient #3b9cf6 → #5b5ff0, as a decorative rule only. */}
        <div
          aria-hidden="true"
          className="h-1 w-full bg-linear-to-r from-gradient-from to-gradient-to"
        />
        <div className="flex flex-col gap-10 p-8">
          <header className="flex flex-col gap-3">
            <h1 className="text-3xl font-semibold tracking-tight text-fg">Nephos</h1>
            <p className="text-sm leading-6 text-fg-secondary">
              An on-premise cloud on Proxmox VE.
            </p>
            <p className="text-xs leading-5 text-fg-muted">
              Dashboard scaffold. The console, Virtual Machines and networking pages follow in
              later issues.
            </p>
          </header>
          <ThemeSwitcher />
        </div>
      </section>
      <p className="font-mono text-xs text-fg-muted">nephos-web · scaffold</p>
    </main>
  );
}