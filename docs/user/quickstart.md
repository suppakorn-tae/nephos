<!-- Guide to creating, connecting to, and deleting a first Virtual Machine. -->
# Your first Virtual Machine

Explore the intended steps for creating and connecting to a Virtual Machine.

!!! warning "Availability"
    The complete dashboard walkthrough is **not available yet**. The project
    switcher currently shows a placeholder, so it cannot select a real project.
    Creating a project does not make it selectable there yet. The steps below
    describe the shipped controls to use when project selection is available.

!!! note "Before you begin"
    Use a nested or disposable environment. Sign in and ask for the Owner or
    Member role in the project; Viewer is read-only and cannot open the console.
    An administrator can also work in any project. To create a project, you also
    need permission to create projects. Ask an administrator if you need access.
    An image and a suitable shape must be available in the installation.

1. Open **Projects**. To create a project, choose **New Project**, enter a
    **Name** and optional **Description** in **Create Project**, and choose
    **Create**. Or use an existing project you can access. Choose it in the
    top bar's **Project** switcher when real project selection is available.

    Expected result: The selected project appears in the top bar. Today the
    switcher only shows a placeholder, even after creating a project.

2. Open **Networking** → **VPC Networks** and open the project's
    `default-vpc`. Check **Subnets** for `default-subnet` and its range. New
    projects create these default resources and queue their provisioning. If
    they are missing or provisioning fails, ask an administrator for help.

    Expected result: The VPC detail shows the default subnet. A VPC's gateway
    is an owned resource and does not have a separate page in the normal lists.

3. Open **Virtual Machines** and choose **Create Virtual Machine**. Check the
    suggested **Name**, or enter a name using lowercase letters, digits and
    hyphens. Under **Shape**, choose a size and review **vCPU**, **Memory** and
    **Boot disk**. Memory is shown in MiB or GiB; disk size is in GiB.

    Expected result: The chosen size and values appear in **Summary**.

4. Under **Image**, choose an offered release and a **Build**. A **Basic
    image** only confirms that the console works. Under **Network**, select
    **Subnet** and check its subnet name, range and VPC name. Select the default
    subnet if that is the intended network; the preselected subnet may be a
    different one.

    Expected result: **Summary** shows the chosen image and subnet. If no
    image or subnet is offered, ask an administrator for help.

5. Under **Login**, keep **Generate a key** and optionally set **Password**
    for password login. Choose **Create Virtual Machine**. In **Your private
    key**, choose **Download** or **Copy** and save the key securely. Then
    choose **I saved the key**. The private key is shown only once.

    Expected result: The machine detail page opens. A password is needed for
    password login at a guest console; leaving it empty does not enable that
    login method.

6. On the detail page, follow **Progress** until the status is **Running**.
    If the operation fails, read the displayed reason and hint.

    !!! warning
        Live steps are not available in this view yet when no operation is shown.

    Expected result: The machine shows **Running** and **Console** is enabled.

7. Choose **Console**. Use **Serial** or **Graphical** to open the browser
    console. Sign in using the guest's supported credentials when prompted.

    Expected result: The console shows **Connected** and displays the guest
    console. If disconnected, choose **Reconnect**.

SSH requires a working guest SSH service and login credentials, plus an
already configured network path to the machine's private address and rules
that permit the connection. A generated key belongs to the image's default
user. Creating a machine does not itself set up an inbound access path. A
**Basic image** does not confirm guest networking or SSH. Use the browser
console as the baseline.

## Clean up

1. Return to the machine detail page and choose **Delete**. Type the machine's
    name in the confirmation field and choose **Delete** again. This removes
    the machine, its disk and its address; data stored only on it is lost.

    Expected result: Deletion runs, then the detail page reports that the
    Virtual Machine has been deleted. The project and its default network
    remain available.

## Next steps

- [Networking and access paths](../concepts/networking.md)
