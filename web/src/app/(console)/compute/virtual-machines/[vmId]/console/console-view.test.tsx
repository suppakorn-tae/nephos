// @vitest-environment jsdom
// Console page: status line, reconnect, and leaving the terminal with Ctrl+].

import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeApi, Providers } from '../../test-support';
import { ConsoleView } from './console-view';
import { FakeWebSocket, lastSocket, lastTerminal, resetConsoleFakes } from './test-support';

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

vi.mock('@xterm/xterm', async () => {
  const mocks = await import('./test-support');
  return { Terminal: mocks.FakeTerminal };
});
vi.mock('@xterm/addon-fit', async () => {
  const mocks = await import('./test-support');
  return { FitAddon: mocks.FakeFitAddon };
});

beforeEach(() => {
  resetConsoleFakes();
  vi.stubGlobal('WebSocket', FakeWebSocket);
});

describe('ConsoleView', () => {
  it('Ctrl+] moves focus out of the terminal', async () => {
    render(<ConsoleView api={fakeApi()} />, { wrapper: Providers });
    await screen.findByRole('tab', { name: 'Serial' });
    act(() => {
      lastTerminal()?.press({ key: ']', ctrlKey: true });
    });
    expect(document.activeElement?.getAttribute('role')).toBe('tab');
  });

  it('a socket closed before open shows the could-not-open message and Reconnect', async () => {
    render(<ConsoleView api={fakeApi()} />, { wrapper: Providers });
    const socket = lastSocket();
    expect(socket).toBeDefined();
    act(() => socket?.fail());
    expect(await screen.findByText(/Could not open the console\./)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Reconnect' })).toBeTruthy();
    await waitFor(() => expect(document.title).toBe('Console · dev-1'));
  });

  it('Reconnect opens a new socket', async () => {
    render(<ConsoleView api={fakeApi()} />, { wrapper: Providers });
    act(() => lastSocket()?.fail());
    await userEvent.click(await screen.findByRole('button', { name: 'Reconnect' }));
    expect(FakeWebSocket.instances).toHaveLength(2);
    expect(FakeWebSocket.instances[1]?.url).toBe('ws://localhost:3000/console/vm-1?kind=serial');
  });
});