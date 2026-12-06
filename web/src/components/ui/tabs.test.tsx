// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it } from 'vitest';
import { Tab, TabList, TabPanel, Tabs } from './tabs';
import { expectNoA11yViolations } from './test-utils';

function Example() {
  return (
    <Tabs>
      <TabList aria-label="Virtual Machine">
        <Tab id="overview">Overview</Tab>
        <Tab id="disks">Disks</Tab>
        <Tab id="network">Network</Tab>
      </TabList>
      <TabPanel id="overview">Overview content</TabPanel>
      <TabPanel id="disks">Disks content</TabPanel>
      <TabPanel id="network">Network content</TabPanel>
    </Tabs>
  );
}

describe('Tabs', () => {
  it('has no axe violations', async () => {
    render(<Example />);
    await expectNoA11yViolations();
  });

  it('moves with arrow keys, Home and End', async () => {
    const user = userEvent.setup();
    render(<Example />);
    await user.tab();
    expect(screen.getByRole('tab', { name: 'Overview' }).getAttribute('aria-selected')).toBe(
      'true',
    );
    await user.keyboard('{ArrowRight}');
    expect(screen.getByRole('tab', { name: 'Disks' }).getAttribute('aria-selected')).toBe('true');
    expect(screen.getByText('Disks content')).toBeTruthy();
    await user.keyboard('{End}');
    expect(screen.getByText('Network content')).toBeTruthy();
    await user.keyboard('{Home}');
    expect(screen.getByText('Overview content')).toBeTruthy();
  });
});
