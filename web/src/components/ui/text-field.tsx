'use client';

import {
  Input,
  NumberField as AriaNumberField,
  TextField as AriaTextField,
  Group,
  type NumberFieldProps as AriaNumberFieldProps,
  type TextFieldProps as AriaTextFieldProps,
  type ValidationResult,
} from 'react-aria-components';
import { cn } from './cn';
import { Description, FieldError, Label, inputBase } from './field';
import { MinusIcon, PlusIcon } from './icons';
import { IconButton } from './button';

interface CommonFieldProps {
  label: string;
  description?: string;
  errorMessage?: string | ((validation: ValidationResult) => string);
}

export interface TextFieldProps
  extends Omit<AriaTextFieldProps, 'className' | 'children'>, CommonFieldProps {
  placeholder?: string;
  className?: string;
}

export function TextField({
  label,
  description,
  errorMessage,
  placeholder,
  className,
  ...props
}: TextFieldProps) {
  return (
    <AriaTextField {...props} className={cn('flex flex-col gap-1.5', className)}>
      <Label>{label}</Label>
      <Input placeholder={placeholder} className={inputBase} />
      {description ? <Description>{description}</Description> : null}
      <FieldError>{errorMessage}</FieldError>
    </AriaTextField>
  );
}

export interface NumberFieldProps
  extends Omit<AriaNumberFieldProps, 'className' | 'children'>, CommonFieldProps {
  /** Unit shown after the value, e.g. "GiB". Binary units only. */
  unit?: string;
  className?: string;
}

/** Number input with stepper buttons and an optional unit (hi-fi: "Size 100 GiB"). */
export function NumberField({
  label,
  description,
  errorMessage,
  unit,
  className,
  ...props
}: NumberFieldProps) {
  return (
    <AriaNumberField {...props} className={cn('flex flex-col gap-1.5', className)}>
      <Label>{label}</Label>
      <Group className="flex items-stretch">
        <Input className={cn(inputBase, 'rounded-r-none tabular-nums')} />
        {unit ? (
          <span
            aria-hidden="true"
            className="flex h-10 items-center border-y border-border-strong bg-layer-2 px-3 text-sm text-fg-secondary"
          >
            {unit}
          </span>
        ) : null}
        <IconButton
          slot="decrement"
          variant="secondary"
          aria-label="Decrease"
          noTooltip
          className="rounded-none border-l-0"
        >
          <MinusIcon />
        </IconButton>
        <IconButton
          slot="increment"
          variant="secondary"
          aria-label="Increase"
          noTooltip
          className="rounded-l-none border-l-0"
        >
          <PlusIcon />
        </IconButton>
      </Group>
      {description ? <Description>{description}</Description> : null}
      <FieldError>{errorMessage}</FieldError>
    </AriaNumberField>
  );
}
