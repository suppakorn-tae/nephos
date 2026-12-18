// Search and navigate console pages from a keyboard-accessible command palette.
'use client';

import { useEffect, useState } from 'react';
import { useRouter } from 'next/navigation';
import { Autocomplete, Button, Dialog, Input, ListBox, ListBoxItem, SearchField, useFilter } from 'react-aria-components';
import { Modal } from '@/components/ui/dialog';
import { useTheme } from '@/components/theme-provider';
import { signOut } from '@/app/(auth)/sign-in/actions';
import { ADMIN_ITEM, DASHBOARD_ITEM, type NavGroup } from './nav';
import { useProject } from './project-provider';
import { TOP_BAR_FOCUS } from './styles';
import { KeyboardShortcuts } from './keyboard-shortcuts';

const ADMIN_PAGES = [
  ADMIN_ITEM,
  { id: 'admin-hosts', label: 'Hosts', href: '/admin/hosts' },
  { id: 'admin-users', label: 'Users', href: '/admin/users' },
  { id: 'admin-sign-in', label: 'Sign-in providers', href: '/admin/sign-in' },
  { id: 'admin-settings', label: 'Administration settings', href: '/admin/settings' },
  { id: 'admin-shapes', label: 'Shapes', href: '/admin/shapes' },
  { id: 'admin-addons', label: 'Add-ons', href: '/admin/addons' },
  { id: 'admin-images', label: 'Image sources', href: '/admin/images' },
  { id: 'admin-updates', label: 'Updates', href: '/admin/updates' },
  { id: 'admin-provisioning', label: 'Provisioning statistics', href: '/admin/provisioning' },
];

export function CommandPalette({ groups, showAdmin }: { groups: readonly NavGroup[]; showAdmin: boolean }) {
  const [isOpen, setOpen] = useState(false);
  const [showShortcuts, setShowShortcuts] = useState(false);
  const router = useRouter();
  const { projects, setProject } = useProject();
  const { resolvedTheme, setPreference } = useTheme();
  const { contains } = useFilter({ sensitivity: 'base' });
  const items = [
    ...[DASHBOARD_ITEM, ...groups.flatMap((group) => group.items), ...(showAdmin ? ADMIN_PAGES : [])]
      .map((item) => ({ id: `page:${item.id}`, label: item.label, run: () => router.push(item.href) })),
    { id: 'action:create', label: 'Create Virtual Machine', run: () => router.push('/compute/virtual-machines/new') },
    ...projects.map((project) => ({ id: `project:${project.id}`, label: `Switch project: ${project.name}`, run: () => setProject(project.id) })),
    { id: 'action:theme', label: 'Toggle theme', run: () => setPreference(resolvedTheme === 'dark' ? 'light' : 'dark') },
    { id: 'action:shortcuts', label: 'Keyboard shortcuts', run: () => setShowShortcuts(true) },
    { id: 'action:sign-out', label: 'Sign out', run: () => { void signOut(); } },
  ];

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      const target = event.target;
      const editable = target instanceof HTMLElement && (target.isContentEditable || !!target.closest('input, textarea, select, [contenteditable]:not([contenteditable="false"])'));
      if (!isOpen && !showShortcuts && event.key === '?' && !event.ctrlKey && !event.metaKey && !event.altKey && !editable && !document.querySelector('[role="dialog"], [role="alertdialog"]')) {
        event.preventDefault();
        setShowShortcuts(true);
      } else if (isOpen && event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setOpen(false);
      } else if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        setOpen(true);
      }
    }
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [isOpen, showShortcuts]);

  return (
    <>
      <Button aria-label="Search, open command palette" onPress={() => setOpen(true)} className={`h-12 cursor-pointer px-3 text-sm text-[#f2f4f8] data-[hovered]:bg-[#192036] ${TOP_BAR_FOCUS}`}>
        Search <span aria-hidden="true" className="ml-1 text-[#b6bfd1] before:content-['⌘K']" />
      </Button>
      <KeyboardShortcuts isOpen={showShortcuts} onOpenChange={setShowShortcuts} />
      <Modal isOpen={isOpen} onOpenChange={setOpen}>
        <Dialog aria-label="Command palette" className="outline-none">
          <Autocomplete filter={contains}>
            <SearchField aria-label="Search navigation" autoFocus className="border-b border-border p-3">
              <Input placeholder="Search navigation" className="h-10 w-full rounded-sm border border-border-strong bg-layer-2 px-3 text-sm text-fg outline-none placeholder:text-fg-muted focus-visible:outline-2 focus-visible:outline-focus" />
            </SearchField>
            <ListBox aria-label="Navigation results" items={items} onAction={(key) => {
              const item = items.find((entry) => entry.id === key);
              if (item) { setOpen(false); item.run(); }
            }} className="max-h-80 overflow-auto p-2 outline-none" renderEmptyState={() => <div className="px-3 py-2 text-sm text-fg-muted">No matching pages.</div>}>
              {(item) => <ListBoxItem id={item.id} textValue={item.label} className="cursor-pointer rounded-sm px-3 py-2 text-sm text-fg outline-none data-[focused]:bg-hover data-[focus-visible]:outline-2 data-[focus-visible]:outline-focus">{item.label}</ListBoxItem>}
            </ListBox>
          </Autocomplete>
        </Dialog>
      </Modal>
    </>
  );
}
