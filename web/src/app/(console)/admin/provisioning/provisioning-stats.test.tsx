// @vitest-environment jsdom
// Tests the admin statistics table, export and empty state.

import { render, screen } from '@testing-library/react';
import { expect, it } from 'vitest';
import { ProvisioningStats } from './provisioning-stats';

it('shows the 30-day window, report values and CSV link', () => {
  render(<ProvisioningStats stats={[{
    image_build_id: 'build-1',
    image: 'Ubuntu 24.04 (1)',
    host_id: 'host-1',
    host: 'node-1',
    step: 'clone',
    runs: 2,
    median_seconds: 22,
    p95_seconds: 31,
  }]} />);
  expect(screen.getByText(/last 30 days/)).toBeTruthy();
  expect(screen.getByRole('rowheader', { name: 'Ubuntu 24.04 (1)' })).toBeTruthy();
  for (const label of ['node-1', 'clone', '2', '22', '31']) {
    expect(screen.getByRole('gridcell', { name: label })).toBeTruthy();
  }
  expect(screen.getByRole('link', { name: 'Download CSV' }).getAttribute('href'))
    .toBe('/api/admin/provisioning/stats.csv');
});

it('shows an empty report and still offers its CSV', () => {
  render(<ProvisioningStats stats={[]} />);
  expect(screen.getByText('No successful provisioning runs in this period')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'Download CSV' })).toBeTruthy();
});
