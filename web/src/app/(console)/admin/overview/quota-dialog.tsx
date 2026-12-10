// Edit a project's resource quota from the administration overview.
'use client';

import { useId, useState, type FormEvent } from 'react';
import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { NumberField } from '@/components/ui/text-field';

type Project = components['schemas']['ProjectUsageView'];
type Quota = components['schemas']['SetProjectQuotaRequest'];
type Field = 'max_vcpu' | 'max_memory_mib' | 'max_disk_gib' | 'max_vpcs' | 'max_subnets_per_vpc';

export function QuotaDialog({ project, onClose, onSaved }: {
  project: Project; onClose: () => void; onSaved: (project: Project) => void;
}) {
  const formId = useId();
  const [values, setValues] = useState<Record<Field, number>>({
    max_vcpu: project.quota?.max_vcpu ?? NaN,
    max_memory_mib: project.quota?.max_memory_mib == null ? NaN : project.quota.max_memory_mib / 1024,
    max_disk_gib: project.quota?.max_disk_gib ?? NaN,
    max_vpcs: project.quota?.max_vpcs ?? NaN,
    max_subnets_per_vpc: project.quota?.max_subnets_per_vpc ?? NaN,
  });
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const fields: { key: Field; label: string; usage: string; used?: number }[] = [
    { key: 'max_vcpu', label: 'vCPU', usage: `${project.vcpu} in use`, used: project.vcpu },
    { key: 'max_memory_mib', label: 'Memory (GiB)', usage: `${project.memory_mib / 1024} GiB in use`, used: project.memory_mib / 1024 },
    { key: 'max_disk_gib', label: 'Disk (GiB)', usage: `${project.disk_gib} GiB in use`, used: project.disk_gib },
    { key: 'max_vpcs', label: 'VPCs', usage: `${project.vpcs} in use`, used: project.vpcs },
    { key: 'max_subnets_per_vpc', label: 'Subnets per VPC', usage: `${project.subnets} subnets in total; per-VPC use unavailable` },
  ];

  async function save(remove: boolean) {
    if (pending) return;
    const value = (key: Field) => Number.isNaN(values[key]) ? null : values[key];
    const memory = value('max_memory_mib');
    const body: Quota = remove ? {
      max_vcpu: null, max_memory_mib: null, max_disk_gib: null, max_vpcs: null,
      max_subnets_per_vpc: null, max_pseudo_public_ips: null,
    } : {
      max_vcpu: value('max_vcpu'), max_memory_mib: memory === null ? null : Math.round(memory * 1024),
      max_disk_gib: value('max_disk_gib'), max_vpcs: value('max_vpcs'),
      max_subnets_per_vpc: value('max_subnets_per_vpc'),
      max_pseudo_public_ips: project.quota?.max_pseudo_public_ips ?? null,
    };
    setPending(true);
    setError('');
    try {
      const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
      const response = await client.PUT('/api/admin/projects/{id}/quota', {
        params: { path: { id: project.id } }, body,
      });
      if (!response.data) throw new Error('Quota update failed');
      onSaved(response.data);
      onClose();
    } catch {
      setError('Could not update quota. Please try again.');
    } finally {
      setPending(false);
    }
  }

  return (
    <Modal isOpen onOpenChange={(open) => { if (!open && !pending) onClose(); }} isDismissable={!pending} isKeyboardDismissDisabled={pending}>
      <Dialog title={`Edit quota: ${project.name}`} hideCloseButton footer={
        <>
          <Button variant="secondary" onPress={() => save(true)} isDisabled={pending}>Remove quota</Button>
          <Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button>
          <Button type="submit" form={formId} isPending={pending}>Save</Button>
        </>
      }>
        <form id={formId} onSubmit={(event: FormEvent) => { event.preventDefault(); void save(false); }} className="flex flex-col gap-4">
          <p>Leave a field empty for Unlimited.</p>
          {fields.map(({ key, label, usage, used }) => (
            <NumberField key={key} label={label} value={values[key]} minValue={0}
              maxValue={key === 'max_memory_mib' ? Number.MAX_SAFE_INTEGER / 1024 : 2147483647}
              step={key === 'max_memory_mib' ? 1 / 1024 : 1}
              formatOptions={key === 'max_memory_mib' ? { maximumFractionDigits: 10 } : undefined}
              onChange={(value) => setValues((previous) => ({ ...previous, [key]: value }))}
              description={`${usage}${used !== undefined && !Number.isNaN(values[key]) && values[key] < used ? ' — blocks new resources; nothing running stops' : ''}`}
            />
          ))}
          {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
        </form>
      </Dialog>
    </Modal>
  );
}
