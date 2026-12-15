// Add-on catalog table with create, edit and enable/disable (confirmed) actions.
'use client';

import { useCallback, useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { AddonDialog } from './addon-dialog';
import { sourceLabel } from './manifest-form';

type Addon = components['schemas']['AddonView'];
const client = () => createNephosClient({ baseUrl: window.location.origin });

/** The cached version a person would call latest: the one tagged `latest`, else the first listed. */
function latest(addon: Addon): string {
  const v = addon.versions.find((x) => x.tag === 'latest') ?? addon.versions[0];
  return v ? v.version : 'Not cached';
}

export function Addons() {
  const [addons, setAddons] = useState<Addon[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [editing, setEditing] = useState<Addon | 'new' | null>(null);
  const [toggling, setToggling] = useState<Addon | null>(null);
  // Ids whose current manifest has not passed a scratch test in this session: the API does not report the test state.
  const [untested, setUntested] = useState<ReadonlySet<string>>(new Set());

  const load = useCallback(async () => {
    try {
      const result = await client().GET('/api/addons');
      if (!result.response.ok || !result.data) throw new Error();
      setAddons(result.data); setError('');
    } catch { setError('Add-ons could not be loaded.'); }
    finally { setLoading(false); }
  }, []);
  useEffect(() => {
    let active = true;
    client().GET('/api/addons').then((result) => {
      if (!active) return;
      if (result.response.ok && result.data) setAddons(result.data);
      else setError('Add-ons could not be loaded.');
    }).catch(() => { if (active) setError('Add-ons could not be loaded.'); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  function markUntested(id: string) { setUntested((old) => new Set(old).add(id)); }

  async function toggle(addon: Addon) {
    const result = await client().PATCH('/api/admin/addons/{id}', { params: { path: { id: addon.id } }, body: { enabled: !addon.enabled } });
    if (!result.response.ok) throw new Error(result.error?.error ?? `Could not ${addon.enabled ? 'disable' : 'enable'} the add-on.`);
    await load();
  }

  const columns: DataTableColumn<Addon>[] = [
    { id: 'id', header: 'Id', isRowHeader: true, cell: (a) => a.manifest?.name ?? a.name },
    { id: 'title', header: 'Title', cell: (a) => a.title },
    { id: 'category', header: 'Category', cell: (a) => a.manifest?.category ?? 'Not shown' },
    { id: 'source', header: 'Source', cell: (a) => sourceLabel(a.manifest, a.builtin) },
    { id: 'latest', header: 'Latest', cell: latest },
    { id: 'status', header: 'Status', cell: (a) => <span className="flex flex-wrap gap-1.5"><Badge tone={a.enabled ? 'success' : 'neutral'}>{a.enabled ? 'Enabled' : 'Disabled'}</Badge>{untested.has(a.id) && <Badge tone="warning">Untested</Badge>}</span> },
    { id: 'actions', header: 'Actions', cell: (a) => <div className="flex flex-wrap gap-2">
      <Button variant="secondary" size="sm" onPress={() => setEditing(a)} aria-label={`Edit ${a.title}`}>Edit</Button>
      <Button variant="secondary" size="sm" isDisabled={!a.enabled && untested.has(a.id)} onPress={() => setToggling(a)} aria-label={`${a.enabled ? 'Disable' : 'Enable'} ${a.title}`}>{a.enabled ? 'Disable' : 'Enable'}</Button>
    </div> },
  ];
  const needsTest = addons.some((a) => untested.has(a.id) && !a.enabled);
  return <div className="flex min-w-0 flex-col gap-4">
    <div className="flex items-center justify-between"><h1 className="text-2xl font-semibold text-fg">Add-ons</h1><Button onPress={() => setEditing('new')}>Create add-on</Button></div>
    <p className="text-sm text-fg-muted">The catalog people choose from when creating a Virtual Machine. New and changed manifests stay disabled until a scratch test passes.</p>
    {needsTest && <p className="text-sm text-fg-muted">Untested add-ons cannot be enabled until a scratch test of their current manifest passes.</p>}
    {error && <p role="alert">{error}</p>}
    {loading ? <p>Loading add-ons…</p> : <DataTable aria-label="Add-ons" columns={columns} rows={addons} emptyState={{ title: 'No add-ons' }} />}
    {editing && <AddonDialog addon={editing === 'new' ? null : editing} onClose={() => setEditing(null)} onSaved={(saved, manifestChanged) => {
      if (editing === 'new' || manifestChanged) markUntested(saved.id);
      setEditing(null); void load();
    }} />}
    {toggling && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setToggling(null); }}
      title={toggling.enabled ? 'Disable add-on' : 'Enable add-on'}
      description={toggling.enabled
        ? `Disabling ${toggling.title} removes it from the add-on picker when people create a Virtual Machine. Virtual Machines that already have it keep it.`
        : `Enabling ${toggling.title} adds it to the add-on picker when people create a Virtual Machine. Nephos refuses this unless its current manifest passed a scratch test.`}
      confirmLabel={toggling.enabled ? 'Disable add-on' : 'Enable add-on'} onConfirm={() => toggle(toggling)} />}
  </div>;
}
