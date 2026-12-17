// Virtual Machine detail: overview, live step progress with elapsed time, power actions, delete, error reason.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import Link from 'next/link';
import { useParams } from 'next/navigation';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { StepProgress } from '@/components/ui/step-progress';
import { Time } from '@/components/ui/time';
import { toast } from '@/components/ui/toast';
import {
  createVmApi,
  type ApiError,
  type DesiredPower,
  type OperationView,
  type ResourceDetail,
  type VmApi,
} from '../vm-api';
import { cn, focusRing } from '@/components/ui/cn';
import {
  desiredPowerOf,
  formatElapsed,
  isBusy,
  operationElapsed,
  specNumber,
  specText,
  statusOf,
  stepsOf,
} from '../vm-model';
import { LoadError, ReasonPanel, VmStatusBadge } from '../vm-status';
import { useLiveRefresh } from '../use-live-refresh';
import { PublicIps } from '../../../networking/pseudo-public-ips/public-ips';
import { Volumes } from '../../../storage/block-volumes/volumes';
import { SnapshotsSection } from '../../../storage/snapshots/snapshots-section';
import { MakePublic } from './make-public';
import { TailscaleButton } from './tailscale';
import { RebuildAction } from './rebuild-action';
import { ResizePanel } from './resize-panel';
import { SecurityGroupsSection } from './security-groups-section';
import { VmAddons } from './vm-addons';
import { VmMetricsPanel } from './vm-metrics-panel';

const defaultApi = createVmApi();

/** Styled like a small secondary button; the console is a link, not an action. */
const CONSOLE_LINK_CLASS =
  'inline-flex h-8 shrink-0 items-center justify-center rounded-sm border border-border-strong bg-layer px-3 text-sm font-medium whitespace-nowrap text-fg hover:bg-hover';

const POWER_COPY: Record<DesiredPower, { done: string; verb: string }> = {
  running: { verb: 'Start', done: 'Starting' },
  stopped: { verb: 'Stop', done: 'Stopping' },
  restarting: { verb: 'Restart', done: 'Restarting' },
};

