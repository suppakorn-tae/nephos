// Lists the selected project's security groups and opens their rule editor.
'use client';

import { useEffect, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { TextField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import { useLiveRefresh } from '../../compute/virtual-machines/use-live-refresh';
import { GroupEditor } from './group-editor';
import { api, collection, errorMessage, projectPath, readRules, resource, type Group } from './rules';

export default function SecurityGroupsPage() {
  const { project } = useProject();
  return <div className="flex flex-col gap-4">
    <h1 className="text-2xl font-semibold text-fg">Security Groups</h1>
    {project ? <ProjectGroups key={project.id} projectId={project.id} /> :
      <p className="text-sm text-fg-secondary">Select a project to view its security groups.</p>}
  </div>;
}

function deleting(group: Group) {
  return group.deleting_at != null || group.phase === 'deleting';
}

function ProjectGroups({ projectId }: { projectId: string }) {
  const [groups, setGroups] = useState<Group[] | null>(null);
  const [error, setError] = useState('');
  const [version, setVersion] = useState(0);
  const [query, setQuery] = useState('');
  const [editor, setEditor] = useState<Group | 'new' | null>(null);
  const [remove, setRemove] = useState<Group | null>(null);
  const refresh = () => setVersion((current) => current + 1);
  useLiveRefresh(refresh);

  useEffect(() => {
    const request = new AbortController();
    api().GET(collection, { params: { path: projectPath(projectId) }, signal: request.signal })
      .then(({ data, error }) => {
        if (request.signal.aborted) return;
        if (!data) throw new Error(error?.error ?? 'Could not load security groups.');
        setGroups(data);
        setError('');
      })
      .catch((cause) => {
        if (!request.signal.aborted) setError(errorMessage(cause, 'Could not load security groups.'));
      });
    return () => request.abort();
  }, [projectId, version]);

  async function deleteGroup(group: Group) {
    const params = { path: { ...projectPath(projectId), resource_id: group.id } };
    try {
      const client = api();
      // Verify the kind's spec is available before the generic route queues deletion.
      const detail = await client.GET(resource, { params });
      if (!detail.data) throw new Error(detail.error?.error ?? 'Could not load the security group.');
      readRules(detail.data.spec);
      const result = await client.DELETE(resource, { params });
      if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not delete the security group.');
      setGroups((current) => current?.map((row) => row.id === group.id ? { ...row, phase: 'deleting' } : row) ?? null);
      toast.success('Security group deletion requested');
      refresh();
    } catch (cause) {
      throw new Error(errorMessage(cause, 'Could not reach the Nephos API.'));
    }
  }

  const columns: DataTableColumn<Group>[] = [
    { id: 'name', header: 'Name', isRowHeader: true, cell: (row) => row.name, sortValue: (row) => row.name },
    { id: 'status', header: 'Status', cell: (row) => <div>
      <span className="capitalize">{deleting(row) ? 'Deleting' : row.phase}</span>
      {row.error_reason && <p className="text-sm text-(--ui-danger)">{row.error_reason}</p>}
    </div> },
    { id: 'actions', header: 'Actions', cell: (row) => <div className="flex flex-wrap gap-2">
      <Button size="sm" variant="secondary" aria-label={`Edit rules for ${row.name}`}
        isDisabled={deleting(row)} onPress={() => setEditor(row)}>Edit rules</Button>
      <Button size="sm" variant="ghost" aria-label={`Delete ${row.name}`}
        isDisabled={deleting(row)} onPress={() => setRemove(row)}>Delete</Button>
    </div> },
  ];
  const rows = groups?.filter((row) => row.name.includes(query.trim().toLowerCase())) ?? [];

  return <>
    <div className="flex flex-wrap items-end justify-between gap-3">
      <TextField label="Search security groups" value={query} onChange={setQuery} autoComplete="off" />
      <Button variant="primary" isDisabled={!groups || !!error} onPress={() => setEditor('new')}>Create security group</Button>
    </div>
    {error ? <div className="flex flex-wrap items-center gap-3">
      <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>
      <Button variant="secondary" size="sm" onPress={refresh}>Try again</Button>
    </div> : <DataTable aria-label="Security groups" columns={columns} rows={rows} isLoading={!groups}
      defaultSort={{ column: 'name', direction: 'ascending' }}
      emptyState={{ title: query.trim() ? 'No matching security groups' : 'This project has no security groups' }} />}
    {editor && <GroupEditor projectId={projectId} group={editor === 'new' ? null : editor}
      groups={groups ?? []} onClose={() => setEditor(null)} onSaved={refresh} />}
    {remove && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setRemove(null); }}
      title="Delete security group" tone="danger" confirmLabel="Delete security group" confirmName={remove.name}
      description={<>Delete <strong>{remove.name}</strong> from this project?</>} onConfirm={() => deleteGroup(remove)} />}
  </>;
}
