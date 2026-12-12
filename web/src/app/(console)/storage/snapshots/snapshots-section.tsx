// Renders a Virtual Machine's snapshots and tracks snapshot actions.

'use client';

import { useCallback, useEffect, useId, useRef, useState } from 'react';
import Link from 'next/link';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { Time } from '@/components/ui/time';
import { createSnapshotApi, type CreateSnapshot, type Snapshot } from './snapshot-api';
import { SnapshotNameDialog } from './snapshot-name-dialog';
import type { ApiError } from '../../compute/virtual-machines/vm-api';

const defaultApi = createSnapshotApi();
const POLL_MS = 2_000;
const ROW_ACTIONS = [
  { kind: 'rollback', label: 'Roll back' },
  { kind: 'restore', label: 'Restore as new' },
  { kind: 'delete', label: 'Delete' },
] as const;
type RowAction = { kind: (typeof ROW_ACTIONS)[number]['kind']; snapshot: Snapshot };
type Action = { kind: 'take' } | RowAction;
type Restore = { operationId: string; resourceId: string };

export function SnapshotsSection({ projectId, vmId, canEdit, running, api = defaultApi }: {
  projectId: string;
  vmId: string;
  canEdit: boolean;
  running: boolean;
  api?: typeof defaultApi;
}) {
  const heading = useId();
  const [rows, setRows] = useState<Snapshot[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [action, setAction] = useState<Action | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [restore, setRestore] = useState<Restore | null>(null);
  const [restoredId, setRestoredId] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [operationError, setOperationError] = useState<string | null>(null);
  const [uncertain, setUncertain] = useState(false);
  const loadSeq = useRef(0);
  const busy = submitting || restore !== null;
  const polling = busy || uncertain;
  const canAct = canEdit && !busy && !uncertain && rows !== null && listError === null;

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    const result = await api.list(projectId, vmId);
    if (seq !== loadSeq.current) return;
    if (result.error) setListError(result.error.message);
    else {
      setRows(result.data);
      setListError(null);
    }
  }, [api, projectId, vmId]);

  useEffect(() => {
    // The load updates state only after the API responds.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);

  useEffect(() => {
    if (!polling) return;
    let active = true;
    let timer = setTimeout(tick, POLL_MS);
    async function tick() {
      await load();
      if (!active) return;
      if (restore) {
        const result = await api.operation(restore.operationId);
        if (!active) return;
        if (result.error) setOperationError(result.error.message);
        else {
          const { status, error_message } = result.data;
          setOperationError(null);
          if (status === 'succeeded' || status === 'failed' || status === 'cancelled') {
            setRestore(null);
            setNotice(status === 'succeeded' ? 'Restored as a new Virtual Machine.' : null);
            if (status === 'succeeded') setRestoredId(restore.resourceId);
            else setOperationError(error_message ?? (status === 'cancelled' ? 'Restore was cancelled.' : 'Restore failed.'));
            return;
          }
        }
      }
      timer = setTimeout(tick, POLL_MS);
    }
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [api, polling, load, restore]);

  function writeFailed({ status, message }: ApiError) {
    if (status !== 504 && status !== 0) throw new Error(message);
    setUncertain(true);
    setOperationError(`${message} The outcome is unconfirmed. Check the result before trying again.`);
  }

  async function submit(target: Action, options: CreateSnapshot = { name: '' }) {
    if (!canAct || ('snapshot' in target && !rows?.some(({ id }) => id === target.snapshot.id))) {
      throw new Error('This snapshot action is no longer available.');
    }
    setSubmitting(true);
    setRestoredId(null);
    setNotice(null);
    setOperationError(null);
    try {
      if (target.kind === 'take') {
        const result = await api.take(projectId, vmId, options);
        if (result.error) return writeFailed(result.error);
        setNotice('Snapshot taken.');
      } else if (target.kind === 'rollback') {
        const result = await api.rollback(projectId, vmId, target.snapshot.id);
        if (result.error) return writeFailed(result.error);
        setNotice(result.data.message);
      } else if (target.kind === 'delete') {
        const result = await api.delete(projectId, vmId, target.snapshot.id);
        if (result.error) return writeFailed(result.error);
        setNotice('Snapshot deleted.');
      } else {
        const result = await api.restore(projectId, vmId, target.snapshot.id, options.name);
        if (result.error) return writeFailed(result.error);
        const { operation_id, resource_id } = result.data;
        if (operation_id) setRestore({ operationId: operation_id, resourceId: resource_id });
        else {
          setUncertain(true);
          setOperationError('Restore was accepted. Its progress is unavailable.');
        }
      }
    } finally {
      await load();
      setSubmitting(false);
    }
  }

  const columns: DataTableColumn<Snapshot>[] = [
    { id: 'name', header: 'Name', isRowHeader: true, cell: (row) => <span className="font-medium">{row.name}</span> },
    { id: 'created', header: 'Created', cell: (row) => <Time value={row.created_at} />, sortValue: (row) => row.created_at },
    { id: 'description', header: 'Description', cell: (row) => row.description || '—' },
    {
      id: 'actions',
      header: 'Actions',
      cell: (snapshot) => (
        <div className="flex flex-wrap gap-2">
          {ROW_ACTIONS.map(({ kind, label }) => (
            <Button key={kind} variant="secondary" size="sm" aria-label={`${label} — ${snapshot.name}`}
              isDisabled={!canAct} onPress={() => setAction({ kind, snapshot })}
            >
              {label}…
            </Button>
          ))}
        </div>
      ),
    },
  ];

  return (
    <section aria-labelledby={heading} className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 id={heading} className="text-base font-semibold text-fg">Snapshots</h2>
        <Button size="sm" variant="primary" isDisabled={!canAct} onPress={() => setAction({ kind: 'take' })}>Take snapshot</Button>
      </div>
      {busy || notice ? (
        <p role="status" className="text-sm text-fg-secondary">
          {restore ? 'Restoring as a new Virtual Machine…' : submitting ? 'Snapshot action in progress…' : notice}
          {restoredId && !busy ? (
            <> <Link href={`/compute/virtual-machines/${encodeURIComponent(restoredId)}`}
              className="rounded-sm text-accent-text underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
            >Open Virtual Machine</Link></>
          ) : null}
        </p>
      ) : null}
      {operationError ? <p role="alert" className="text-sm text-(--ui-danger)">{operationError}</p> : null}
      {listError ? (
        <div className="flex flex-wrap items-center gap-2 text-sm">
          <p role="alert" className="text-(--ui-danger)">{listError}</p>
          <Button size="sm" variant="secondary" onPress={() => void load()}>Try again</Button>
        </div>
      ) : null}
      {rows !== null || !listError ? (
        <DataTable aria-label="Snapshots" columns={columns} rows={rows ?? []} isLoading={rows === null}
          defaultSort={{ column: 'created', direction: 'descending' }}
          emptyState={{ title: 'No snapshots yet', description: 'Take a snapshot to save the current state of this Virtual Machine.' }}
        />
      ) : null}

      {action?.kind === 'take' || action?.kind === 'restore' ? (
        <SnapshotNameDialog snapshotName={action.kind === 'restore' ? action.snapshot.name : undefined}
          canIncludeMemory={running} onClose={() => setAction(null)}
          onSubmit={(options) => submit(action, options)}
        />
      ) : null}
      {action?.kind === 'rollback' || action?.kind === 'delete' ? (
        <ConfirmDialog isOpen tone="danger" onOpenChange={(open) => { if (!open) setAction(null); }}
          title={action.kind === 'rollback' ? `Roll back to ${action.snapshot.name}?` : `Delete snapshot ${action.snapshot.name}?`}
          description={action.kind === 'rollback'
            ? 'Changes made since this snapshot will be lost. If the Virtual Machine is running, it will stop before rolling back.'
            : 'This permanently removes the snapshot.'}
          confirmName={action.kind === 'delete' ? action.snapshot.name : undefined}
          confirmLabel={action.kind === 'rollback' ? 'Roll back' : 'Delete snapshot'}
          onConfirm={() => submit(action)}
        />
      ) : null}
    </section>
  );
}
