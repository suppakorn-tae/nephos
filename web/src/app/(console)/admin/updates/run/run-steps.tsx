// The stepper pieces of the update run view: status marks, the four checks, the host and VPC tables.

import type { ReactNode } from 'react';
import { SpinnerIcon, StatusCheckIcon, StatusCrossIcon, StatusHollowIcon, StatusWarningIcon } from '@/components/ui/icons';
import { styleOf, type RunModel, type Tone } from './run-model';

const TONE_CLASS: Record<Tone, string> = {
  muted: 'text-fg-muted',
  accent: 'text-accent-text',
  success: 'text-(color:--ui-success)',
  danger: 'text-(--ui-danger)',
  warning: 'text-(color:--ui-warning)',
};

function Mark({ tone, spinner }: { tone: Tone; spinner: boolean }) {
  if (spinner) return <SpinnerIcon aria-hidden />;
  if (tone === 'success') return <StatusCheckIcon aria-hidden />;
  if (tone === 'danger') return <StatusCrossIcon aria-hidden />;
  if (tone === 'warning') return <StatusWarningIcon aria-hidden />;
  return <StatusHollowIcon aria-hidden />;
}

/** A state as icon and label; the shape differs by tone, not only the colour. */
export function StateMark({ state, label }: { state: string; label?: string }) {
  const style = styleOf(state);
  return (
    <span data-tone={style.tone} className={`inline-flex items-center gap-1.5 font-medium ${TONE_CLASS[style.tone]}`}>
      <Mark tone={style.tone} spinner={style.spinner} />
      {label ?? style.label}
    </span>
  );
}

export function Step({ title, state, label, children }: { title: string; state: string; label?: string; children?: ReactNode }) {
  return (
    <li className="border-l-2 border-border pb-6 pl-5 last:pb-0" aria-label={title}>
      <div className="flex items-center justify-between gap-4">
        <h2 className="text-base font-semibold">{title}</h2>
        <StateMark state={state} label={label} />
      </div>
      {children ? <div className="mt-2 text-sm text-fg-secondary">{children}</div> : null}
    </li>
  );
}

export function Checks({ checks }: { checks: RunModel['checks'] }) {
  return (
    <ul className="flex flex-col gap-1.5">
      {checks.map((c) => (
        <li key={c.key} className="flex items-center justify-between gap-4">
          <span>
            {c.label}
            {c.detail ? <span className="text-fg-muted"> · {c.detail}</span> : null}
          </span>
          <StateMark state={c.state} />
        </li>
      ))}
    </ul>
  );
}

export function HostTable({ hosts }: { hosts: RunModel['agents']['hosts'] }) {
  if (hosts.length === 0) return <p className="text-fg-muted">No hosts listed yet.</p>;
  return (
    <table className="w-full text-left">
      <thead>
        <tr className="text-xs text-fg-muted">
          <th scope="col" className="py-1 pr-4 font-medium">Host</th>
          <th scope="col" className="py-1 pr-4 font-medium">Version</th>
          <th scope="col" className="py-1 font-medium">State</th>
        </tr>
      </thead>
      <tbody>
        {hosts.map((h) => (
          <tr key={h.id} className="border-t border-border">
            <th scope="row" className="py-1.5 pr-4 font-medium text-fg">{h.name}</th>
            <td className="py-1.5 pr-4 font-mono text-xs">{h.from ?? '?'} → {h.to ?? '?'}</td>
            <td className="py-1.5"><StateMark state={h.state} /></td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

export function VpcTable({ vpcs }: { vpcs: RunModel['gateways']['vpcs'] }) {
  if (vpcs.length === 0) return null;
  return (
    <table className="mt-2 w-full text-left">
      <thead>
        <tr className="text-xs text-fg-muted">
          <th scope="col" className="py-1 pr-4 font-medium">VPC</th>
          <th scope="col" className="py-1 pr-4 font-medium">Template</th>
          <th scope="col" className="py-1 font-medium">State</th>
        </tr>
      </thead>
      <tbody>
        {vpcs.map((v) => (
          <tr key={v.id} className="border-t border-border">
            <th scope="row" className="py-1.5 pr-4 font-medium text-fg">{v.name}</th>
            <td className="py-1.5 pr-4 font-mono text-xs">{v.from ?? '?'} → {v.to ?? '?'}</td>
            <td className="py-1.5"><StateMark state={v.state} /></td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}
