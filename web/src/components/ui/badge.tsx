import type { ReactNode } from 'react';
import { cn } from './cn';
import {
  SpinnerIcon,
  StatusCheckIcon,
  StatusCrossIcon,
  StatusDisabledIcon,
  StatusHollowIcon,
  StatusWarningIcon,
} from './icons';

export type BadgeTone = 'neutral' | 'info' | 'success' | 'warning' | 'danger';

const TONES: Record<BadgeTone, string> = {
  neutral:
    'bg-(--ui-neutral-bg) text-(color:--ui-neutral) [--ui-status-glyph:var(--ui-neutral-bg)]',
  info: 'bg-(--ui-info-bg) text-(color:--ui-info) [--ui-status-glyph:var(--ui-info-bg)]',
  success:
    'bg-(--ui-success-bg) text-(color:--ui-success) [--ui-status-glyph:var(--ui-success-bg)]',
  warning:
    'bg-(--ui-warning-bg) text-(color:--ui-warning) [--ui-status-glyph:var(--ui-warning-bg)]',
  danger: 'bg-(--ui-danger-bg) text-(color:--ui-danger) [--ui-status-glyph:var(--ui-danger-bg)]',
};

/** Small label/tag. Colour is never the only signal: the text says it. */
export function Badge({
  tone = 'neutral',
  icon,
  children,
  className,
}: {
  tone?: BadgeTone;
  icon?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1.5 rounded-sm px-2 py-0.5 text-xs leading-4 font-medium whitespace-nowrap',
        TONES[tone],
        className,
      )}
    >
      {icon}
      {children}
    </span>
  );
}

/** Resource states used across the console. */
export type Status = 'running' | 'stopped' | 'starting' | 'attention' | 'failed' | 'disabled';

const STATUSES: Record<Status, { label: string; tone: BadgeTone; icon: ReactNode }> = {
  running: { label: 'Running', tone: 'success', icon: <StatusCheckIcon /> },
  stopped: { label: 'Stopped', tone: 'neutral', icon: <StatusHollowIcon /> },
  starting: { label: 'Starting', tone: 'info', icon: <SpinnerIcon /> },
  attention: { label: 'Needs attention', tone: 'warning', icon: <StatusWarningIcon /> },
  failed: { label: 'Failed', tone: 'danger', icon: <StatusCrossIcon /> },
  disabled: { label: 'Disabled', tone: 'neutral', icon: <StatusDisabledIcon /> },
};

/**
 * Status = shape + colour + word (WCAG 1.4.1): filled check, hollow circle,
 * spinner arc, triangle, filled cross, struck circle.
 */
export function StatusBadge({ status, label }: { status: Status; label?: string }) {
  const { label: defaultLabel, tone, icon } = STATUSES[status];
  return (
    <Badge tone={tone} icon={icon}>
      {label ?? defaultLabel}
    </Badge>
  );
}
