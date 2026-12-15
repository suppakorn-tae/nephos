// Pure add-on picker model for Create Virtual Machine: search, grouping,
// versions and the "requires" check (ADD-02, ADD-05).

import type { AddonView } from './create-vm-api';
import type { AddonPick, CreateVmForm } from './create-vm-model';

export interface AddonGroup {
  category: string;
  addons: AddonView[];
}

const OTHER = 'other';

/** The category the picker groups by; built-ins without a manifest fall under "other". */
export function categoryOf(addon: AddonView): string {
  const category = addon.manifest?.category?.trim().toLowerCase();
  return category ? category : OTHER;
}

/** Add-ons matching the search text (title, name, description), grouped by category, "other" last. */
export function groupAddons(addons: readonly AddonView[], search: string): AddonGroup[] {
  const needle = search.trim().toLowerCase();
  const matches = addons.filter(
    (a) =>
      needle === '' ||
      [a.title, a.name, a.description].some((text) => text.toLowerCase().includes(needle)),
  );
  const byCategory = new Map<string, AddonView[]>();
  for (const addon of matches) {
    const key = categoryOf(addon);
    byCategory.set(key, [...(byCategory.get(key) ?? []), addon]);
  }
  return [...byCategory.entries()]
    .sort(([a], [b]) => (a === OTHER ? 1 : b === OTHER ? -1 : a.localeCompare(b)))
    .map(([category, list]) => ({
      category,
      addons: list.sort((a, b) => a.title.localeCompare(b.title)),
    }));
}

/** Alias tags (`latest`, `LTS`, `stable`): cached rows whose tag is not the exact version. */
export function aliasVersions(addon: AddonView): AddonView['versions'] {
  return addon.versions.filter((v) => v.tag !== v.version);
}

/** Exact cached versions, as listed by the API. */
export function exactVersions(addon: AddonView): string[] {
  return addon.versions.filter((v) => v.tag === v.version).map((v) => v.version);
}

/** The version the server takes when none is sent: the default tag's cached version. */
export function defaultVersion(addon: AddonView): string | null {
  return addon.versions.find((v) => v.tag === addon.default_tag)?.version ?? null;
}

/** The version a pick means: the pinned one, else the default. */
export function resolvedVersion(addon: AddonView, pick: AddonPick): string | null {
  return pick.version ?? defaultVersion(addon);
}

/** The tag a pinned version came from, when it matches an alias row (for the pressed tag button). */
export function pickedTag(addon: AddonView, pick: AddonPick): string | null {
  if (pick.version === null) return null;
  return aliasVersions(addon).find((v) => v.version === pick.version)?.tag ?? null;
}

export interface Requirement {
  /** The required add-on's `name`, with its version constraint if any. */
  label: string;
  /** The catalog entry; null when the required add-on is not offered to this project. */
  addon: AddonView | null;
}

/** The requirements of `addon` that are not picked yet (ADD-05). Nothing is picked for the person. */
export function missingRequirements(
  addon: AddonView,
  catalog: readonly AddonView[],
  picks: readonly AddonPick[],
): Requirement[] {
  const picked = new Set(picks.map((p) => p.id));
  return addon.requires.flatMap((req) => {
    const found = catalog.find((a) => a.name === req.addon) ?? null;
    if (found && picked.has(found.id)) return [];
    return [{ label: req.version ? `${req.addon} ${req.version}` : req.addon, addon: found }];
  });
}

/** Adds (or removes) an add-on; a new pick goes to the end, keeping the person's order. */
export function togglePick(form: CreateVmForm, id: string, on: boolean): CreateVmForm {
  const without = form.addons.filter((p) => p.id !== id);
  return { ...form, addons: on ? [...without, { id, version: null }] : without };
}

/** Adds the available requirements the person has not picked; the order is the requirement order. */
export function addRequired(form: CreateVmForm, missing: readonly Requirement[]): CreateVmForm {
  const picked = new Set(form.addons.map((p) => p.id));
  const added = missing.flatMap((m) =>
    m.addon && !picked.has(m.addon.id) ? [{ id: m.addon.id, version: null }] : [],
  );
  return { ...form, addons: [...form.addons, ...added] };
}

/** Pins (or, with null, unpins) the version of a picked add-on. */
export function setPickVersion(
  form: CreateVmForm,
  id: string,
  version: string | null,
): CreateVmForm {
  return { ...form, addons: form.addons.map((p) => (p.id === id ? { ...p, version } : p)) };
}