export function VmDetail({ api = defaultApi }: { api?: VmApi }) {
  const { project } = useProject();
  const projectId = project?.id ?? '';
  const params = useParams<{ vmId: string }>();
  const vmId = params.vmId ?? '';

  const [loading, setLoading] = useState(true);
  const [vm, setVm] = useState<ResourceDetail | null>(null);
  const [operation, setOperation] = useState<OperationView | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [gone, setGone] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const [power, setPower] = useState<DesiredPower | null>(null);
  const [powerNote, setPowerNote] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [resizeOpen, setResizeOpen] = useState(false);
  const operationId = useRef<string | null>(null);
  const vmDeleted = useRef(false);
  /** Ordering guard: only the newest `load` may write state. */
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId || !vmId) {
      setLoading(false);
      return;
    }
    const seq = ++loadSeq.current;
    const result = await api.get(projectId, vmId);
    if (seq !== loadSeq.current) return;
    if (result.error) {
      if (result.error.status === 404 && (vmDeleted.current || operationId.current)) {
        setGone(true);
        setError(null);
      } else {
        setError(result.error);
      }
      setLoading(false);
    } else {
      setVm(result.data);
      setError(null);
      setLoading(false);
    }
    // The action the user just started wins; else the API's newest operation
    // (#182), so steps survive a refresh, a new tab or a visit from the list.
    const id = operationId.current ?? result.data?.current_operation_id ?? null;
    if (id) {
      const op = await api.operation(id);
      if (seq === loadSeq.current && op.data) setOperation(op.data);
    }
  }, [api, projectId, vmId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  // Elapsed time ticks every second while a step is running.
  const running = operation !== null && operation.finished_at == null;
  useEffect(() => {
    if (!running) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [running]);

  async function applyPower(next: DesiredPower) {
    if (!projectId || !vmId) return;
    setPower(next);
    setPowerNote(null);
    const result = await api.setPower(projectId, vmId, next);
    setPower(null);
    if (result.error) {
      // 501: the server has no Virtual Machine spec writer yet (#177).
      if (result.error.status === 501) {
        const message =
          'Power actions are not available yet on this server. This server cannot change power yet.';
        setPowerNote(message);
        toast.info('Power actions are not available yet', message);
      } else {
        setPowerNote(result.error.message);
        toast.error(`${POWER_COPY[next].verb} failed`, result.error.message);
      }
      return;
    }
    operationId.current = result.data.operationId;
    toast.success(`${POWER_COPY[next].done} ${vm?.name ?? 'Virtual Machine'}`);
    await load();
  }

  async function deleteVm() {
    const result = await api.remove(projectId, vmId);
    if (result.error) throw new Error(result.error.message);
    vmDeleted.current = true;
    operationId.current = result.data.operationId;
    await load();
  }

  /** After a 202 the resize runs as an operation; show its steps. */
  function resized(newOperationId: string | null) {
    if (newOperationId) operationId.current = newOperationId;
    void load();
  }

  const phase = vm?.phase ?? '';
  const desired = desiredPowerOf(vm?.spec);
  const actionable = vm !== null && phase === 'ready' && !gone;
  const consoleReady = vm !== null && statusOf({ phase: vm.phase }, vm.spec).status === 'running';
  const failedOperation = operation?.status === 'failed' ? operation : null;
  const reason = vm?.error_reason ?? failedOperation?.error_message;
  const hint = vm?.error_hint ?? failedOperation?.error_hint;
  const showError = phase === 'error' || failedOperation !== null;
  const deleting = vm !== null && vm.phase === 'deleting';

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-col gap-1">
        <Link
          href="/compute/virtual-machines"
          className="text-sm text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          ← All Virtual Machines
        </Link>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-3">
            <h1 className="text-2xl font-semibold text-fg">{vm?.name ?? 'Virtual Machine'}</h1>
            {vm ? <VmStatusBadge phase={phase} spec={vm.spec} /> : null}
          </div>
          {vm && !gone ? (
            <div className="flex flex-wrap gap-2" role="group" aria-label="Actions">
              {consoleReady ? (
                <Link
                  href={`/compute/virtual-machines/${vmId}/console`}
                  className={cn(CONSOLE_LINK_CLASS, focusRing)}
                >
                  Console
                </Link>
              ) : (
                <span
                  aria-disabled="true"
                  className={cn(
                    CONSOLE_LINK_CLASS,
                    'cursor-not-allowed border-transparent bg-layer-3 text-fg-muted',
                  )}
                >
                  Console
                </span>
              )}
              <Button
                variant="secondary"
                size="sm"
                isDisabled={!actionable || desired === 'running' || power !== null}
                isPending={power === 'running'}
                onPress={() => void applyPower('running')}
              >
                Start
              </Button>
              <Button
                variant="secondary"
                size="sm"
                isDisabled={!actionable || desired === 'stopped' || power !== null}
                isPending={power === 'stopped'}
                onPress={() => void applyPower('stopped')}
              >
                Stop
              </Button>
              <Button
                variant="secondary"
                size="sm"
                isDisabled={!actionable || desired !== 'running' || power !== null}
                isPending={power === 'restarting'}
                onPress={() => void applyPower('restarting')}
              >
                Restart
              </Button>
              <Button
                variant="secondary"
                size="sm"
                isDisabled={!actionable}
                onPress={() => setResizeOpen(true)}
              >
                Resize
              </Button>
              <RebuildAction vm={vm} projectId={projectId} busy={!actionable} onRebuilt={resized} />
              {project && vm.project_id === project.id ? <TailscaleButton key={`${project.id}:${vm.id}`} projectId={project.id} targetId={vm.id} target="machine" disabled={!actionable || vm.id !== vmId} /> : null}
              {project && vm.project_id === project.id ? (
                <MakePublic
                  key={vm.id}
                  projectId={project.id}
                  projectName={project.name}
                  machineId={vm.id}
                  machineName={vm.name}
                  disabled={!actionable || vm.id !== vmId}
                />
              ) : null}
              <Button
                variant="danger"
                size="sm"
                isDisabled={deleting}
                onPress={() => setConfirmDelete(true)}
              >
                Delete
              </Button>
            </div>
          ) : null}
        </div>
      </div>

      {powerNote ? (
        <p role="status" className="text-sm text-fg-secondary">
          {powerNote}
        </p>
      ) : null}

      {error && error.status === 404 ? (
        <div role="status" className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3">
          <p className="text-sm font-medium text-fg">Virtual Machine not found</p>
          <p className="text-sm text-fg-secondary">
            It does not exist in {project ? `the project ${project.name}` : 'this project'}, or you cannot see it.
            If you opened a shared link, switch to the project that owns it with the project switcher above.
          </p>
          <div>
            <Link href="/compute/virtual-machines" className="text-sm text-accent-text hover:underline">
              Back to Virtual Machines
            </Link>
          </div>
        </div>
      ) : error ? (
        <LoadError error={error} onRetry={() => void load()} />
      ) : null}
      {loading && !vm && !error ? <p className="text-sm text-fg-secondary">Loading…</p> : null}

      {gone ? (
        <div role="status" className="rounded-sm border border-border bg-layer-2 px-4 py-3 text-sm text-fg-secondary">
          This Virtual Machine has been deleted.{' '}
          <Link href="/compute/virtual-machines" className="text-accent-text hover:underline">
            Back to the list
          </Link>
        </div>
      ) : null}

      {showError ? (
        <ReasonPanel
          title={failedOperation ? `${failedOperation.action} failed` : 'This Virtual Machine has a problem'}
          reason={reason}
          hint={hint}
        />
      ) : null}

      {operation ? (
        <section aria-labelledby="steps-heading" className="flex flex-col gap-3">
          <h2 id="steps-heading" className="text-base font-semibold text-fg">
            Progress
          </h2>
          <StepProgress
            label={`${operation.action} ${operation.resource_name}`}
            steps={stepsOf(operation, now)}
          />
          <p className="text-xs text-fg-muted">
            {operation.finished_at ? 'Took' : 'Elapsed'} {operationElapsed(operation, now)}
            {!operation.finished_at && operation.typical_seconds != null
              ? ` · Usually about ${formatElapsed(operation.typical_seconds * 1000)}`
              : null}
          </p>
        </section>
      ) : vm && isBusy(phase) ? (
        <p role="status" className="text-sm text-fg-secondary">
          Live steps are not available in this view yet. Check the status and the overview below for where this Virtual Machine is.
        </p>
      ) : null}

      {vm && !gone ? (
        <>
          <Overview vm={vm} />
          <VmAddons key={`addons:${projectId}:${vmId}`} projectId={projectId} vmId={vmId} />
          <SecurityGroupsSection key={`secgroups:${projectId}:${vmId}`} projectId={projectId} vmId={vmId} />
          <VmMetricsPanel projectId={projectId} vmId={vmId} />
          {projectId && vm.project_id === projectId && vm.id === vmId && !error ? (
            <PublicIps key={`public-ips:${projectId}:${vmId}`} projectId={projectId} machineId={vmId}
              canEdit={!deleting && !vm.deleting_at} />
          ) : null}
          <Volumes machineId={vmId} />
          {projectId && vm.project_id === projectId && vm.id === vmId ? (
            <SnapshotsSection
              key={`${projectId}:${vmId}`}
              projectId={projectId}
              vmId={vmId}
              canEdit={actionable}
              running={consoleReady}
            />
          ) : null}
        </>
      ) : null}

      {vm ? (
        <ResizePanel vm={vm} open={resizeOpen} onOpenChange={setResizeOpen} onApplied={resized} />
      ) : null}

      {vm ? (
        <ConfirmDialog
          isOpen={confirmDelete}
          onOpenChange={setConfirmDelete}
          title={`Delete ${vm.name}?`}
          tone="danger"
          confirmName={vm.name}
          confirmLabel="Delete"
          description="This removes the Virtual Machine, its disk and its address. Anything stored only on it is lost."
          onConfirm={deleteVm}
        />
      ) : null}
    </div>
  );
}

