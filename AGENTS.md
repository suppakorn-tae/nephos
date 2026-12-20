# Working on Nephos (agents and humans)

Nephos is an on-premise cloud on Proxmox VE 9: projects, VPCs, one-click Virtual Machines.
Several coding agents work on this repo **at the same time**. These rules keep them out of each other's way.
Tae (`@suppakorn-tae`) owns the product decisions.

This repo is public. Never commit real home-lab details (hostnames, domains, public IPs, tokens, network rollout plans); use the example values already in the docs (`node-1`, `example.com`, `10.10.40.0/24`).

## Read first

| What | Where |
|---|---|
| Requirements (IDs like `VM-01`, `NET-04`) and phases | [docs/requirements.md](docs/requirements.md) |
| Architecture (decisions `AD-xx`, risks `R-xx`) | [docs/architecture.md](docs/architecture.md) |
| Database design (`DB-xx`) and full schema | [docs/database/design.md](docs/database/design.md), [docs/database/schema.md](docs/database/schema.md) |
| UI: hi-fi screens | `docs/ux/nephos-ui-hifi.drawio.html`: open in a browser, no draw.io needed. 10 pages: Principles, Foundations, Iconography, Global, Compute, Storage, Networking, Access/observability/project, Administration, Dark theme |
| UI: wireframes, user flow, editable hi-fi | `docs/ux/*.drawio` (open with draw.io) |
| Decisions made during development | [docs/dev-decisions.md](docs/dev-decisions.md) |

Current scope: **phases 1–4**. Phases 5–6 (object storage, functions) and golden images (ADD-07) are out of scope.

## The loop

