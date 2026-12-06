// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { StepProgress, type Step } from './step-progress';
import { expectNoA11yViolations } from './test-utils';

const STEPS: Step[] = [
  { id: 'clone', label: 'Clone the image', state: 'done', detail: '12 s' },
  { id: 'disk', label: 'Resize the disk', state: 'running' },
  { id: 'boot', label: 'Start the Virtual Machine', state: 'pending' },
];

describe('StepProgress', () => {
  it('has no axe violations', async () => {
    render(<StepProgress label="Creating dev-1" steps={STEPS} />);
    await expectNoA11yViolations();
  });

  it('exposes progress, marks the current step and never relies on an icon alone', () => {
    render(<StepProgress label="Creating dev-1" steps={STEPS} />);
    const bar = screen.getByRole('progressbar', { name: 'Creating dev-1' });
    expect(bar.getAttribute('aria-valuenow')).toBe('1');
    expect(bar.getAttribute('aria-valuemax')).toBe('3');
    const current = screen.getAllByRole('listitem')[1];
    expect(current?.getAttribute('aria-current')).toBe('step');
    expect(current?.textContent).toContain('in progress');
    expect(screen.getAllByRole('listitem')[0]?.textContent).toContain('done');
  });

  it('announces the running step in a polite live region and updates as steps change', () => {
    const { rerender } = render(<StepProgress label="Creating dev-1" steps={STEPS} />);
    const live = screen.getAllByRole('status')[0] as HTMLElement;
    expect(live.getAttribute('aria-live')).toBe('polite');
    expect(live.textContent).toBe('Step 2 of 3, Resize the disk: in progress');
    rerender(
      <StepProgress
        label="Creating dev-1"
        steps={STEPS.map((step, index) =>
          index === 1
            ? {
                ...step,
                state: 'failed',
                detail: 'No space on node-1. Free some space or pick another host.',
              }
            : step,
        )}
      />,
    );
    expect(screen.getAllByRole('status')[0]?.textContent).toBe(
      'Step 2 of 3, Resize the disk: failed',
    );
    expect(screen.getByText(/No space on node-1/)).toBeTruthy();
    rerender(
      <StepProgress
        label="Creating dev-1"
        steps={STEPS.map((step) => ({ ...step, state: 'done' as const }))}
      />,
    );
    expect(screen.getAllByRole('status')[0]?.textContent).toBe('All steps done');
  });
});
