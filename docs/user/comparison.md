<!-- Compares Nephos with virtualization managers and private cloud platforms. -->

# How Nephos compares

Compare the planned Nephos workflow with other platforms.

!!! warning "Availability"
    Sources checked on 2026-12-10. Nephos is in early development and is **not available yet**. Its entries below describe the planned design, not a usable release. The Datacenter Manager description uses its 1.2.1 documentation; the other external links are current documentation rather than pinned releases.

| Platform | Primary purpose | Underlying infrastructure | Resource and network model | Who operates it | Sources |
| --- | --- | --- | --- | --- | --- |
| Nephos | Planned: a cloud workflow with projects and Virtual Machines. [Requirements][req] | Planned: a control plane on Proxmox VE 9. [README][readme] | Planned: project resources and VPCs, each with a Proxmox SDN EVPN zone and its own VRF. [Requirements][req] | Planned: an administrator sets it up; users work in their projects. [Requirements][req] | [README][readme], [requirements][req], [architecture][arch] |
| Proxmox VE | Server virtualization management. [Overview][pve] | Integrates KVM and Linux Containers. [Overview][pve] | Manages Virtual Machines and containers, with software-defined networking and storage. [Overview][pve] | Administrators manage hosts and clusters through its web interface. [Overview][pve] | [Proxmox VE overview][pve] |
| Proxmox Datacenter Manager | Central management across Proxmox installations. [Introduction][pdm] | Connects Proxmox VE and Proxmox Backup Server installations as remotes. [Introduction][pdm] | Shows resources across remotes; detailed network and cluster setup stays in each remote's interface. [Introduction][pdm] | Administrators monitor and control resources across remotes. [Introduction][pdm] | [Datacenter Manager 1.2.1 introduction][pdm] |
| Incus | Manages system containers and Virtual Machines. [Incus documentation][incus] | Runs instances on a single machine or across a cluster. [Incus documentation][incus] | Projects group resources; managed networks include bridges and OVN networks. [Projects][incus-projects], [networking][incus-net] | Administrators manage the server and can restrict users to projects. [Projects][incus-projects] | [Incus documentation][incus], [projects][incus-projects], [networking][incus-net] |
| OpenStack | Modular infrastructure as a service (IaaS). [Get started][openstack] | Interrelated services run across infrastructure; the installation guide's example uses controller and compute nodes. [Get started][openstack], [overview][openstack-overview] | Compute runs instances; Networking connects them to virtual networks. The guide describes provider and self-service networks. [Overview][openstack-overview] | Cloud operators deploy and manage services; users can create self-service networks when configured. [Overview][openstack-overview] | [OpenStack installation guide][openstack], [overview][openstack-overview] |

## Where each fits

- **Nephos** is planned for people who already run Proxmox VE and want a project-based cloud workflow. Its planned architecture stores desired state in PostgreSQL and applies changes through jobs; its isolation design limits managed Virtual Machines by tag, pool and ID range. [Requirements][req], [architecture][arch]

    !!! warning
        These capabilities are not available yet.
- **Proxmox VE** is the native place to administer virtualization on a host or cluster, including guests, storage and networking. [Overview][pve]
- **Proxmox Datacenter Manager** provides a central view and operations across multiple remotes, while detailed configuration remains with each remote. [Introduction][pdm]
- **Incus** is a separate instance manager for system containers and Virtual Machines, with projects and managed networks. [Incus documentation][incus], [projects][incus-projects], [networking][incus-net]
- **OpenStack** combines services into an IaaS cloud. Operators select services for their deployment; users consume resources through those services. [Get started][openstack], [conceptual architecture][openstack-concept]

[readme]: https://github.com/suppakorn-tae/nephos/blob/main/README.md
[req]: https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md
[arch]: https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md
[pve]: https://www.proxmox.com/en/products/proxmox-virtual-environment/overview
[pdm]: https://pdm.proxmox.com/docs/introduction.html
[incus]: https://linuxcontainers.org/incus/docs/main/
[incus-projects]: https://linuxcontainers.org/incus/docs/main/explanation/projects/
[incus-net]: https://linuxcontainers.org/incus/docs/main/explanation/networks/
[openstack]: https://docs.openstack.org/install-guide/get-started-with-openstack.html
[openstack-overview]: https://docs.openstack.org/install-guide/overview.html
[openstack-concept]: https://docs.openstack.org/install-guide/get-started-conceptual-architecture.html

## Next steps

- [Create your first Virtual Machine](quickstart.md)
