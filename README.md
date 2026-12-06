<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/nephos-logo-dark.svg">
    <img alt="Nephos" src="docs/brand/nephos-logo-light.svg" height="56">
  </picture>
</p>

<p align="center"><b>A private cloud on Proxmox</b> — projects, VPCs and one-click Virtual Machines for the Proxmox you already run.</p>

> **Status: early development.** Nothing here is usable yet. Follow progress on the [project board](https://github.com/users/suppakorn-tae/projects/2).

## What it is

Nephos is a thin control plane on top of Proxmox VE 9. Proxmox runs the VMs, SDN, firewall and backups; Nephos adds:

- **Projects with real VPCs**: EVPN/VXLAN per VPC with its own VRF, /24 subnets, firewall and security groups.
- **Three ways in**: pseudo-public IPs from your home LAN, your own Tailscale tailnet (one machine or a whole VPC), and Cloudflare Tunnel hostnames.
- **Ready machines**: image catalog with update rules and a test boot per version, toolchain add-ons (Go, Node, Python, Rust, Docker, or your own manifest).
- **Never touches your other VMs**: Nephos only manages VMs in its pool, with its tag and ID range.

## Built with

Rust (tokio, axum, sqlx) · PostgreSQL 19 · Next.js + React Aria Components + Tailwind · Caddy.

## Docs

Start at [docs/](docs/README.md). Contributors and coding agents: read [AGENTS.md](AGENTS.md).

## Licence

[PolyForm Shield 1.0.0](LICENSE.md) — source-available. You may use, modify and share Nephos for any purpose except providing a product that competes with it.
