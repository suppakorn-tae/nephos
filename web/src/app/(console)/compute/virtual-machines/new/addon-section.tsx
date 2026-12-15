// Add-on picker for the Create Virtual Machine page: a searchable list grouped
// by category with versions, the "requires" prompt and the inline admission
// error (ADD-02, ADD-05). Nothing is selected by default and dependencies are
// never picked silently.

'use client';

import { useState } from 'react';
import { Checkbox } from 'react-aria-components';
import { cn, focusRing } from '@/components/ui/cn';
import { CheckIcon } from '@/components/ui/icons';
import { TextField } from '@/components/ui/text-field';
import { RequiresPrompt, VersionPicker } from './addon-options';
import {
  addRequired,
  defaultVersion,
  groupAddons,
  missingRequirements,
  setPickVersion,
  togglePick,
} from './addon-model';
import type { AddonView } from './create-vm-api';
import type { CreateVmData, CreateVmForm as CreateVmFormState } from './create-vm-model';

export interface AddonSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
  /** The API's 422 message from the last create attempt. */
  error: string | null;
  clearError: () => void;
}

function categoryLabel(category: string): string {
  return category.charAt(0).toUpperCase() + category.slice(1);
}

function AddonRow({
  addon,
  data,
  form,
  onChange,
}: {
  addon: AddonView;
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
}) {
  const pick = form.addons.find((p) => p.id === addon.id) ?? null;
  const missing = pick ? missingRequirements(addon, data.addons, form.addons) : [];
  const version = pick ? (pick.version ?? defaultVersion(addon)) : defaultVersion(addon);
  return (
    <li
      className={cn(
        'flex flex-col gap-3 rounded-sm border border-border bg-layer p-3',
        pick && 'border-accent-text',
      )}
    >
      <Checkbox
        isSelected={pick !== null}
        onChange={(on) => onChange(togglePick(form, addon.id, on))}
        className={cn('group flex cursor-pointer items-start gap-3', focusRing)}
      >
        <span
          aria-hidden="true"
          className={cn(
            'mt-0.5 flex size-4 shrink-0 items-center justify-center rounded-[3px] border-2 border-border-strong',
            'group-data-[selected]:border-accent-text group-data-[selected]:bg-accent-text',
          )}
        >
          <CheckIcon className="size-3 text-layer opacity-0 group-data-[selected]:opacity-100" />
        </span>
        <span className="flex min-w-0 flex-col">
          <span className="text-sm font-medium text-fg">
            {addon.title}
            {version ? <span className="ml-2 font-normal text-fg-secondary">{version}</span> : null}
          </span>
          <span className="text-xs text-fg-secondary">{addon.description}</span>
          {addon.requires.length > 0 ? (
            <span className="text-xs text-fg-muted">
              Requires {addon.requires.map((r) => r.addon).join(', ')}
            </span>
          ) : null}
        </span>
      </Checkbox>
      {pick ? (
        <div className="flex flex-col gap-3 pl-7">
          <VersionPicker
            addon={addon}
            pick={pick}
            onVersion={(v) => onChange(setPickVersion(form, addon.id, v))}
          />
          <RequiresPrompt
            addon={addon}
            missing={missing}
            onAddAll={() => onChange(addRequired(form, missing))}
          />
        </div>
      ) : null}
    </li>
  );
}

export function AddonSection({ data, form, onChange, error, clearError }: AddonSectionProps) {
  const [search, setSearch] = useState('');
  if (data.addons.length === 0) return null;
  const groups = groupAddons(data.addons, search);
  const change = (next: CreateVmFormState) => {
    clearError();
    onChange(next);
  };
  return (
    <section aria-labelledby="create-vm-addons" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-addons" className="text-base font-semibold text-fg">
          Add-ons
        </h2>
        <p className="text-sm text-fg-secondary">
          Software installed on first boot. None are selected by default.
        </p>
      </div>
      <TextField
        label="Search add-ons"
        type="search"
        value={search}
        onChange={setSearch}
        autoComplete="off"
        className="sm:max-w-md"
      />
      {groups.length === 0 ? (
        <p className="text-sm text-fg-secondary">No add-ons match &ldquo;{search}&rdquo;.</p>
      ) : (
        groups.map((group) => (
          <div key={group.category} className="flex flex-col gap-2">
            <h3 className="text-sm font-semibold text-fg-secondary">
              {categoryLabel(group.category)}
            </h3>
            <ul className="flex flex-col gap-2">
              {group.addons.map((addon) => (
                <AddonRow key={addon.id} addon={addon} data={data} form={form} onChange={change} />
              ))}
            </ul>
          </div>
        ))
      )}
      {error ? (
        <p role="alert" className="text-xs leading-4 font-medium text-(--ui-danger)">
          {error}
        </p>
      ) : null}
    </section>
  );
}
