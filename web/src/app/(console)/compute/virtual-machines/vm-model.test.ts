import { describe, expect, it } from 'vitest';
import type { OperationView } from './vm-api';
import { formatElapsed, statusOf, stepLabel, stepsOf } from './vm-model';

const op = (steps: OperationView['steps'], extra: Partial<OperationView> = {}): OperationView => ({
  id: 'o1',
  resource_kind: 'vm',
  resource_name: 'dev-1',
  action: 'create',
  status: 'running',
  created_at: '2026-12-08T10:00:00Z',
  steps,
  ...extra,
});

describe('vm model', () => {
  it('maps phase and desired power to a status', () => {
    expect(statusOf({ phase: 'ready' }).label).toBe('Ready');
    expect(statusOf({ phase: 'ready' }, { desired_power: 'stopped' })).toEqual({
      status: 'stopped',
      label: 'Stopped',
    });
    expect(statusOf({ phase: 'ready' }, { desired_power: 'running' }).label).toBe('Running');
    expect(statusOf({ phase: 'error' }).status).toBe('failed');
    expect(statusOf({ phase: 'provisioning' }).label).toBe('Provisioning');
  });

  it('formats elapsed time', () => {
    expect(formatElapsed(74_000)).toBe('1 min 14 s');
    expect(formatElapsed(5_000)).toBe('5 s');
    expect(formatElapsed(3_780_000)).toBe('1 h 3 min');
  });

  it('turns steps into progress steps with elapsed time and the hint on failure', () => {
    const steps = stepsOf(
      op(
        [
          { seq: 1, name: 'configure_disk', started_at: '2026-12-08T10:00:10Z', outcome: null },
          { seq: 0, name: 'clone', started_at: '2026-12-08T10:00:00Z', finished_at: '2026-12-08T10:00:10Z', outcome: 'ok' },
          { seq: 2, name: 'start', started_at: '2026-12-08T10:00:20Z', finished_at: '2026-12-08T10:00:21Z', outcome: 'failed' },
        ],
        { error_hint: 'Check the host.' },
      ),
      Date.parse('2026-12-08T10:00:15Z'),
    );
    expect(steps.map((s) => [s.label, s.state, s.detail])).toEqual([
      ['Clone', 'done', '10 s'],
      ['Configure disk', 'running', '5 s'],
      ['Start', 'failed', '1 s · Check the host.'],
    ]);
    expect(stepLabel('a-b_c')).toBe('A b c');
  });
});
