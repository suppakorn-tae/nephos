'use client';

import { ProgressBar } from 'react-aria-components';
import { cn } from './cn';
import { CheckIcon, SpinnerIcon, StatusCrossIcon } from './icons';

export type StepState = 'pending' | 'running' | 'done' | 'failed';

export interface Step {
  id: string;
  label: string;
  state: StepState;
  /** Extra line under the step: elapsed time, or what to do next on failure (UX-03). */
  detail?: string;
}

const STATE_WORD: Record<StepState, string> = {
  pending: 'waiting',
  running: 'in progress',
  done: 'done',
  failed: 'failed',
};

/**
 * Real steps for a long action, never only a spinner (UX-02). Drive it from
 * the job's status: it re-renders as each step changes, and a polite live
 * region announces the step that is running (or the one that failed).
 */
export function StepProgress({ steps, label }: { steps: Step[]; label: string }) {
  const done = steps.filter((step) => step.state === 'done').length;
  const active = steps.find((step) => step.state === 'running' || step.state === 'failed');
  const announcement = active
    ? `Step ${steps.indexOf(active) + 1} of ${steps.length}, ${active.label}: ${STATE_WORD[active.state]}`
    : done === steps.length && steps.length > 0
      ? 'All steps done'
      : '';

  return (
    <div className="flex flex-col gap-3">
      <ProgressBar
        aria-label={label}
        value={done}
        minValue={0}
        maxValue={Math.max(steps.length, 1)}
        valueLabel={`${done} of ${steps.length} steps done`}
      >
        {({ percentage }) => (
          <div className="flex flex-col gap-1.5">
            <div className="flex justify-between text-xs">
              <span className="font-medium text-fg-secondary">{label}</span>
              <span className="text-fg-muted tabular-nums">{`${done} of ${steps.length}`}</span>
            </div>
            <div className="h-1 w-full overflow-hidden rounded-full bg-layer-3">
              <div
                className={cn(
                  'h-full rounded-full motion-safe:transition-[width]',
                  steps.some((step) => step.state === 'failed')
                    ? 'bg-(--ui-danger)'
                    : 'bg-(--ui-btn)',
                )}
                style={{ width: `${percentage}%` }}
              />
            </div>
          </div>
        )}
      </ProgressBar>
      <ol className="flex flex-col gap-2">
        {steps.map((step) => (
          <li
            key={step.id}
            aria-current={step.state === 'running' ? 'step' : undefined}
            className="flex items-start gap-3 text-sm"
          >
            <span className="mt-0.5 flex size-4 shrink-0 items-center justify-center">
              {step.state === 'done' ? <CheckIcon className="text-(--ui-success)" /> : null}
              {step.state === 'running' ? <SpinnerIcon className="text-(--ui-btn)" /> : null}
              {step.state === 'failed' ? (
                <StatusCrossIcon className="text-(--ui-danger) [--ui-status-glyph:var(--layer)]" />
              ) : null}
              {step.state === 'pending' ? (
                <span className="size-2 rounded-full border border-border-strong" />
              ) : null}
            </span>
            <span className="flex flex-col">
              <span
                className={cn(
                  step.state === 'pending' ? 'text-fg-muted' : 'text-fg',
                  step.state === 'running' && 'font-medium',
                )}
              >
                {step.label}
                {/* Text alternative for the shape: state is never icon-only. */}
                <span className="sr-only">{`, ${STATE_WORD[step.state]}`}</span>
              </span>
              {step.detail ? (
                <span
                  className={cn(
                    'text-xs',
                    step.state === 'failed' ? 'text-(--ui-danger)' : 'text-fg-muted',
                  )}
                >
                  {step.detail}
                </span>
              ) : null}
            </span>
          </li>
        ))}
      </ol>
      <p role="status" aria-live="polite" className="sr-only">
        {announcement}
      </p>
    </div>
  );
}
