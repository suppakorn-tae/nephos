// Administrator controls for Cloudflare and Tailscale connections.
'use client';

import { useEffect, useId, useState, type FormEvent } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { ConfirmDialog, Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';

type Cloudflare = components['schemas']['ConnectionView'];
type Tailscale = components['schemas']['TailscaleConnectionView'];
type Kind = 'Cloudflare' | 'Tailscale';
const client = () => createNephosClient({ baseUrl: window.location.origin });

export function Connections() {
  const [cloudflare, setCloudflare] = useState<Cloudflare[]>([]);
  const [tailscale, setTailscale] = useState<Tailscale[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [creating, setCreating] = useState<Kind | null>(null);
  const [deleting, setDeleting] = useState<{ kind: Kind; id: string; name: string } | null>(null);
  const [busy, setBusy] = useState(false);

  async function load() {
    const [cf, ts] = await Promise.all([client().GET('/api/admin/connections/cloudflare'), client().GET('/api/admin/connections/tailscale')]);
    if (!cf.response.ok || !ts.response.ok || !cf.data || !ts.data) throw new Error('Connections could not be loaded.');
    setCloudflare(cf.data); setTailscale(ts.data);
  }
  useEffect(() => {
    let active = true;
    Promise.all([client().GET('/api/admin/connections/cloudflare'), client().GET('/api/admin/connections/tailscale')]).then(([cf, ts]) => {
      if (!active) return;
      if (!cf.response.ok || !ts.response.ok || !cf.data || !ts.data) throw new Error();
      setCloudflare(cf.data); setTailscale(ts.data);
    }).catch(() => { if (active) setError('Connections could not be loaded.'); }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, []);

  async function action(run: () => Promise<void>) {
    setBusy(true); setError('');
    try { await run(); await load(); }
    catch (e) { setError(e instanceof Error ? e.message : 'The action failed.'); }
    finally { setBusy(false); }
  }
  async function remove(item: NonNullable<typeof deleting>) {
    const params = { path: { id: item.id } };
    const result = item.kind === 'Cloudflare' ? await client().DELETE('/api/admin/connections/cloudflare/{id}', { params }) : await client().DELETE('/api/admin/connections/tailscale/{id}', { params });
    if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not delete connection.');
    await load();
  }
  return <div className="flex min-w-0 flex-col gap-6">
    <div><h1 className="text-2xl font-semibold text-fg">Connections</h1><p className="text-sm text-fg-muted">Manage Cloudflare and Tailscale access. To change a connection, delete it and create a new one. Secrets are never shown after creation.</p></div>
    {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
    {loading ? <p>Loading connections…</p> : <>
      <section className="flex flex-col gap-3" aria-labelledby="cloudflare-heading"><div className="flex items-center justify-between"><h2 id="cloudflare-heading" className="text-lg font-semibold">Cloudflare</h2><Button onPress={() => setCreating('Cloudflare')}>Add Cloudflare connection</Button></div>
        {cloudflare.length === 0 && <p className="text-fg-muted">No Cloudflare connections.</p>}
        {cloudflare.map((item) => <div key={item.id} className="rounded-sm border border-border bg-layer p-4"><div className="flex flex-wrap items-center justify-between gap-3"><div><h3 className="font-semibold">{item.name}</h3><p className="text-sm text-fg-muted">Account ID: {item.account_id}</p></div><div className="flex gap-2"><Button variant="secondary" isDisabled={busy} onPress={() => action(async () => { const result = await client().POST('/api/admin/connections/cloudflare/{id}/sync', { params: { path: { id: item.id } } }); if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not sync zones.'); })}>Sync zones</Button><Button variant="secondary" onPress={() => setDeleting({ kind: 'Cloudflare', id: item.id, name: item.name })}>Delete</Button></div></div>
          <h4 className="mt-4 text-sm font-semibold">Zones</h4>{item.zones.length === 0 ? <p className="text-sm text-fg-muted">No zones.</p> : <ul>{item.zones.map((zone) => <li key={zone.id} className="flex items-center justify-between gap-2 border-t border-border py-2 text-sm"><span>{zone.name}{zone.is_default ? ' (Default)' : ''}</span>{!zone.is_default && <Button size="sm" variant="secondary" isDisabled={busy} onPress={() => action(async () => { const result = await client().PUT('/api/admin/cloudflare-zones/{id}/default', { params: { path: { id: zone.id } } }); if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not set default zone.'); })}>Set default</Button>}</li>)}</ul>}
        </div>)}
      </section>
      <section className="flex flex-col gap-3" aria-labelledby="tailscale-heading"><div className="flex items-center justify-between"><h2 id="tailscale-heading" className="text-lg font-semibold">Tailscale</h2><Button onPress={() => setCreating('Tailscale')}>Add Tailscale connection</Button></div>
        {tailscale.length === 0 && <p className="text-fg-muted">No Tailscale connections.</p>}
        {tailscale.map((item) => <div key={item.id} className="flex flex-wrap items-center justify-between gap-3 rounded-sm border border-border bg-layer p-4"><div><h3 className="font-semibold">{item.name}</h3><p className="text-sm text-fg-muted">{item.tailnet} · {item.device_tag} · {item.project_id ? `Project: ${item.project_id}` : 'Global'}</p></div><Button variant="secondary" onPress={() => setDeleting({ kind: 'Tailscale', id: item.id, name: item.name })}>Delete</Button></div>)}
      </section>
    </>}
    {creating && <CreateDialog kind={creating} onClose={() => setCreating(null)} onCreated={() => { setCreating(null); action(async () => {}); }} />}
    {deleting && <ConfirmDialog isOpen onOpenChange={(open) => { if (!open) setDeleting(null); }} title={`Delete ${deleting.kind} connection`} description={`Delete ${deleting.name}? Connections in use cannot be deleted.`} confirmName={deleting.name} confirmLabel="Delete connection" tone="danger" onConfirm={() => remove(deleting)} />}
  </div>;
}

type Values = { name: string; account_id: string; api_token: string; tailnet: string; oauth_client_id: string; oauth_client_secret: string; device_tag: string; project_id: string };
const initial: Values = { name: '', account_id: '', api_token: '', tailnet: '', oauth_client_id: '', oauth_client_secret: '', device_tag: '', project_id: '' };
function CreateDialog({ kind, onClose, onCreated }: { kind: Kind; onClose: () => void; onCreated: () => void }) {
  const id = useId();
  const [values, setValues] = useState<Values>(initial);
  const [errors, setErrors] = useState<Partial<Record<keyof Values, string>>>({});
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);
  const fields: { key: keyof Values; label: string; required?: boolean; secret?: boolean; placeholder?: string }[] = kind === 'Cloudflare' ? [
    { key: 'name', label: 'Name', required: true }, { key: 'account_id', label: 'Account ID', required: true }, { key: 'api_token', label: 'API token', required: true, secret: true },
  ] : [
    { key: 'name', label: 'Name', required: true }, { key: 'tailnet', label: 'Tailnet', required: true, placeholder: 'example.com' }, { key: 'oauth_client_id', label: 'OAuth client ID', required: true }, { key: 'oauth_client_secret', label: 'OAuth client secret', required: true, secret: true }, { key: 'device_tag', label: 'Device tag', placeholder: 'tag:nephos' }, { key: 'project_id', label: 'Project ID (optional)' },
  ];
  async function submit(event: FormEvent) {
    event.preventDefault();
    const next: typeof errors = {};
    for (const field of fields) if (field.required && !values[field.key].trim()) next[field.key] = 'This field is required.';
    if (values.project_id && !/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(values.project_id.trim())) next.project_id = 'Enter a valid project ID.';
    setErrors(next); if (Object.keys(next).length || pending) return;
    setPending(true); setError('');
    try {
      const result = kind === 'Cloudflare' ? await client().POST('/api/admin/connections/cloudflare', { body: { name: values.name.trim(), account_id: values.account_id.trim(), api_token: values.api_token } }) : await client().POST('/api/admin/connections/tailscale', { body: { name: values.name.trim(), tailnet: values.tailnet.trim(), oauth_client_id: values.oauth_client_id.trim(), oauth_client_secret: values.oauth_client_secret, device_tag: values.device_tag.trim() || null, project_id: values.project_id.trim() || null } });
      if (!result.response.ok) { setError(result.error?.error ?? 'Could not create connection.'); return; }
      onCreated();
    } catch { setError('Could not create connection. Try again.'); } finally { setPending(false); }
  }
  return <Modal isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}><Dialog title={`Add ${kind} connection`} hideCloseButton footer={<><Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button><Button type="submit" form={id} isPending={pending}>Create connection</Button></>}><form id={id} onSubmit={submit} noValidate className="flex flex-col gap-4">{fields.map((field) => <TextField key={field.key} label={field.label} type={field.secret ? 'password' : 'text'} placeholder={field.placeholder} value={values[field.key]} onChange={(value) => { setValues((v) => ({ ...v, [field.key]: value })); setErrors((e) => ({ ...e, [field.key]: undefined })); }} isRequired={field.required} isInvalid={!!errors[field.key]} errorMessage={errors[field.key]} isDisabled={pending} />)}{error && <p role="alert" className="text-(--ui-danger)">{error}</p>}</form></Dialog></Modal>;
}
