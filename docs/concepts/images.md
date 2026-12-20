<!-- Explains how images, shapes and toolchains fit into Virtual Machine creation. -->
# Images, shapes and toolchains

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Families, releases, builds

A **source** points to an upstream catalog and sets which release line to track,
such as Ubuntu LTS. A **family** groups versions of one image, such as
`ubuntu-24.04`. Its **release** is the distribution version you choose, such
as Ubuntu 24.04 LTS. The catalog API uses *family* for that release. A
**build** is a dated version of the image within that release.

![A source feeds an image family, release and build. Test boot gates the offer in Create Virtual Machine, where shapes provide a separate sizing shortcut.](image-catalog.drawio.svg)

In **Create Virtual Machine**, choose an offered release under **Image**.
**Build** defaults to **Latest** and lists the available builds with their
dates and test results. The new machine records the exact build it received.
The form uses the family's default login user, such as `ubuntu`. Administrators
can manage sources and set their default release and the login user that new
families inherit. Editing the login user of an individual family is
**not available yet** in the dashboard.

Custom images belong to a project. The API can accept an upload or fetch an
image from a URL when the corresponding import path is configured. Uploads can
set a default login user. Administrators can use the API to copy a tested
project image into the shared catalog. Project uploads, URL imports and saving
a Virtual Machine as an image are **not available yet** in the dashboard.

## Test boot

The [image catalog design](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#image-catalog-pipeline)
calls for a test boot of every new build before users can choose it. A new
upstream release needs a **Full** build before Nephos offers the release.

- **Full** means cloud-init and the guest agent both work.
- **Basic** confirms that the image boots and the console works. The picker
  warns that cloud-init and the guest agent are unconfirmed.

The project import worker runs a test boot. The dashboard shows **Full** and
**Basic** for selectable builds and hides pending and failed builds. A
configured worker can check for security builds of offered releases.
Automatic onboarding of new upstream releases and the **Check now** and
**Pull this build** actions are **not available yet**.

## Toolchains

Go, Node, Python, Rust and Docker ship as add-ons. A manifest defines the
version source, installation and verification scripts by distribution, and
dependencies.

1. In **Create Virtual Machine**, choose the tools you want under **Add-ons**.
   Keep the catalog's default version or pick a specific version.
2. Submit the form. **Expected result** — Nephos records the versions and
   installs the selected tools on first boot through cloud-init.

Administrators can create a custom manifest with a static version list. A
custom add-on starts disabled and needs a successful scratch install before
it can be enabled. Running that scratch test from the dashboard is
**not available yet**.

## Shapes

A shape fills in vCPU and memory. New installations default to `n1.medium`
with 4 vCPU and 8 GiB of memory. Administrators can choose a different default
in **Administration** → **Shapes**. Use **Custom** (`n1.flex` in the default
series) for your own vCPU and memory values. Choose the boot disk size
separately in GiB. Memory appears in MiB or GiB.

## Next steps

- [Manage image sources and shapes](../user/admin-catalog.md)
- [Work with Virtual Machines](../user/virtual-machines.md)
