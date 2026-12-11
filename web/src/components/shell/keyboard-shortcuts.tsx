// Display the console's keyboard shortcuts in an accessible modal.
'use client';

import { Dialog, Modal } from '@/components/ui/dialog';

export function KeyboardShortcuts({ isOpen, onOpenChange }: { isOpen: boolean; onOpenChange: (open: boolean) => void }) {
  const modifier = typeof navigator !== 'undefined' && /Mac|iPhone|iPad|iPod/.test(navigator.platform) ? '⌘' : 'Ctrl';
  const shortcuts = [
    ['Open command palette', `${modifier}+K`],
    ['Open keyboard shortcuts', '?'],
    ['Close a dialog', 'Esc'],
    ['Leave the Virtual Machine console', 'Ctrl+]'],
    ['Copy selection in the serial console', 'Ctrl+Shift+C'],
    ['Paste in the serial console', 'Ctrl+Shift+V'],
  ];
  return (
    <Modal isOpen={isOpen} onOpenChange={onOpenChange} size="sm">
      <Dialog title="Keyboard shortcuts">
        <dl className="divide-y divide-border">
          {shortcuts.map(([description, keys]) => (
            <div key={description} className="flex items-center justify-between gap-4 py-3">
              <dt>{description}</dt>
              <dd><kbd className="whitespace-nowrap rounded-sm border border-border bg-layer-2 px-2 py-1 font-mono text-xs text-fg">{keys}</kbd></dd>
            </div>
          ))}
        </dl>
      </Dialog>
    </Modal>
  );
}
