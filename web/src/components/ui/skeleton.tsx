import { cn } from './cn';

/** Loading placeholder block. Decorative: pair it with a labelled busy region. */
export function Skeleton({ className }: { className?: string }) {
  return (
    <div
      aria-hidden="true"
      className={cn(
        'h-4 rounded-sm bg-layer-3 motion-safe:animate-[ui-pulse_1.6s_ease-in-out_infinite]',
        className,
      )}
    />
  );
}

/** Skeleton rows while a list loads (a spinner is only for a working button). */
export function SkeletonRows({ rows = 5, label = 'Loading' }: { rows?: number; label?: string }) {
  return (
    <div role="status" aria-busy="true" aria-label={label} className="flex flex-col gap-3">
      {Array.from({ length: rows }, (_, index) => (
        <Skeleton key={index} className="h-5 w-full" />
      ))}
    </div>
  );
}
