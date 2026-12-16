// Reads the free-form `steps` JSON of an update run defensively and maps each step state to a tone and label.

import type { components } from '@/api/schema';

export type UpdateRun = components['schemas']['UpdateRunView'];

export type Tone = 'muted' | 'accent' | 'success' | 'danger' | 'warning';

export interface StateStyle {
  label: string;
  tone: Tone;
  /** Accent states are in progress: they show a spinner. */
  spinner: boolean;
}

const STATES: Record<string, StateStyle> = {
  pending: { label: 'Pending', tone: 'muted', spinner: false },
  running: { label: 'Running', tone: 'accent', spinner: true },
  updating: { label: 'Updating', tone: 'accent', spinner: true },
  rebuilding: { label: 'Rebuilding', tone: 'accent', spinner: true },
  handed_off: { label: 'Handed off', tone: 'accent', spinner: true },
  passed: { label: 'Passed', tone: 'success', spinner: false },
  failed: { label: 'Failed', tone: 'danger', spinner: false },
  timed_out: { label: 'Timed out', tone: 'danger', spinner: false },
  stopped: { label: 'Stopped', tone: 'danger', spinner: false },
  skipped: { label: 'Skipped', tone: 'warning', spinner: false },
};

const PENDING: StateStyle = { label: 'Pending', tone: 'muted', spinner: false };

/** Unknown or missing states render as pending. */
export function styleOf(state: unknown): StateStyle {
  return (typeof state === 'string' ? STATES[state] : undefined) ?? PENDING;
}

type Rec = Record<string, unknown>;

function rec(value: unknown): Rec {
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as Rec) : {};
}

function text(value: unknown): string | undefined {
  return typeof value === 'string' && value !== '' ? value : undefined;
}

export interface Check {
  key: string;
  label: string;
  state: string;
  detail?: string;
}

const CHECKS: [string, string][] = [
  ['hosts', 'Hosts reachable'],
  ['disk', 'Disk space'],
  ['protocol', 'Protocol compatible'],
  ['backup', 'Database backup'],
];

export interface HostRow {
  id: string;
  name: string;
  from?: string;
  to?: string;
  state: string;
}

export interface VpcRow {
  id: string;
  name: string;
  from?: string;
  to?: string;
  state: string;
}

/** `local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst` -> `debian-13-standard_13.1-2`. */
export function shortTemplate(volume: string | undefined): string | undefined {
  if (!volume) return undefined;
  return volume.replace(/^.*vztmpl\//, '').replace(/_amd64\.tar\.zst$/, '');
}

export interface RunModel {
  checks: Check[];
  preflight: string;
  agents: { state: string; detail?: string; hosts: HostRow[] };
  panel: { state: string; detail?: string; from?: string };
  gateways: { state: string; detail?: string; available: boolean; vpcs: VpcRow[] };
  error?: string;
  finished: boolean;
  failed: boolean;
  /** Stopped, not finished: the run waits for retry, skip or stop. */
  paused: boolean;
  /** Paused at the gateways step (otherwise at agents). */
  pausedAtGateways: boolean;
  /** Stopped by an administrator: finished with the reason. */
  adminStopped: boolean;
}

function preflightState(checks: Check[], runState: string): string {
  if (checks.some((c) => c.state === 'failed')) return 'failed';
  if (checks.every((c) => c.state === 'passed')) return 'passed';
  return runState === 'preflight' ? 'running' : 'pending';
}

/** A run is finished once it has a finish time or is in state `done`. */
export function isFinished(run: UpdateRun): boolean {
  return !!run.finished_at || run.state === 'done';
}

export function readRun(run: UpdateRun): RunModel {
  const steps = rec(run.steps);
  const checks = CHECKS.map(([key, label]) => {
    const step = rec(steps[key]);
    const state = typeof step.state === 'string' && STATES[step.state] ? step.state : 'pending';
    return { key, label, state, detail: text(step.detail) };
  });
  const agents = rec(steps.agents);
  const hosts = (Array.isArray(agents.hosts) ? agents.hosts : []).map((raw, i) => {
    const h = rec(raw);
    const id = text(h.id) ?? String(i);
    return { id, name: text(h.name) ?? id, from: text(h.from), to: text(h.to), state: String(h.state ?? 'pending') };
  });
  const panel = rec(steps.panel);
  const gateways = rec(steps.gateways);
  const vpcs = (Array.isArray(gateways.vpcs) ? gateways.vpcs : []).map((raw, i) => {
    const v = rec(raw);
    const id = text(v.id) ?? text(v.vpc_id) ?? String(i);
    return {
      id,
      name: text(v.name) ?? text(v.vpc_id) ?? id,
      from: shortTemplate(text(v.from)),
      to: shortTemplate(text(v.to)),
      state: String(v.state ?? 'pending'),
    };
  });
  const finished = isFinished(run);
  return {
    checks,
    preflight: preflightState(checks, run.state),
    agents: { state: String(agents.state ?? 'pending'), detail: text(agents.detail), hosts },
    panel: { state: String(panel.state ?? 'pending'), detail: text(panel.detail), from: text(panel.from) },
    gateways: {
      state: String(gateways.state ?? 'pending'),
      detail: text(gateways.detail),
      available: steps.gateways !== undefined && steps.gateways !== null,
      vpcs,
    },
    error: text(steps.error),
    finished,
    failed: run.state === 'failed',
    paused: run.state === 'stopped' && !finished,
    pausedAtGateways: run.state === 'stopped' && !finished && gateways.state === 'stopped',
    adminStopped: run.state === 'stopped' && finished,
  };
}
