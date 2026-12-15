// Manifest section of the add-on form: version source, per-distro scripts, requirements and devices.
'use client';

import { TextArea, TextField as AriaTextField } from 'react-aria-components';
import { Button } from '@/components/ui/button';
import { Description, FieldError, Label, inputBase } from '@/components/ui/field';
import { TextField } from '@/components/ui/text-field';
import { cn } from '@/components/ui/cn';
import type { ManifestErrors, ManifestValues } from './manifest-form';

export function Area({ label, value, onChange, error, description, rows = 4, isDisabled }: { label: string; value: string; onChange: (v: string) => void; error?: string; description?: string; rows?: number; isDisabled?: boolean }) {
  return <AriaTextField value={value} onChange={onChange} isInvalid={!!error} isDisabled={isDisabled} className="flex flex-col gap-1.5">
    <Label>{label}</Label>
    <TextArea rows={rows} className={cn(inputBase, 'h-auto py-2 font-mono')} />
    {description && <Description>{description}</Description>}
    <FieldError>{error}</FieldError>
  </AriaTextField>;
}

export function ManifestFields({ values, errors, isNew, disabled, onChange }: { values: ManifestValues; errors: ManifestErrors; isNew: boolean; disabled: boolean; onChange: (next: ManifestValues) => void }) {
  const set = <K extends keyof ManifestValues>(key: K, value: ManifestValues[K]) => onChange({ ...values, [key]: value });
  const setScript = (i: number, patch: Partial<ManifestValues['scripts'][number]>) => set('scripts', values.scripts.map((s, j) => (j === i ? { ...s, ...patch } : s)));
  return <div className="flex flex-col gap-4">
    <TextField label="Name" description="The id users pick, such as go or nodejs. Fixed after creation." value={values.name} onChange={(v) => set('name', v)} isDisabled={disabled || !isNew} isInvalid={!!errors.name} errorMessage={errors.name} />
    <TextField label="Category" description="For example language, runtime, driver or tool." value={values.category} onChange={(v) => set('category', v)} isDisabled={disabled} isInvalid={!!errors.category} errorMessage={errors.category} />
    <fieldset className="flex flex-col gap-2" disabled={disabled}>
      <legend className="text-xs font-medium text-fg-secondary">Version source</legend>
      <div className="flex gap-2">
        <Button variant={values.source === 'static' ? 'primary' : 'secondary'} size="sm" aria-pressed={values.source === 'static'} onPress={() => set('source', 'static')}>Static list</Button>
        <Button variant={values.source === 'upstream' ? 'primary' : 'secondary'} size="sm" aria-pressed={values.source === 'upstream'} onPress={() => set('source', 'upstream')}>Upstream URL</Button>
      </div>
    </fieldset>
    {values.source === 'static' ? <>
      <Area label="Versions" rows={3} value={values.versions} onChange={(v) => set('versions', v)} error={errors.versions} isDisabled={disabled} description="One per line: a numeric version, then a tag. For example: 24.11.1 lts" />
      <TextField label="Preferred version" description="The default users get. It must match one listed version." value={values.preferred} onChange={(v) => set('preferred', v)} isDisabled={disabled} isInvalid={!!errors.preferred} errorMessage={errors.preferred} />
    </> : <TextField label="Upstream URL" description="Nephos caches the version list it returns." value={values.url} onChange={(v) => set('url', v)} isDisabled={disabled} isInvalid={!!errors.url} errorMessage={errors.url} />}
    <div className="flex flex-col gap-3">
      <p className="text-xs font-medium text-fg-secondary">Scripts per distro</p>
      {values.scripts.map((s, i) => <div key={i} className="flex flex-col gap-3 rounded-sm border border-border p-3">
        <TextField label={`Distro ${i + 1}`} description="For example debian, ubuntu or rocky." value={s.distro} onChange={(v) => setScript(i, { distro: v })} isDisabled={disabled} />
        <Area label={`Install script ${i + 1}`} value={s.install} onChange={(v) => setScript(i, { install: v })} isDisabled={disabled} />
        <Area label={`Verify script ${i + 1}`} rows={2} value={s.verify} onChange={(v) => setScript(i, { verify: v })} isDisabled={disabled} description="Optional. Without it, the add-on counts as ready when install finishes." />
        {values.scripts.length > 1 && <Button variant="secondary" size="sm" isDisabled={disabled} onPress={() => set('scripts', values.scripts.filter((_, j) => j !== i))}>{`Remove distro ${i + 1}`}</Button>}
      </div>)}
      {errors.scripts && <p role="alert" className="text-xs font-medium text-(--ui-danger)">{errors.scripts}</p>}
      <div><Button variant="secondary" size="sm" isDisabled={disabled} onPress={() => set('scripts', [...values.scripts, { distro: '', install: '', verify: '' }])}>Add distro</Button></div>
    </div>
    <Area label="Requires" rows={2} value={values.requires} onChange={(v) => set('requires', v)} error={errors.requires} isDisabled={disabled} description="Other add-ons installed first, one per line, with an optional version constraint. For example: python >= 3.11" />
    <TextField label="Devices" description="Devices the host must provide, such as gpu or kvm." value={values.devices} onChange={(v) => set('devices', v)} isDisabled={disabled} isInvalid={!!errors.devices} errorMessage={errors.devices} />
  </div>;
}
