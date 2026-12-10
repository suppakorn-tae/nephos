// Dialog for changing or resetting a single platform setting.
'use client';

import { useId, useState, type FormEvent } from 'react';
import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { NumberField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import type { Setting } from './settings';

const quotaFields = [
  ['max_vcpu', 'vCPU'], ['max_memory_mib', 'Memory (MiB)'], ['max_disk_gib', 'Disk (GiB)'],
  ['max_pseudo_public_ips', 'Pseudo-public IPs'], ['max_vpcs', 'VPCs'], ['max_subnets_per_vpc', 'Subnets per VPC'],
] as const;
const modes = [{ id: 'open', label: 'All signed-in users' }, { id: 'admins_only', label: 'Administrators only' }];
const cpus = [{ id: 'x86-64-v3', label: 'x86-64-v3' }, { id: 'host', label: 'host' }];

export function SettingsDialog({ setting, onClose, onSaved }: {
  setting: Setting; onClose: () => void; onSaved: (value: unknown) => void;
}) {
  const formId = useId();
  const initial = setting.value ?? setting.default;
  const object = initial && typeof initial === 'object' ? initial as Record<string, unknown> : {};
  const [number, setNumber] = useState(typeof initial === 'number' ? initial : NaN);
  const [choice, setChoice] = useState(setting.key === 'projects.creation' ? String(object.mode ?? 'open') : String(initial ?? ''));
  const [quota, setQuota] = useState<Record<string, number>>(() => Object.fromEntries(quotaFields.map(([key]) => [key, typeof object[key] === 'number' ? object[key] : NaN])));
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const isQuota = setting.key === 'quota.default';
  const isChoice = setting.key === 'projects.creation' || setting.key === 'compute.default_cpu_type';
  const choices = setting.key === 'projects.creation' ? modes : cpus;

  async function save(reset: boolean) {
    if (pending) return;
    if (!reset && !isChoice && !isQuota && !Number.isFinite(number)) {
      setError('Enter a number or reset to default.');
      return;
    }
    const value = reset ? null : isQuota ? Object.fromEntries(Object.entries(quota).filter(([, v]) => Number.isFinite(v))) :
      setting.key === 'projects.creation' ? { mode: choice } : isChoice ? choice : number;
    setPending(true);
    setError('');
    try {
      const result = await createNephosClient({ baseUrl: DEFAULT_API_URL }).PUT('/api/admin/settings/{key}', {
        params: { path: { key: setting.key } }, body: { value },
      });
      if (!result.response.ok) {
        setError(result.error?.error ?? 'Could not update setting. Please try again.');
        return;
      }
      onSaved(value);
    } catch {
      setError('Could not update setting. Please try again.');
    } finally {
      setPending(false);
    }
  }

  return <Modal isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}>
    <Dialog title={`Edit ${setting.key}`} hideCloseButton footer={<>
      <Button variant="secondary" onPress={() => void save(true)} isDisabled={pending}>Reset to default</Button>
      <Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button>
      <Button type="submit" form={formId} isPending={pending}>Save</Button>
    </>}>
      <form id={formId} onSubmit={(event: FormEvent) => { event.preventDefault(); void save(false); }} className="flex flex-col gap-4">
        <p>{setting.description}</p>
        {isQuota ? <>
          <p>Leave a field empty for Unlimited.</p>
          {quotaFields.map(([key, label]) => <NumberField key={key} label={label} value={quota[key]} minValue={0} step={1}
            onChange={(value) => setQuota((previous) => ({ ...previous, [key]: value }))} />)}
        </> : isChoice ? <Select label="Value" value={choice} onChange={(key) => { if (key != null) setChoice(String(key)); }} items={choices}>
          {(item) => <SelectItem id={item.id} textValue={item.label}>{item.label}</SelectItem>}
        </Select> : <NumberField label="Value" value={number} onChange={setNumber} minValue={0} step={1} />}
        {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
      </form>
    </Dialog>
  </Modal>;
}
