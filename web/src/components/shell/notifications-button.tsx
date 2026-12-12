// Notifications bell (MON-05): the unread count on the bell, the open alerts
// of the signed-in user's projects in the popover, and mark read on
// interaction. The feed comes from the public API on the same origin as
// /api/events: GET /api/notifications and POST /api/notifications/{id}/read.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Button, Dialog, DialogTrigger, Heading, Popover } from 'react-aria-components';
import type { components } from '@/api/schema';
import { Time, Tooltip, TooltipTrigger } from '@/components/ui';
import { BellIcon } from './icons';
import { TOP_BAR_ICON_BUTTON } from './styles';

/** One feed item: an open alert with the viewer's read state. */
type Notification = components['schemas']['NotificationView'];

/** How the feed load went. */
type FeedState =
  | { status: 'loading' }
  | { status: 'ready'; notifications: Notification[] }
  | { status: 'error' };

/** Human labels for the allowed `alerts.alert_type` values. */
const ALERT_TYPE_LABELS: Record<string, string> = {
  vm_stopped: 'Virtual Machine stopped unexpectedly',
  fs_full: 'Filesystem over 90%',
  cpu_high: 'CPU above 95% for 15 minutes',
  cluster_readonly: 'Cluster read-only',
  storage_full: 'Storage full',
};

function isUnread(notification: Notification): boolean {
  return notification.read_at == null;
}

/** The caller's open alerts, newest first (the API scopes them to projects). */
async function loadNotifications(): Promise<Notification[]> {
  const response = await fetch('/api/notifications', {
    headers: { accept: 'application/json' },
  });
  if (!response.ok) throw new Error(`notification feed: ${response.status}`);
  return (await response.json()) as Notification[];
}

/** Marks one alert read for the caller; the server call is idempotent. */
async function markRead(alertId: string): Promise<void> {
  const response = await fetch(`/api/notifications/${encodeURIComponent(alertId)}/read`, {
    method: 'POST',
  });
  if (!response.ok) throw new Error(`mark read: ${response.status}`);
}

/** Opens a small panel with the user's alerts; the bell shows the unread count. */
export function NotificationsButton() {
  const [feed, setFeed] = useState<FeedState>({ status: 'loading' });
  const dialogRef = useRef<HTMLElement>(null);

  const load = useCallback(async () => {
    try {
      setFeed({ status: 'ready', notifications: await loadNotifications() });
    } catch {
      // The API is unreachable or refused: the bell stays quiet (fail-soft,
      // like the rest of the shell) instead of breaking the console.
      setFeed({ status: 'error' });
    }
  }, []);

  useEffect(() => {
    // The fetch is asynchronous; the lint rule cannot see the await boundary
    // (same pattern and suppression as the members page).
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);

  const notifications = feed.status === 'ready' ? feed.notifications : [];
  const unread = notifications.filter(isUnread).length;

  const markOneRead = useCallback(
    (notification: Notification) => {
      if (!isUnread(notification)) return;
      // Optimistic: show it read at once; a failed mark reloads the feed.
      const marked: Notification = { ...notification, read_at: new Date().toISOString() };
      setFeed((current) =>
        current.status === 'ready'
          ? {
              status: 'ready',
              notifications: current.notifications.map((item) =>
                item.id === notification.id ? marked : item,
              ),
            }
          : current,
      );
      // The activated row turns read (disabled) and loses focus to the
      // document; keep focus inside the dialog so Escape and the focus scope
      // keep working from there.
      dialogRef.current?.focus();
      void markRead(notification.id).catch(() => {
        void load();
      });
    },
    [load],
  );

  return (
    <DialogTrigger
      onOpenChange={(open) => {
        // Fresh data whenever the bell is opened.
        if (open) void load();
      }}
    >
      <TooltipTrigger delay={400}>
        <Button
          aria-label={unread > 0 ? `Notifications, ${unread} unread` : 'Notifications'}
          className={TOP_BAR_ICON_BUTTON}
        >
          <span className="relative inline-flex">
            <BellIcon />
            {unread > 0 && (
              <span
                aria-hidden="true"
                className="absolute -top-1.5 -right-2 flex h-4 min-w-4 items-center justify-center rounded-full bg-[#8c9bff] px-1 text-[10px] font-semibold text-[#0b1020] ring-2 ring-[#0b1020]"
              >
                {unread > 99 ? '99+' : unread}
              </span>
            )}
          </span>
        </Button>
        <Tooltip>Notifications</Tooltip>
      </TooltipTrigger>
      <Popover
        placement="bottom end"
        className="w-80 rounded-sm border border-border-2 bg-layer shadow-(--ui-shadow) data-[entering]:opacity-0 motion-safe:transition-opacity"
      >
        <Dialog
          ref={dialogRef}
          aria-label="Notifications"
          className="flex max-h-96 flex-col gap-1 overflow-y-auto p-4 outline-none"
        >
          <Heading slot="title" className="text-sm font-semibold text-fg">
            Notifications{unread > 0 ? ` (${unread} unread)` : ''}
          </Heading>
          {feed.status === 'loading' && <p className="text-sm text-fg-muted">Loading…</p>}
          {feed.status === 'error' && (
            <p className="text-sm text-fg-muted">Notifications are unavailable right now.</p>
          )}
          {feed.status === 'ready' && notifications.length === 0 && (
            <p className="text-sm text-fg-muted">
              You are all caught up. Finished operations and alerts will show up here.
            </p>
          )}
          {feed.status === 'ready' && notifications.length > 0 && (
            <ul aria-label="Alerts" className="flex flex-col gap-1">
              {notifications.map((notification) => (
                <li key={notification.id}>
                  <Button
                    onPress={() => markOneRead(notification)}
                    isDisabled={!isUnread(notification)}
                    aria-label={
                      isUnread(notification)
                        ? `Mark as read: ${notification.message}`
                        : notification.message
                    }
                    className="flex w-full cursor-pointer flex-col items-start gap-0.5 rounded-sm px-2 py-1.5 text-left outline-none data-[disabled]:cursor-default data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-2 data-[focus-visible]:outline-focus data-[hovered]:bg-layer-2 motion-safe:transition-colors"
                  >
                    <span className="flex w-full items-center gap-2">
                      <span
                        aria-hidden="true"
                        className={`size-2 shrink-0 rounded-full ${
                          isUnread(notification) ? 'bg-accent' : ''
                        }`}
                      />
                      <span
                        className={
                          isUnread(notification) ? 'text-sm text-fg' : 'text-sm text-fg-muted'
                        }
                      >
                        {notification.message}
                      </span>
                    </span>
                  </Button>
                  {/* The meta line sits outside the button: the button's
                      accessible name (aria-label) must contain its visible
                      text (WCAG 2.5.3 / axe label-content-name-mismatch). */}
                  <span className="block pl-4 text-xs text-fg-muted">
                    {ALERT_TYPE_LABELS[notification.alert_type] ?? notification.alert_type}
                    {' · '}
                    <Time value={notification.raised_at} />
                  </span>
                </li>
              ))}
            </ul>
          )}
        </Dialog>
      </Popover>
    </DialogTrigger>
  );
}