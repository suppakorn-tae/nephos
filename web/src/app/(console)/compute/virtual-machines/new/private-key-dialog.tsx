// The one-time private key dialog (KEY-02): shows the generated private key
// once with Download and Copy; it cannot be dismissed until the key is saved.

'use client';

import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { toast } from '@/components/ui/toast';

export interface PrivateKeyDialogProps {
  privateKey: string;
  /** The Virtual Machine's name; the download file is `<name>.pem`. */
  name: string;
  onClose: () => void;
}

/** Saves the key as `<name>.pem` via a Blob and an object URL that is revoked after the click. */
function download(fileName: string, text: string) {
  const blob = new Blob([text], { type: 'text/plain' });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = fileName;
  anchor.click();
  URL.revokeObjectURL(url);
}

/**
 * Mounted only while a key exists, so the key lives only in this component's
 * tree and is gone when it unmounts (KEY-02). The overlay refuses Escape and
 * outside clicks: the only way out is "I saved the key".
 */
export function PrivateKeyDialog({ privateKey, name, onClose }: PrivateKeyDialogProps) {
  async function copy() {
    try {
      if (!navigator.clipboard) throw new Error('no clipboard');
      await navigator.clipboard.writeText(privateKey);
      toast.success('Copied');
    } catch {
      toast.error('Could not copy', 'Select the key and copy it manually.');
    }
  }

  return (
    <Modal
      isOpen
      isDismissable={false}
      isKeyboardDismissDisabled
      size="md"
      onOpenChange={(open) => void (open ? undefined : onClose())}
    >
      <Dialog
        title="Your private key"
        hideCloseButton
        footer={
          <>
            <Button variant="secondary" onPress={() => download(`${name}.pem`, privateKey)}>
              Download
            </Button>
            <Button variant="secondary" onPress={() => void copy()}>
              Copy
            </Button>
            <Button variant="primary" onPress={onClose} autoFocus>
              I saved the key
            </Button>
          </>
        }
      >
        <p className="mb-3">
          This is the only time the private key is shown. Nephos does not store it — download or
          copy it now. The key logs you in as the image&apos;s default user.
        </p>
        <textarea
          aria-label="Private key"
          value={privateKey}
          readOnly
          rows={8}
          onFocus={(event) => event.currentTarget.select()}
          className={
            'w-full resize-y rounded-sm border border-border-strong bg-layer-2 p-3 ' +
            'font-mono text-xs leading-5 text-fg outline-none ' +
            'focus:border-focus focus:outline-2 focus:-outline-offset-2 focus:outline-focus'
          }
        />
      </Dialog>
    </Modal>
  );
}