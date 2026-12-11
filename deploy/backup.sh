#!/bin/sh
# Back up PostgreSQL and retain the newest successful archives.
set -eu

for value in "$BACKUP_INTERVAL_SECONDS" "$BACKUP_RETAIN"; do
    case "$value" in
        ''|0*|*[!0-9]*) echo "Backup interval and retention must be positive integers" >&2; exit 1 ;;
    esac
done

cd /backups
umask 077
while :; do
    started=$(date +%s)
    temporary=$(mktemp .nephos-backup.XXXXXXXX)
    if pg_dump -Fc -f "$temporary"; then
        archive="nephos-$(date -u +%Y%m%dT%H%M%S%NZ).dump"
        mv "$temporary" "$archive"
        set -- nephos-[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]Z.dump
        while [ "$#" -gt "$BACKUP_RETAIN" ]; do
            rm -- "$1"
            shift
        done
        echo "Backup completed: $archive"
    else
        rm -f -- "$temporary"
        echo "Backup failed; existing archives retained" >&2
    fi
    elapsed=$(($(date +%s) - started))
    if [ "$elapsed" -lt "$BACKUP_INTERVAL_SECONDS" ]; then
        sleep "$((BACKUP_INTERVAL_SECONDS - elapsed))"
    fi
done
