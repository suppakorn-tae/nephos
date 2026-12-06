// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { NumberField, TextField } from './text-field';
import { Slider } from './slider';
import { expectNoA11yViolations } from './test-utils';

describe('TextField', () => {
  it('labels the input, shows the description and has no axe violations', async () => {
    render(<TextField label="Name" description="Leave empty for a generated name" />);
    expect(screen.getByLabelText('Name')).toBeTruthy();
    expect(screen.getByText('Leave empty for a generated name')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows the error text and marks the input invalid', async () => {
    render(
      <TextField
        label="Subnet"
        isInvalid
        errorMessage="Already used by subnet-a. Pick another range."
      />,
    );
    const input = screen.getByLabelText('Subnet');
    expect(input.getAttribute('aria-invalid')).toBe('true');
    expect(screen.getByText(/Already used by subnet-a/)).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('reports typing', async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(<TextField label="Login user" onChange={onChange} />);
    await user.type(screen.getByLabelText('Login user'), 'ubuntu');
    expect(onChange).toHaveBeenLastCalledWith('ubuntu');
  });
});

describe('NumberField', () => {
  it('has no axe violations and steps with the arrow keys', async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(
      <NumberField label="Size" unit="GiB" defaultValue={100} minValue={1} onChange={onChange} />,
    );
    await expectNoA11yViolations();
    await user.tab();
    await user.keyboard('{ArrowUp}');
    expect(onChange).toHaveBeenLastCalledWith(101);
    await user.keyboard('{ArrowDown}{ArrowDown}');
    expect(onChange).toHaveBeenLastCalledWith(99);
  });

  it('has increment and decrement buttons with names', () => {
    render(<NumberField label="Size" defaultValue={1} />);
    expect(screen.getByRole('button', { name: /Increase/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Decrease/ })).toBeTruthy();
  });
});

describe('Slider', () => {
  it('is a named slider with a value, and moves with the keyboard', async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(<Slider label="vCPU" minValue={1} maxValue={8} defaultValue={2} onChange={onChange} />);
    const thumb = screen.getByRole('slider', { name: 'vCPU' });
    expect(thumb.getAttribute('aria-valuenow') ?? (thumb as HTMLInputElement).value).toBe('2');
    await expectNoA11yViolations();
    await user.tab();
    await user.keyboard('{ArrowRight}');
    expect(onChange).toHaveBeenLastCalledWith(3);
    await user.keyboard('{End}');
    expect(onChange).toHaveBeenLastCalledWith(8);
  });
});
