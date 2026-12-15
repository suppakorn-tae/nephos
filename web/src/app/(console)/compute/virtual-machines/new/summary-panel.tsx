// The sticky summary rail of the Create Virtual Machine page: what the machine
// will be so far.

'use client';

import { Button } from '@/components/ui/button';
import { resolvedVersion } from './addon-model';
import type { ShapeView } from './create-vm-api';
import {
  deviceFor,
  eolDateLabel,
  formatMib,
  isPastEol,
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

/** The image line: the picked release's display name (IMG-17). */
function imageLabel(data: CreateVmData, form: CreateVmFormState): string {
  const family = data.families.find((f) => f.id === form.releaseId);
  return family ? family.display_name : '—';
}

/** The subnet line: the picked subnet's name (VM-01). */
function subnetLabel(data: CreateVmData, form: CreateVmFormState): string {
  const subnet = data.subnets.find((s) => s.id === form.subnetId);
  return subnet ? subnet.name : '—';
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
  submitting,
  onSubmit,
}: {
  data: CreateVmData;
  form: CreateVmFormState;
  /** True while the create request runs: the button shows a spinner and is disabled. */
  submitting: boolean;
  onSubmit: () => void;
}) {
  const eol = data.families.find((family) => family.id === form.releaseId)?.eol_standard ?? null;
  const eolDate = eol && isPastEol(eol) ? eolDateLabel(eol) : null;
  const device = deviceFor(data, form);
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
        <Row label="Image" value={imageLabel(data, form)} />
        <Row label="Subnet" value={subnetLabel(data, form)} />
        {/* The device row appears only when a device is picked (DEV-03). */}
        {device ? <Row label="Device" value={device.name} /> : null}
        {/* Add-ons in the order picked, with the version that will be installed (ADD-02). */}
        {form.addons.map((pick) => {
          const addon = data.addons.find((a) => a.id === pick.id);
          if (!addon) return null;
          const version = resolvedVersion(addon, pick);
          return (
            <Row
              key={pick.id}
              label="Add-on"
              value={version ? `${addon.title} ${version}` : addon.title}
            />
          );
        })}
      </dl>
      {eolDate ? (
        <p className="text-sm text-fg-secondary">
          This release is past its end of life ({eolDate}). It still works but gets no security updates.
        </p>
      ) : null}
      {/* The submit, validation and navigation live in use-create-vm (#211). */}
      <Button
        variant="primary"
        className="w-full"
        isDisabled={submitting}
        isPending={submitting}
        onPress={onSubmit}
      >
        Create Virtual Machine
      </Button>
    </aside>
  );
}