// @vitest-environment jsdom
// Serial terminal: the wire protocol between xterm and the /console WebSocket.

import { act, render } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import {
  FakeWebSocket,
  lastFitAddon,
  lastSocket,
  lastTerminal,
  resetConsoleFakes,
} from './test-support';
import { SerialTerminal } from './serial-terminal';

vi.mock('@xterm/xterm', async () => {
  const mocks = await import('./test-support');
  return { Terminal: mocks.FakeTerminal };
});
vi.mock('@xterm/addon-fit', async () => {
  const mocks = await import('./test-support');
  return { FitAddon: mocks.FakeFitAddon };
});

/** Resize callbacks captured so a test can trigger a resize. */
let resizeTriggers: (() => void)[] = [];

beforeEach(() => {
  resetConsoleFakes();
  resizeTriggers = [];
  vi.stubGlobal('WebSocket', FakeWebSocket);
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(callback: ResizeObserverCallback) {
        resizeTriggers.push(() => callback([], this as unknown as ResizeObserver));
      }
      observe(): void {}
      unobserve(): void {}
      disconnect(): void {}
    },
  );
});

function renderTerminal() {
  return render(<SerialTerminal vmId="vm-1" onStatus={vi.fn()} onLeave={vi.fn()} />);
}

describe('SerialTerminal', () => {
  it('typed input is sent as a binary frame', () => {
    renderTerminal();
    const socket = lastSocket();
    expect(socket?.url).toBe('ws://localhost:3000/console/vm-1?kind=serial');
    expect(socket?.binaryType).toBe('arraybuffer');
    act(() => socket?.open());
    act(() => lastTerminal()?.type('hello\r'));
    const frame = socket?.sent[0];
    // jsdom can hand back a cross-realm Uint8Array, so check the bytes, not instanceof.
    expect(typeof frame).not.toBe('string');
    expect(new TextDecoder().decode(frame as Uint8Array)).toBe('hello\r');
  });

  it('output frames are written to the terminal', () => {
    renderTerminal();
    const socket = lastSocket();
    act(() => socket?.open());
    act(() => socket?.emit(new TextEncoder().encode('login: ')));
    expect(lastTerminal()?.written).toEqual(['login: ']);
  });

  it('resize sends the JSON text frame', () => {
    renderTerminal();
    const socket = lastSocket();
    act(() => socket?.open());
    act(() => {
      for (const trigger of resizeTriggers) trigger();
    });
    expect((lastFitAddon()?.calls ?? 0)).toBeGreaterThan(0);
    expect(socket?.sent).toContain('{"type":"resize","cols":100,"rows":40}');
  });
});