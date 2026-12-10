<!-- Operator procedure for backing up and restoring the Nephos control plane. -->

# Control-plane backup and restore

Back up, restore, and validate the Nephos control plane.

This guide covers the PostgreSQL database, keyring, and deployment configuration.
It does not back up Proxmox Virtual Machines. Proxmox backups and workload
restores follow a separate procedure; see [STO-06](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#storage-and-backup).

!!! warning
    The objective is a database backup at least hourly
    ([NFR-03](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#quality-targets)). Backup scheduling,
    retention automation, and a bundled backup or restore command are **not available
    yet**. An operator must arrange and monitor them. Use only disposable credentials
    for a rehearsal.

## Back up

1. Before a rehearsal backup, use a disposable installation to create a known
    test record and a disposable encrypted value. Record the record's expected
    contents, the secret's identifier, purpose, and expected plaintext securely.
    The [secret store](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets)
    describes the library's write and read operations.

    !!! warning
        A standalone operator command to create or read a test secret is **not available yet**.

    Expected result: the known record and encrypted value exist before the dump,
    and their expected values can be checked after restore.

2. Use PostgreSQL backup tools to create a consistent dump of the `nephos`
    database. Check that the tool reports success and that the dump is readable.
    Record the completion time and protect the dump from unauthorized access.
    The Compose database and service are defined in
    [compose.yaml](https://github.com/suppakorn-tae/nephos/blob/main/deploy/compose.yaml).

    Expected result: a readable dump and its successful completion time are
    available in protected backup storage.

3. Compare the latest successful completion time with the current time at least
    hourly. Treat a backup older than one hour, a failed dump, or an unreadable
    dump as stale or failed. Investigate and make a fresh, checked backup.

    Expected result: an operator can identify a missed hourly objective.

    !!! warning
        Automatic stale-backup detection is **not available yet**.

4. Separately retain the complete `deploy/master.key` keyring and the needed
    deployment configuration, including `deploy/.env` and the Compose setup.
    Protect the keyring and configuration as secrets, separately from the dump.
    Keep all keys needed by the saved data, including older keys during rotation;
    preserve the key file's mode `0600`. See the
    [keyring lifecycle](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets)
    and [deployment instructions](https://github.com/suppakorn-tae/nephos/blob/main/deploy/README.md#install).

    Expected result: the dump, configuration, and full matching keyring can be
    recovered independently. Losing the necessary keys makes stored secrets
    unrecoverable.

## Restore

1. For a rehearsal, prepare a disposable PostgreSQL instance with an empty
    database. Isolate the restored control plane, workers, and agents from
    production systems and production networks before restoring. Do not connect
    it to production Proxmox hosts. Use disposable credentials.

    Expected result: the rehearsal cannot act on production resources.

2. Restore the checked dump into the clean database using PostgreSQL restore
    tools. Check the tool's result for errors. Do not restore over a live database.

    Expected result: the restore completes without errors in the isolated
    database.

3. Restore the matching full keyring and configuration securely. In the Compose
    setup, `deploy/master.key` supplies the `master_key` secret at
    `/run/secrets/master_key`, selected by `NEPHOS_MASTER_KEY_FILE`. Point the
    restored server configuration at the isolated database. Do not generate a
    replacement keyring for existing encrypted data.

    Expected result: the restored database and its matching keys are available
    to the isolated server; production access remains blocked.

## Validate

1. Read the known test record from the restored database and compare it with
    the recorded expected contents. Check the restore and database for errors.

    Expected result: the record matches and no restore error remains.

2. With the restored keyring and database, use the secret store's read operation
    for the recorded disposable secret identifier. Compare the decrypted value
    with the recorded expected plaintext without logging either value.

    !!! warning
        The [store example](https://github.com/suppakorn-tae/nephos/blob/main/crates/platform/nephos-store/README.md#secrets) shows
        the library operation; a standalone verification command is **not available
        yet**. A successful key file load alone does not prove decryption.

    Expected result: the disposable value decrypts and matches. A missing key,
    wrong purpose, damaged ciphertext, or mismatch fails this check.

3. Check the dump time against the hourly objective and identify changes since
    that point. Review restored state against the actual infrastructure before
    allowing workers or agents to act. The [recovery design](https://github.com/suppakorn-tae/nephos/blob/main/docs/architecture.md#deployment)
    describes possible orphaned resources after database loss.

    Expected result: the recovery point and any unresolved differences are known.

## Return to service

1. Do not return to service if the restore failed, the known record differs,
    the disposable value cannot be verified, the required keyring or
    configuration is missing, or infrastructure differences remain unresolved.
    Correct the problem and repeat the relevant checks.

    Expected result: every validation check passes before production access is
    restored.

2. For an actual recovery, restore access in a controlled manner after validation
    and review the recovered service and infrastructure. Keep the rehearsal
    isolated; it must not be promoted into production.

    Expected result: the recovered production service is available and its
    state has been reviewed. A live rehearsal on a disposable or nested-Proxmox
    installation remains to be performed by Tae.

## Next steps

- [Upgrade and recovery](upgrade.md)
