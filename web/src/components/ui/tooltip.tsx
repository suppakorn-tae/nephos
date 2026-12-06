'use client';

import {
  OverlayArrow,
  Tooltip as AriaTooltip,
  TooltipTrigger,
  type TooltipProps as AriaTooltipProps,
} from 'react-aria-components';
import type { ReactNode } from 'react';
import { cn } from './cn';

export interface TooltipProps extends Omit<AriaTooltipProps, 'children'> {
  children: ReactNode;
}

/** Dark, compact tooltip. Use inside a `TooltipTrigger` (see `IconButton`). */
export function Tooltip({ children, className, offset = 6, ...props }: TooltipProps) {
  return (
    <AriaTooltip
      {...props}
      offset={offset}
      className={cn(
        'max-w-64 rounded-sm bg-[#121619] px-2 py-1 text-xs leading-4 text-white shadow-(--ui-shadow)',
        'data-[entering]:opacity-0 motion-safe:transition-opacity',
        typeof className === 'string' ? className : undefined,
      )}
    >
      <OverlayArrow>
        <svg width={8} height={8} viewBox="0 0 8 8" className="fill-[#121619]" aria-hidden="true">
          <path d="M0 0 4 4 8 0z" />
        </svg>
      </OverlayArrow>
      {children}
    </AriaTooltip>
  );
}

export { TooltipTrigger };
