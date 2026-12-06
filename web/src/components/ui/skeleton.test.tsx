// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { Skeleton, SkeletonRows } from './skeleton';
import { expectNoA11yViolations } from './test-utils';

describe('Skeleton', () => {
  it('is hidden from assistive tech and has no axe violations', async () => {
    const { container } = render(<Skeleton />);
    expect(container.firstElementChild?.getAttribute('aria-hidden')).toBe('true');
    await expectNoA11yViolations();
  });

  it('SkeletonRows is one labelled busy region', async () => {
    render(<SkeletonRows rows={3} label="Loading Virtual Machines" />);
    const region = screen.getByRole('status', { name: 'Loading Virtual Machines' });
    expect(region.getAttribute('aria-busy')).toBe('true');
    expect(region.children).toHaveLength(3);
    await expectNoA11yViolations();
  });
});
