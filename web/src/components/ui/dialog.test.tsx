// @vitest-environment jsdom
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';
import { Button } from './button';
import { ConfirmDialog, Dialog, DialogTrigger, Modal } from './dialog';
import { expectNoA11yViolations } from './test-utils';

function Harness({
  onConfirm = () => {},
  confirmName,
  tone,
}: {
  onConfirm?: () => void | Promise<void>;
  confirmName?: string;
  tone?: 'default' | 'danger';
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button onPress={() => setOpen(true)}>Delete</Button>
      <ConfirmDialog
        isOpen={open}
        onOpenChange={setOpen}
        title="Delete dev-1?"
        description="The Virtual Machine and its disk are removed."
        confirmLabel="Delete Virtual Machine"
        tone={tone}
        confirmName={confirmName}
        onConfirm={onConfirm}
      />
    </>
  );
}

describe('Dialog', () => {
  it('opens from a trigger, is labelled by its title, closes with Escape and returns focus', async () => {
    const user = userEvent.setup();
    render(
      <DialogTrigger>
        <Button>Open</Button>
        <Modal>
          <Dialog title="Resize" footer={<Button slot="close">Done</Button>}>
            Pick a size.
          </Dialog>
        </Modal>
      </DialogTrigger>,
    );
    const trigger = screen.getByRole('button', { name: 'Open' });
    await user.click(trigger);
    const dialog = await screen.findByRole('dialog', { name: 'Resize' });
    expect(dialog).toBeTruthy();
    await expectNoA11yViolations();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });
});

describe('ConfirmDialog', () => {
  it('has no axe violations (danger, typed name)', async () => {
    const user = userEvent.setup();
    render(<Harness confirmName="dev-1" tone="danger" />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    expect(await screen.findByRole('alertdialog', { name: 'Delete dev-1?' })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('keeps Delete disabled until the exact name is typed, then confirms with Enter', async () => {
    const onConfirm = vi.fn();
    const user = userEvent.setup();
    render(<Harness confirmName="dev-1" tone="danger" onConfirm={onConfirm} />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    const confirm = await screen.findByRole('button', { name: 'Delete Virtual Machine' });
    expect(confirm.hasAttribute('disabled')).toBe(true);

    const input = screen.getByLabelText('Type dev-1 to confirm');
    // The field takes focus first.
    expect(document.activeElement).toBe(input);
    await user.type(input, 'dev-');
    expect(confirm.hasAttribute('disabled')).toBe(true);
    await user.type(input, '1');
    expect(confirm.hasAttribute('disabled')).toBe(false);
    await user.keyboard('{Enter}');
    expect(onConfirm).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull());
  });

  it('does not match a different case', async () => {
    const user = userEvent.setup();
    render(<Harness confirmName="dev-1" />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    await user.type(await screen.findByLabelText('Type dev-1 to confirm'), 'DEV-1');
    expect(
      screen.getByRole('button', { name: 'Delete Virtual Machine' }).hasAttribute('disabled'),
    ).toBe(true);
  });

  it('cancels without confirming, and a failure keeps the dialog open with the reason', async () => {
    const user = userEvent.setup();
    const onConfirm = vi
      .fn()
      .mockRejectedValue(new Error('The host is offline. Try again in a minute.'));
    render(<Harness onConfirm={onConfirm} />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    await user.click(await screen.findByRole('button', { name: 'Delete Virtual Machine' }));
    expect((await screen.findByRole('alert')).textContent).toContain('The host is offline');
    expect(screen.getByRole('dialog')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('never enables Confirm for an empty confirmName', async () => {
    const user = userEvent.setup();
    render(<Harness confirmName="" />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    const confirm = await screen.findByRole('button', { name: 'Delete Virtual Machine' });
    expect(confirm.hasAttribute('disabled')).toBe(true);
  });

  it('ignores Escape and outside clicks while onConfirm is pending', async () => {
    const user = userEvent.setup();
    let finish: () => void = () => {};
    const onConfirm = vi.fn(() => new Promise<void>((resolve) => (finish = resolve)));
    render(<Harness onConfirm={onConfirm} />);
    await user.click(screen.getByRole('button', { name: 'Delete' }));
    await user.click(await screen.findByRole('button', { name: 'Delete Virtual Machine' }));
    expect(onConfirm).toHaveBeenCalledTimes(1);
    await user.keyboard('{Escape}');
    await user.click(document.body);
    expect(screen.getByRole('dialog')).toBeTruthy();
    finish();
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  });

  it('gives each dialog its own form id', async () => {
    render(
      <>
        <ConfirmDialog
          isOpen
          onOpenChange={() => {}}
          title="A"
          description="a"
          confirmLabel="Do A"
          onConfirm={() => {}}
        />
        <ConfirmDialog
          isOpen
          onOpenChange={() => {}}
          title="B"
          description="b"
          confirmLabel="Do B"
          onConfirm={() => {}}
        />
      </>,
    );
    const a = (await screen.findByRole('button', { name: 'Do A', hidden: true })).getAttribute('form');
    const b = screen.getByRole('button', { name: 'Do B', hidden: true }).getAttribute('form');
    expect(a).toBeTruthy();
    expect(a).not.toBe(b);
    expect(a).not.toBe('nephos-confirm-form');
  });
});
