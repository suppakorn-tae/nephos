'use client';

import {
  FieldError as AriaFieldError,
  Label as AriaLabel,
  Text,
  type FieldErrorProps,
  type LabelProps,
} from 'react-aria-components';
import { cn } from './cn';

/** Shared look for the text-like controls. Border uses the 3:1 `border-strong` token. */
export const inputBase =
  'h-10 w-full min-w-0 rounded-sm border border-border-strong bg-layer px-3 text-sm text-fg placeholder:text-fg-muted outline-none ' +
  'data-[hovered]:bg-layer-2 data-[focused]:border-focus data-[focused]:outline-2 data-[focused]:-outline-offset-2 data-[focused]:outline-focus ' +
  'data-[invalid]:border-(--ui-danger) data-[disabled]:cursor-not-allowed data-[disabled]:border-border data-[disabled]:bg-layer-3 data-[disabled]:text-fg-muted';

export function Label({ className, ...props }: LabelProps) {
  return (
    <AriaLabel {...props} className={cn('text-xs font-medium text-fg-secondary', className)} />
  );
}

export function Description({ children }: { children: React.ReactNode }) {
  return (
    <Text slot="description" className="text-xs leading-4 text-fg-muted">
      {children}
    </Text>
  );
}

/**
 * Validation message. Says what to do next, not only what failed (UX-03): the
 * caller passes the whole sentence. A leading shape keeps it from being colour-only.
 */
export function FieldError({ className, ...props }: FieldErrorProps) {
  return (
    <AriaFieldError
      {...props}
      className={cn('text-xs leading-4 font-medium text-(--ui-danger)', className as string)}
    />
  );
}
