// Lists a project's routes and lets users request unpublication.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { toast } from '@/components/ui/toast';
import { useLiveRefresh } from '../../compute/virtual-machines/use-live-refresh';
import { routeApi } from './route-api';

type Row = Awaited<ReturnType<typeof routeApi.list>>[number];
const statuses: Record<string, string> = {
  pending: 'Pending',
  provisioning: 'Publishing',
  ready: 'Public',
  updating: 'Updating',
  error: 'Failed',
  deleting: 'Making private',
};

export function PublishedRoutes() {
  const { project } = useProject();
  return (
    <div className="flex flex-col gap-4">
      <h1 className="text-2xl font-semibold text-fg">Public Endpoints</h1>
      {project ? <Routes key={project.id} projectId={project.id} /> : (
        <p className="text-sm text-fg-secondary">Select a project to view its published routes.</p>
      )}
    </div>
  );
}

function Routes({ projectId }: { projectId: string }) {
  const [rows, setRows] = useState<Row[] | null>(null);
  const [error, setError] = useState('');
  const [selected, setSelected] = useState<Row | null>(null);
  const loadSequence = useRef(0);

  const load = useCallback(async () => {
    const sequence = ++loadSequence.current;
    try {
      const next = await routeApi.list(projectId);
      if (sequence !== loadSequence.current) return;
      setRows(next);
      setError('');
    } catch {
      if (sequence !== loadSequence.current) return;
      setError('Could not load published routes.');
    }
  }, [projectId]);

  useEffect(() => {
    // State is updated only after the network request settles.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  async function makePrivate(row: Row) {
    try {
      await routeApi.unpublish(projectId, row.id);
    } catch (cause) {
      if (cause instanceof TypeError) throw new Error('Could not reach the Nephos API.');
      throw cause;
    }
    toast.success('Unpublication requested');
    await load();
  }

  return (
    <>
      {error ? (
        <div className="flex items-center gap-3">
          <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>
          <Button size="sm" variant="secondary" onPress={() => void load()}>Retry</Button>
        </div>
      ) : rows === null ? (
        <p role="status" className="text-sm text-fg-secondary">Loading published routes…</p>
      ) : rows.length === 0 ? (
        <p className="text-sm text-fg-secondary">No published routes. Use Make public on a Virtual Machine to add one.</p>
      ) : (
        <ul className="divide-y divide-border rounded-sm border border-border bg-layer">
          {rows.map((row) => (
            <li key={row.id} className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
              <div className="min-w-0">
                <h2 className="break-all text-sm font-semibold text-fg">{row.hostname ?? row.name}</h2>
                <p className="text-sm text-fg-secondary">
                  {row.port == null ? null : `Port ${row.port} · `}
                  {statuses[row.phase] ?? 'Unknown status'}
                </p>
                {row.error_reason ? <p className="text-sm text-(--ui-danger)">{row.error_reason}</p> : null}
              </div>
              <Button
                size="sm"
                variant="secondary"
                aria-label={`Make private: ${row.hostname ?? row.name}`}
                isDisabled={row.phase === 'deleting' || row.deleting_at != null}
                onPress={() => setSelected(row)}
              >
                Make private
              </Button>
            </li>
          ))}
        </ul>
      )}
      {selected ? (
        <ConfirmDialog
          isOpen
          onOpenChange={(open) => { if (!open) setSelected(null); }}
          title="Make route private?"
          description={`Remove public access through ${selected.hostname ?? selected.name}?`}
          confirmLabel="Make private"
          onConfirm={() => makePrivate(selected)}
        />
      ) : null}
    </>
  );
}
