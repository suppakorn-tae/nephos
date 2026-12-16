// @vitest-environment jsdom
// The update run view: step colours, hosts, paused/stopped/failed/passed, actions and polling.

import { act, cleanup, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import type { UpdateRun } from './run-model';
import { StateMark } from './run-steps';
import { RunView } from './run-view';

const ID = '019a0000-0000-7000-8000-000000000703';
const OK = { state: 'passed', detail: 'ok' };

function makeRun(over: Partial<UpdateRun> = {}, steps: Record<string, unknown> = {}): UpdateRun {
  return {
    id: ID,
    started_by: ID,
    target_version: '1.4.0',
    state: 'agents',
    started_at: '2026-12-16T10:00:00Z',
    updated_at: '2026-12-16T10:01:00Z',
    finished_at: null,
    steps: { hosts: OK, disk: OK, protocol: OK, backup: OK, ...steps },
    ...over,
  } as UpdateRun;
}

const HOSTS = [
  { id: 'h1', name: 'node-1', from: '1.3.0', to: '1.4.0', state: 'passed' },
  { id: 'h2', name: 'node-2', from: '1.3.0', to: '1.4.0', state: 'updating' },
  { id: 'h3', name: 'node-3', from: '1.3.0', to: '1.4.0', state: 'timed_out' },
  { id: 'h4', name: 'node-4', from: '1.3.0', to: '1.4.0', state: 'skipped' },
];

const paused = () =>
  makeRun({ state: 'stopped' }, { agents: { state: 'stopped', detail: 'node-3 timed out', hosts: HOSTS }, error: 'node-3 timed out' });

/** Stubs fetch: `handler(method, url)` returns [status, body]. */
function stubFetch(handler: (method: string, url: string) => [number, unknown]) {
  const fn = vi.fn(async (req: Request) => {
    const [status, body] = handler(req.method, new URL(req.url).pathname);
    return Response.json(body, { status });
  });
  vi.stubGlobal('fetch', fn);
  return fn;
}

const calls = (fn: ReturnType<typeof stubFetch>) => fn.mock.calls.map(([r]) => `${r.method} ${new URL(r.url).pathname}`);

beforeEach(() => vi.useRealTimers());
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it('shows each step state with its own colour and label', () => {
  const cases: [string, string, string][] = [
    ['pending', 'Pending', 'text-fg-muted'],
    ['running', 'Running', 'text-accent-text'],
    ['updating', 'Updating', 'text-accent-text'],
    ['handed_off', 'Handed off', 'text-accent-text'],
    ['passed', 'Passed', 'text-(color:--ui-success)'],
    ['failed', 'Failed', 'text-(--ui-danger)'],
    ['timed_out', 'Timed out', 'text-(--ui-danger)'],
    ['stopped', 'Stopped', 'text-(--ui-danger)'],
    ['skipped', 'Skipped', 'text-(color:--ui-warning)'],
    ['something-new', 'Pending', 'text-fg-muted'],
  ];
  for (const [state, label, tone] of cases) {
    const { unmount } = render(<StateMark state={state} />);
    const mark = screen.getByText(label);
    expect(mark.className).toContain(tone);
    // In-progress states show a spinner, which no other state has.
    expect(mark.querySelector('svg[class*="ui-spin"]') !== null).toBe(['running', 'updating', 'handed_off'].includes(state));
    unmount();
  }
});

it('draws the five steps with the four pre-flight checks and the host table', async () => {
  render(<RunView initialRun={makeRun({}, { agents: { state: 'running', hosts: HOSTS } })} />);
  const names = screen.getAllByRole('heading', { level: 2 }).map((h) => h.textContent);
  expect(names).toEqual(['Pre-flight', 'Agents', 'Panel', 'Gateways', 'Summary']);
  for (const check of ['Hosts reachable', 'Disk space', 'Protocol compatible', 'Database backup']) {
    expect(screen.getByText(check)).toBeTruthy();
  }
  const row = screen.getByRole('row', { name: /node-2/ });
  expect(within(row).getByText('1.3.0 → 1.4.0')).toBeTruthy();
  expect(within(row).getByText('Updating')).toBeTruthy();
  expect(within(screen.getByRole('row', { name: /node-3/ })).getByText('Timed out')).toBeTruthy();
  expect(within(screen.getByRole('row', { name: /node-4/ })).getByText('Skipped')).toBeTruthy();
  // Gateways come with #700: until then the step is pending.
  expect(screen.getByText('Pending, not available yet')).toBeTruthy();
  await expectNoA11yViolations();
});

it('reads missing or odd steps as pending', () => {
  render(<RunView initialRun={makeRun({ state: 'preflight', steps: { hosts: 'bad', agents: 7 } as never })} />);
  expect(screen.getAllByText('Pending').length).toBeGreaterThan(3);
  expect(screen.queryByRole('button', { name: 'Retry host' })).toBeNull();
  expect(screen.getByRole('button', { name: 'Stop' })).toBeTruthy();
});

it('shows retry, skip and stop for a paused run', () => {
  render(<RunView initialRun={paused()} />);
  expect(screen.getByRole('button', { name: 'Retry host' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Skip host' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Stop' })).toBeTruthy();
  expect(screen.getByText(/The run is paused: node-3 timed out/)).toBeTruthy();
});

it('shows a run stopped by an administrator as finished, with the reason and no actions', () => {
  const run = makeRun({ state: 'stopped', finished_at: '2026-12-16T10:05:00Z' }, { error: 'Stopped by an administrator' });
  render(<RunView initialRun={run} />);
  expect(screen.getByText('Stopped by an administrator')).toBeTruthy();
  expect(screen.queryByRole('button')).toBeNull();
  expect(screen.queryByText(/paused/)).toBeNull();
});

it('shows a failed run with its reason and no actions', () => {
  render(<RunView initialRun={makeRun({ state: 'failed' }, { error: 'Backup failed' })} />);
  expect(screen.getByText('Backup failed')).toBeTruthy();
  expect(screen.queryByRole('button')).toBeNull();
});

it('shows success when the run is finished and not failed', () => {
  const run = makeRun({ state: 'gateways', finished_at: '2026-12-16T10:09:00Z' }, { panel: { state: 'passed' } });
  render(<RunView initialRun={run} />);
  expect(screen.getByText('Succeeded')).toBeTruthy();
  expect(screen.getByText('Updated to 1.4.0.')).toBeTruthy();
  expect(screen.queryByRole('button')).toBeNull();
});

it.each([
  ['Retry host', 'retry'],
  ['Skip host', 'skip'],
  ['Stop', 'stop'],
])('confirms %s, posts, and shows the returned run', async (button, path) => {
  const user = userEvent.setup();
  const fetchFn = stubFetch(() => [200, makeRun({ state: 'agents' }, { agents: { state: 'running', hosts: HOSTS } })]);
  render(<RunView initialRun={paused()} />);
  await user.click(screen.getByRole('button', { name: button }));
  expect(calls(fetchFn)).toEqual([]);
  const dialog = await screen.findByRole(path === 'stop' ? 'alertdialog' : 'dialog');
  await user.click(within(dialog).getByRole('button', { name: new RegExp(button === 'Stop' ? 'Stop update' : button) }));
  await vi.waitFor(() => expect(calls(fetchFn)).toEqual([`POST /api/admin/updates/runs/${ID}/${path}`]));
  await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Retry host' })).toBeNull());
});

it('shows an inline message and refreshes on a 409', async () => {
  const user = userEvent.setup();
  const fetchFn = stubFetch((method) =>
    method === 'POST' ? [409, { error: 'wrong state' }] : [200, makeRun({ state: 'panel' }, { panel: { state: 'pending' } })],
  );
  render(<RunView initialRun={paused()} />);
  await user.click(screen.getByRole('button', { name: 'Retry host' }));
  await user.click(within(await screen.findByRole('dialog')).getByRole('button', { name: 'Retry host' }));
  expect((await screen.findByRole('alert')).textContent).toContain('no longer in a state');
  await vi.waitFor(() => expect(calls(fetchFn)).toEqual([`POST /api/admin/updates/runs/${ID}/retry`, `GET /api/admin/updates/runs/${ID}`]));
  await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Retry host' })).toBeNull());
});

it('asks for an extra confirmation to stop while the panel is handed off', async () => {
  const user = userEvent.setup();
  const run = makeRun({ state: 'panel' }, { panel: { state: 'handed_off', from: '1.3.0' } });
  const fetchFn = stubFetch(() => [200, makeRun({ state: 'stopped', finished_at: '2026-12-16T10:06:00Z' }, { error: 'Stopped' })]);
  render(<RunView initialRun={run} />);
  await user.click(screen.getByRole('button', { name: 'Stop' }));
  const dialog = await screen.findByRole('alertdialog');
  expect(within(dialog).getByText(/may still finish updating the panel/)).toBeTruthy();
  const confirm = within(dialog).getByRole('button', { name: 'Stop update' });
  expect((confirm as HTMLButtonElement).disabled).toBe(true);
  await user.type(within(dialog).getByRole('textbox'), 'stop');
  await user.click(confirm);
  await vi.waitFor(() => expect(calls(fetchFn)).toEqual([`POST /api/admin/updates/runs/${ID}/stop`]));
});

it('polls every 3 seconds, shows Reconnecting… on a failed poll and recovers', async () => {
  vi.useFakeTimers();
  let fail = true;
  const fetchFn = vi.fn(async () => {
    if (fail) throw new TypeError('network down');
    return Response.json(makeRun({ state: 'panel' }, { panel: { state: 'running' } }));
  });
  vi.stubGlobal('fetch', fetchFn);
  render(<RunView initialRun={makeRun({}, { agents: { state: 'running', hosts: HOSTS } })} />);
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(fetchFn).toHaveBeenCalledTimes(1);
  expect(screen.getByText('Reconnecting…')).toBeTruthy();
  // The last data stays on screen, with no error page.
  expect(screen.getByText('node-2')).toBeTruthy();
  fail = false;
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(screen.queryByText('Reconnecting…')).toBeNull();
});

it('stops polling once the run is finished', async () => {
  vi.useFakeTimers();
  const finished = makeRun({ state: 'gateways', finished_at: '2026-12-16T10:09:00Z' });
  const fetchFn = vi.fn(async () => Response.json(finished));
  vi.stubGlobal('fetch', fetchFn);
  render(<RunView initialRun={makeRun()} />);
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(fetchFn).toHaveBeenCalledTimes(1);
  expect(screen.getByText('Succeeded')).toBeTruthy();
  await act(() => vi.advanceTimersByTimeAsync(12000));
  expect(fetchFn).toHaveBeenCalledTimes(1);
});

it('does not poll a run that arrives finished', async () => {
  vi.useFakeTimers();
  const fetchFn = vi.fn(async () => Response.json({}));
  vi.stubGlobal('fetch', fetchFn);
  render(<RunView initialRun={makeRun({ state: 'failed', finished_at: '2026-12-16T10:09:00Z' }, { error: 'x' })} />);
  await act(() => vi.advanceTimersByTimeAsync(9000));
  expect(fetchFn).not.toHaveBeenCalled();
});

it('shows the no-run state with a link back to Updates', () => {
  render(<RunView initialRun={null} />);
  expect(screen.getByText('No update is running')).toBeTruthy();
  expect(screen.getByRole('link', { name: 'Back to Updates' }).getAttribute('href')).toBe('/admin/updates');
});

const VPCS = [
  { id: 'g1', vpc_id: 'v1', name: 'prod', from: 'local:vztmpl/debian-12-standard_12.7-1_amd64.tar.zst', to: 'local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst', state: 'passed', requested: true },
  { id: 'g2', vpc_id: 'v2', name: 'dev', from: 'local:vztmpl/debian-12-standard_12.7-1_amd64.tar.zst', to: 'local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst', state: 'rebuilding', requested: true },
  { id: 'g3', vpc_id: 'v3', name: 'lab', state: 'timed_out', requested: true },
  { id: 'g4', vpc_id: 'v4', name: 'old', state: 'skipped', requested: false },
];

const gwRun = (gwState: string, over: Partial<UpdateRun> = {}) =>
  makeRun({ state: 'gateways', ...over }, { gateways: { state: gwState, detail: 'Rebuilding gateways', vpcs: VPCS } });

it('shows one gateways row per VPC with shortened templates and states', () => {
  render(<RunView initialRun={gwRun('running')} />);
  const prod = screen.getByRole('row', { name: /prod/ });
  expect(within(prod).getByText('debian-12-standard_12.7-1 → debian-13-standard_13.1-2')).toBeTruthy();
  expect(within(prod).getByText('Passed')).toBeTruthy();
  const dev = within(screen.getByRole('row', { name: /dev/ })).getByText('Rebuilding');
  expect(dev).toBeTruthy();
});

it('draws rebuilding as accent with a spinner', () => {
  render(<StateMark state="rebuilding" />);
  const mark = screen.getByText('Rebuilding');
  expect(mark.className).toContain('text-accent-text');
  expect(mark.querySelector('svg[class*="ui-spin"]')).not.toBeNull();
});

it('reads missing or odd gateway VPCs defensively', () => {
  const run = makeRun({ state: 'gateways' }, { gateways: { state: 'running', vpcs: ['x', null, { name: 'lab' }] } });
  render(<RunView initialRun={run} />);
  expect(within(screen.getByRole('row', { name: /lab/ })).getByText('? → ?')).toBeTruthy();
  expect(screen.getAllByRole('row').length).toBeGreaterThan(3);
});

it('names the buttons after the gateways step when paused there', async () => {
  const user = userEvent.setup();
  const fetchFn = stubFetch(() => [200, gwRun('running')]);
  render(<RunView initialRun={gwRun('stopped', { state: 'stopped' })} />);
  expect(screen.queryByRole('button', { name: 'Retry host' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Skip host' })).toBeNull();
  expect(screen.getByRole('button', { name: 'Retry gateway' })).toBeTruthy();
  await user.click(screen.getByRole('button', { name: 'Skip gateways' }));
  const dialog = await screen.findByRole('dialog');
  expect(within(dialog).getByText('Skip gateways?')).toBeTruthy();
  expect(within(dialog).getByText(/the run finishes/)).toBeTruthy();
  await user.click(within(dialog).getByRole('button', { name: 'Skip gateways' }));
  await vi.waitFor(() => expect(calls(fetchFn)).toEqual([`POST /api/admin/updates/runs/${ID}/skip`]));
});

it('confirms Retry gateway with its own copy', async () => {
  const user = userEvent.setup();
  render(<RunView initialRun={gwRun('stopped', { state: 'stopped' })} />);
  await user.click(screen.getByRole('button', { name: 'Retry gateway' }));
  expect(within(await screen.findByRole('dialog')).getByText('Retry gateway?')).toBeTruthy();
});

it('offers Skip gateways, but not retry, while the gateways step runs', () => {
  render(<RunView initialRun={gwRun('running')} />);
  expect(screen.getByRole('button', { name: 'Skip gateways' })).toBeTruthy();
  expect(screen.queryByRole('button', { name: /Retry/ })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Skip host' })).toBeNull();
});

it('shows Succeeded for a run in state done', () => {
  render(<RunView initialRun={gwRun('passed', { state: 'done' })} />);
  expect(screen.getByText('Succeeded')).toBeTruthy();
  expect(screen.queryByRole('button')).toBeNull();
});
