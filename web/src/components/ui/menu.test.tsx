// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { MenuButton, MenuItem, MenuSeparator, OverflowMenu } from './menu';
import { expectNoA11yViolations } from './test-utils';

describe('Menu', () => {
  it('opens from the keyboard, moves with arrows, runs an action with Enter and returns focus', async () => {
    const onAction = vi.fn();
    const user = userEvent.setup();
    render(
      <MenuButton label="Actions" onAction={onAction}>
        <MenuItem id="resize">Resize</MenuItem>
        <MenuItem id="move">Move to host</MenuItem>
        <MenuSeparator />
        <MenuItem id="delete" destructive>
          Delete
        </MenuItem>
      </MenuButton>,
    );
    const trigger = screen.getByRole('button', { name: 'Actions' });
    await user.tab();
    await user.keyboard('{Enter}');
    expect(await screen.findByRole('menu')).toBeTruthy();
    await expectNoA11yViolations();
    await user.keyboard('{ArrowDown}{Enter}');
    expect(onAction.mock.calls[0]?.[0]).toBe('move');
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });

  it('closes with Escape', async () => {
    const user = userEvent.setup();
    render(
      <MenuButton label="Actions">
        <MenuItem id="a">A</MenuItem>
      </MenuButton>,
    );
    await user.click(screen.getByRole('button', { name: 'Actions' }));
    await screen.findByRole('menu');
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull());
  });

  it('OverflowMenu is an icon button with an accessible name', async () => {
    const user = userEvent.setup();
    render(
      <OverflowMenu label="Actions for dev-1">
        <MenuItem id="a">Restart</MenuItem>
      </OverflowMenu>,
    );
    await user.click(screen.getByRole('button', { name: 'Actions for dev-1' }));
    expect(await screen.findByRole('menuitem', { name: 'Restart' })).toBeTruthy();
    await expectNoA11yViolations();
  });
});
