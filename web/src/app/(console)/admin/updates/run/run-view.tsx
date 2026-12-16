// The update wizard's run view: a live, step-by-step stepper with retry, skip and stop.

'use client';

import Link from 'next/link';
import { useCallback, useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { isFinished, readRun, styleOf, type UpdateRun } from './run-model';
import { Checks, HostTable, Step, VpcTable } from './run-steps';

const POLL_MS = 3000;
const client = () => createNephosClient({ baseUrl: window.location.origin });

type Action = 'retry' | 'skip' | 'stop';

type Copy = { title: string; confirm: string; text: string };

const GATEWAY_COPY: Record<'retry' | 'skip', Copy> = {
  retry: { title: 'Retry gateway?', confirm: 'Retry gateway', text: 'The updater tries the stopped gateway again.' },
  skip: { title: 'Skip gateways?', confirm: 'Skip gateways', text: 'The remaining gateways stay on their current template, the gateways step ends and the run finishes.' },
};

const COPY: Record<Action, Copy> = {
  retry: { title: 'Retry host?', confirm: 'Retry host', text: 'The updater tries the stopped host again.' },
  skip: { title: 'Skip host?', confirm: 'Skip host', text: 'The host stays on its current version and the run goes on with the next step.' },
  stop: { title: 'Stop the update?', confirm: 'Stop update', text: 'The run ends here. Hosts that are not updated yet stay on their current version.' },
};

export function RunView({ initialRun }: { initialRun: UpdateRun | null }) {
  const [run, setRun] = useState<UpdateRun | null>(initialRun);
  const [reconnecting, setReconnecting] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [action, setAction] = useState<Action | null>(null);
  const runId = run?.id;
  const finished = run ? isFinished(run) : false;

  const refresh = useCallback(async () => {
    if (!runId) return;
    try {
      const { data } = await client().GET('/api/admin/updates/runs/{id}', { params: { path: { id: runId } } });
      if (!data) throw new Error('poll failed');
      setRun(data);
      setReconnecting(false);
    } catch {
      // The panel restarts during a run: keep the last data and try again.
      setReconnecting(true);
    }
  }, [runId]);

  useEffect(() => {
    if (!runId || finished) return;
    const timer = setInterval(() => void refresh(), POLL_MS);
    return () => clearInterval(timer);
  }, [runId, finished, refresh]);

  async function perform(kind: Action) {
    if (!runId) return;
    setNotice(null);
    try {
      const { data, response } = await client().POST(`/api/admin/updates/runs/{id}/${kind}`, {
        params: { path: { id: runId } },
      });
      if (data) {
        setRun(data);
        return;
      }
      setNotice(
        response.status === 409
          ? 'The run is no longer in a state where this applies. It was refreshed.'
          : `Could not ${kind} the run (status ${response.status}).`,
      );
    } catch {
      setNotice(`Could not ${kind} the run. Check the connection and try again.`);
    }
    await refresh();
  }

  if (!run) {
    return (
      <section className="flex flex-col gap-3">
        <h1 className="text-2xl font-semibold">Update run</h1>
        <p>No update is running</p>
        <Link href="/admin/updates" className="text-accent-text underline">Back to Updates</Link>
      </section>
    );
  }

  const m = readRun(run);
  const unfinishedOk = !m.finished && !m.failed;
  const handedOff = m.panel.state === 'handed_off';
  const stopCopy = handedOff
    ? 'The updater may still finish updating the panel after you stop. Type stop to confirm.'
    : COPY.stop.text;
  const gatewaysRunning = m.gateways.available && m.gateways.state === 'running';
  const gw = m.pausedAtGateways || gatewaysRunning;
  const copy = (a: Action): Copy => (gw && a !== 'stop' ? GATEWAY_COPY[a] : COPY[a]);
  const agentsStyle = styleOf(m.agents.state);
  const gatewaysState = m.gateways.available ? m.gateways.state : 'pending';
  const summaryState = m.failed || m.adminStopped ? 'failed' : m.finished ? 'passed' : 'pending';
  const summaryLabel = m.failed ? 'Failed' : m.adminStopped ? 'Stopped' : m.finished ? 'Succeeded' : 'Not finished';
  const reason = m.error ?? m.agents.detail ?? m.panel.detail;

  return (
    <section className="flex flex-col gap-4">
      <div className="flex items-center justify-between gap-4">
        <h1 className="text-2xl font-semibold">Update to {run.target_version}</h1>
        {reconnecting ? <span role="status" className="text-sm text-fg-muted">Reconnecting…</span> : null}
      </div>
      {notice ? <p role="alert" className="text-(--ui-danger)">{notice}</p> : null}
      {m.paused ? (
        <p role="status" className="text-(color:--ui-warning)">The run is paused{m.error ? `: ${m.error}` : ''}.</p>
      ) : null}
      <ol className="flex flex-col">
        <Step title="Pre-flight" state={m.preflight}>
          <Checks checks={m.checks} />
        </Step>
        <Step title="Agents" state={m.agents.state} label={agentsStyle.label}>
          {m.agents.detail ? <p className="mb-2">{m.agents.detail}</p> : null}
          <HostTable hosts={m.agents.hosts} />
        </Step>
        <Step title="Panel" state={m.panel.state}>
          {m.panel.detail ?? (m.panel.from ? `Updating from ${m.panel.from}.` : null)}
        </Step>
        <Step title="Gateways" state={gatewaysState}>
          {m.gateways.available ? (
            <>
              {m.gateways.detail ? <p>{m.gateways.detail}</p> : null}
              <VpcTable vpcs={m.gateways.vpcs} />
            </>
          ) : 'Pending, not available yet'}
        </Step>
        <Step title="Summary" state={summaryState} label={summaryLabel}>
          {m.failed || m.adminStopped ? (
            <>
              <p>{m.error ?? 'The run stopped.'}</p>
              <p>Start a new update from <Link href="/admin/updates" className="text-accent-text underline">Updates</Link> once the cause is fixed.</p>
            </>
          ) : m.finished ? (
            <p>Updated to {run.target_version}.</p>
          ) : (
            <p>{m.paused ? (m.pausedAtGateways ? 'Retry the gateway, skip gateways, or stop the run.' : 'Retry the host, skip it, or stop the run.') : (reason ?? 'The update is in progress.')}</p>
          )}
        </Step>
      </ol>
      {unfinishedOk ? (
        <div className="flex gap-2">
          {m.paused ? <Button variant="secondary" onPress={() => setAction('retry')}>{copy('retry').confirm}</Button> : null}
          {m.paused || gatewaysRunning ? (
            <Button variant="secondary" onPress={() => setAction('skip')}>{copy('skip').confirm}</Button>
          ) : null}
          <Button variant="danger" onPress={() => setAction('stop')}>Stop</Button>
        </div>
      ) : null}
      <ConfirmDialog
        isOpen={action !== null}
        onOpenChange={(open) => { if (!open) setAction(null); }}
        title={action ? copy(action).title : ''}
        description={action === 'stop' ? stopCopy : action ? copy(action).text : ''}
        confirmLabel={action ? copy(action).confirm : 'Confirm'}
        tone={action === 'stop' ? 'danger' : 'default'}
        confirmName={action === 'stop' && handedOff ? 'stop' : undefined}
        onConfirm={() => (action ? perform(action) : undefined)}
      />
    </section>
  );
}
