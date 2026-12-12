// Adds a machine or network to Tailscale and follows its resource operation.
'use client';

import { useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import { Button } from '@/components/ui/button';
import type { components } from '@/api/schema';

type Detail = components['schemas']['ResourceDetail'];
type Operation = components['schemas']['OperationView'];
type Target = 'machine' | 'network';
type State = { kind: 'loading' | 'idle' | 'pending' | 'success' | 'failure'; message?: string };
const client = createNephosClient({ baseUrl: '' });

function message(error: unknown, fallback: string): string {
  return typeof error === 'object' && error !== null && 'error' in error && typeof error.error === 'string'
    ? error.error : fallback;
}

async function findNode(projectId: string, target: Target, targetId: string): Promise<Detail | null> {
  const list = await client.GET('/api/projects/{id}/{kind}', { params: { path: { id: projectId, kind: 'tsnode' } } });
  if (!list.data) throw new Error(message(list.error, 'Could not load Tailscale status.'));
  const nodes = await Promise.all(list.data.map(async (node) => {
    const result = await client.GET('/api/projects/{id}/{kind}/{resource_id}', {
      params: { path: { id: projectId, kind: 'tsnode', resource_id: node.id } },
    });
    if (!result.data) throw new Error(message(result.error, 'Could not load Tailscale status.'));
    return result.data;
  }));
  return nodes.find((node) => {
    const spec = node.spec as { node_type?: string; vm_id?: string; vpc_id?: string } | null;
    return spec?.node_type === target && (target === 'machine' ? spec.vm_id : spec.vpc_id) === targetId;
  }) ?? null;
}

function status(node: Detail, operation: Operation | null): State {
  if (node.deleting_at) return { kind: 'pending', message: 'Removing Tailscale access…' };
  if (node.phase === 'error' || operation?.status === 'failed' || operation?.status === 'cancelled') {
    return { kind: 'failure', message: node.error_reason || operation?.error_message || 'Tailscale setup failed.' };
  }
  if (node.phase === 'ready' && (!operation || operation.status === 'succeeded')) return { kind: 'success' };
  return { kind: 'pending', message: 'Adding to Tailscale…' };
}

export function TailscaleButton({ projectId, targetId, target, disabled = false }: {
  projectId: string; targetId: string; target: Target; disabled?: boolean;
}) {
  const [state, setState] = useState<State>({ kind: 'loading' });
  const [version, setVersion] = useState(0);
  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function refresh() {
      try {
        const node = await findNode(projectId, target, targetId);
        let operation: Operation | null = null;
        if (node?.current_operation_id) {
          const result = await client.GET('/api/operations/{id}', { params: { path: { id: node.current_operation_id } } });
          if (!result.data) throw new Error(message(result.error, 'Could not load Tailscale progress.'));
          operation = result.data;
        }
        const next = node ? status(node, operation) : { kind: 'idle' as const };
        if (live) {
          setState(next);
          if (next.kind === 'pending') timer = setTimeout(refresh, 3000);
        }
      } catch (cause) {
        if (live) setState({ kind: 'failure', message: cause instanceof Error ? cause.message : 'Could not load Tailscale status.' });
      }
    }
    void refresh();
    return () => { live = false; if (timer) clearTimeout(timer); };
  }, [projectId, targetId, target, version]);

  async function add() {
    if (state.kind !== 'idle' || disabled) return;
    setState({ kind: 'pending', message: 'Adding to Tailscale…' });
    try {
      const result = await client.POST('/api/projects/{id}/{kind}', {
        params: { path: { id: projectId, kind: 'tsnode' } },
        body: { spec: target === 'machine' ? { node_type: 'machine', vm_id: targetId } : { node_type: 'network', vpc_id: targetId } },
      });
      if (!result.data) throw new Error(message(result.error, 'Could not add to Tailscale.'));
      setVersion((value) => value + 1);
    } catch (cause) {
      setState({ kind: 'failure', message: cause instanceof Error ? cause.message : 'Could not add to Tailscale.' });
    }
  }

  const label = target === 'machine' ? 'Add this machine' : 'Add this network';
  return <div className="flex flex-wrap items-center gap-2">
    <Button size="sm" variant="secondary" isDisabled={disabled || state.kind !== 'idle'} isPending={state.kind === 'pending'} onPress={() => void add()}>{label}</Button>
    <span role={state.kind === 'failure' ? 'alert' : 'status'} className="text-sm text-fg-secondary">
      {state.kind === 'loading' ? 'Checking Tailscale…' : state.kind === 'success' ? 'Added to Tailscale' : state.message}
    </span>
    {state.kind === 'failure' ? <Button size="sm" variant="secondary" onPress={() => { setState({ kind: 'loading' }); setVersion((value) => value + 1); }}>Check status</Button> : null}
  </div>;
}
