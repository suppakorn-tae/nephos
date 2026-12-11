// Create and edit a Virtual Machine shape preset.
'use client';

import { useId, useState, type FormEvent } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';

type Shape = components['schemas']['ShapeView'];
type Series = components['schemas']['ShapeSeriesView'];
type Values = { series: string; size: string; vcpu: string; memory: string };

export function ShapeDialog({ shape, series, onClose, onSaved }: { shape: Shape | null; series: Series[]; onClose: () => void; onSaved: () => void }) {
  const formId = useId();
  const [values, setValues] = useState<Values>({ series: shape?.series_code ?? series[0]?.code ?? '', size: shape?.size ?? '', vcpu: shape?.vcpu?.toString() ?? '', memory: shape?.memory_mib?.toString() ?? '' });
  const [errors, setErrors] = useState<Partial<Record<keyof Values, string>>>({});
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);
  async function save(event: FormEvent) {
    event.preventDefault();
    if (pending) return;
    const next: typeof errors = {};
    if (!series.some((s) => s.code === values.series.trim())) next.series = 'Enter an existing series code.';
    if (!/^[a-z0-9]+$/.test(values.size)) next.size = 'Use lowercase letters and numbers.';
    for (const key of ['vcpu', 'memory'] as const) {
      if (values.size === 'flex') { if (values[key]) next[key] = 'Leave this empty for a flex shape.'; continue; }
      if (!/^[1-9]\d*$/.test(values[key]) || Number(values[key]) > (key === 'vcpu' ? 32767 : 2147483647)) next[key] = 'Enter a positive whole number.';
    }
    setErrors(next);
    if (Object.keys(next).length) return;
    const body = { size: values.size, vcpu: values.vcpu ? Number(values.vcpu) : null, memory_mib: values.memory ? Number(values.memory) : null };
    setPending(true); setError('');
    try {
      const api = createNephosClient({ baseUrl: window.location.origin });
      const result = shape ? await api.PATCH('/api/admin/shapes/{id}', { params: { path: { id: shape.id } }, body }) : await api.POST('/api/admin/shapes', { body: { ...body, series_code: values.series.trim() } });
      if (!result.response.ok) { setError(result.error?.error ?? 'Could not save shape.'); return; }
      onSaved();
    } catch { setError('Could not save shape. Try again.'); }
    finally { setPending(false); }
  }
  const fields = [['series', 'Series code'], ['size', 'Size'], ['vcpu', 'vCPU'], ['memory', 'Memory (MiB)']] as const;
  return <Modal isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}>
    <Dialog title={shape ? 'Edit shape' : 'Create shape'} hideCloseButton footer={<><Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button><Button type="submit" form={formId} isPending={pending}>Save</Button></>}>
      <form id={formId} onSubmit={save} noValidate className="flex flex-col gap-4">
        {fields.map(([key, label]) => <TextField key={key} label={label} value={values[key]} onChange={(value) => { setValues((old) => ({ ...old, [key]: value })); setErrors((old) => ({ ...old, [key]: undefined })); }} isDisabled={pending || (key === 'series' && !!shape)} isInvalid={!!errors[key]} errorMessage={errors[key]} description={key === 'series' ? `Available: ${series.map((s) => s.code).join(', ') || 'none'}` : key === 'vcpu' ? 'Leave vCPU and memory empty for a flex shape.' : undefined} />)}
        {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
      </form>
    </Dialog>
  </Modal>;
}