function Overview({ vm }: { vm: ResourceDetail }) {
  const vcpu = specNumber(vm.spec, 'vcpu');
  const memory = specNumber(vm.spec, 'memory_mib');
  const disk = specNumber(vm.spec, 'boot_disk_gib');
  const user = specText(vm.spec, 'login_user');
  const items: [string, React.ReactNode][] = [
    ['Status', <VmStatusBadge key="s" phase={vm.phase} spec={vm.spec} />],
    ['vCPUs', vcpu ?? '—'],
    ['Memory', memory === null ? '—' : `${memory} MiB`],
    ['Boot disk', disk === null ? '—' : `${disk} GiB`],
    ['Login user', user ?? '—'],
    ['Created', <Time key="c" value={vm.created_at} />],
    ['Updated', <Time key="u" value={vm.updated_at} relative />],
  ];
  return (
    <section aria-labelledby="overview-heading" className="flex flex-col gap-3">
      <h2 id="overview-heading" className="text-base font-semibold text-fg">
        Overview
      </h2>
      <dl className="grid max-w-xl grid-cols-[10rem_1fr] gap-x-4 gap-y-2 text-sm">
        {items.map(([term, value]) => (
          <div key={term} className="contents">
            <dt className="text-fg-secondary">{term}</dt>
            <dd className="text-fg">{value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}
