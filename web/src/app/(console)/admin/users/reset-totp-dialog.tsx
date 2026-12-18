// Admin confirmation: reset another local user's TOTP factor (#602).

'use client';

import { ConfirmDialog } from '@/components/ui/dialog';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import type { components } from '@/api/schema';

type UserView = components['schemas']['UserView'];

export interface ResetTotpDialogProps {
  /** The selected local user; while this is null the dialog stays closed. */
  user: UserView | null;
  onOpenChange: (isOpen: boolean) => void;
}

/**
 * Explicit confirmation before clearing another local account's TOTP factor
 * and pending enrolment. The no-body `POST /api/admin/users/{id}/totp/reset`
 * answers 204 both for the reset and for the already-off no-op: that shows a
 * success toast and closes the dialog. Every error status (401, 403, 404,
 * 409) keeps the dialog open with the API's reason — no success toast — so
 * the administrator can retry or cancel. The password reset stays a separate
 * action (#589).
 */
export function ResetTotpDialog({ user, onOpenChange }: ResetTotpDialogProps) {
  const client = createNephosClient({ baseUrl: '' });

  async function handleConfirm() {
    if (!user) return;
    const { error } = await client.POST('/api/admin/users/{id}/totp/reset', {
      params: { path: { id: user.id } },
    });
    if (error) throw new Error(error.error);
    toast.success(`TOTP reset for ${user.username}`);
  }

  return (
    <ConfirmDialog
      isOpen={!!user}
      onOpenChange={onOpenChange}
      title="Reset TOTP"
      description={
        <>
          <p>
            This will clear the TOTP factor and the pending enrolment of{' '}
            <strong>{user?.username}</strong>.
          </p>
          <p className="text-sm text-fg-muted mt-1">
            Their active sessions and personal API tokens will end. They can
            enrol a new authenticator after the reset.
          </p>
        </>
      }
      confirmLabel="Reset TOTP"
      tone="default"
      onConfirm={handleConfirm}
    />
  );
}