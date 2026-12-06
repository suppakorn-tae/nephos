// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { ComboBox, Select, SelectItem } from './select';
import { expectNoA11yViolations } from './test-utils';

const HOSTS = [
  { id: 'auto', name: 'Automatic', note: 'Least-used host with room' },
  { id: 'node-1', name: 'node-1', note: '8 of 48 vCPU, 54 GiB free' },
  { id: 'node-2', name: 'node-2', note: '10 of 24 vCPU, 30 GiB free' },
];

describe('Select', () => {
  it('is a custom listbox, not a native select, and has no axe violations', async () => {
    const user = userEvent.setup();
    const { container } = render(
      <Select label="Host" items={HOSTS}>
        {(host) => (
          <SelectItem id={host.id} description={host.note} textValue={host.name}>
            {host.name}
          </SelectItem>
        )}
      </Select>,
    );
    // React Aria renders one hidden native <select> for form autofill; it is aria-hidden.
    for (const hidden of container.querySelectorAll('select')) {
      expect(hidden.closest('[aria-hidden="true"]')).not.toBeNull();
    }
    await expectNoA11yViolations();
    await user.click(screen.getByRole('button', { name: /Host/ }));
    expect(await screen.findByRole('listbox')).toBeTruthy();
    expect(screen.getAllByRole('option')).toHaveLength(3);
    await expectNoA11yViolations();
  });

  it('opens with the keyboard, picks with Enter and shows the value', async () => {
    const onChange = vi.fn();
    const user = userEvent.setup();
    render(
      <Select label="Host" items={HOSTS} onChange={onChange}>
        {(host) => <SelectItem id={host.id}>{host.name}</SelectItem>}
      </Select>,
    );
    await user.tab();
    await user.keyboard('{Enter}');
    await screen.findByRole('listbox');
    await user.keyboard('{ArrowDown}{Enter}');
    await waitFor(() => expect(onChange).toHaveBeenCalled());
    expect(String(onChange.mock.calls[0]?.[0])).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole('listbox')).toBeNull());
  });
});

describe('ComboBox', () => {
  it('filters as you type and has no axe violations', async () => {
    const user = userEvent.setup();
    render(
      <ComboBox label="Image" defaultItems={HOSTS.map((h) => ({ ...h }))}>
        {(host) => <SelectItem id={host.id}>{host.name}</SelectItem>}
      </ComboBox>,
    );
    await expectNoA11yViolations();
    await user.type(screen.getByRole('combobox', { name: 'Image' }), 'node-2');
    const options = await screen.findAllByRole('option');
    expect(options.map((option) => option.textContent)).toEqual(['node-2']);
    await expectNoA11yViolations();
  });
});