1. **Pick** an issue on the [Nephos project](https://github.com/users/suppakorn-tae/projects/2): status *Todo*, no assignee, and every issue under **Blocked by** closed. Builders pick only issues labelled **`ready`**. An issue without `ready` is waiting for refinement: don't build it, and don't refine it yourself unless you were asked to refine. Prefer the lowest phase, then `priority:high`.
2. **Claim** it before writing code: assign it to yourself (or add label `claimed` and comment `Claimed by <agent name>`) and move it to *In Progress*. If someone claimed it first, pick another.
3. **Work in your own git worktree** and branch: `git worktree add ../nephos-<issue> -b <issue>-<short-slug> origin/main`. Never work on `main` and never share a worktree.
4. **Stay inside the issue's *Touches* list.** If you need a change elsewhere, especially in a hotspot, open a separate small issue/PR for it, or ask on the issue. Don't widen your PR.
5. **Open one PR per issue**, titled exactly like the issue (Conventional Commits form, `feat(engine): job queue with SKIP LOCKED`), body starting with `Closes #<issue>`. Keep PRs small (aim < 400 changed lines excluding generated files).
6. **Keep issues `size:S` and explicit.** One issue covers one concern, touches 1–3 files (at most one hotspot), and states exact file paths, symbols/routes/schemas, error cases (no open-ended "such as X or Y"), and concrete test cases. Split `size:M`/`size:L` issues into `size:S` issues before implementing. Fill the template's **Steps** (numbered, one file per step, with names and signatures) and **Pattern to copy**, so a smaller model can build it without guessing.
7. **Issue title = the PR title.** Write it as `type(scope): subject` (rules under *Commits and PR titles* below), so the builder copies it unchanged. Scope is the crate short name: `core`, `proto`, `api`, `engine`, `store`, `ipam`, `pve-client`, `prov-vm`, `prov-vpc`, `prov-subnet`, `prov-gateway`, `prov-image`, `node` (nephos-node), `nephos` (the server binary), `web`, `ci`, `lab`, `deploy`, `docs`, `repo`. An epic is `epic(<scope>): …` and a spike is `spike: …`; neither becomes a PR.
8. **Get CI green.** Rebase on `main` when it moves; don't merge `main` into your branch.
9. Normal PRs **auto-merge** (squash) on green CI. Enable it: `gh pr merge --auto --squash`.
10. **Hotspot** PRs (below) also need a review by a *different* agent. See [Hotspot review](#hotspot-review).
11. When it merges, the issue closes; remove your worktree.

## When the docs don't decide something

Don't guess on product or architecture questions. Comment on the issue with **2–4 multiple-choice options** (mark the one you recommend), add label `needs-decision`, and either work on the parts that don't depend on it or pick another issue. Tae answers on the issue. Record the answer in `docs/dev-decisions.md` in your PR.

Small engineering choices inside your crate (naming, internal structure, helper crates already in the workspace) are yours. Follow the docs over this file if they disagree, and flag the conflict.

## Hotspots

A hotspot is a file whose change can break other agents' work, the API contract, the database, or the home-lab network. The `hotspot-gate` check labels PRs automatically when they touch:

| Path | Why |
|---|---|
| `migrations/**` | schema is shared by everything; applied migrations are never edited |
| `crates/core/nephos-core/**` | shared types, resource kinds, the `Provider` trait |
| `crates/core/nephos-proto/**` | server ↔ `nephos-node` wire protocol |
| `openapi/**` | the public API contract the dashboard is generated from |
| `crates/platform/nephos-engine/**` | job queue, retries, idempotency (ARC-03) |
| `crates/platform/nephos-ipam/**` | allocation of addresses, subnets and VMIDs |
| `crates/clients/pve-client/**` | the isolation guards (ISO-01/02): never touch non-Nephos VMs |
| `crates/bin/nephos-node/**` | changes nftables, VRF routes, keepalived on real hosts |
| `crates/providers/nephos-prov-gateway/**` | creates and moves the VPC gateway container on real hosts; its waits drive the engine's job lifecycle |
| `crates/platform/nephos-api/src/auth/**`, `crates/platform/nephos-store/src/secrets/**` | sign-in, sessions, roles, secret encryption |
| `Cargo.toml` (workspace root), `rust-toolchain.toml`, `web/package.json`, `.github/**`, `deploy/**`, `AGENTS.md` | build, CI, release and these rules |

Lockfiles and per-crate `Cargo.toml` files are not hotspots.

### Hotspot review

1. The author finishes, CI is green, and the PR description lists **what contract changed and who is affected**.
2. A **different** agent reviews. The author may spawn a fresh reviewer agent for this, as long as it starts without the author's context (it gets only the PR number and these rules) and reaches its own verdict. It checks: correctness, retry safety (every step twice = same result), migration safety, isolation guards, security, and whether dependent code still builds.
3. The reviewer either requests changes in a review comment, or adds label **`review:passed`**.
4. Any new push removes `review:passed` automatically, so the next review covers the new code.
5. With `review:passed` and green CI, auto-merge completes.

## Engineering rules

**Rust** (edition 2024, toolchain in `rust-toolchain.toml`)
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` must pass.
- No `unwrap`/`expect` outside tests and `main` start-up. Errors: `thiserror` in libraries, `anyhow` only in binaries.
- Async: tokio. HTTP: axum. DB: sqlx (Postgres). OpenAPI: utoipa. Logs: `tracing` (JSON, UTC, operation ID in spans).
- IDs are UUIDv7 (AD-09). Timestamps are UTC everywhere (AD-11).
- Only `pve-client` talks to Proxmox, and only providers/engine call `pve-client` (ARC-01). Never bypass the guards.
- Every provider step must be idempotent: running it twice gives the same result (ARC-03). Test that.

**Database**
- New migration = new file `migrations/NNNN_<what>.sql` with the next free number. If two PRs pick the same number, the later one renumbers on rebase.
- Never edit a migration that is on `main`.
- Keep `docs/database/schema.md` in step with the migration in the same PR.

**API**
- The OpenAPI document is generated from code into `openapi/nephos.json`; CI fails if it is stale. The dashboard's client is generated from it. Don't hand-edit either.

**Web** (`web/`, Next.js App Router server, TypeScript strict, pnpm, Tailwind)
- Build components on **React Aria Components**. Never use the browser's `alert`, `confirm`, `prompt` or a native `<select>`; use our own dialogs, menus and toasts.
- WCAG 2.2 AA, keyboard first, visible focus, contrast checked. Light, dark and system themes.
- Wording: say **Virtual Machines**, never "VM", in the UI. Sizes in binary units (MiB, GiB). Times shown in the user's zone, stored in UTC.
- Brand: accent `#3D4FE0` (dark `#8C9BFF`), logo gradient `#3b9cf6 → #5b5ff0`, logos in `docs/brand/`. Follow the hi-fi screens in `docs/ux/nephos-ui-hifi.drawio.html` (same content as the `.drawio`). No "AI-slop" look: calm, console-like, like the GCP/AWS/Oracle consoles.
- The dashboard reads data only through the public API (ARC-01).

**Tests**
- Keep inline `#[cfg(test)]` blocks small (<= 150 lines); put larger unit test suites in a sibling `tests.rs` (`#[cfg(test)] mod tests;`) or the crate's `tests/` directory.
- Proxmox contract tests run against a nested PVE 9 in CI (`pve-contract` workflow, label `needs-pve`).
- Never run anything against the real home-lab hosts (node-1, node-2) from CI or from an agent. Spikes on real hosts are done by Tae, step by step.

**Files and modularity**:
- Every new source file starts with a one-line comment saying what it does (Rust: `//!`).
- Keep source files focused on one responsibility and **<= 400 lines** (excluding generated files such as `web/src/api/schema.d.ts`). **Test files get 800**: `tests.rs`, `*_tests.rs`, `tests_*.rs`, anything under a `tests/` folder, and `*.test.ts(x)` / `*.spec.ts(x)`. Inline `#[cfg(test)]` blocks still count toward their file's 400.
- Never append new features to a file already over 400 lines; extract a submodule (`foo/mod.rs` + `foo/bar.rs`, or separate `.ts`/`.tsx` modules) first. CI blocks new files over the limit and any growth of existing files over it.
- Split-up PRs (`refactor(...)`) only move code: no behaviour change, no renames of public items, tests unchanged except their location. Make one split per PR so the diff reads as moves. Lines that only move do not count toward the 400 changed-line cap. New files still must be within the limit (400, or 800 for test files); a split PR may create as many new files as that needs inside the split module's folder. Its issue lists that folder in **Touches** (e.g. `crates/x/src/foo/**`): the one exception to the 1–3 files rule. Show the moves with `git diff --color-moved=zebra origin/main` and write "pure move" in the PR description.

**Commits and PR titles**: [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/). Types: `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `chore`, `ci`, `revert`; scope = crate or area (optional); subject starts lower-case, no trailing period. PRs are squash-merged and the **PR title becomes the commit on `main`**, so the required `pr-title` check fails any PR whose title doesn't follow this. Breaking changes: `feat(api)!: …`.

## Labels

| Label | Meaning |
|---|---|
| `phase:1` … `phase:4` | delivery phase (also the milestone) |
| `area:*` | `core`, `db`, `api`, `auth`, `engine`, `network`, `compute`, `images`, `access`, `storage`, `monitoring`, `web`, `agent`, `ci`, `docs`, `spike` |
| `hotspot` | set by CI; needs a review agent |
| `review:passed` | set by the reviewing agent |
| `needs-decision` | waiting for Tae |
| `needs-pve` | run the nested-Proxmox contract tests on this PR |
| `claimed` | an agent is working on it |
| `priority:high` | on the critical path |
| `size:S/M/L` | about ≤ ½ day / 1 day / 2–3 days of agent work |
| `ready` | refined: `size:S`, real paths, Steps and Pattern to copy filled in. Added only by Tae or an agent asked to refine. Builders pick only these |
| `epic` | tracking issue split into `size:S` sub-issues; never built directly: build its sub-issues, and it closes when they are done |

## Licence

Nephos uses the copyleft [AGPL-3.0-only](LICENSE.md) licence. Under section 13, anyone running a modified Nephos for users over a network must offer them the corresponding source.
Use AGPL-compatible dependencies and code, including MIT, Apache-2.0, permissive BSD, GPLv3 and AGPLv3. Exclude proprietary, PolyForm and SSPL code.
