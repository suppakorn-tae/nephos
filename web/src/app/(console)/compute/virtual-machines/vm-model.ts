// Pure helpers: phase and power to a status badge, operation steps to progress steps, elapsed time, spec fields.

import type { Status } from '@/components/ui/badge';
import type { Step } from '@/components/ui/step-progress';
import type { OperationView, ResourceView } from './vm-api';

export interface VmStatusView {
  readonly status: Status;
  readonly label: string;
}

/** Reads `desired_power` out of the kind-specific spec, which the API leaves free-form. */
export function desiredPowerOf(spec: unknown): 'running' | 'stopped' | 'restarting' | null {
  if (typeof spec !== 'object' || spec === null) return null;
  const value = (spec as Record<string, unknown>).desired_power;
  return value === 'running' || value === 'stopped' || value === 'restarting' ? value : null;
}

/**
 * Status of a Virtual Machine from its lifecycle phase (VM-03) and, when the
 * detail is loaded, the power the user asked for (VM-07).
 */
export function statusOf(vm: Pick<ResourceView, 'phase'>, spec?: unknown): VmStatusView {
  const power = desiredPowerOf(spec);
  switch (vm.phase) {
    case 'ready':
      if (power === 'stopped') return { status: 'stopped', label: 'Stopped' };
      if (power === 'restarting') return { status: 'starting', label: 'Restarting' };
      return { status: 'running', label: spec === undefined ? 'Ready' : 'Running' };
    case 'error':
      return { status: 'failed', label: 'Failed' };
    case 'deleting':
      return { status: 'starting', label: 'Deleting' };
    case 'updating':
      return { status: 'starting', label: 'Updating' };
    case 'provisioning':
      return { status: 'starting', label: 'Provisioning' };
    default:
      return { status: 'starting', label: 'Pending' };
  }
}

/** Whether something is still in flight, so the page expects more events. */
export function isBusy(phase: string): boolean {
  return phase === 'pending' || phase === 'provisioning' || phase === 'updating' || phase === 'deleting';
}

/** "74 s", "2 min 5 s", "1 h 3 min". */
export function formatElapsed(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  if (total < 60) return `${total} s`;
  const minutes = Math.floor(total / 60);
  if (minutes < 60) return `${minutes} min ${total % 60} s`;
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

/** "clone_disk" to "Clone disk". */
export function stepLabel(name: string): string {
  const text = name.replace(/[_-]+/g, ' ').trim();
  return text.charAt(0).toUpperCase() + text.slice(1);
}

/**
 * Steps for `StepProgress`: running while `outcome` is null, with the elapsed
 * time against `now` (UX-02). A failed step carries the next-step hint.
 */
export function stepsOf(operation: OperationView, now: number): Step[] {
  return [...operation.steps]
    .sort((a, b) => a.seq - b.seq)
    .map((step) => {
      const started = Date.parse(step.started_at);
      const finished = step.finished_at ? Date.parse(step.finished_at) : now;
      const elapsed = Number.isNaN(started) ? '' : formatElapsed(finished - started);
      const state = step.outcome == null ? 'running' : step.outcome === 'failed' ? 'failed' : 'done';
      const detail =
        state === 'failed'
          ? [elapsed, operation.error_hint].filter(Boolean).join(' · ')
          : step.outcome === 'skipped'
            ? 'Skipped'
            : elapsed;
      return { id: String(step.seq), label: stepLabel(step.name), state, detail };
    });
}

/** Total time the operation took, or has taken so far. */
export function operationElapsed(operation: OperationView, now: number): string {
  const started = Date.parse(operation.created_at);
  if (Number.isNaN(started)) return '';
  const end = operation.finished_at ? Date.parse(operation.finished_at) : now;
  return formatElapsed(end - started);
}

/** A number field of the spec, formatted in binary units. */
export function specNumber(spec: unknown, key: string): number | null {
  if (typeof spec !== 'object' || spec === null) return null;
  const value = (spec as Record<string, unknown>)[key];
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

export function specText(spec: unknown, key: string): string | null {
  if (typeof spec !== 'object' || spec === null) return null;
  const value = (spec as Record<string, unknown>)[key];
  return typeof value === 'string' && value ? value : null;
}

/** Remembers the operation a page started so a reload still shows its steps. */
const OPERATION_KEY = (vmId: string) => `nephos.vm.${vmId}.operation`;

export function rememberOperation(vmId: string, operationId: string | null): void {
  if (!operationId || typeof sessionStorage === 'undefined') return;
  try {
    sessionStorage.setItem(OPERATION_KEY(vmId), operationId);
  } catch {
    /* storage may be blocked; the steps then show until reload */
  }
}

export function recalledOperation(vmId: string): string | null {
  if (typeof sessionStorage === 'undefined') return null;
  try {
    return sessionStorage.getItem(OPERATION_KEY(vmId));
  } catch {
    return null;
  }
}
