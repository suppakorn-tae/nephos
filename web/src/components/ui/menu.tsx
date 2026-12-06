'use client';

import type { ReactNode } from 'react';
import {
  Header,
  Menu as AriaMenu,
  MenuItem as AriaMenuItem,
  MenuSection as AriaMenuSection,
  MenuTrigger,
  Popover,
  Separator,
  type MenuItemProps as AriaMenuItemProps,
  type MenuProps as AriaMenuProps,
} from 'react-aria-components';
import { Button, IconButton, type ButtonProps } from './button';
import { cn } from './cn';
import { MoreIcon } from './icons';

export { MenuTrigger };

export function Menu<T extends object>(props: Omit<AriaMenuProps<T>, 'className'>) {
  return (
    <Popover className="min-w-44 overflow-auto rounded-sm border border-border-2 bg-layer p-1 shadow-(--ui-shadow) data-[entering]:opacity-0 motion-safe:transition-opacity">
      <AriaMenu {...props} className="max-h-72 outline-none" />
    </Popover>
  );
}

export interface MenuItemProps extends Omit<AriaMenuItemProps, 'className' | 'children'> {
  /** Red text, for Delete and other destructive actions. */
  destructive?: boolean;
  children: ReactNode;
}

export function MenuItem({ destructive, children, ...props }: MenuItemProps) {
  return (
    <AriaMenuItem
      {...props}
      textValue={props.textValue ?? (typeof children === 'string' ? children : undefined)}
      className={cn(
        'flex cursor-pointer items-center gap-2 rounded-sm px-3 py-2 text-sm outline-none',
        destructive ? 'text-(--ui-danger)' : 'text-fg',
        'data-[focused]:bg-hover data-[disabled]:cursor-not-allowed data-[disabled]:text-fg-muted',
        'data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
      )}
    >
      {children}
    </AriaMenuItem>
  );
}

export function MenuSeparator() {
  return <Separator className="mx-1 my-1 h-px bg-border" />;
}

export function MenuSection({ title, children }: { title: string; children: ReactNode }) {
  return (
    <AriaMenuSection>
      <Header className="px-3 py-1 text-xs font-medium text-fg-muted">{title}</Header>
      {children}
    </AriaMenuSection>
  );
}

/** Text button that opens a menu ("Actions ▾"). */
export function MenuButton<T extends object>({
  label,
  variant = 'secondary',
  children,
  ...menuProps
}: Omit<AriaMenuProps<T>, 'className'> & { label: string; variant?: ButtonProps['variant'] }) {
  return (
    <MenuTrigger>
      <Button variant={variant} aria-haspopup="menu">
        {label}
      </Button>
      <Menu {...(menuProps as AriaMenuProps<T>)}>{children}</Menu>
    </MenuTrigger>
  );
}

/** The row-level "⋮" overflow menu: icon button with an accessible name plus a menu. */
export function OverflowMenu<T extends object>({
  label = 'More actions',
  children,
  ...menuProps
}: Omit<AriaMenuProps<T>, 'className'> & { label?: string }) {
  return (
    <MenuTrigger>
      <IconButton aria-label={label} noTooltip size="sm">
        <MoreIcon />
      </IconButton>
      <Menu {...(menuProps as AriaMenuProps<T>)}>{children}</Menu>
    </MenuTrigger>
  );
}
