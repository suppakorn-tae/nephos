// Volume inventory and operations shared with the Virtual Machine detail page.
'use client';
import { useCallback, useEffect, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { NumberField, TextField } from '@/components/ui/text-field';
import { createVolumeApi, type Volume, type VolumeApi } from './volume-api';

const defaultApi = createVolumeApi();
type Machine = Awaited<ReturnType<VolumeApi['machines']>>[number];
type StorageClass = Awaited<ReturnType<VolumeApi['classes']>>[number];

export function Volumes({ machineId, api = defaultApi }: { machineId?: string; api?: VolumeApi }) {
  const { project } = useProject();
  return <VolumeContent key={`${project?.id ?? ''}:${machineId ?? ''}`} projectId={project?.id ?? ''} machineId={machineId} api={api} />;
}

function VolumeContent({ projectId, machineId, api }: { projectId: string; machineId?: string; api: VolumeApi }) {
  const [volumes, setVolumes] = useState<Volume[]>([]);
  const [machines, setMachines] = useState<Machine[]>([]);
  const [classes, setClasses] = useState<StorageClass[]>([]);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [name, setName] = useState('');
  const [size, setSize] = useState(1);
  const [storageClass, setStorageClass] = useState('');
  const [target, setTarget] = useState('');
  const [grow, setGrow] = useState(1);
  const [deleting, setDeleting] = useState<Volume | null>(null);
  const load = useCallback(async () => {
    if (!projectId) { setVolumes([]); return; }
    setLoading(true);
    try {
      const [next, nextMachines, nextClasses] = await Promise.all([api.list(projectId), api.machines(projectId), api.classes()]);
      setVolumes(next); setMachines(nextMachines); setClasses(nextClasses); setError('');
      setStorageClass((current) => nextClasses.some((item) => item.id === current) ? current : nextClasses.find((item) => item.is_default)?.id ?? '');
    } catch (err) { setVolumes([]); setError(err instanceof Error ? err.message : 'Could not load volumes.'); }
    finally { setLoading(false); }
  }, [api, projectId]);
  useEffect(() => { // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  async function run(action: () => Promise<void>) {
    setBusy(true); setError('');
    try { await action(); await load(); }
    catch (err) { setError(err instanceof Error ? err.message : 'The request failed.'); throw err; }
    finally { setBusy(false); }
  }
  const visible = machineId ? volumes.filter((volume) => volume.machineId === machineId) : volumes;
  return <section className="flex flex-col gap-4" aria-label={machineId ? 'Virtual Machine volumes' : 'Block Volumes'}>
    <h2 className="text-xl font-semibold text-fg">{machineId ? 'Volumes' : 'Block Volumes'}</h2>
    {!projectId ? <p>Select a project to view volumes.</p> : null}
    {error ? <p role="alert" className="text-sm text-(--ui-danger)">{error}</p> : null}
    {loading ? <p>Loading volumes…</p> : null}
    {projectId ? <div><Button variant="secondary" isDisabled={loading || busy} onPress={() => void load()}>Refresh</Button></div> : null}
    {projectId && !machineId ? <div className="flex flex-wrap items-end gap-3">
      <TextField label="Volume name" value={name} onChange={setName} />
      <NumberField label="Size" unit="GiB" minValue={1} maxValue={2147483647} value={size} onChange={setSize} />
      <Select label="Storage class" selectedKey={storageClass || null} onSelectionChange={(key) => setStorageClass(String(key))} items={classes}>
        {(item) => <SelectItem id={item.id}>{item.name}</SelectItem>}
      </Select>
      <Button isDisabled={busy || !name.trim() || !storageClass || !Number.isInteger(size) || size < 1} onPress={() => void run(async () => { await api.create(projectId, name.trim(), size, storageClass); setName(''); }).catch(() => {})}>Create volume</Button>
    </div> : null}
    {projectId && !loading && visible.length === 0 ? <p className="text-sm text-fg-secondary">No volumes found.</p> : null}
    {visible.map((volume) => <div key={volume.id} className="flex flex-col gap-3 rounded-sm border border-border bg-layer p-4">
      <div><strong>{volume.name}</strong> · {volume.size === null ? 'Size unavailable' : `${volume.size} GiB`} · {volume.phase} · {volume.machineId ? `Desired attachment: ${machines.find((m) => m.id === volume.machineId)?.name ?? volume.machineId}` : 'Not attached'}</div>
      {!machineId ? <div className="flex flex-wrap items-end gap-3">
        {!volume.machineId ? <><Select label={`Virtual Machine for ${volume.name}`} selectedKey={target || null} onSelectionChange={(key) => setTarget(String(key))} items={machines}>
          {(item) => <SelectItem id={item.id}>{item.name}</SelectItem>}
        </Select><Button variant="secondary" isDisabled={busy || !target || volume.phase !== 'ready'} onPress={() => void run(() => api.patch(projectId, volume.id, { vm_id: target })).catch(() => {})}>Attach</Button></> : <Button variant="secondary" isDisabled={busy || volume.phase !== 'ready'} onPress={() => void run(() => api.patch(projectId, volume.id, { vm_id: null })).catch(() => {})}>Detach</Button>}
        <NumberField label={`New size for ${volume.name}`} unit="GiB" minValue={1} maxValue={2147483647} value={grow} onChange={setGrow} />
        <Button variant="secondary" isDisabled={busy || volume.phase !== 'ready' || volume.size === null || !Number.isInteger(grow) || grow <= volume.size} onPress={() => void run(() => api.patch(projectId, volume.id, { size_gib: grow })).catch(() => {})}>Grow</Button>
        <Button variant="danger" isDisabled={busy || volume.phase !== 'ready' || !!volume.machineId} onPress={() => setDeleting(volume)}>Delete</Button>
      </div> : null}
    </div>)}
    <ConfirmDialog isOpen={!!deleting} onOpenChange={(open) => { if (!open) setDeleting(null); }} title={`Delete ${deleting?.name ?? 'volume'}?`} description="This permanently deletes the volume and its data." confirmLabel="Delete" tone="danger" confirmName={deleting?.name} onConfirm={async () => { if (deleting) await run(() => api.remove(projectId, deleting.id)); }} />
  </section>;
}
