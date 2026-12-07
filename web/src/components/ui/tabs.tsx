'use client';

import {
  Tab as AriaTab,
  TabList as AriaTabList,
  TabPanel as AriaTabPanel,
  Tabs as AriaTabs,
  type TabListProps,
  type TabPanelProps,
  type TabProps,
  type TabsProps,
} from 'react-aria-components';
import { cn } from './cn';

export function Tabs({
  className,
  defaultSelectedKey,
  ...props
}: Omit<TabsProps, 'className'> & { className?: string; defaultSelectedKey?: string }) {
  return <AriaTabs {...props} defaultSelectedKey={defaultSelectedKey} className={cn('flex flex-col', className)} />;
}

export function TabList<T extends object>(props: Omit<TabListProps<T>, 'className'> & { className?: string }) {
  return <AriaTabList {...props} className={cn('flex gap-1 overflow-x-auto border-b border-border', props.className)} />;
}

/** Underlined tab. Arrow keys move, Home/End jump; focus selects (automatic activation). */
export function Tab(props: Omit<TabProps, 'className'> & { className?: string }) {
  return (
    <AriaTab
      {...props}
      className={cn(
        '-mb-px cursor-pointer border-b-2 border-transparent px-4 py-2.5 text-sm font-medium whitespace-nowrap text-fg-secondary outline-none',
        'data-[hovered]:bg-hover data-[hovered]:text-fg',
        'data-[selected]:border-(--ui-btn) data-[selected]:text-fg',
        'data-[disabled]:cursor-not-allowed data-[disabled]:text-fg-muted',
        'data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus',
        props.className,
      )}
    />
  );
}

export function TabPanel(props: Omit<TabPanelProps, 'className'> & { className?: string }) {
  return (
    <AriaTabPanel
      {...props}
      className={cn('pt-4 outline-none data-[focus-visible]:outline-2 data-[focus-visible]:outline-offset-2 data-[focus-visible]:outline-focus', props.className)}
    />
  );
}
