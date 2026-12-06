// Notifications bell: a placeholder popover until the notification feed exists.

'use client';

import { Button, Dialog, DialogTrigger, Heading, Popover } from 'react-aria-components';
import { Tooltip, TooltipTrigger } from '@/components/ui';
import { BellIcon } from './icons';
import { TOP_BAR_ICON_BUTTON } from './styles';

/** Opens a small panel that says there is nothing new (a real empty state, not a blank popover). */
export function NotificationsButton() {
  return (
    <DialogTrigger>
      <TooltipTrigger delay={400}>
        <Button aria-label="Notifications" className={TOP_BAR_ICON_BUTTON}>
          <BellIcon />
        </Button>
        <Tooltip>Notifications</Tooltip>
      </TooltipTrigger>
      <Popover
        placement="bottom end"
        className="w-80 rounded-sm border border-border-2 bg-layer shadow-(--ui-shadow) data-[entering]:opacity-0 motion-safe:transition-opacity"
      >
        <Dialog aria-label="Notifications" className="flex flex-col gap-1 p-4 outline-none">
          <Heading slot="title" className="text-sm font-semibold text-fg">
            Notifications
          </Heading>
          <p className="text-sm text-fg-muted">
            You are all caught up. Finished operations and alerts will show up here.
          </p>
        </Dialog>
      </Popover>
    </DialogTrigger>
  );
}
