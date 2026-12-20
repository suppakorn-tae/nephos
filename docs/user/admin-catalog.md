<!-- Guide to managing image sources, shapes and pseudo-public IP pools in Administration. -->
# Catalog and IP pools

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Images

An image source points Nephos to an upstream release feed. The catalog API calls
each distribution release a *family*. **Create Virtual Machine** lists offered
families and lets users pick a tested build from a release.

1. Open **Administration** → **Image sources** and choose **Add source**. Enter
   a unique **Name**, the **Distro** and the **Default login user** that new
   releases inherit. Set the **Source kind**, **Index URL**, **Track** and
   **Update rule** for the feed. **Offered releases** controls how many recent
   releases appear in the picker. **Kept builds** controls how many builds to
   retain per release. Choose **Add source**.

   **Expected result** — the source appears in the table. Nephos can discover
   releases once the source is enabled and the tracker reads its feed.

2. Choose **Edit** on a source to change its settings or view **Releases**. The
   list marks the current **Default** and any releases that are **Not offered**.
   Choose a **Default release** from the list and select **Save**. Editing an
   individual release is **not available yet** in the dashboard.

3. To remove a source, choose **Edit**, then **Delete**, and confirm with its
   name. Deleting the source removes its releases and builds from the catalog.

Administrators can list and add sources through `/api/images/sources`, read,
update or delete one through `/api/images/sources/{id}`, and list its releases
through `/api/images/sources/{id}/releases`. Signed-in users can list offered
releases through `GET /api/images/families`.

### Project images

With project write access and upload staging enabled, send image bytes as
`application/octet-stream` to `POST /api/projects/{project_id}/images/upload`.
Supply `name` and `format` in the query string and optionally set `login_user`
as the default login user for the image. Uploads support `qcow2`, `raw`, `img`
and `ova`, up to 32 GiB within the deployment's upload budget. The API queues
an import and test boot. The image picker labels offered builds **Full** or
**Basic**. Pending and failed builds stay out of the picker.

Project image upload and saving a Virtual Machine as an image are
**not available yet** in the dashboard. See the
[Virtual Machines guide](virtual-machines.md) for the machine pages. The image
and shape concept guide (`concepts/images.md`) and its catalog diagram
(`image-catalog.drawio.svg`) are tracked in
[#1055](https://github.com/suppakorn-tae/nephos/issues/1055).

## Shapes

A shape presets vCPU and memory for a new Virtual Machine. A series groups
shapes by a shared code. A `flex` shape lets users enter their own vCPU and
memory values. Users choose the disk size separately.

1. Open **Administration** → **Shapes** and choose **Create shape**. Enter an
   existing **Series code**, a **Size**, **vCPU** and **Memory (MiB)**. For a
   `flex` size, leave vCPU and memory blank. Choose **Save**.

2. Use **Edit** to change a shape's size or preset values. Use **Set default**
   next to a fixed-size shape to make it the preset for new Virtual Machines.

   **Expected result** — the **Default** badge moves to the selected shape.
   Nephos requires exactly one default and rejects a `flex` default. Set a
   replacement before deleting the current default.

3. Choose **Delete** and confirm the shape name. Nephos refuses to delete a
   shape while a Virtual Machine uses it.

Administrators manage series through `POST /api/admin/shapes` and `PATCH` or
`DELETE /api/admin/shapes/{id}`, using the series code as the ID for edits or
deletion. A series must be empty before deletion. Series management is
**not available yet** in the dashboard. The default shape action uses
`POST /api/admin/shapes/default`.

## IP pools

A pseudo-public IP pool defines which IPv4 addresses Nephos can allocate. See
[Public access](public-access.md#pseudo-public-ips) for how projects use them.

1. Open **Administration** → **IP pools** and select **Create pool**. Enter a
   **Name**, **Subnet (CIDR)**, **Range start**, **Range end** and **Gateway**.
   Keep the gateway inside the subnet and outside the allocatable range. Enter
   a **VLAN ID** if needed. In **Excluded addresses**, enter comma-separated
   IPv4 addresses to skip within the range. Choose **Save**.

   **Expected result** — the pool appears as **Enabled**. **Used / capacity**
   shows allocated addresses and the total capacity after exclusions.

2. Choose **Edit** to change the pool definition or toggle **Enabled**. The
   subnet stays fixed. Nephos refuses changes that conflict with a held address.

3. Choose **Delete** and confirm the pool name. Nephos refuses to delete a pool
   with allocated addresses.

The page uses `GET` and `POST /api/admin/ip-pools` to list and create pools and
`PUT` and `DELETE /api/admin/ip-pools/{id}` to update and delete them.
