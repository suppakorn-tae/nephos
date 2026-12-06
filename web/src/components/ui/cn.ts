// Every UI component imports `cn`, which makes this the one place that loads the
// component tokens (status colours, filled-button colours).
import './tokens.css';

type ClassValue = string | false | null | undefined;

/** Join class names, skipping falsy values. */
export function cn(...parts: ClassValue[]): string {
  return parts.filter(Boolean).join(' ');
}

/** Shared focus ring for elements that opt out of the global `:focus-visible` outline. */
export const focusRing =
  'outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-2 data-[focus-visible]:outline-focus';
