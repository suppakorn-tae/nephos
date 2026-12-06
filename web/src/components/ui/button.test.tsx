// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { Button, IconButton } from './button';
import { CloseIcon } from './icons';
import { expectNoA11yViolations } from './test-utils';

describe('Button', () => {
  it('has no axe violations for every variant', async () => {
    render(
      <div>
        {(['primary', 'secondary', 'tertiary', 'ghost', 'danger'] as const).map((variant) => (
          <Button key={variant} variant={variant}>
            {variant}
          </Button>
        ))}
        <Button isDisabled>Disabled</Button>
        <Button isPending>Saving</Button>
      </div>,
    );
    await expectNoA11yViolations();
  });

  it('activates with Enter and Space', async () => {
    const onPress = vi.fn();
    const user = userEvent.setup();
    render(<Button onPress={onPress}>Create</Button>);
    await user.tab();
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Create' }));
    await user.keyboard('{Enter}');
    await user.keyboard(' ');
    expect(onPress).toHaveBeenCalledTimes(2);
  });

  it('does not fire while pending or disabled', async () => {
    const onPress = vi.fn();
    const user = userEvent.setup();
    render(
      <>
        <Button isPending onPress={onPress}>
          Saving
        </Button>
        <Button isDisabled onPress={onPress}>
          Off
        </Button>
      </>,
    );
    await user.click(screen.getByText('Saving'));
    await user.click(screen.getByText('Off'));
    expect(onPress).not.toHaveBeenCalled();
  });
});

describe('IconButton', () => {
  it('is named by aria-label and has no axe violations', async () => {
    render(
      <IconButton aria-label="Close" shortcut="Esc">
        <CloseIcon />
      </IconButton>,
    );
    expect(screen.getByRole('button', { name: 'Close' })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows its label (and shortcut) in a tooltip on keyboard focus', async () => {
    const user = userEvent.setup();
    render(
      <IconButton aria-label="Refresh list" shortcut="R">
        <CloseIcon />
      </IconButton>,
    );
    await user.tab();
    const tooltip = await screen.findByRole('tooltip');
    expect(tooltip.textContent).toContain('Refresh list (R)');
    await expectNoA11yViolations();
  });
});
