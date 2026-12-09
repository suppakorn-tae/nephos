// Admin image sources table: every field of SourceView, with add, edit and delete.

'use client';

import { useState } from 'react';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { Button } from '@/components/ui/button';
import { EditIcon, PlusIcon } from '@/components/ui/icons';
import { SourceCreateDialog } from './source-create';
import { SourcePanel } from './source-panel';
import type { components } from '@/api/schema';

type SourceView = components['schemas']['SourceView'];

export interface SourcesTableProps {
  initialSources: SourceView[];
}

/** The update rule values the API accepts, in UI wording (IMG-03). */
const UPDATE_RULES: Record<string, string> = {
  releases_security: 'Releases + security',
  manual: 'Manual',
};

function ruleLabel(rule: string): string {
  return UPDATE_RULES[rule] ?? rule;
}

function sourceColumns(onEdit: (source: SourceView) => void): DataTableColumn<SourceView>[] {
  return [
    {
      id: 'name',
      header: 'Name',
      cell: (row) => <span className="font-medium">{row.name}</span>,
      sortValue: (row) => row.name,
      isRowHeader: true,
    },
    {
      id: 'distro',
      header: 'Distro',
      cell: (row) => row.distro,
      sortValue: (row) => row.distro,
    },
    {
      id: 'source_kind',
      header: 'Kind',
      cell: (row) => row.source_kind,
      sortValue: (row) => row.source_kind,
    },
    {
      id: 'track',
      header: 'Track',
      cell: (row) => row.track,
      sortValue: (row) => row.track,
    },
    {
      id: 'update_rule',
      header: 'Update rule',
      cell: (row) => ruleLabel(row.update_rule),
      sortValue: (row) => row.update_rule,
    },
    {
      id: 'offered',
      header: 'Offered',
      cell: (row) => row.offered,
      sortValue: (row) => row.offered,
      align: 'end',
    },
    {
      id: 'keep_builds',
      header: 'Kept builds',
      cell: (row) => row.keep_builds,
      sortValue: (row) => row.keep_builds,
      align: 'end',
    },
    {
      id: 'default_login_user',
      header: 'Login user',
      cell: (row) => row.default_login_user || <span className="text-fg-muted">—</span>,
      sortValue: (row) => row.default_login_user ?? '',
    },
    {
      id: 'default_release_id',
      header: 'Default release',
      cell: (row) =>
        row.default_release_id ? (
          <span className="font-mono text-xs" title={row.default_release_id}>
            {row.default_release_id.slice(0, 8)}…
          </span>
        ) : (
          <span className="text-fg-muted">—</span>
        ),
      sortValue: (row) => row.default_release_id ?? '',
    },
    {
      id: 'index_url',
      header: 'Index URL',
      cell: (row) =>
        row.index_url ? (
          <span className="block max-w-56 truncate font-mono text-xs" title={row.index_url}>
            {row.index_url}
          </span>
        ) : (
          <span className="text-fg-muted">—</span>
        ),
      sortValue: (row) => row.index_url ?? '',
    },
    {
      id: 'enabled',
      header: 'Enabled',
      cell: (row) => (
        <span className={row.enabled ? 'text-accent-text' : 'text-fg-muted'}>
          {row.enabled ? 'Yes' : 'No'}
        </span>
      ),
      sortValue: (row) => (row.enabled ? 0 : 1),
    },
    {
      id: 'actions',
      header: 'Actions',
      cell: (row) => (
        <Button variant="ghost" size="sm" onPress={() => onEdit(row)}>
          <EditIcon className="size-4" />
          <span className="hidden sm:inline">Edit</span>
        </Button>
      ),
      align: 'end',
      width: 100,
    },
  ];
}

export function SourcesTable({ initialSources }: SourcesTableProps) {
  const [sources, setSources] = useState<SourceView[]>(initialSources);
  const [editSource, setEditSource] = useState<SourceView | null>(null);
  const [showCreate, setShowCreate] = useState(false);

  function handleSaved(updated: SourceView) {
    setSources(sources.map((s) => (s.id === updated.id ? updated : s)));
    setEditSource(null);
  }

  function handleCreated(created: SourceView) {
    setSources([...sources, created]);
    setShowCreate(false);
  }

  function handleDeleted(id: string) {
    setSources(sources.filter((s) => s.id !== id));
    setEditSource(null);
  }

  const emptyState = {
    title: 'No image sources',
    description: 'The tracker has not been given a source to follow yet.',
    action: (
      <Button onPress={() => setShowCreate(true)}>
        <PlusIcon className="size-4" />
        Add source
      </Button>
    ),
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between">
        <h1 className="text-2xl font-semibold text-fg">Image sources</h1>
        <Button onPress={() => setShowCreate(true)}>
          <PlusIcon className="size-4" />
          Add source
        </Button>
      </div>

      <DataTable
        aria-label="Image sources"
        columns={sourceColumns(setEditSource)}
        rows={sources}
        emptyState={emptyState}
      />

      <SourceCreateDialog
        isOpen={showCreate}
        onOpenChange={(open) => !open && setShowCreate(false)}
        onCreated={handleCreated}
      />

      <SourcePanel
        key={editSource?.id ?? 'closed'}
        source={editSource}
        onOpenChange={(open) => !open && setEditSource(null)}
        onSaved={handleSaved}
        onDeleted={handleDeleted}
      />
    </div>
  );
}