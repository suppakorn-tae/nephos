<!-- Operator procedure for upgrading and recovering the Nephos control plane. -->

# Upgrade and recovery

Prepare, verify, and recover a control-plane upgrade.

Run Compose commands from the `deploy` directory. Follow the
[control-plane backup and restore guide](backup-restore.md) for backup, restore,
validation, and return to service. A live rehearsal remains to be performed by
Tae on a disposable or nested-Proxmox installation.

!!! note "Before you begin"
    1. Read the target release notes and check the upgrade and host agent guidance.
        Record the current and target release image tags. Release tags use `vX.Y.Z`;
        the matching image tag is `X.Y.Z`. Check that the target images are available
        and that the previous images can be retrieved for recovery.

        Expected result: the release requirements and both image versions are known.
        Stop if the notes or required images are unavailable.

    2. Review the target release's `migrations/` against the current release and
        the release notes. The server embeds migrations and applies pending ones in
        filename order when it connects to PostgreSQL at startup.

        !!! warning
            A separate migration preview or downgrade command is **not available yet**.
            Plan for a restore if startup may have applied a migration; do not assume
            the previous image can use the upgraded database.

        Expected result: migration changes and the recovery decision are understood.
        Stop if database compatibility or the recovery path is unclear.

    3. Follow the backup guide to make and check a database dump, and retain the
        matching complete keyring and deployment configuration. Rehearse restore and
        validation in isolation with the previous image before upgrading. Review the
        recovery point and infrastructure differences as the backup guide requires.

        Expected result: a checked backup and a validated, compatible database,
        keyring, configuration, and previous image are available. Stop if any check
        fails or the restore cannot be validated.

## Manual upgrade

The update wizard is planned in [#437](https://github.com/suppakorn-tae/nephos/issues/437).
Until it is available, update the Compose stack and each applicable host manually.

1. Set `NEPHOS_VERSION` in `deploy/.env` to the target image tag. The same tag
    selects the `nephos` and `nephos-web` images; the default is `latest`.

    Expected result: both application images are pinned to the intended release.

2. Update the Compose stack:

    ```sh
    docker compose pull && docker compose up -d
    ```

    Expected result: the stack starts with the target images. Stop and recover if
    pulling or startup fails, or if migration errors appear. Starting the server
    can change the database before the rest of the stack is ready.

3. On each applicable x86_64 host, download these three assets from the target
    GitHub release into the same directory: `nephos-node-x86_64-linux`,
    `nephos-node-x86_64-linux.sha256`, and `nephos-node-x86_64-linux.minisig`.
    Copy the trusted `deploy/nephos-release.pub` from the Nephos deployment to
    that directory. Verify both the checksum and the signature:

    ```sh
    sha256sum -c nephos-node-x86_64-linux.sha256
    minisign -Vm nephos-node-x86_64-linux -p nephos-release.pub
    ```

    Expected result: both checks succeed. Stop if either fails; do not install
    the downloaded binary.

4. Replace the agent and restart its systemd service on each applicable host:

    ```sh
    sudo install -m 755 nephos-node-x86_64-linux /usr/local/bin/nephos-node
    sudo systemctl restart nephos-node
    ```

    Expected result: the agent runs separately from Compose at the new version.
    Stop and recover if the service fails to start.

## Verify

1. Open the dashboard and sign in. Check that the expected data is visible and
    an API-backed operation works.

    Expected result: the UI and API work without errors. Stop and recover if they
    do not. `/healthz` and `/readyz` are internal; readiness checks the database,
    while liveness alone does not prove database access.

2. Review the server logs and confirm the worker processes a suitable job. In
    the default Compose configuration, the `nephos` process runs both API and
    worker roles. Do not create a job that could affect production resources just
    for this check.

    ```sh
    docker compose logs nephos
    ```

    Expected result: startup and migrations have no errors and a suitable job
    completes. Stop and investigate if worker operation cannot be confirmed;
    recover if the upgrade has failed.

3. Check each applicable host's `nephos-node` service and its recent operation.
    Compare the observed state with the release guidance and expected host state.

    Expected result: each applicable agent is running and operating as expected.
    Stop and recover if an agent fails or the host state is unexpected.

## Recover

If an update wizard run stops, use its pre-flight database backup for the
following recovery procedure and pin `NEPHOS_VERSION` in `deploy/.env` to the
previous image tag. The wizard is planned in #437.

1. Stop the upgrade when a preceding check fails. Prevent workers and agents
    from acting on inconsistent state while investigating. If migration may have
    run, use the pre-upgrade database backup and matching keyring with the previous
    image; changing the image tag alone does not roll back the database.

    Expected result: the recovery point and compatible image are identified, and
    inconsistent state cannot cause further work.

2. Follow the backup guide's Restore and Validate sections using the checked
    pre-upgrade dump, full matching keyring, configuration, and previous pinned
    `NEPHOS_VERSION`. First validate the restore in isolation. Check the known
    record, disposable encrypted value, recovery point, and infrastructure
    differences. Do not restore over a live database.

    Expected result: the previous image works with the restored database and
    matching keyring, and every restore validation passes.

    !!! warning
        A standalone command to verify a test secret is **not available yet**.

3. Follow the backup guide's Return to service section only after validation
    passes and infrastructure differences are resolved. Restore access in a
    controlled manner and repeat the applicable UI, API, worker, and agent checks.

    Expected result: the recovered service and host state are reviewed. If any
    validation fails, keep access blocked and correct the problem before retrying.

## Next steps

- [Operator incident runbook](runbook.md)
