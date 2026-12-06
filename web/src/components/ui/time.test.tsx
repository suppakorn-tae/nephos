// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it } from 'vitest';
import { Time, TimeZoneProvider } from './time';
import { expectNoA11yViolations } from './test-utils';

describe('Time', () => {
  it('shows the instant in the provided zone with its label', async () => {
    render(
      <TimeZoneProvider timeZone="Asia/Bangkok">
        <Time value="2026-12-05T14:31:00Z" />
      </TimeZoneProvider>,
    );
    const element = screen.getByText('5 Dec 2026, 21:31 GMT+7');
    expect(element.getAttribute('datetime')).toBe('2026-12-05T14:31:00.000Z');
    await expectNoA11yViolations();
  });

  it('relative times show the exact time on keyboard focus', async () => {
    const user = userEvent.setup();
    const twoHoursAgo = new Date(Date.now() - 2 * 3_600_000);
    render(<Time value={twoHoursAgo} relative timeZone="UTC" />);
    const element = await screen.findByText('2 h ago');
    await user.tab();
    expect(document.activeElement).toBe(element);
    const tooltip = await screen.findByRole('tooltip');
    expect(tooltip.textContent).toMatch(/GMT$/);
    await expectNoA11yViolations();
  });

  it('shows a dash for an invalid value', () => {
    render(<Time value="not a date" />);
    expect(screen.getByText('-')).toBeTruthy();
  });
});
