// Administrator management of pseudo-public IP pools.
'use client';

import { useEffect, useId, useState, type FormEvent } from 'react';
import { Checkbox } from 'react-aria-components';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { ConfirmDialog, Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { DataTable, type DataTableColumn } from '@/components/ui/table';

type Pool = components['schemas']['IpPoolView'];
type Request = components['schemas']['CreateIpPoolRequest'];
type Values = { name: string; subnet: string; range_start: string; range_end: string; gateway: string; vlan: string; exclusions: string };
const blank: Values = { name: '', subnet: '', range_start: '', range_end: '', gateway: '', vlan: '', exclusions: '' };
const fields = [ ['name', 'Name'], ['subnet', 'Subnet (CIDR)'], ['range_start', 'Range start'], ['range_end', 'Range end'], ['gateway', 'Gateway'], ['vlan', 'VLAN ID'], ['exclusions', 'Excluded addresses'] ] as const;
const client = () => createNephosClient({ baseUrl: window.location.origin });

export default function IpPoolsPage() {
  const [pools, setPools] = useState<Pool[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [editing, setEditing] = useState<Pool | 'new' | null>(null);
  const [deleting, setDeleting] = useState<Pool | null>(null);

  useEffect(() => {
    let active = true;
    client().GET('/api/admin/ip-pools').then(({ data, response }) => {
      if (!active) return;
      if (response.ok && data) setPools(data);
      else setLoadError('IP pools could not be loaded.');
    }).catch(() => { if (active) setLoadError('IP pools could not be loaded.'); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  async function remove(pool: Pool) {
    const { response, error } = await client().DELETE('/api/admin/ip-pools/{id}', { params: { path: { id: pool.id } } });
    if (!response.ok) throw new Error(error?.error ?? 'Could not delete IP pool.');
    setPools((previous) => previous.filter((item) => item.id !== pool.id));
  }

  const columns: DataTableColumn<Pool>[] = [
    { id: 'name', header: 'Name', cell: (p) => p.name, isRowHeader: true, sortValue: (p) => p.name },
    { id: 'subnet', header: 'Subnet', cell: (p) => p.subnet },
    { id: 'range', header: 'Range', cell: (p) => `${p.range_start} – ${p.range_end}` },
    { id: 'usage', header: 'Used / capacity', cell: (p) => `${p.used} / ${p.size}` },
    { id: 'enabled', header: 'Status', cell: (p) => p.enabled ? 'Enabled' : 'Disabled' },
    { id: 'actions', header: 'Actions', cell: (p) => <div className="flex gap-2"><Button variant="secondary" size="sm" onPress={() => setEditing(p)} aria-label={`Edit ${p.name}`}>Edit</Button><Button variant="secondary" size="sm" onPress={() => setDeleting(p)} aria-label={`Delete ${p.name}`}>Delete</Button></div> },
  ];
  return <div className="flex min-w-0 flex-col gap-4">
    <div className="flex items-center justify-between"><h1 className="text-2xl font-semibold text-fg">IP pools</h1><Button onPress={() => setEditing('new')}>Create pool</Button></div>
    {loading ? <p>Loading IP pools…</p> : loadError ? <p role="alert">{loadError}</p> : <DataTable aria-label="IP pools" columns={columns} rows={pools} emptyState={{ title: 'No IP pools', description: 'Create a pool to make addresses available.' }} />}
    {editing && <PoolDialog key={editing === 'new' ? 'new' : editing.id} pool={editing === 'new' ? null : editing} onClose={() => setEditing(null)} onSaved={(pool) => { setPools((previous) => editing === 'new' ? [...previous, pool] : previous.map((item) => item.id === pool.id ? pool : item)); setEditing(null); }} />}
    {deleting && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setDeleting(null); }} title="Delete IP pool" description={`Delete ${deleting.name}? Pools with allocated addresses cannot be deleted.`} confirmName={deleting.name} confirmLabel="Delete pool" tone="danger" onConfirm={() => remove(deleting)} />}
  </div>;
}

function PoolDialog({ pool, onClose, onSaved }: { pool: Pool | null; onClose: () => void; onSaved: (pool: Pool) => void }) {
  const formId = useId();
  const [values, setValues] = useState<Values>(pool ? { name: pool.name, subnet: pool.subnet, range_start: pool.range_start, range_end: pool.range_end, gateway: pool.gateway, vlan: pool.vlan_id == null ? '' : String(pool.vlan_id), exclusions: pool.exclusions.join(', ') } : blank);
  const [enabled, setEnabled] = useState(pool?.enabled ?? true);
  const [errors, setErrors] = useState<Partial<Record<keyof Values, string>>>({});
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);

  async function save(event: FormEvent) {
    event.preventDefault();
    if (pending) return;
    const next: typeof errors = {};
    for (const key of ['name', 'subnet', 'range_start', 'range_end', 'gateway'] as const) if (!values[key].trim()) next[key] = 'This field is required.';
    if (values.vlan.trim() && (!/^\d+$/.test(values.vlan) || Number(values.vlan) < 1 || Number(values.vlan) > 4094)) next.vlan = 'Enter a VLAN ID from 1 to 4094.';
    setErrors(next);
    if (Object.keys(next).length) return;
    const body: Request = { name: values.name.trim(), subnet: values.subnet.trim(), range_start: values.range_start.trim(), range_end: values.range_end.trim(), gateway: values.gateway.trim(), vlan_id: values.vlan.trim() ? Number(values.vlan) : null, exclusions: values.exclusions.split(',').map((v) => v.trim()).filter(Boolean) };
    setPending(true); setError('');
    try {
      const result = pool ? await client().PUT('/api/admin/ip-pools/{id}', { params: { path: { id: pool.id } }, body: { ...body, enabled } }) : await client().POST('/api/admin/ip-pools', { body });
      if (!result.response.ok || !result.data) { setError(result.error?.error ?? 'Could not save IP pool.'); return; }
      onSaved(result.data);
    } catch { setError('Could not save IP pool. Try again.'); }
    finally { setPending(false); }
  }
  return <Modal isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}>
    <Dialog title={pool ? 'Edit IP pool' : 'Create IP pool'} hideCloseButton footer={<><Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button><Button type="submit" form={formId} isPending={pending}>Save</Button></>}>
      <form id={formId} onSubmit={save} noValidate className="flex flex-col gap-4">
        {fields.map(([key, label]) => <TextField key={key} label={label} value={values[key]} onChange={(value) => { setValues((previous) => ({ ...previous, [key]: value })); setErrors((previous) => ({ ...previous, [key]: undefined })); }} isDisabled={pending || (key === 'subnet' && !!pool)} isInvalid={!!errors[key]} errorMessage={errors[key]} description={key === 'exclusions' ? 'Separate IPv4 addresses with commas.' : undefined} />)}
        {pool && <Checkbox isSelected={enabled} onChange={setEnabled} isDisabled={pending} className="flex items-center gap-2"><span aria-hidden="true" className="size-4 border border-border-strong">{enabled ? '✓' : ''}</span>Enabled</Checkbox>}
        {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
      </form>
    </Dialog>
  </Modal>;
}
