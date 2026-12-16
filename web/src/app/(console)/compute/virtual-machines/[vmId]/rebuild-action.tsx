// The Rebuild action: names the build the OS disk is rebuilt from, warns it is erased, asks for the VM name (IMG-12).

'use client';

import { useState } from 'react';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { toast } from '@/components/ui/toast';
import type { ResourceDetail } from '../vm-api';
import { createRebuildApi, type RebuildApi } from './rebuild-api';

const defaultRebuild = createRebuildApi();

export function RebuildAction({
  vm,
  projectId,
  busy,
  onRebuilt,
  rebuildApi = defaultRebuild,
}: {
  vm: ResourceDetail;
  projectId: string;
  /** The VM is not in a state that accepts changes (not ready, or going away). */
  busy: boolean;
  /** Called after a 202 with the new operation id, so the page refreshes. */
  onRebuilt: (operationId: string | null) => void;
  rebuildApi?: RebuildApi;
}) {
  const [open, setOpen] = useState(false);
  const target = vm.rebuild;
  if (!target) return null;

  async function rebuild() {
    // The dialog shows a thrown message inline and stays open (409, 422).
    const result = await rebuildApi(projectId, vm.id, vm.name);
    if (result.error) throw new Error(result.error.message);
    toast.success(`Rebuilding ${vm.name}`);
    onRebuilt(result.data.operationId);
  }

  return (
    <>
      <Button
        variant="secondary"
        size="sm"
        isDisabled={busy || vm.rebuild_pending}
        onPress={() => setOpen(true)}
      >
        {`Rebuild from build ${target.serial}`}
      </Button>
      <ConfirmDialog
        isOpen={open}
        onOpenChange={setOpen}
        title={`Rebuild ${vm.name}?`}
        tone="danger"
        confirmName={vm.name}
        confirmLabel="Rebuild"
        description={`The OS disk is erased and replaced with a fresh copy of build ${target.serial}. Data volumes, name and IP addresses are kept. Anything stored on the OS disk is lost.`}
        onConfirm={rebuild}
      />
    </>
  );
}
