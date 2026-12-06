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
pnpm test       # Vitest: pure helpers in Node, component tests in jsdom with axe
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

Accent is the hi-fi `#3D4FE0` (dark theme `#8C9BFF`); the logo gradient
`#3b9cf6 → #5b5ff0` is not used in the interface. Accent-coloured text uses
`--accent-text`. Type is IBM Plex Sans and
IBM Plex Mono via `next/font`.

## Components

`src/components/ui` is the component kit on React Aria Components (Button,
IconButton, Dialog/ConfirmDialog, Menu, Select/ComboBox, Toast, DataTable, Tabs,
TextField/NumberField/Slider, Badge/StatusBadge, StepProgress, Skeleton, Time).
Import from `@/components/ui`. Status and filled-button colours live in
`src/components/ui/tokens.css`. Every component has a Vitest + axe test next to
it. `src/lib/format` has the binary-unit (MiB/GiB) and UTC to user-zone
formatters. Run `pnpm dev` and open `/dev/components` (dev only, 404 in
production) to review everything in light and dark.

## API client

`src/api` is the typed client for the public API (ARC-01). `openapi-typescript`
turns `../openapi/nephos.json` into `src/api/schema.d.ts`; `openapi-fetch`
(`createNephosClient` in `src/api/client.ts`) uses those types, so a changed
endpoint breaks `pnpm typecheck` where it is used. The base URL is
`NEPHOS_API_URL` (default `http://localhost:8080`).

When the API changes, regenerate both files and commit them (CI fails when
either is stale; never edit them by hand):

```bash
cargo run -q -p nephos -- openapi > openapi/nephos.json
pnpm gen:api
```
