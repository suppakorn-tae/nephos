// Create and edit dialog for a catalog add-on; a replaced manifest is reported as untested.
'use client';

import { useId, useState, type FormEvent } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { Area, ManifestFields } from './manifest-fields';
import { emptyManifestValues, manifestFromValues, validateManifestValues, valuesFromManifest, type ManifestErrors, type ManifestValues } from './manifest-form';

type Addon = components['schemas']['AddonView'];

export function AddonDialog({ addon, onClose, onSaved }: { addon: Addon | null; onClose: () => void; onSaved: (saved: Addon, manifestChanged: boolean) => void }) {
  const formId = useId();
  const hasManifest = !addon || !!addon.manifest;
  const [title, setTitle] = useState(addon?.title ?? '');
  const [description, setDescription] = useState(addon?.description ?? '');
  const [values, setValues] = useState<ManifestValues>(addon?.manifest ? valuesFromManifest(addon.manifest) : emptyManifestValues());
  const [errors, setErrors] = useState<ManifestErrors>({});
  const [titleError, setTitleError] = useState('');
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);

  async function save(event: FormEvent) {
    event.preventDefault();
    if (pending) return;
    const next = hasManifest ? validateManifestValues(values, !addon) : {};
    const missingTitle = title.trim() ? '' : 'Enter a title.';
    setErrors(next); setTitleError(missingTitle);
    if (missingTitle || Object.keys(next).length) return;
    const manifest = hasManifest ? manifestFromValues(values, addon?.manifest) : null;
    // Only a changed manifest is sent: replacing it clears the add-on's tested state.
    const manifestChanged = !!manifest && JSON.stringify(manifest) !== JSON.stringify(addon?.manifest ? manifestFromValues(valuesFromManifest(addon.manifest), addon.manifest) : null);
    setPending(true); setError('');
    try {
      const api = createNephosClient({ baseUrl: window.location.origin });
      const result = addon
        ? await api.PATCH('/api/admin/addons/{id}', { params: { path: { id: addon.id } }, body: { title: title.trim(), description, ...(manifestChanged && manifest ? { manifest } : {}) } })
        : await api.POST('/api/admin/addons', { body: { title: title.trim(), description, manifest: manifest! } });
      if (!result.response.ok || !result.data) { setError(result.error?.error ?? 'Could not save the add-on.'); return; }
      onSaved(result.data, manifestChanged);
    } catch { setError('Could not save the add-on. Try again.'); }
    finally { setPending(false); }
  }

  return <Modal size="lg" isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}>
    <Dialog title={addon ? `Edit ${addon.title}` : 'Create add-on'} hideCloseButton footer={<><Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button><Button type="submit" form={formId} isPending={pending}>Save</Button></>}>
      <form id={formId} onSubmit={save} noValidate className="flex flex-col gap-4">
        {!addon && <p>A new add-on starts disabled. It can be enabled after a scratch test of its manifest passes.</p>}
        {addon && hasManifest && <p>Changing the manifest marks the add-on untested and it cannot be enabled until a scratch test passes.</p>}
        {addon && !hasManifest && <p>This add-on has no editable manifest. Only the title and description can change.</p>}
        <TextField label="Title" value={title} onChange={(v) => { setTitle(v); setTitleError(''); }} isDisabled={pending} isInvalid={!!titleError} errorMessage={titleError} />
        <Area label="Description" rows={2} value={description} onChange={setDescription} isDisabled={pending} />
        {hasManifest && <ManifestFields values={values} errors={errors} isNew={!addon} disabled={pending} onChange={(next) => { setValues(next); setErrors({}); }} />}
        {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
      </form>
    </Dialog>
  </Modal>;
}
