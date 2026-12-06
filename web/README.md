# Nephos web

Next.js App Router dashboard for Nephos. It is a **server** (AD-02): it holds no
state of its own and reads data only through the public API (ARC-01). This PR is
the scaffold; the app shell, pages and component library come later.

## Commands

```bash
pnpm install --frozen-lockfile
pnpm dev        # dev server on http://localhost:3000
pnpm lint       # ESLint flat config, including the no-native-controls rule
pnpm typecheck  # tsc --noEmit, TypeScript strict
pnpm test       # Vitest (pure unit tests, no DOM environment)
pnpm build      # next build, output: 'standalone'
```

## Theme

- System / Light / Dark (UX-07), saved in `localStorage` as `nephos-theme`.
- An inline script in `src/app/layout.tsx` applies the saved theme **before the
  first paint** (no flash); System follows `prefers-color-scheme`.
- The switcher (`src/components/theme-switcher.tsx`) uses React Aria Components.

## Tokens

Design tokens are CSS variables on `:root` and `[data-theme='dark']` in
`src/app/globals.css`, mapped to Tailwind through `@theme` (which also exposes
`--color-*` aliases, so both `var(--layer)` and `bg-layer` work):

| CSS variable         | Tailwind class             |
| -------------------- | -------------------------- |
| `--bg`               | `bg-bg`                    |
| `--layer`            | `bg-layer`                 |
| `--text`             | `text-fg`                  |
| `--text-muted`       | `text-fg-muted`            |
| `--border`           | `border-border`            |
| `--accent`           | `bg-accent`, `ring-accent` |
| `--accent-text`      | `text-accent-text`         |
| `--gradient-from/to` | `from-gradient-from`       |

Accent is `#3b82f6`; the brand gradient is `#3b9cf6 → #5b5ff0`. Accent-coloured
text uses `--accent-text`, the AA-contrast companion. Type is IBM Plex Sans and
IBM Plex Mono via `next/font`.
