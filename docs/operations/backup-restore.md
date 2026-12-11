<!-- Operator procedure for backing up and restoring the Nephos control plane. -->

# Control-plane backup and restore

Back up, restore, and validate the Nephos control plane.

This guide covers the PostgreSQL database, keyring, and deployment configuration.
It does not back up Proxmox Virtual Machines. Proxmox backups and workload
restores follow a separate procedure; see [STO-06](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#storage-and-backup).

The Compose backup service creates a custom-format PostgreSQL dump on startup
and starts another every 3600 seconds by default. If a dump takes longer than
the configured interval, the next attempt starts immediately. Archives land in
`deploy/backups/` on the Compose host by default, with UTC timestamps in their
names. Set `BACKUP_DIRECTORY` in `deploy/.env` to a mounted backup target (for
example `/mnt/nephos-backups`), `BACKUP_INTERVAL_SECONDS` to the desired delay,
and `BACKUP_RETAIN` to the number of successful archives to keep (default 48).
Both numeric values must be positive integers. Recreate the backup service after
changing them: `docker compose up -d backup` from `deploy/`.

!!! warning
    The hourly objective ([NFR-03](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#quality-targets))
    can be missed when a dump takes longer than an hour or fails.
    Protect the backup directory and mount it on separate storage to survive host
    loss. Dumps can contain sensitive data. Monitor backup age and failures;
    automatic stale-backup detection is not available.

## Back up

1. Before a rehearsal backup, use a disposable installation to create a known
    test record and a disposable encrypted value. Record the record's expected
    contents, the secret's identifier, purpose, and expected plaintext securely.
    The [secret store](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets)
    describes the library's write and read operations.

    !!! warning
        A standalone operator command to create or read a test secret is **not available yet**.

    **Expected:** the known record and encrypted value exist before the dump,
    and their expected values can be checked after restore.

2. From `deploy/`, check the backup service and inspect an archive:

    ```sh
    docker compose logs backup
    docker compose exec -T backup pg_restore -l /backups/nephos-20260101T000000000000000Z.dump
    ```

    Replace the example name with an actual archive from the backup directory.
    A failed dump leaves previous archives intact and is retried on the next cycle.

    **Expected:** A successful completion is logged and `pg_restore -l` lists the
    archive contents without errors.

3. Compare the latest successful completion time with the current time at least
    hourly. Treat a backup older than one hour, a failed dump, or an unreadable
    dump as stale or failed. Investigate and make a fresh, checked backup.

    **Expected:** an operator can identify a missed hourly objective.

    !!! warning
        Automatic stale-backup detection is **not available yet**.

4. Separately retain the complete `deploy/master.key` keyring and the needed
    deployment configuration, including `deploy/.env` and the Compose setup.
    Protect the keyring and configuration as secrets, separately from the dump.
    Keep all keys needed by the saved data, including older keys during rotation;
    preserve the key file's mode `0600`. See the
    [keyring lifecycle](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets)
    and [deployment instructions](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#install).

    **Expected:** the dump, configuration, and full matching keyring can be
    recovered independently. Losing the necessary keys makes stored secrets
    unrecoverable.

## Restore

1. For a rehearsal, prepare a disposable PostgreSQL instance with an empty
    database. Isolate the restored control plane, workers, and agents from
    production systems and production networks before restoring. Do not connect
    it to production Proxmox hosts. Use disposable credentials.

    **Expected:** the rehearsal cannot act on production resources.

2. Restore the checked archive into the empty isolated `nephos` database. From
    the isolated deployment's `deploy/` directory, copy the archive into its
    configured backup directory, then run (replace the example filename):

    ```sh
    docker compose stop nephos backup
    docker compose run --rm --no-deps --entrypoint pg_restore backup --exit-on-error --no-owner --no-privileges -d nephos /backups/nephos-20260101T000000000000000Z.dump
    ```

    !!! warning
        Never restore into a live database. The commands stop the isolated application
        and scheduled backups first. Do not place passwords on the command line.

    **Expected:** `pg_restore` exits successfully with no errors in the isolated
    database.

3. Restore the matching full keyring and configuration securely. In the Compose
    setup, `deploy/master.key` supplies the `master_key` secret at
    `/run/secrets/master_key`, selected by `NEPHOS_MASTER_KEY_FILE`. Point the
    restored server configuration at the isolated database. Do not generate a
    replacement keyring for existing encrypted data.

    **Expected:** the restored database and its matching keys are available
    to the isolated server; production access remains blocked.

## Validate

1. Read the known test record from the restored database and compare it with
    the recorded expected contents. Check the restore and database for errors.

    **Expected:** the record matches and no restore error remains.

2. With the restored keyring and database, use the secret store's read operation
    for the recorded disposable secret identifier. Compare the decrypted value
    with the recorded expected plaintext without logging either value.

    !!! warning
        The [store example](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets) shows
        the library operation; a standalone verification command is **not available
        yet**. A successful key file load alone does not prove decryption.

    **Expected:** the disposable value decrypts and matches. A missing key,
    wrong purpose, damaged ciphertext, or mismatch fails this check.

3. Check the dump time against the hourly objective and identify changes since
    that point. Review restored state against the actual infrastructure before
    allowing workers or agents to act. The [recovery design](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#deployment)
    describes possible orphaned resources after database loss.

    **Expected:** the recovery point and any unresolved differences are known.

## Return to service

1. Do not return to service if the restore failed, the known record differs,
    the disposable value cannot be verified, the required keyring or
    configuration is missing, or infrastructure differences remain unresolved.
    Correct the problem and repeat the relevant checks.

    **Expected:** every validation check passes before production access is
    restored.

2. For an actual recovery, restore access in a controlled manner after validation
    and review the recovered service and infrastructure. Keep the rehearsal
    isolated; it must not be promoted into production.

    **Expected:** the recovered production service is available and its
    state has been reviewed. A live rehearsal on a disposable or nested-Proxmox
    installation remains to be performed by Tae.

## Next steps

- [Upgrade and recovery](upgrade.md)
