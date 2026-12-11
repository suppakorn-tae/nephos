// Administrator management of Virtual Machine shape presets.
'use client';

import { useCallback, useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { ShapeDialog } from './shape-dialog';

type Series = components['schemas']['ShapeSeriesView'];
type Shape = components['schemas']['ShapeView'];
const client = () => createNephosClient({ baseUrl: window.location.origin });

export default function ShapesPage() {
  const [series, setSeries] = useState<Series[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [editing, setEditing] = useState<Shape | 'new' | null>(null);
  const [deleting, setDeleting] = useState<Shape | null>(null);
  const [pending, setPending] = useState(false);

  const load = useCallback(async () => {
    try {
      const result = await client().GET('/api/admin/shapes');
      if (!result.response.ok || !result.data) throw new Error();
      setSeries(result.data); setError('');
    } catch { setError('Shapes could not be loaded.'); }
    finally { setLoading(false); }
  }, []);
  useEffect(() => {
    let active = true;
    client().GET('/api/admin/shapes').then((result) => {
      if (!active) return;
      if (result.response.ok && result.data) setSeries(result.data);
      else setError('Shapes could not be loaded.');
    }).catch(() => { if (active) setError('Shapes could not be loaded.'); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  async function setDefault(shape: Shape) {
    setPending(true); setError('');
    try {
      const result = await client().POST('/api/admin/shapes/default', { body: { shape_id: shape.id } });
      if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not set default shape.');
      await load();
    } catch (e) { setError(e instanceof Error ? e.message : 'Could not set default shape.'); }
    finally { setPending(false); }
  }
  async function remove(shape: Shape) {
    const result = await client().DELETE('/api/admin/shapes/{id}', { params: { path: { id: shape.id } } });
    if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not delete shape.');
    await load();
  }
  const columns: DataTableColumn<Shape>[] = [
    { id: 'name', header: 'Name', isRowHeader: true, cell: (s) => <span>{s.name} {s.is_default && <Badge>Default</Badge>}</span> },
    { id: 'vcpu', header: 'vCPU', cell: (s) => s.vcpu ?? 'Custom' },
    { id: 'memory', header: 'Memory', cell: (s) => s.memory_mib == null ? 'Custom' : `${s.memory_mib} MiB` },
    { id: 'disk', header: 'Disk', cell: () => 'Not included' },
    { id: 'actions', header: 'Actions', cell: (s) => <div className="flex flex-wrap gap-2"><Button variant="secondary" size="sm" onPress={() => setEditing(s)} aria-label={`Edit ${s.name}`}>Edit</Button><Button variant="secondary" size="sm" onPress={() => setDeleting(s)} aria-label={`Delete ${s.name}`}>Delete</Button>{!s.is_default && s.size !== 'flex' && <Button variant="secondary" size="sm" isDisabled={pending} onPress={() => void setDefault(s)} aria-label={`Set ${s.name} as default`}>Set default</Button>}</div> },
  ];
  return <div className="flex min-w-0 flex-col gap-4">
    <div className="flex items-center justify-between"><h1 className="text-2xl font-semibold text-fg">Shapes</h1><Button onPress={() => setEditing('new')}>Create shape</Button></div>
    <p className="text-sm text-fg-muted">Shapes preset vCPU and memory. Disk size is chosen separately for each Virtual Machine.</p>
    {error && <p role="alert">{error}</p>}
    {loading ? <p>Loading shapes…</p> : <DataTable aria-label="Shapes" columns={columns} rows={series.flatMap((s) => s.shapes)} emptyState={{ title: 'No shapes' }} />}
    {editing && <ShapeDialog shape={editing === 'new' ? null : editing} series={series} onClose={() => setEditing(null)} onSaved={() => { setEditing(null); void load(); }} />}
    {deleting && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setDeleting(null); }} title="Delete shape" description={`Delete ${deleting.name}?`} confirmName={deleting.name} confirmLabel="Delete shape" tone="danger" onConfirm={() => remove(deleting)} />}
  </div>;
}
