// "Install add-on" dialog for the Virtual Machine page (#931): picks add-ons
// from the catalog and requests an agent install. Reuses the picker model
// (#780, PR #928) without forking it.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Checkbox } from 'react-aria-components';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { groupAddons, missingRequirements } from '../new/addon-model';
import { RequiresPrompt, VersionPicker } from '../new/addon-options';
import type { AddonView, AddonsApi } from './vm-addons-api';
import { cn, focusRing } from '@/components/ui/cn';
import { CheckIcon } from '@/components/ui/icons';

type AddonPick = { id: string; version: string | null };

interface InstallAddonDialogProps {
  open: boolean;
  onClose: () => void;
  projectId: string;
  vmId: string;
  api: AddonsApi;
  onInstalled: () => void;
}

export function InstallAddonDialog({
  open,
  onClose,
  projectId,
  vmId,
  api,
  onInstalled,
}: InstallAddonDialogProps) {
  const [catalog, setCatalog] = useState<AddonView[]>([]);
  /** Picks: `{ addonId -> { version } }` in the order the person picked them. */
  const [picks, setPicks] = useState<AddonPick[]>([]);
  const [search, setSearch] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  /** Ordering guard: only the newest `load` may write state. */
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId) return;
    const seq = ++loadSeq.current;
    const result = await api.catalog();
    if (seq !== loadSeq.current) return;
    if (result.error) {
      setError(result.error.message || 'The add-ons could not be loaded.');
      setCatalog([]);
    } else {
      setCatalog(result.data);
      setError(null);
    }
  }, [api, projectId]);

  useEffect(() => {
    if (!open) return;
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [open, load]);

  if (!open) return null;

  const groups = groupAddons(catalog, search);
  const disabled = pending || picks.length === 0;

  async function install() {
    setPending(true);
    setError(null);
    const versionOf = (id: string) => {
      const pick = picks.find((p) => p.id === id);
      const addon = catalog.find((a) => a.id === id);
      return pick?.version ?? defaultVersion(addon!) ?? undefined;
    };
    const result = await api.install(projectId, vmId, {
      addons: picks.map((p) => ({ id: p.id, version: versionOf(p.id) })),
    });
    setPending(false);
    if (result.error) {
      setError(result.error.message || 'The add-on install could not be requested.');
      return;
    }
    onInstalled();
    onClose();
  }

  const change = (next: AddonPick[]) => {
    setPicks(next);
    setError(null);
  };

  return (
    <Modal
      isOpen={open}
      onOpenChange={(next) => { if (!next) onClose(); }}
      isDismissable={!pending}
      isKeyboardDismissDisabled={pending}
      size="md"
    >
      <Dialog
        title="Install add-on"
        hideCloseButton
        footer={
          <>
            <Button variant="secondary" onPress={onClose} isDisabled={pending}>
              Cancel
            </Button>
            <Button
              variant="primary"
              onPress={install}
              isDisabled={disabled}
              isPending={pending}
            >
              Install add-on
            </Button>
          </>
        }
      >
        <div className="flex flex-col gap-4">
          <p className="text-sm text-fg-secondary">
            Choose add-ons to install on this Virtual Machine. Dependencies are
            never picked silently.
          </p>
          <TextField
            label="Search add-ons"
            type="search"
            value={search}
            onChange={setSearch}
            autoComplete="off"
            className="sm:max-w-md"
          />
          {error ? (
            <p role="alert" className="text-xs leading-4 font-medium text-(--ui-danger)">
              {error}
            </p>
          ) : null}
          {groups.length === 0 ? (
            <p className="text-sm text-fg-secondary">No add-ons match &ldquo;{search}&rdquo;.</p>
          ) : (
            <ul className="flex max-w-xl flex-col divide-y divide-border rounded-sm border border-border">
              {groups.map((group) => (
                <div key={group.category} className="flex flex-col gap-2">
                  <h3 className="text-sm font-semibold text-fg-secondary">
                    {group.category.charAt(0).toUpperCase() + group.category.slice(1)}
                  </h3>
                  {group.addons.map((addon) => (
                    <AddonRow key={addon.id} addon={addon} change={change} />
                  ))}
                </div>
              ))}
            </ul>
          )}
        </div>
      </Dialog>
    </Modal>
  );

  function AddonRow({
    addon,
    change,
  }: {
    addon: AddonView;
    change: (next: AddonPick[]) => void;
  }) {
    const pick = picks.find((p) => p.id === addon.id) ?? null;
    const missing = pick ? missingRequirements(addon, catalog, picks) : [];
    const version = pick ? (pick.version ?? defaultVersion(addon)) : defaultVersion(addon);

    const toggle = (on: boolean) => {
      const without = picks.filter((p) => p.id !== addon.id);
      change(on ? [...without, { id: addon.id, version: null }] : without);
    };

    const setVersion = (version: string | null) => {
      change(picks.map((p) => (p.id === addon.id ? { ...p, version } : p)));
    };

    const addMissing = () => {
      const picked = new Set(picks.map((p) => p.id));
      const added = missing
        .filter((m) => m.addon && !picked.has(m.addon.id))
        .map((m) => ({ id: m.addon!.id, version: null }));
      change([...picks, ...added]);
    };

    return (
      <li className="flex flex-col gap-3 rounded-sm border border-border bg-layer p-3">
        <Checkbox
          isSelected={pick !== null}
          onChange={(on) => toggle(on)}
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
              pick={{ id: pick.id, version: pick.version }}
              onVersion={setVersion}
            />
            {missing.length > 0 ? (
              <RequiresPrompt
                addon={addon}
                missing={missing}
                onAddAll={addMissing}
              />
            ) : null}
          </div>
        ) : null}
      </li>
    );
  }

  function defaultVersion(addon: AddonView): string | null {
    return addon.versions.find((v) => v.tag === addon.default_tag)?.version ?? null;
  }
}
