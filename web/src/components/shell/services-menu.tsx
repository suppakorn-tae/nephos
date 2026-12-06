// "Services" menu in the top bar: every service and its pages, from the kind registry.

'use client';

import { Button, MenuTrigger } from 'react-aria-components';
import { Menu, MenuItem, MenuSection } from '@/components/ui';
import { GridIcon } from './icons';
import type { NavGroup } from './nav';
import { TOP_BAR_BUTTON, TOP_BAR_DIVIDER } from './styles';

/** Quick jump to any service page, also reachable by keyboard (Enter or Down opens it). */
export function ServicesMenu({ groups }: { groups: readonly NavGroup[] }) {
  return (
    <div className={`hidden md:block ${TOP_BAR_DIVIDER}`}>
      <MenuTrigger>
        <Button className={TOP_BAR_BUTTON}>
          <GridIcon />
          Services
        </Button>
        <Menu>
          {groups.map((group) => (
            <MenuSection key={group.id} title={group.title}>
              {group.items.map((item) => (
                <MenuItem key={item.id} id={item.id} href={item.href}>
                  {item.label}
                </MenuItem>
              ))}
            </MenuSection>
          ))}
        </Menu>
      </MenuTrigger>
    </div>
  );
}
