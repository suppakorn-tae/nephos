'use client';

import type { ReactNode } from 'react';
import {
  Button as AriaButton,
  ComboBox as AriaComboBox,
  Input,
  ListBox,
  ListBoxItem,
  Popover,
  Select as AriaSelect,
  SelectValue,
  Text,
  type ComboBoxProps as AriaComboBoxProps,
  type ListBoxItemProps,
  type SelectProps as AriaSelectProps,
  type ValidationResult,
} from 'react-aria-components';
import { cn, focusRing } from './cn';
import { Description, FieldError, Label, inputBase } from './field';
import { CheckIcon, ChevronDownIcon } from './icons';

/** Option for `Select` and `ComboBox`. `description` is a second muted line ("8 of 48 vCPU free"). */
export function SelectItem({
  description,
  children,
  textValue,
  ...props
}: Omit<ListBoxItemProps, 'className' | 'children'> & {
  description?: string;
  children: ReactNode;
}) {
  return (
    <ListBoxItem
      {...props}
      textValue={textValue ?? (typeof children === 'string' ? children : undefined)}
      className={cn(
        'flex cursor-pointer items-center gap-2 rounded-sm px-3 py-2 text-sm text-fg outline-none',
        'data-[focused]:bg-hover data-[selected]:font-medium',
        'data-[disabled]:cursor-not-allowed data-[disabled]:text-fg-muted',
        'data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
      )}
    >
      {({ isSelected }) => (
        <>
          <span className="flex min-w-0 flex-1 flex-col">
            <Text slot="label" className="truncate">
              {children}
            </Text>
            {description ? (
              <Text slot="description" className="truncate text-xs text-fg-muted">
                {description}
              </Text>
            ) : null}
          </span>
          {isSelected ? <CheckIcon className="shrink-0 text-accent-text" /> : null}
        </>
      )}
    </ListBoxItem>
  );
}

const popoverClass =
  'w-(--trigger-width) min-w-48 overflow-auto rounded-sm border border-border-2 bg-layer p-1 shadow-(--ui-shadow) ' +
  'data-[entering]:opacity-0 motion-safe:transition-opacity';

interface CommonFieldProps {
  label: string;
  description?: string;
  errorMessage?: string | ((validation: ValidationResult) => string);
  className?: string;
}

export interface SelectProps<T extends object>
  extends Omit<AriaSelectProps<T>, 'className' | 'children'>, CommonFieldProps {
  placeholder?: string;
  items?: Iterable<T>;
  children: ReactNode | ((item: T) => ReactNode);
}

/** A custom listbox dropdown (never a native `<select>`). Type to jump, arrows to move, Enter to pick. */
export function Select<T extends object>({
  label,
  description,
  errorMessage,
  className,
  placeholder = 'Select an option',
  items,
  children,
  ...props
}: SelectProps<T>) {
  return (
    <AriaSelect
      {...props}
      placeholder={placeholder}
      className={cn('flex flex-col gap-1.5', className)}
    >
      <Label>{label}</Label>
      <AriaButton
        className={cn(inputBase, 'flex cursor-pointer items-center gap-2 text-left', focusRing)}
      >
        <SelectValue className="flex-1 truncate data-[placeholder]:text-fg-muted" />
        <ChevronDownIcon className="shrink-0 text-fg-secondary" />
      </AriaButton>
      {description ? <Description>{description}</Description> : null}
      <FieldError>{errorMessage}</FieldError>
      <Popover className={popoverClass}>
        <ListBox items={items} className="max-h-72 outline-none">
          {children}
        </ListBox>
      </Popover>
    </AriaSelect>
  );
}

export interface ComboBoxProps<T extends object>
  extends Omit<AriaComboBoxProps<T>, 'className' | 'children'>, CommonFieldProps {
  placeholder?: string;
  children: ReactNode | ((item: T) => ReactNode);
}

/** Type-to-filter select (for long lists such as images and hosts). */
export function ComboBox<T extends object>({
  label,
  description,
  errorMessage,
  className,
  placeholder,
  children,
  items,
  ...props
}: ComboBoxProps<T>) {
  return (
    <AriaComboBox {...props} items={items} className={cn('flex flex-col gap-1.5', className)}>
      <Label>{label}</Label>
      <div className="relative flex">
        <Input placeholder={placeholder} className={cn(inputBase, 'pr-10')} />
        <AriaButton
          className={cn(
            'absolute inset-y-0 right-0 flex w-10 cursor-pointer items-center justify-center text-fg-secondary',
            focusRing,
          )}
        >
          <ChevronDownIcon />
        </AriaButton>
      </div>
      {description ? <Description>{description}</Description> : null}
      <FieldError>{errorMessage}</FieldError>
      <Popover className={popoverClass}>
        <ListBox
          className="max-h-72 outline-none"
          renderEmptyState={() => (
            <div className="px-3 py-2 text-sm text-fg-muted">No matches.</div>
          )}
        >
          {children}
        </ListBox>
      </Popover>
    </AriaComboBox>
  );
}
