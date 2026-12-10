// Group and edit the administrator's allow-listed platform settings.
'use client';

import { useState } from 'react';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { SettingsDialog } from './settings-dialog';

export type Setting = components['schemas']['SettingView'];
const groups = [
  { name: 'Compute', prefixes: ['compute.', 'capacity.'] },
  { name: 'Network gateway', prefixes: ['network.'] },
  { name: 'Projects and quotas', prefixes: ['projects.', 'quota.'] },
];

function display(value: unknown): string {
  if (value == null) return 'Unlimited';
  if (typeof value === 'object') {
    const entries = Object.entries(value);
    if (!entries.length) return 'Unlimited';
    return entries.map(([key, item]) => `${key.replaceAll('_', ' ')}: ${item}`).join(', ');
  }
  return String(value);
}

export function Settings({ initialSettings }: { initialSettings: Setting[] | undefined }) {
  const [settings, setSettings] = useState(initialSettings);
  const [selected, setSelected] = useState<Setting | null>(null);
  return <div className="flex flex-col gap-6">
    <h1 className="text-2xl font-semibold text-fg">Settings</h1>
    {!settings ? <p role="alert" className="text-(--ui-danger)">Settings could not be loaded.</p> : groups.map((group) => {
      const rows = settings.filter((setting) => group.prefixes.some((prefix) => setting.key.startsWith(prefix)));
      return <section key={group.name} aria-label={group.name} className="rounded-sm border border-border bg-layer">
        <h2 className="border-b border-border px-5 py-4 font-semibold text-fg">{group.name}</h2>
        {rows.map((setting) => <div key={setting.key} className="flex flex-wrap items-center justify-between gap-4 border-b border-border px-5 py-4 last:border-b-0">
          <div className="min-w-0">
            <h3 className="font-medium text-fg">{setting.key}</h3>
            <p className="text-sm text-fg-muted">{setting.description}</p>
            <p className="mt-1 text-sm text-fg">{setting.value == null ? `Default (${display(setting.default)})` : display(setting.value)}</p>
          </div>
          <Button size="sm" aria-label={`Edit ${setting.key}`} onPress={() => setSelected(setting)}>Edit</Button>
        </div>)}
      </section>;
    })}
    {selected && <SettingsDialog setting={selected} onClose={() => setSelected(null)} onSaved={(value) => {
      setSettings((previous) => previous?.map((setting) => setting.key === selected.key ? { ...setting, value } : setting));
      setSelected(null);
    }} />}
  </div>;
}
