<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/nephos-logo-dark.svg">
    <img alt="Nephos" src="docs/brand/nephos-logo-light.svg" height="56">
  </picture>
</p>

<p align="center"><b>An on-premise cloud on Proxmox</b> — projects, VPCs and one-click Virtual Machines for the Proxmox you already run.</p>

<p align="center">
  <a href="https://github.com/suppakorn-tae/nephos/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/suppakorn-tae/nephos/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="LICENSE.md"><img alt="License: AGPL-3.0-only" src="https://img.shields.io/badge/license-AGPL--3.0--only-blue"></a>
  <a href="https://www.conventionalcommits.org/en/v1.0.0/"><img alt="Conventional Commits 1.0.0" src="https://img.shields.io/badge/Conventional%20Commits-1.0.0-fe5196?logo=conventionalcommits&logoColor=white"></a>
  <img alt="Rust 2024" src="https://img.shields.io/badge/Rust-2024%20edition-b7410e?logo=rust&logoColor=white">
  <img alt="PostgreSQL 19" src="https://img.shields.io/badge/PostgreSQL-19-4169e1?logo=postgresql&logoColor=white">
  <img alt="Proxmox VE 9" src="https://img.shields.io/badge/Proxmox%20VE-9-e57000?logo=proxmox&logoColor=white">
  <img alt="Next.js" src="https://img.shields.io/badge/Next.js-server-000000?logo=nextdotjs&logoColor=white">
  <img alt="Status: test release" src="https://img.shields.io/badge/status-test%20release-orange">
</p>

> **Status: first test release.** Use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end. Follow progress on the [project board](https://github.com/users/suppakorn-tae/projects/2).

## What it is

Nephos is a thin control plane on top of Proxmox VE 9. Proxmox runs the VMs, SDN, firewall and backups; Nephos adds:

- **Projects with real VPCs**: EVPN/VXLAN per VPC with its own VRF, /24 subnets, firewall and security groups.
- **Three ways in**: pseudo-public IPs from your home LAN, your own Tailscale tailnet (one machine or a whole VPC), and Cloudflare Tunnel hostnames.
- **Ready machines**: image catalog with update rules and a test boot per version, toolchain add-ons (Go, Node, Python, Rust, Docker, or your own manifest).
- **Never touches your other VMs**: Nephos only manages VMs in its pool, with its tag and ID range.

## Why Nephos?

Proxmox VE runs Virtual Machines well, but its UI is a cluster admin console: every new machine means a wizard, a network, an address and SSH keys by hand. Nephos adds the cloud workflow on top: pick an image and a size, click Create, and get a ready work machine in its own private network — reachable from your LAN, your tailnet or the internet.

Other Proxmox panels are customer portals for hosting and resale, or whole platforms (Incus, OpenStack) that replace Proxmox. Nephos keeps the Proxmox you already run and spends its effort on two things none of them combine: **your network is the cloud's network** (pseudo-public IPs, Tailscale, Cloudflare Tunnel, real VPCs) and **machines that are ready for work** (toolchain add-ons, an image catalog that stays current, adopting existing VMs).

*Nephos* (νέφος) is Greek for cloud.

## Why Proxmox?

Nephos is a control plane, not a hypervisor. Proxmox VE already does the heavy lifting — KVM, live migration, SDN with EVPN/VXLAN, firewall, storage, backups and the console — and exposes all of it through one REST API with scoped tokens and pools. It runs comfortably on 1–3 hosts with no Kubernetes or OpenStack control plane to babysit, and most home labs already have it. Building on bare KVM/libvirt would mean rewriting clustering, networking, storage and backups first.

Only Nephos's providers talk to Proxmox, so another backend could be added later behind the same API.

## Why Rust?

Resource efficiency. Nephos is built primarily for home labs, where every megabyte must justify its existence: the control plane shares the hosts with the workloads it manages, and the host agent runs on every node. Rust gives one small native binary per role, no garbage collector or runtime to feed, and predictable memory use.

## Built with

Rust (tokio, axum, sqlx) · PostgreSQL 19 · Next.js + React Aria Components + Tailwind · Caddy.

## Docs

Start at [docs/](docs/README.md). Contributors and coding agents: read [AGENTS.md](AGENTS.md).

## Licence

Nephos is free software under the GNU Affero General Public License version 3 ([AGPL-3.0-only](LICENSE.md)). If you run a modified Nephos for users over a network, section 13 requires you to offer them the corresponding source at no charge. Nephos comes with no warranty.

Copyright (C) 2026 Suppakorn Krabtong
