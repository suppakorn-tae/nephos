// The sticky summary rail of the Create Virtual Machine page: what the machine
// will be so far; the image and subnet lines arrive with #210.

'use client';

import { Button } from '@/components/ui/button';
import type { ShapeView } from './create-vm-api';
import {
  formatMib,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';

function findShape(data: CreateVmData, shapeId: string): ShapeView | null {
  for (const series of data.series) {
    const shape = series.shapes.find((v) => v.id === shapeId);
    if (shape) return shape;
  }
  return null;
}

/** The shape line: the preset's name, or Custom once the sizes are not a preset's (VM-02). */
function shapeLabel(data: CreateVmData, form: CreateVmFormState): string {
  const shape = findShape(data, form.shapeId);
  if (!shape) return '—';
  const isPreset =
    shape.size !== 'flex' &&
    (shape.vcpu ?? null) === form.vcpu &&
    (shape.memory_mib ?? null) === form.memoryMib;
  return isPreset ? shape.name : 'Custom';
}

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="text-fg-secondary">{label}</dt>
      <dd className="text-right font-medium text-fg">{value}</dd>
    </div>
  );
}

export function SummaryPanel({
  data,
  form,
}: {
  data: CreateVmData;
  form: CreateVmFormState;
}) {
  return (
    <aside
      aria-label="Summary"
      className="flex flex-col gap-4 rounded-sm border border-border bg-layer p-4"
    >
      <h2 className="text-base font-semibold text-fg">Summary</h2>
      <dl className="flex flex-col gap-2 text-sm">
        <Row label="Shape" value={shapeLabel(data, form)} />
        <Row label="vCPU" value={String(form.vcpu)} />
        <Row label="Memory" value={formatMib(form.memoryMib)} />
        <Row label="Boot disk" value={`${form.bootDiskGib} GiB`} />
        {/* Image and subnet lines are filled by ImageSection and NetworkSection (#210). */}
        <Row label="Image" value="—" />
        <Row label="Subnet" value="—" />
      </dl>
      {/* The submit wiring, validation and navigation land with #211. */}
      <Button variant="primary" isDisabled className="w-full">
        Create Virtual Machine
      </Button>
    </aside>
  );
}