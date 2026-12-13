// @vitest-environment jsdom
// The admin drift report renders the findings and repairs the API returns.

import { render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { DriftReport } from './drift-report';

afterEach(() => vi.unstubAllGlobals());

const PROJECT = '019a0000-0000-7000-8000-000000000001';

const FINDING = {
  id: 11,
  at: '2026-12-11T20:00:00Z',
  kind: 'missing',
  vmid: 101,
  name: 'web-1',
  proxmox_name: null,
  node: null,
  project_id: PROJECT,
};

const REPAIR = {
  id: 12,
  at: '2026-12-11T20:05:00Z',
  kind: 'changed',
  repair: 're-apply',
  vmid: 101,
  name: 'web-1',
  proxmox_name: 'web-1-renamed',
  project_id: null,
};

function stubReport(body: unknown, status = 200) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => Response.json(body, { status })),
  );
}

it('renders the findings and repairs an administrator sees', async () => {
  stubReport({
    findings: [
      FINDING,
      {
        id: 13,
        at: FINDING.at,
        kind: 'changed',
        zone_id: 'nxvpc1',
        differing_fields: ['controller', 'exitnodes-primary'],
      },
    ],
    repairs: [REPAIR],
  });
  render(<DriftReport />);

  // The finding shows in the findings table, the repair in the repairs one.
  expect((await screen.findAllByText('web-1')).length).toBe(2);
  expect(screen.getByText('missing')).toBeTruthy();
  expect(screen.getByText('nxvpc1')).toBeTruthy();
  expect(screen.getByText('controller, exitnodes-primary')).toBeTruthy();
  expect(screen.getByText('re-apply')).toBeTruthy();
  expect(screen.getByText('web-1-renamed')).toBeTruthy();
  expect(screen.getByText(PROJECT)).toBeTruthy();
  expect(screen.queryByText('No drift findings')).toBeNull();
  expect(screen.queryByText('No repairs recorded')).toBeNull();
  expect(screen.queryByRole('alert')).toBeNull();
  await expectNoA11yViolations();
});

it('shows the empty states when there is no drift', async () => {
  stubReport({ findings: [], repairs: [] });
  render(<DriftReport />);

  expect(await screen.findByText('No drift findings')).toBeTruthy();
  expect(screen.getByText('No repairs recorded')).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
});

it('shows an alert when the report cannot be loaded', async () => {
  stubReport({ error: 'only an administrator can do this' }, 403);
  render(<DriftReport />);

  const alert = await screen.findByRole('alert');
  expect(alert.textContent).toBe('The drift report could not be loaded.');
  expect(screen.queryByText('No drift findings')).toBeNull();
});