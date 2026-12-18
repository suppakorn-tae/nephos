// Exit node switch and priority field of the host edit panel (NET-04).
'use client';

import { Switch } from 'react-aria-components';
import { TextField } from '@/components/ui/text-field';

/** The highest priority the API accepts; the lowest priority is the primary exit node. */
export const MAX_EXIT_PRIORITY = 254;

/** The priority typed in the field, or `null` when it is not a whole number from 0 through 254. */
export function parseExitPriority(text: string): number | null {
  const value = Number(text);
  return text.trim() !== '' && Number.isInteger(value) && value >= 0 && value <= MAX_EXIT_PRIORITY
    ? value
    : null;
}

export function ExitNodeFields({ id, enabled, onEnabledChange, priority, onPriorityChange, isDisabled }: {
  id: string; enabled: boolean; onEnabledChange: (enabled: boolean) => void;
  priority: string; onPriorityChange: (priority: string) => void; isDisabled: boolean;
}) {
  const invalid = enabled && parseExitPriority(priority) === null;
  return (
    <div className="grid gap-2 border-t border-border pt-4">
      <Switch isSelected={enabled} onChange={onEnabledChange} aria-label="Use as an exit node"
        aria-describedby={`${id}-exit`} isDisabled={isDisabled}
        className="group flex w-fit items-center gap-3 rounded-sm font-medium text-fg outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-4 data-[focus-visible]:outline-(--ui-btn) data-[disabled]:opacity-50">
        <span aria-hidden="true"
          className="flex h-6 w-11 items-center rounded-full border border-border-strong bg-layer-3 px-0.5 group-data-[selected]:border-transparent group-data-[selected]:bg-(--ui-btn)">
          <span className="size-4 rounded-full bg-fg-muted group-data-[selected]:translate-x-5 group-data-[selected]:bg-white" />
        </span>
        {enabled ? 'Exit node' : 'Not an exit node'}
      </Switch>
      <p id={`${id}-exit`} className="text-fg-muted">
        VPCs send internet traffic out through exit nodes. When no host is marked, every healthy host is one.
      </p>
      {enabled && (
        <TextField label="Exit priority" value={priority} onChange={onPriorityChange} inputMode="numeric"
          description={`From 0 through ${MAX_EXIT_PRIORITY}. The lowest priority is the primary exit node.`}
          isInvalid={invalid} errorMessage={`Enter a whole number from 0 through ${MAX_EXIT_PRIORITY}.`}
          isDisabled={isDisabled} />
      )}
    </div>
  );
}
