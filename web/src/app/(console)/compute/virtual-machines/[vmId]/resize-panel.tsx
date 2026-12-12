// Resize panel on the Virtual Machine detail page (UC-03): vCPU, memory and
// boot-disk sizes; a pending shrink shows that a restart is required before
// the new size applies (the API never puts `needs_restart` on the wire); a
// refused growth (422) surfaces the API's reason in the dialog so the person
// can pick a smaller size and retry.

'use client';

import { useState } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { NumberField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import type { ApiError, ResourceDetail } from '../vm-api';
import { createResizeApi, type ResizeApi } from './resize-api';
import {
  currentSizeLine,
  currentSizeOf,
  DISK_MAX_GIB,
  DISK_MIN_GIB,
  MEMORY_MAX_MIB,
  MEMORY_MIN_MIB,
  MEMORY_STEP_MIB,
  pendingResize,
  resizeFieldError,
  resizeNeedsRestart,
  VCPU_MAX,
  VCPU_MIN,
  type SizeFields,
} from './resize-model';

const defaultResize = createResizeApi();

export interface ResizePanelProps {
  vm: ResourceDetail;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** The resize write; tests pass a fake. */
  resize?: ResizeApi;
  /** Called after a 202 so the page can show the operation's steps. */
  onApplied?: (operationId: string | null) => void;
}

/** The dialog; mounted only while open, so the fields reset on every open. */
export function ResizePanel({
  vm,
  open,
  onOpenChange,
  resize = defaultResize,
  onApplied,
}: ResizePanelProps) {
  const [busy, setBusy] = useState(false);
  function setOpen(next: boolean) {
    if (!next) setBusy(false);
    onOpenChange(next);
  }
  return (
    <Modal
      isOpen={open}
      onOpenChange={setOpen}
      size="lg"
      isDismissable={!busy}
      isKeyboardDismissDisabled={busy}
    >
      {open ? (
        <ResizeForm vm={vm} resize={resize} onApplied={onApplied} onBusy={setBusy} close={() => setOpen(false)} />
      ) : null}
    </Modal>
  );
}

function ResizeForm({
  vm,
  resize,
  onApplied,
  onBusy,
  close,
}: {
  vm: ResourceDetail;
  resize: ResizeApi;
  onApplied?: (operationId: string | null) => void;
  onBusy: (busy: boolean) => void;
  close: () => void;
}) {
  const current = currentSizeOf(vm.spec);
  const [fields, setFields] = useState<SizeFields>({
    vcpu: current.vcpu,
    memory_mib: current.memory_mib,
    boot_disk_gib: current.boot_disk_gib,
  });
  const [busy, setLocalBusy] = useState(false);
  const [apiError, setApiError] = useState<ApiError | null>(null);

  const pending = pendingResize(current, fields);
  const fieldError = resizeFieldError(current, fields);
  const restart = pending !== null && resizeNeedsRestart(current, pending);
  const message = fieldError ?? apiError?.message ?? null;

  function set<K extends keyof SizeFields>(key: K) {
    // RAC reports an emptied field as null/undefined/NaN depending on the
    // path; the model keeps one empty spelling: null.
    return (value: SizeFields[K] | undefined) =>
      setFields((prev) => ({ ...prev, [key]: value == null || Number.isNaN(value) ? null : value }));
  }

  async function apply() {
    if (pending === null || fieldError !== null || busy) return;
    setLocalBusy(true);
    onBusy(true);
    setApiError(null);
    const result = await resize(vm.project_id, vm.id, pending);
    setLocalBusy(false);
    onBusy(false);
    if (result.error) {
      // Keep the dialog open: the room reason tells the person what to pick
      // instead, and the write can be retried.
      setApiError(result.error);
      return;
    }
    toast.success(
      `Resizing ${vm.name}`,
      restart
        ? 'A restart is required before the new size applies.'
        : 'The steps below show the progress.',
    );
    onApplied?.(result.data.operationId);
    close();
  }

  return (
    <Dialog
      title={`Resize ${vm.name}`}
      footer={
        <>
          <Button variant="secondary" onPress={close} isDisabled={busy}>
            Cancel
          </Button>
          <Button
            variant="primary"
            onPress={() => void apply()}
            isDisabled={pending === null || fieldError !== null}
            isPending={busy}
          >
            Apply
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-4">
        <p>
          Now <span className="font-medium text-fg">{currentSizeLine(current)}</span>
        </p>
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
          <NumberField
            label="vCPUs"
            value={fields.vcpu ?? undefined}
            onChange={set('vcpu')}
            minValue={VCPU_MIN}
            maxValue={VCPU_MAX}
            step={1}
          />
          <NumberField
            label="Memory"
            unit="MiB"
            value={fields.memory_mib ?? undefined}
            onChange={set('memory_mib')}
            minValue={MEMORY_MIN_MIB}
            maxValue={MEMORY_MAX_MIB}
            step={MEMORY_STEP_MIB}
          />
          <NumberField
            label="Boot disk"
            unit="GiB"
            value={fields.boot_disk_gib ?? undefined}
            onChange={set('boot_disk_gib')}
            minValue={DISK_MIN_GIB}
            maxValue={DISK_MAX_GIB}
            step={1}
            description="Grows only"
          />
        </div>
        {restart ? (
          <div role="status" className="flex flex-col gap-1 rounded-sm border border-border bg-layer-2 px-4 py-3">
            <p className="text-sm font-medium text-fg">A restart is required before this change applies.</p>
            <p className="text-sm text-fg-secondary">
              The new vCPU or memory size takes effect when this Virtual Machine restarts. Growth applies without
              one.
            </p>
          </div>
        ) : null}
        {message ? (
          <p role="alert" className="text-xs font-medium text-(--ui-danger)">
            {message}
          </p>
        ) : null}
      </div>
    </Dialog>
  );
}