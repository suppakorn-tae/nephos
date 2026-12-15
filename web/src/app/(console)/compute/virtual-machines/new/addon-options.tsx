// The panel under a picked add-on: its version (tag buttons and an exact
// version list) and the "requires" prompt with "Add all required" (ADD-02, ADD-05).

'use client';

import { ToggleButton } from 'react-aria-components';
import { Button } from '@/components/ui/button';
import { cn, focusRing } from '@/components/ui/cn';
import { Select, SelectItem } from '@/components/ui/select';
import {
  aliasVersions,
  defaultVersion,
  exactVersions,
  pickedTag,
  type Requirement,
} from './addon-model';
import type { AddonView } from './create-vm-api';
import type { AddonPick } from './create-vm-model';

const DEFAULT_KEY = '__default';

export function VersionPicker({
  addon,
  pick,
  onVersion,
}: {
  addon: AddonView;
  pick: AddonPick;
  onVersion: (version: string | null) => void;
}) {
  const aliases = aliasVersions(addon);
  const exact = exactVersions(addon);
  if (aliases.length === 0 && exact.length === 0) return null;
  const tag = pickedTag(addon, pick);
  const fallback = defaultVersion(addon);
  const options = [
    { id: DEFAULT_KEY, label: fallback ? `Default (${fallback})` : 'Default' },
    ...exact.map((v) => ({ id: v, label: v })),
  ];
  return (
    <div className="flex flex-wrap items-end gap-3">
      {aliases.length > 0 ? (
        <div role="group" aria-label={`${addon.title} version tags`} className="flex gap-2">
          {aliases.map((alias) => (
            <ToggleButton
              key={alias.tag}
              aria-label={`${alias.tag} ${alias.version}`}
              isSelected={tag === alias.tag}
              onChange={(on) => onVersion(on ? alias.version : null)}
              className={cn(
                'h-8 cursor-pointer rounded-sm border border-border-strong bg-layer px-3 text-sm text-fg',
                'data-[hovered]:bg-hover data-[selected]:border-accent-text data-[selected]:bg-accent-soft',
                focusRing,
              )}
            >
              {alias.tag}
            </ToggleButton>
          ))}
        </div>
      ) : null}
      {exact.length > 0 ? (
        <Select
          label={`${addon.title} version`}
          items={options}
          selectedKey={pick.version !== null && exact.includes(pick.version) ? pick.version : DEFAULT_KEY}
          onChange={(key) => onVersion(key === DEFAULT_KEY ? null : String(key))}
          className="w-56"
        >
          {(option) => <SelectItem id={option.id}>{option.label}</SelectItem>}
        </Select>
      ) : null}
    </div>
  );
}

/** What a picked add-on still needs; nothing is picked until the person asks (ADD-05). */
export function RequiresPrompt({
  addon,
  missing,
  onAddAll,
}: {
  addon: AddonView;
  missing: Requirement[];
  onAddAll: () => void;
}) {
  if (missing.length === 0) return null;
  const available = missing.filter((m) => m.addon !== null);
  const unavailable = missing.filter((m) => m.addon === null);
  return (
    <div
      role="group"
      aria-label={`${addon.title} requirements`}
      className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 p-3 text-sm"
    >
      <p className="text-fg">
        {addon.title} requires {missing.map((m) => m.label).join(', ')}.
      </p>
      {unavailable.length > 0 ? (
        <p className="text-fg-secondary">
          Not available in the catalog: {unavailable.map((m) => m.label).join(', ')}. Creating will
          be refused until it is.
        </p>
      ) : null}
      {available.length > 0 ? (
        <div>
          <Button variant="tertiary" size="sm" onPress={onAddAll}>
            Add all required
          </Button>
        </div>
      ) : null}
    </div>
  );
}
