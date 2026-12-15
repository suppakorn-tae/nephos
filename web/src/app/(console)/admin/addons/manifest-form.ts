// Form state for an add-on manifest: conversion to and from the API type, and the checks the API makes.

import type { components } from '@/api/schema';

export type Manifest = components['schemas']['Manifest'];
export type ScriptRow = { distro: string; install: string; verify: string };
export type ManifestValues = {
  name: string;
  category: string;
  source: 'static' | 'upstream';
  /** One `version tag` pair per line. */
  versions: string;
  preferred: string;
  url: string;
  scripts: ScriptRow[];
  /** One `addon [constraint]` per line. */
  requires: string;
  /** Comma or space separated. */
  devices: string;
};
export type ManifestErrors = Partial<Record<'name' | 'category' | 'versions' | 'preferred' | 'url' | 'scripts' | 'requires' | 'devices', string>>;

const LABEL = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/;
const FAMILY = /^[a-z][a-z0-9-]*$/;
const VERSION = /^\d+(\.\d+)*$/;
const TAG = /^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?$/;
const MAX_SCRIPT = 65536;

export function emptyManifestValues(): ManifestValues {
  return { name: '', category: '', source: 'static', versions: '', preferred: '', url: '', scripts: [{ distro: '', install: '', verify: '' }], requires: '', devices: '' };
}

/** Fills the form from an existing manifest. */
export function valuesFromManifest(m: Manifest): ManifestValues {
  const source = m.version;
  const versions = 'static' in source ? source.static.versions : [];
  return {
    name: m.name,
    category: m.category,
    source: 'static' in source ? 'static' : 'upstream',
    versions: versions.map((v) => `${v.version} ${v.tag}`).join('\n'),
    preferred: versions.find((v) => v.preferred)?.version ?? '',
    url: 'upstream' in source ? source.upstream.url : '',
    scripts: Object.entries(m.scripts ?? {}).map(([distro, s]) => ({ distro, install: s.install, verify: s.verify ?? '' })),
    requires: (m.requires ?? []).map((r) => (r.version ? `${r.addon} ${r.version}` : r.addon)).join('\n'),
    devices: (m.devices ?? []).join(', '),
  };
}

const lines = (text: string) => text.split('\n').map((l) => l.trim()).filter(Boolean);
const words = (text: string) => text.split(/[\s,]+/).filter(Boolean);

/** Builds the API manifest. `base` keeps fields the form does not edit (the icon). */
export function manifestFromValues(v: ManifestValues, base?: Manifest | null): Manifest {
  const version: Manifest['version'] = v.source === 'upstream'
    ? { upstream: { url: v.url.trim() } }
    : { static: { versions: lines(v.versions).map((line) => {
        const [version = '', ...tag] = line.split(/\s+/);
        return { version, tag: tag.join(' '), preferred: version === v.preferred.trim() };
      }) } };
  return {
    ...(base?.icon ? { icon: base.icon } : {}),
    name: v.name.trim(),
    category: v.category.trim(),
    version,
    scripts: Object.fromEntries(v.scripts.map((s) => [s.distro.trim(), { install: s.install, ...(s.verify.trim() ? { verify: s.verify } : {}) }])),
    requires: lines(v.requires).map((line) => {
      const [addon = '', ...rest] = line.split(/\s+/);
      return rest.length ? { addon, version: rest.join(' ') } : { addon };
    }),
    devices: words(v.devices),
  };
}

/** The same checks the API makes (`Manifest::from_json`), so the common mistakes show inline before a request. */
export function validateManifestValues(v: ManifestValues, isNew: boolean): ManifestErrors {
  const e: ManifestErrors = {};
  if (isNew && (!v.name.trim() || v.name.trim().length > 63 || !LABEL.test(v.name.trim()))) e.name = 'Use 1-63 lowercase letters, digits or hyphens, starting and ending with a letter or digit.';
  if (!FAMILY.test(v.category.trim()) || v.category.trim().length > 32) e.category = 'Use lowercase letters, digits or hyphens, starting with a letter.';
  if (v.source === 'upstream') {
    if (!v.url.trim().startsWith('https://')) e.url = 'Enter a URL that starts with https://.';
  } else {
    const rows = lines(v.versions).map((l) => l.split(/\s+/));
    if (!rows.length) e.versions = 'Add at least one version, one per line, such as "24.11.1 lts".';
    else if (rows.some(([ver = '', ...tag]) => !VERSION.test(ver) || !TAG.test(tag.join(' ')))) e.versions = 'Write each line as a numeric version and a tag, such as "24.11.1 lts".';
    else if (rows.filter(([ver]) => ver === v.preferred.trim()).length !== 1) e.preferred = 'Enter exactly one of the listed versions as the preferred one.';
  }
  const distros = v.scripts.map((s) => s.distro.trim());
  if (!v.scripts.length) e.scripts = 'Add at least one distro with an install script.';
  else if (distros.some((d) => !FAMILY.test(d) || d.length > 32)) e.scripts = 'Distro names use lowercase letters, digits or hyphens, starting with a letter.';
  else if (new Set(distros).size !== distros.length) e.scripts = 'Each distro can appear only once.';
  else if (v.scripts.some((s) => !s.install.trim() || s.install.length > MAX_SCRIPT || s.verify.length > MAX_SCRIPT)) e.scripts = 'Every distro needs an install script of at most 65536 characters.';
  const req = lines(v.requires).map((l) => l.split(/\s+/)[0] ?? '');
  if (req.some((a) => !LABEL.test(a)) || new Set(req).size !== req.length) e.requires = 'List each required add-on once, by name, one per line.';
  const dev = words(v.devices);
  if (dev.some((d) => !FAMILY.test(d)) || new Set(dev).size !== dev.length) e.devices = 'List each device once, in lowercase, such as "gpu, kvm".';
  return e;
}

/** Source label for the table: where the versions come from. */
export function sourceLabel(m: Manifest | null | undefined, builtin: boolean): string {
  if (!m) return builtin ? 'Built-in' : 'Unknown';
  return 'upstream' in m.version ? 'Upstream URL' : 'Static list';
}
