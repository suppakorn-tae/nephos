'use client';

import {
  Button as AriaButton,
  Text,
  UNSTABLE_Toast as Toast,
  UNSTABLE_ToastContent as ToastContent,
  UNSTABLE_ToastList as ToastList,
  UNSTABLE_ToastQueue as ToastQueue,
  UNSTABLE_ToastRegion as ToastRegion,
  type ToastOptions,
} from 'react-aria-components';
import { cn, focusRing } from './cn';
import {
  CloseIcon,
  StatusCheckIcon,
  StatusCrossIcon,
  StatusHollowIcon,
  StatusWarningIcon,
} from './icons';

export type ToastTone = 'success' | 'error' | 'warning' | 'info';

export interface ToastContentValue {
  tone: ToastTone;
  title: string;
  /** What happened and what to do next (UX-03). */
  description?: string;
}

/** Success auto-dismisses after 6 s (paused on hover and focus); everything else stays until closed. */
const SUCCESS_TIMEOUT_MS = 6000;
/** At most three toasts at once (hi-fi Foundations). */
const MAX_VISIBLE = 3;

export const toastQueue = new ToastQueue<ToastContentValue>({ maxVisibleToasts: MAX_VISIBLE });

function show(tone: ToastTone, title: string, description?: string, options?: ToastOptions) {
  return toastQueue.add(
    { tone, title, description },
    { timeout: tone === 'success' ? SUCCESS_TIMEOUT_MS : undefined, ...options },
  );
}

/**
 * Imperative API: `toast.success('Ready in 74 s')`. Never use `alert()`.
 * Call from event handlers and effects; the <Toaster /> must be mounted once.
 */
export const toast = {
  success: (title: string, description?: string, options?: ToastOptions) =>
    show('success', title, description, options),
  error: (title: string, description?: string, options?: ToastOptions) =>
    show('error', title, description, options),
  warning: (title: string, description?: string, options?: ToastOptions) =>
    show('warning', title, description, options),
  info: (title: string, description?: string, options?: ToastOptions) =>
    show('info', title, description, options),
  close: (key: string) => toastQueue.close(key),
  clear: () => toastQueue.clear(),
};

const TONES: Record<ToastTone, { box: string; icon: typeof StatusCheckIcon; iconClass: string }> = {
  success: {
    box: 'border-l-(--ui-success)',
    icon: StatusCheckIcon,
    iconClass: 'text-(--ui-success) [--ui-status-glyph:var(--layer)]',
  },
  error: {
    box: 'border-l-(--ui-danger)',
    icon: StatusCrossIcon,
    iconClass: 'text-(--ui-danger) [--ui-status-glyph:var(--layer)]',
  },
  warning: {
    box: 'border-l-(--ui-warning)',
    icon: StatusWarningIcon,
    iconClass: 'text-(--ui-warning) [--ui-status-glyph:var(--layer)]',
  },
  info: { box: 'border-l-(--ui-info)', icon: StatusHollowIcon, iconClass: 'text-(--ui-info)' },
};

/** Mount once near the root. Bottom-right, newest on top. */
export function Toaster() {
  return (
    <ToastRegion<ToastContentValue>
      queue={toastQueue}
      aria-label="Notifications"
      className="fixed right-4 bottom-4 z-60 w-[min(24rem,calc(100vw-2rem))] outline-none"
    >
      <ToastList<ToastContentValue> className="flex flex-col gap-2">
        {({ toast: queued }) => {
          const { tone, title, description } = queued.content;
          const { box, icon: Icon, iconClass } = TONES[tone];
          return (
            <Toast
              toast={queued}
              className={cn(
                'flex items-start gap-3 rounded-sm border border-l-4 border-border-2 bg-layer p-3 text-fg shadow-(--ui-shadow)',
                box,
                'data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-2 data-[focus-visible]:outline-focus outline-none',
              )}
            >
              <Icon className={cn('mt-0.5 shrink-0', iconClass)} />
              {/* Errors interrupt screen readers (role=alert); the rest are polite. */}
              <ToastContent
                {...(tone === 'error' ? {} : { role: 'status', 'aria-live': 'polite' as const })}
                className="flex min-w-0 flex-1 flex-col gap-0.5"
              >
                <Text slot="title" className="text-sm font-medium">
                  {title}
                </Text>
                {description ? (
                  <Text slot="description" className="text-xs leading-4 text-fg-secondary">
                    {description}
                  </Text>
                ) : null}
              </ToastContent>
              <AriaButton
                slot="close"
                className={cn(
                  '-mt-1 -mr-1 flex size-8 shrink-0 cursor-pointer items-center justify-center rounded-sm text-fg-secondary data-[hovered]:bg-hover',
                  focusRing,
                )}
              >
                <CloseIcon />
              </AriaButton>
            </Toast>
          );
        }}
      </ToastList>
    </ToastRegion>
  );
}
