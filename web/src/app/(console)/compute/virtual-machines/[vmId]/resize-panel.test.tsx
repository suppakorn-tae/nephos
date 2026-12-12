// @vitest-environment jsdom
// Resize panel tests (issue #749): a grow that fits is applied through the
// PATCH, a pending shrink shows the client-side restart notice, and a 422
// room refusal surfaces the API's reason in the dialog.

import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { Toaster, toastQueue } from '@/components/ui/toast';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { detail } from '../test-support';
import type { ResizeApi } from './resize-api';
import { ResizePanel } from './resize-panel';

vi.setConfig({ testTimeout: 20_000 });

const VM = detail({
  spec: { vcpu: 4, memory_mib: 8192, boot_disk_gib: 40, login_user: 'ubuntu', desired_power: 'running' },
});

const ROOM_REASON =
  'the host has no room for the vCPU growth; pick a smaller size, stop Virtual Machines on the host, or ask an admin';

function renderPanel(resize: ResizeApi, onApplied?: (operationId: string | null) => void) {
  const onOpenChange = vi.fn();
  render(
    <>
      <ResizePanel vm={VM} open onOpenChange={onOpenChange} resize={resize} onApplied={onApplied} />
      <Toaster />
    </>,
  );
  return { onOpenChange };
}

const ok = vi.fn(async () => ({ data: { operationId: 'op-9' }, error: null }));
const refused = vi.fn(
  async () => ({ data: null, error: { status: 422, message: ROOM_REASON } }),
);

async function typeInto(name: string, value: string) {
  // The stepper buttons carry the field's label in their accessible name too,
  // so target the textbox role only. RAC commits a NumberField on blur/Enter,
  // not per keystroke, so tab out to commit the typed value.
  const field = screen.getByRole('textbox', { name });
  await userEvent.clear(field);
  await userEvent.type(field, value);
  await userEvent.tab();
}

beforeEach(() => {
  toastQueue.clear();
  ok.mockClear();
  refused.mockClear();
});

describe('ResizePanel', () => {
  it('shows the current size and keeps Apply disabled until something changes', async () => {
    renderPanel(ok);
    expect(screen.getByText('4 vCPU · 8 GiB · 40 GiB')).toBeTruthy();
    const apply = screen.getByRole('button', { name: 'Apply' });
    expect((apply as HTMLButtonElement).disabled).toBe(true);
  });

  it('applies a grow that fits and sends only the changed fields', async () => {
    const onApplied = vi.fn();
    const { onOpenChange } = renderPanel(ok, onApplied);
    await typeInto('vCPUs', '8');
    await userEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await waitFor(() => expect(ok).toHaveBeenCalledWith(VM.project_id, 'vm-1', { vcpu: 8 }));
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(onApplied).toHaveBeenCalledWith('op-9');
    expect(await screen.findByText('Resizing dev-1')).toBeTruthy();
  });

  it('says a restart is required when the pending resize shrinks vCPU', async () => {
    renderPanel(ok);
    expect(screen.queryByText(/restart is required/i)).toBeNull();
    await typeInto('vCPUs', '2');
    expect(await screen.findByText(/A restart is required before this change applies/)).toBeTruthy();
  });

  it('says a restart is required when the pending resize shrinks memory', async () => {
    renderPanel(ok);
    await typeInto('Memory', '4096');
    expect(await screen.findByText(/A restart is required before this change applies/)).toBeTruthy();
  });

  it('shows no restart notice for growth or a boot-disk-only grow', async () => {
    renderPanel(ok);
    await typeInto('vCPUs', '8');
    await typeInto('Boot disk', '80');
    expect(screen.queryByText(/restart is required/i)).toBeNull();
    expect((screen.getByRole('button', { name: 'Apply' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('surfaces the 422 room reason and keeps the dialog open for a retry', async () => {
    const { onOpenChange } = renderPanel(refused);
    await typeInto('vCPUs', '8');
    await userEvent.click(screen.getByRole('button', { name: 'Apply' }));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain(ROOM_REASON);
    expect(onOpenChange).not.toHaveBeenCalledWith(false);
    // Not stuck pending: the person can pick a smaller size and retry.
    await waitFor(() => expect(refused).toHaveBeenCalledTimes(1));
    await typeInto('vCPUs', '6');
    await userEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await waitFor(() => expect(refused).toHaveBeenCalledTimes(2));
  });

  it('refuses a boot-disk shrink before sending anything', async () => {
    renderPanel(ok);
    await typeInto('Boot disk', '20');
    expect(await screen.findByText(/cannot shrink/)).toBeTruthy();
    expect((screen.getByRole('button', { name: 'Apply' }) as HTMLButtonElement).disabled).toBe(true);
    expect(ok).not.toHaveBeenCalled();
  });

  it('has no a11y violations with the restart notice showing', async () => {
    renderPanel(ok);
    await typeInto('vCPUs', '2');
    await screen.findByText(/A restart is required/);
    await expectNoA11yViolations();
  });
});