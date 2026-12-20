---
hide:
  - toc
---

<!-- Introduces Nephos and directs readers to user and operator guides. -->
# Nephos documentation

Nephos is a cloud control plane on Proxmox VE 9, currently a test release, bringing projects, private networks, and one-click Virtual Machines together.

!!! warning "Test release"
    [v0.2.0](releases/v0.2.0.md) is the latest **test release**. Use it in a disposable lab. The full installation checklist on real hardware has yet to be verified end to end.

## Find your path

<div class="home-cards" markdown>

[:material-rocket-launch-outline: **Create your first Virtual Machine** <span>Explore the intended workflow and its current limitations.</span>](user/quickstart.md){ .home-card }

[:material-lan: **Understand the concepts** <span>Learn about networking, access paths, and provisioning.</span>](concepts/index.md){ .home-card }

[:material-download-outline: **Install Nephos** <span>Review prerequisites, setup, and verification limits.</span>](install/README.md){ .home-card }

[:material-lifebuoy: **Operate and recover** <span>Find incident, backup, restore, and upgrade procedures.</span>](operations/index.md){ .home-card }

[:material-compare: **Compare with other platforms** <span>See where Nephos and other platforms fit.</span>](user/comparison.md){ .home-card }

</div>

Nephos is intended for people running Proxmox in a home lab or small team who want to share it with project users. Read the [requirements](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md) and [architecture](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md) for the capabilities and design.
