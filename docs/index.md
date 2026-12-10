<!-- Introduces Nephos and directs readers to user and operator guides. -->
# Nephos

## What is Nephos?

Nephos is a planned cloud control plane on top of Proxmox VE 9. Proxmox runs the Virtual Machines, networking, storage and backups. Nephos aims to add a cloud workflow: projects group people and resources, VPCs provide private networks, and users can create ready Virtual Machines with a one-click workflow.

**Status: early development.** A usable release is not available yet. The repository contains a Compose example and implementation building blocks to explore in a disposable environment. The complete installation workflow on real hardware has not been verified. The project switcher is a placeholder, so the complete first Virtual Machine walkthrough is not available yet. See the [installation guide](install/README.md) and [first Virtual Machine guide](user/quickstart.md) for their current limits.

## Why Nephos?

Nephos is intended for people who run Proxmox in a home lab or small team and want to share it with project users. Proxmox provides a cluster administration console; setting up a machine, network, address and access can require several manual steps. Nephos plans to bring those tasks together in a project-based workflow while keeping Proxmox as the underlying platform.

Read the [comparison](user/comparison.md) to see where Nephos and other platforms fit. The [requirements](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md) describe the planned capabilities and delivery phases.

## How to use Nephos

The paths below lead to guides and design material you can read today. They do not promise a working end-to-end installation yet.

### Project user

1. Read the [first Virtual Machine guide](user/quickstart.md). Expected result: you know the intended steps and the current project selection limitation.
2. Read the [networking](concepts/networking.md) and [provisioning](concepts/provisioning.md) guides. Expected result: you understand the planned network and how provisioning works.

### Self-hosting operator

1. Read the [installation and administrator setup guide](install/README.md). Expected result: you know the prerequisites, checked-in setup and verification limits.
2. Read the [operator runbook](operations/runbook.md), [backup and restore guide](operations/backup-restore.md), and [upgrade guide](operations/upgrade.md). Expected result: you can find the documented procedures and their current limits.
3. Read the [architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md). Expected result: you understand the control plane and its intended boundaries.
