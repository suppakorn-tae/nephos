'use client';

import { Button as AriaButton, type ButtonProps as AriaButtonProps } from 'react-aria-components';
import type { ReactNode } from 'react';
import { cn, focusRing } from './cn';
import { SpinnerIcon } from './icons';
import { Tooltip, TooltipTrigger } from './tooltip';

export type ButtonVariant = 'primary' | 'secondary' | 'tertiary' | 'ghost' | 'danger';
export type ButtonSize = 'sm' | 'md';

const VARIANTS: Record<ButtonVariant, string> = {
  primary:
    'bg-(--ui-btn) text-(color:--ui-btn-fg) data-[hovered]:bg-(--ui-btn-hover) data-[pressed]:bg-(--ui-btn-hover)',
  secondary:
    'border border-border-strong bg-layer text-fg data-[hovered]:bg-hover data-[pressed]:bg-layer-3',
  tertiary:
    'border border-accent-text text-accent-text data-[hovered]:bg-accent-soft data-[pressed]:bg-accent-soft',
  ghost:
    'text-fg-secondary data-[hovered]:bg-hover data-[hovered]:text-fg data-[pressed]:bg-layer-3',
  danger:
    'bg-(--ui-danger-btn) text-(color:--ui-btn-fg) data-[hovered]:bg-(--ui-danger-btn-hover) data-[pressed]:bg-(--ui-danger-btn-hover)',
};

const SIZES: Record<ButtonSize, string> = {
  sm: 'h-8 gap-1.5 px-3 text-sm',
  md: 'h-10 gap-2 px-4 text-sm',
};

/** Square, no horizontal padding. */
const ICON_SIZES: Record<ButtonSize, string> = { sm: 'size-8 text-sm', md: 'size-10 text-sm' };

export interface ButtonProps extends Omit<AriaButtonProps, 'className'> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  /** Square icon button (use `IconButton`, which also requires a label). */
  iconOnly?: boolean;
  className?: string;
}

/**
 * Text button. `isPending` shows the spinner inside the button and keeps it
 * from firing again (the only place a spinner is allowed: hi-fi Foundations).
 */
export function Button({
  variant = 'secondary',
  size = 'md',
  iconOnly = false,
  className,
  children,
  ...props
}: ButtonProps) {
  return (
    <AriaButton
      {...props}
      className={cn(
        'inline-flex shrink-0 cursor-pointer items-center justify-center rounded-sm font-medium whitespace-nowrap',
        'motion-safe:transition-colors motion-safe:duration-100',
        'data-[disabled]:cursor-not-allowed data-[disabled]:border-transparent data-[disabled]:bg-layer-3 data-[disabled]:text-fg-muted',
        focusRing,
        VARIANTS[variant],
        iconOnly ? ICON_SIZES[size] : SIZES[size],
        className,
      )}
    >
      {(renderProps) => (
        <>
          {renderProps.isPending ? <SpinnerIcon /> : null}
          {typeof children === 'function' ? children(renderProps) : children}
        </>
      )}
    </AriaButton>
  );
}

export interface IconButtonProps extends Omit<ButtonProps, 'children' | 'aria-label'> {
  /** Required: the accessible name, also shown as the tooltip. */
  'aria-label': string;
  /** Keyboard shortcut hint appended to the tooltip, e.g. "R". */
  shortcut?: string;
  /** Hide the tooltip (for a trigger that already has one, such as a menu button). */
  noTooltip?: boolean;
  children: ReactNode;
}

/** Icon-only button: always has an `aria-label` and a tooltip (hover and focus). */
export function IconButton({
  'aria-label': label,
  shortcut,
  noTooltip,
  variant = 'ghost',
  size = 'md',
  className,
  children,
  ...props
}: IconButtonProps) {
  const button = (
    <Button
      {...props}
      aria-label={label}
      variant={variant}
      size={size}
      iconOnly
      className={className}
    >
      {children}
    </Button>
  );
  if (noTooltip) return button;
  return (
    <TooltipTrigger delay={400}>
      {button}
      <Tooltip>{shortcut ? `${label} (${shortcut})` : label}</Tooltip>
    </TooltipTrigger>
  );
}
