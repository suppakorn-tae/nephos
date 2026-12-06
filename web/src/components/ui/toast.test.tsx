// @vitest-environment jsdom
import { act, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { toast, Toaster } from './toast';
import { expectNoA11yViolations } from './test-utils';

afterEach(() => {
  act(() => toast.clear());
  vi.useRealTimers();
});

describe('Toast', () => {
  it('shows a toast with title and description, and has no axe violations', async () => {
    render(<Toaster />);
    act(() => {
      toast.success('Ready in 74 s', 'dev-1 is running.');
    });
    expect(await screen.findByText('Ready in 74 s')).toBeTruthy();
    expect(screen.getByText('dev-1 is running.')).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows at most three, newest on top', () => {
    render(<Toaster />);
    act(() => {
      toast.error('one');
      toast.error('two');
      toast.error('three');
      toast.error('four');
    });
    const titles = screen.getAllByRole('alertdialog').map((el) => el.textContent);
    expect(titles).toHaveLength(3);
    expect(titles[0]).toContain('four');
    expect(screen.queryByText('one')).toBeNull();
  });

  it('auto-dismisses success after 6 s but keeps errors', () => {
    vi.useFakeTimers();
    render(<Toaster />);
    act(() => {
      toast.success('Saved');
      toast.error('Failed', 'The host is offline. Try again.');
    });
    expect(screen.getByText('Saved')).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(6100);
    });
    expect(screen.queryByText('Saved')).toBeNull();
    expect(screen.getByText('Failed')).toBeTruthy();
  });

  it('errors are announced assertively, others politely', () => {
    render(<Toaster />);
    act(() => {
      toast.error('Broke');
      toast.info('FYI');
    });
    expect(screen.getByText('Broke').closest('[role]')?.getAttribute('role')).toBe('alert');
    expect(screen.getByText('FYI').closest('[role="status"]')?.getAttribute('aria-live')).toBe(
      'polite',
    );
  });

  it('closes from the keyboard', async () => {
    const user = userEvent.setup();
    render(<Toaster />);
    act(() => {
      toast.info('Heads up');
    });
    await user.tab();
    await user.tab();
    await user.keyboard('{Enter}');
    expect(screen.queryByText('Heads up')).toBeNull();
  });
});
