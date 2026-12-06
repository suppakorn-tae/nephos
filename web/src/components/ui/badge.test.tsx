// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { Badge, StatusBadge, type Status } from './badge';
import { expectNoA11yViolations } from './test-utils';

const STATUSES: Status[] = ['running', 'stopped', 'starting', 'attention', 'failed', 'disabled'];

describe('Badge', () => {
  it('has no axe violations', async () => {
    render(
      <div>
        <Badge>Linux</Badge>
        <Badge tone="info">Beta</Badge>
        <Badge tone="danger">Expired</Badge>
      </div>,
    );
    await expectNoA11yViolations();
  });
});

describe('StatusBadge', () => {
  it('says every status in words and gives each a different shape', async () => {
    const { container } = render(
      <div>
        {STATUSES.map((status) => (
          <StatusBadge key={status} status={status} />
        ))}
      </div>,
    );
    for (const word of [
      'Running',
      'Stopped',
      'Starting',
      'Needs attention',
      'Failed',
      'Disabled',
    ]) {
      expect(screen.getByText(word)).toBeTruthy();
    }
    // Shape + colour + word: no two statuses share the same icon markup.
    const shapes = Array.from(container.querySelectorAll('svg')).map((svg) => svg.innerHTML);
    expect(new Set(shapes).size).toBe(STATUSES.length);
    // Icons are decorative; the word carries the meaning.
    expect(container.querySelectorAll('svg[aria-hidden="true"]')).toHaveLength(STATUSES.length);
    await expectNoA11yViolations();
  });

  it('accepts a custom label', () => {
    render(<StatusBadge status="running" label="Online" />);
    expect(screen.getByText('Online')).toBeTruthy();
  });
});
