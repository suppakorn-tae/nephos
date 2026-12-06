# Nephos docs

| Doc | Version | Status |
|---|---|---|
| [Requirements & use cases](requirements.md) | v0.3 | baseline for phases 1–4 |
| [Architecture](architecture.md) | v0.1 | baseline |
| [Database design](database/design.md) + [schema](database/schema.md) | v0.1 | accepted 6 Dec 2026; SQL = `migrations/0001_init.sql` |
| [Development decisions](dev-decisions.md) | — | living log |
| UX hi-fi, viewable: `ux/nephos-ui-hifi.drawio.html` | — | open in a browser (loads the diagrams.net viewer) |
| UX: `ux/nephos-wireframes.drawio`, `ux/nephos-ui-hifi.drawio`, `ux/nephos-user-flow.drawio` | — | open in draw.io |

The Markdown was generated from Tae's LaTeX sources; the diagrams are not reproduced here. Home-lab specifics (real hostnames, domains, network rollout) are kept out of this public repo: names like `node-1`, `example.com` and the `10.10.40.0/24` pool are example values.
When a PR changes behaviour that a doc describes, update the Markdown in the same PR; Tae syncs the LaTeX.
