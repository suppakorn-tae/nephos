'use client';

import { useEffect, useId, useState, type FormEvent, type ReactNode } from 'react';
import {
  Dialog as AriaDialog,
  DialogTrigger,
  Heading,
  Modal as AriaModal,
  ModalOverlay,
  type DialogProps as AriaDialogProps,
  type ModalOverlayProps,
} from 'react-aria-components';
import { Button, IconButton } from './button';
import { cn } from './cn';
import { CloseIcon } from './icons';
import { TextField } from './text-field';

export { DialogTrigger };

export interface ModalProps extends Omit<ModalOverlayProps, 'className' | 'children'> {
  children: ReactNode | ((renderProps: { close: () => void }) => ReactNode);
  size?: 'sm' | 'md' | 'lg';
}

const WIDTHS = { sm: 'max-w-md', md: 'max-w-xl', lg: 'max-w-3xl' } as const;

/**
 * Drops live-announcer nodes whose `aria-labelledby` target is no longer in
 * the DOM. React Aria's LiveAnnouncer is vanilla DOM outside React, so its
 * nodes can appear or outlive their target with no re-render to clean up.
 */
function removeDanglingAnnouncerNodes() {
  document.querySelectorAll('div[role="img"][aria-labelledby]').forEach((el) => {
    if (!document.getElementById(el.getAttribute('aria-labelledby') ?? '')) el.remove();
  });
}

/**
 * Drops React Aria live-announcer nodes whose target has unmounted.
 *
 * RAC announces a focused button's pending transitions through a visually
 * hidden `role="img"` node labelled by that button, kept for 7s. When a dialog
 * closes right after such a transition the button is gone, the node's
 * `aria-labelledby` dangles and axe fails the page (`role-img-alt`; the e2e
 * lab on the projects page, #1028). The node is invisible and its target is
 * gone, so removing it loses nothing an announcement could still convey.
 * Rendered inside every `Modal`; the cleanup runs as the dialog content
 * unmounts, after the DOM removal has already happened.
 *
 * This sweep is one-shot, though: React Aria inserts the session's first
 * announcer node ~100 ms after `announce()` runs (the LiveAnnouncer waits for
 * the live region to attach), so a dialog that closes inside that window — a
 * submit the API answers fast — leaves the node to land after this cleanup.
 * {@link AnnouncerGuard} covers that case app-wide.
 */
function AnnouncerCleanup() {
  useEffect(
    () => () => {
      removeDanglingAnnouncerNodes();
    },
    [],
  );
  return null;
}

/**
 * Continuous announcer hygiene for a mounted page: sweeps dangling
 * live-announcer nodes whenever the DOM changes, so a node can never outlive
 * its target no matter when it lands.
 *
 * React Aria inserts the first live-announcer node of a browser session ~100
 * ms after `announce()` runs (the LiveAnnouncer waits for the live region to
 * attach). The one-shot {@link AnnouncerCleanup} in `Modal` misses a node
 * that lands after its dialog closed: a create-project submit the API answers
 * within that window leaves the node pointing at the unmounted button, and
 * axe fails the page (`role-img-alt`; the e2e lab on /projects, #1013). The
 * observer also covers announcements from buttons outside any dialog. The
 * sweep only removes nodes whose target is gone, so announcements whose
 * button is still mounted are untouched. Rendered once in `ConsoleShell`.
 */
