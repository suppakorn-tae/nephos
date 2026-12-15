// Read-only "Add-ons" card of the Virtual Machine page (#781): each add-on with
// its pinned version and a status chip. Only `installed` is shown as done.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Badge, type BadgeTone } from '@/components/ui/badge';
import { useLiveRefresh } from '../use-live-refresh';
import { createVmAddonsApi, type AddonsApi, type VmAddonView } from './vm-addons-api';

const defaultApi = createVmAddonsApi();

const CHIPS: Record<string, { label: string; tone: BadgeTone }> = {
  installed: { label: 'Installed', tone: 'success' },
  installing: { label: 'Installing', tone: 'info' },
  failed: { label: 'Failed', tone: 'danger' },
  pending: { label: 'Pending', tone: 'neutral' },
};

/** Unknown statuses fall back to a neutral chip: never claim success. */
export function addonChip(status: string): { label: string; tone: BadgeTone } {
  return CHIPS[status] ?? { label: 'Pending', tone: 'neutral' };
}

/** Lists the Virtual Machine's add-ons; renders nothing when there are none or on error. */
export function VmAddons({
  projectId,
  vmId,
  api = defaultApi,
}: {
  projectId: string;
  vmId: string;
  api?: AddonsApi;
}) {
  const [addons, setAddons] = useState<VmAddonView[]>([]);
  /** Ordering guard: only the newest `load` may write state. */
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId || !vmId) return;
    const seq = ++loadSeq.current;
    const result = await api.addons(projectId, vmId);
    if (seq !== loadSeq.current) return;
    // On error keep what we last had: a failed refresh must not change the claim.
    if (!result.error) setAddons(result.data);
  }, [api, projectId, vmId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  if (addons.length === 0) return null;

  return (
    <section aria-labelledby="addons-heading" className="flex flex-col gap-3">
      <h2 id="addons-heading" className="text-base font-semibold text-fg">
        Add-ons
      </h2>
      <ul className="flex max-w-xl flex-col divide-y divide-border rounded-sm border border-border">
        {addons.map((addon) => {
          const chip = addonChip(addon.status);
          const installed = addon.status === 'installed';
          return (
            <li key={addon.id} className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2 text-sm">
              <span className="font-medium text-fg">{addon.name}</span>
              <span className="text-fg-secondary">{addon.version}</span>
              <Badge tone={chip.tone}>{chip.label}</Badge>
              {installed ? null : <span className="text-fg-muted">Not yet installed</span>}
              {addon.newer_version ? (
                <Badge tone="info">{`${addon.newer_version} available`}</Badge>
              ) : null}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
