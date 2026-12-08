// Shared pieces of the Virtual Machines pages: status badge for a phase, and the error panel.

import { Button } from '@/components/ui/button';
import { StatusBadge } from '@/components/ui/badge';
import { statusOf } from './vm-model';
import type { ApiError } from './vm-api';

export function VmStatusBadge({ phase, spec }: { phase: string; spec?: unknown }) {
  const { status, label } = statusOf({ phase }, spec);
  return <StatusBadge status={status} label={label} />;
}

/** What failed and what to do next (UX-03); never a bare "error". */
export function ReasonPanel({
  title,
  reason,
  hint,
}: {
  title: string;
  reason: string | null | undefined;
  hint: string | null | undefined;
}) {
  return (
    <div role="alert" className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3">
      <p className="text-sm font-medium text-fg">{title}</p>
      {reason ? <p className="text-sm text-fg-secondary">{reason}</p> : null}
      {hint ? (
        <p className="text-sm text-fg-secondary">
          <span className="font-medium text-fg">What to do next: </span>
          {hint}
        </p>
      ) : null}
    </div>
  );
}

export function LoadError({ error, onRetry }: { error: ApiError; onRetry: () => void }) {
  return (
    <div role="alert" className="flex flex-col gap-2 rounded-sm border border-border bg-layer-2 px-4 py-3">
      <p className="text-sm font-medium text-fg">The page could not be loaded</p>
      <p className="text-sm text-fg-secondary">{error.message}</p>
      <div>
        <Button variant="secondary" size="sm" onPress={onRetry}>
          Try again
        </Button>
      </div>
    </div>
  );
}