export function AnnouncerGuard() {
  useEffect(() => {
    removeDanglingAnnouncerNodes();
    let queued = false;
    const observer = new MutationObserver(() => {
      if (queued) return;
      queued = true;
      // Coalesce a burst of mutations into one sweep per microtask.
      queueMicrotask(() => {
        queued = false;
        removeDanglingAnnouncerNodes();
      });
    });
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, []);
  return null;
}

/** Modal overlay + panel. Focus is trapped and restored; Esc closes unless `isKeyboardDismissDisabled`. */
export function Modal({ children, size = 'md', isDismissable = true, ...props }: ModalProps) {
  return (
    <ModalOverlay
      {...props}
      isDismissable={isDismissable}
      className="fixed inset-0 z-50 flex items-center justify-center bg-(--ui-overlay) p-4 data-[entering]:opacity-0 motion-safe:transition-opacity"
    >
      <AriaModal
        className={cn(
          'max-h-full w-full overflow-auto rounded-sm border border-border-2 bg-layer text-fg shadow-(--ui-shadow)',
          WIDTHS[size],
        )}
      >
        <AnnouncerCleanup />
        {children as ReactNode}
      </AriaModal>
    </ModalOverlay>
  );
}

export interface DialogProps extends Omit<AriaDialogProps, 'className' | 'children'> {
  title: string;
  /** Footer actions, right aligned. */
  footer?: ReactNode;
  children?: ReactNode;
  /** Hide the close (X) button, e.g. when the footer already has Cancel. */
  hideCloseButton?: boolean;
}

/** Dialog content: heading, body and a footer row. Must be rendered inside a `Modal`. */
export function Dialog({ title, footer, children, hideCloseButton, ...props }: DialogProps) {
  return (
    <AriaDialog {...props} className="flex flex-col outline-none">
      {({ close }) => (
        <>
          <div className="flex items-start justify-between gap-4 border-b border-border px-6 py-4">
            <Heading slot="title" className="text-base leading-6 font-semibold">
              {title}
            </Heading>
            {hideCloseButton ? null : (
              <IconButton aria-label="Close" size="sm" onPress={close} className="-mr-2 -mt-1">
                <CloseIcon />
              </IconButton>
            )}
          </div>
          <div className="px-6 py-4 text-sm leading-5 text-fg-secondary">{children}</div>
          {footer ? (
            <div className="flex justify-end gap-2 border-t border-border px-6 py-4">{footer}</div>
          ) : null}
        </>
      )}
    </AriaDialog>
  );
}

export interface ConfirmDialogProps {
  isOpen: boolean;
  onOpenChange: (isOpen: boolean) => void;
  title: string;
  /** What will happen, and what it affects. */
  description: ReactNode;
  confirmLabel: string;
  cancelLabel?: string;
  /** `danger` uses `role="alertdialog"` and the red button. */
  tone?: 'default' | 'danger';
  /**
   * Deleting something? Pass its name: the confirm button stays disabled until
   * the person types it exactly (case-sensitive).
   */
  confirmName?: string;
  /** Runs on confirm. While a returned promise is pending the button shows a spinner. The dialog closes when it resolves. */
  onConfirm: () => void | Promise<void>;
}

/** Confirmation in place of the browser's `confirm()`. Typed-name confirmation for deletes (UX-03). */
export function ConfirmDialog({
  isOpen,
  onOpenChange,
  title,
  description,
  confirmLabel,
  cancelLabel = 'Cancel',
  tone = 'default',
  confirmName,
  onConfirm,
}: ConfirmDialogProps) {
  // Lifted here so the overlay can refuse Esc and outside clicks while onConfirm runs.
  const [pending, setPending] = useState(false);
  return (
    <Modal
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      size="sm"
      isDismissable={!pending}
      isKeyboardDismissDisabled={pending}
    >
      <ConfirmBody
        title={title}
        description={description}
        confirmLabel={confirmLabel}
        cancelLabel={cancelLabel}
        tone={tone}
        confirmName={confirmName}
        onConfirm={onConfirm}
        onPendingChange={setPending}
        onClose={() => onOpenChange(false)}
      />
    </Modal>
  );
}

function ConfirmBody({
  title,
  description,
  confirmLabel,
  cancelLabel,
  tone,
  confirmName,
  onConfirm,
  onPendingChange,
  onClose,
}: Pick<
  ConfirmDialogProps,
  'title' | 'description' | 'confirmLabel' | 'tone' | 'confirmName' | 'onConfirm'
> & { cancelLabel: string; onPendingChange: (pending: boolean) => void; onClose: () => void }) {
  // Mounted only while open, so the typed text resets on every open.
  const [typed, setTyped] = useState('');
  const [pending, setPendingState] = useState(false);
  const formId = useId();
  const [failed, setFailed] = useState<string | null>(null);
  // An empty name would enable Confirm at once, so it never counts as a match.
  const matches = confirmName === undefined || (confirmName !== '' && typed === confirmName);
  function setPending(value: boolean) {
    setPendingState(value);
    onPendingChange(value);
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!matches || pending) return;
    setPending(true);
    setFailed(null);
    try {
      await onConfirm();
      setPending(false);
      onClose();
    } catch (error) {
      // Say what happened and keep the dialog open so the person can retry.
      setFailed(error instanceof Error ? error.message : 'Something went wrong. Try again.');
      setPending(false);
    }
  }

  return (
    <Dialog
      title={title}
      role={tone === 'danger' ? 'alertdialog' : 'dialog'}
      hideCloseButton
      footer={
        <>
          <Button variant="secondary" onPress={onClose} isDisabled={pending}>
            {cancelLabel}
          </Button>
          <Button
            variant={tone === 'danger' ? 'danger' : 'primary'}
            type="submit"
            form={formId}
            isDisabled={!matches}
            isPending={pending}
          >
            {confirmLabel}
          </Button>
        </>
      }
    >
      <form id={formId} onSubmit={submit} className="flex flex-col gap-4">
        <div>{description}</div>
        {confirmName !== undefined ? (
          <TextField
            label={`Type ${confirmName} to confirm`}
            value={typed}
            onChange={setTyped}
            autoComplete="off"
            autoFocus
            description="This cannot be undone."
          />
        ) : null}
        {failed ? (
          <p role="alert" className="text-xs font-medium text-(--ui-danger)">
            {failed}
          </p>
        ) : null}
      </form>
    </Dialog>
  );
}
