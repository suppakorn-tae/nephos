// Sidebar as a slide-in drawer, for windows narrower than 1280 px.

'use client';

import { useEffect, useState } from 'react';
import { Dialog, Modal, ModalOverlay } from 'react-aria-components';
import { IconButton } from '@/components/ui';
import { CloseIcon } from '@/components/ui/icons';
import { MenuIcon } from './icons';
import type { NavGroup } from './nav';
import { SidebarNav } from './sidebar';
import { TOP_BAR_ICON_BUTTON } from './styles';
import { Button } from 'react-aria-components';

const DESKTOP_QUERY = '(min-width: 1280px)';

/** Menu button (top bar, below 1280 px) plus the drawer it opens. Esc, a click outside or choosing a page closes it. */
export function NavDrawer({
  groups,
  showAdmin,
}: {
  groups: readonly NavGroup[];
  showAdmin: boolean;
}) {
  const [isOpen, setOpen] = useState(false);

  // Growing past the breakpoint swaps the drawer for the fixed sidebar.
  useEffect(() => {
    const media = window.matchMedia(DESKTOP_QUERY);
    const onChange = () => {
      if (media.matches) setOpen(false);
    };
    media.addEventListener('change', onChange);
    return () => media.removeEventListener('change', onChange);
  }, []);

  return (
    <>
      <Button
        aria-label="Open navigation"
        className={`${TOP_BAR_ICON_BUTTON} xl:hidden`}
        onPress={() => setOpen(true)}
      >
        <MenuIcon />
      </Button>
      <ModalOverlay
        isOpen={isOpen}
        onOpenChange={setOpen}
        isDismissable
        className="fixed inset-0 z-50 bg-(--ui-overlay) data-[entering]:opacity-0 motion-safe:transition-opacity"
      >
        <Modal className="h-full w-72 max-w-[85vw] border-r border-border-2 bg-layer text-fg shadow-(--ui-shadow)">
          <Dialog aria-label="Navigation" className="flex h-full flex-col outline-none">
            {({ close }) => (
              <>
                <div className="flex h-12 shrink-0 items-center justify-between border-b border-border pl-4 pr-2">
                  <span className="text-sm font-semibold text-fg">Navigation</span>
                  <IconButton aria-label="Close navigation" noTooltip onPress={close}>
                    <CloseIcon />
                  </IconButton>
                </div>
                <div className="min-h-0 flex-1">
                  <SidebarNav groups={groups} showAdmin={showAdmin} onNavigate={close} />
                </div>
              </>
            )}
          </Dialog>
        </Modal>
      </ModalOverlay>
    </>
  );
}
