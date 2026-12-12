// Allocation form for enabled pools and explicit pool IDs.

'use client';

import { useEffect, useState } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';
import { ipApi, type IpPool } from './ip-api';

const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;

export function AllocateIp({ allocate, onClose }: {
  allocate: (poolId: string) => Promise<void>;
  onClose: () => void;
}) {
  const [pools, setPools] = useState<IpPool[] | null>();
  const [poolId, setPoolId] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const valid = pools === null ? uuid.test(poolId.trim()) : pools?.some((pool) => pool.id === poolId);

  useEffect(() => {
    let active = true;
    void ipApi.pools().then((data) => {
      if (active) setPools(data);
    }).catch(() => {
      if (active) setError('Could not load IP pools. Close this dialog and try again.');
    });
    return () => { active = false; };
  }, []);

  async function submit() {
    if (!valid || busy) return;
    setBusy(true);
    setError('');
    try {
      await allocate(poolId.trim());
      onClose();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : 'Could not allocate a public IP.');
      setBusy(false);
    }
  }

  return (
    <Modal isOpen onOpenChange={(open) => { if (!open && !busy) onClose(); }}
      isDismissable={!busy} isKeyboardDismissDisabled={busy}>
      <Dialog title="Allocate public IP" hideCloseButton footer={<>
        <Button variant="secondary" isDisabled={busy} onPress={onClose}>Cancel</Button>
        <Button isDisabled={!valid} isPending={busy} onPress={() => void submit()}>Allocate</Button>
      </>}>
        {pools === null ? (
          <TextField label="IP pool ID" value={poolId} onChange={setPoolId} isDisabled={busy}
            description="Enter the ID of an enabled pool provided by your administrator." />
        ) : pools?.length ? (
          <Select label="IP pool" items={pools} selectedKey={poolId || null} isDisabled={busy}
            onSelectionChange={(key) => setPoolId(key === null ? '' : String(key))}>
            {(pool) => <SelectItem id={pool.id} description={pool.subnet}>{pool.name}</SelectItem>}
          </Select>
        ) : pools ? <p>No enabled IP pools. Ask an administrator to enable a pool.</p>
          : !error ? <p role="status">Loading IP pools…</p> : null}
        {error && <p role="alert" className="mt-3 text-sm text-(--ui-danger)">{error}</p>}
      </Dialog>
    </Modal>
  );
}
