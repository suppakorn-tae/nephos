// Shape picker for the Create Virtual Machine page: one card per shape grouped
// by series, with the vCPU, memory and boot disk sliders under the cards.

'use client';

import { Radio, RadioGroup } from 'react-aria-components';
import { Badge } from '@/components/ui/badge';
import { cn, focusRing } from '@/components/ui/cn';
import { Slider } from '@/components/ui/slider';
import type { ShapeView } from './create-vm-api';
import {
  applyShape,
  formatMib,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';

const GIB = 1024;
/** Memory runs from 256 MiB to 1 TiB in 256 MiB steps (VM-02). */
const MEMORY_MIN_MIB = 256;
const MEMORY_MAX_MIB = 1024 * GIB;
const MEMORY_STEP_MIB = 256;
const VCPU_MIN = 1;
const VCPU_MAX = 32;
/** The boot disk runs from 1 to 64 TiB, counted in GiB. */
const DISK_MIN_GIB = 1;
const DISK_MAX_GIB = 64 * GIB;

function findShape(data: CreateVmData, shapeId: string): ShapeView | null {
  for (const series of data.series) {
    const shape = series.shapes.find((v) => v.id === shapeId);
    if (shape) return shape;
  }
  return null;
}

/** The card title: a `flex` shape is the Custom one, the rest keep their name. */
function cardLabel(shape: ShapeView): string {
  return shape.size === 'flex' ? 'Custom' : shape.name;
}

function cardDetail(shape: ShapeView): string {
  if (shape.size === 'flex') return 'Any vCPU, memory and disk size';
  return `${shape.vcpu ?? 0} vCPU · ${formatMib(shape.memory_mib ?? 0)}`;
}

function ShapeCard({ shape }: { shape: ShapeView }) {
  return (
    <Radio
      value={shape.id}
      className={cn(
        'group flex cursor-pointer flex-col gap-1.5 rounded-sm border border-border bg-layer p-3',
        'data-[hovered]:bg-hover data-[selected]:border-accent-text data-[selected]:bg-accent-soft',
        'data-[disabled]:cursor-not-allowed data-[disabled]:opacity-50',
        focusRing,
      )}
    >
      <span className="flex items-center gap-2">
        <span
          aria-hidden="true"
          className={cn(
            'flex size-4 shrink-0 items-center justify-center rounded-full border-2 border-border-strong',
            'group-data-[selected]:border-accent-text',
          )}
        >
          <span
            className={cn(
              'size-2 rounded-full bg-accent-text opacity-0',
              'group-data-[selected]:opacity-100',
            )}
          />
        </span>
        <span className="text-sm font-medium text-fg">{cardLabel(shape)}</span>
        {shape.is_default ? <Badge tone="info">Default</Badge> : null}
      </span>
      <span className="pl-6 text-sm text-fg-secondary">{cardDetail(shape)}</span>
    </Radio>
  );
}

export interface ShapeSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
}

/**
 * Cards are radios in a React Aria RadioGroup, so arrow keys move the selection.
 * A slider moved away from the selected shape's preset switches to the series'
 * `flex` shape when it has one, which keeps the sizes the user chose (VM-02).
 */
export function ShapeSection({ data, form, onChange }: ShapeSectionProps) {
  const pick = (shapeId: string) => {
    const shape = findShape(data, shapeId);
    if (shape) onChange(applyShape(form, shape));
  };

  const changeSizes = (patch: Partial<Pick<CreateVmFormState, 'vcpu' | 'memoryMib'>>) => {
    const next = { ...form, ...patch };
    const shape = findShape(data, form.shapeId);
    const presetMatches =
      shape !== null &&
      (shape.vcpu ?? null) === next.vcpu &&
      (shape.memory_mib ?? null) === next.memoryMib;
    if (!presetMatches) {
      const series = data.series.find((s) => s.code === (shape?.series_code ?? ''));
      const flex = series?.shapes.find((v) => v.size === 'flex');
      if (flex) next.shapeId = flex.id;
    }
    onChange(next);
  };

  return (
    <section aria-labelledby="create-vm-shape" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-shape" className="text-base font-semibold text-fg">
          Shape
        </h2>
        <p className="text-sm text-fg-secondary">
          Named sizes, or move a slider for any size.
        </p>
      </div>

      {data.series.length === 0 ? (
        <p className="text-sm text-fg-secondary">
          No shapes are configured for this installation yet.
        </p>
      ) : null}

      {data.series.map((series) => (
        <div key={series.code} className="flex flex-col gap-2">
          <h3 className="text-sm font-medium text-fg-secondary">
            {series.code} · {series.description}
          </h3>
          <RadioGroup
            aria-label={`${series.code} shapes`}
            value={form.shapeId}
            onChange={pick}
            className="grid grid-cols-1 gap-2 sm:grid-cols-2"
          >
            {series.shapes.map((shape) => (
              <ShapeCard key={shape.id} shape={shape} />
            ))}
          </RadioGroup>
        </div>
      ))}

      <div className="flex flex-col gap-4 rounded-sm border border-border bg-layer p-4">
        <Slider
          label="vCPU"
          minValue={VCPU_MIN}
          maxValue={VCPU_MAX}
          step={1}
          value={form.vcpu}
          onChange={(vcpu) => changeSizes({ vcpu })}
        />
        {/* The slider works in MiB; the summary renders the value with formatMib. */}
        <Slider
          label="Memory"
          minValue={MEMORY_MIN_MIB}
          maxValue={MEMORY_MAX_MIB}
          step={MEMORY_STEP_MIB}
          value={form.memoryMib}
          onChange={(memoryMib) => changeSizes({ memoryMib })}
        />
        <Slider
          label="Boot disk"
          minValue={DISK_MIN_GIB}
          maxValue={DISK_MAX_GIB}
          step={1}
          value={form.bootDiskGib}
          onChange={(bootDiskGib) => onChange({ ...form, bootDiskGib })}
        />
      </div>
    </section>
  );
}