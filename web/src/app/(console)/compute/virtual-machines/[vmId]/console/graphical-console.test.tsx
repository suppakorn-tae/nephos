// @vitest-environment jsdom
// Graphical console tab: the noVNC contract from issue #233 (the RFB module is mocked).

import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeApi, Providers } from '../../test-support';
import { ConsoleView } from './console-view';
import { FakeWebSocket, resetConsoleFakes } from './test-support';

/** The shape of the fake RFB the tests assert on. */
interface FakeRfb extends EventTarget {
  target: HTMLElement;
  url: string;
  scaleViewport: boolean;
  resizeSession: boolean;
  focusOnClick: boolean;
  ctrlAltDelCalls: number;
  pasted: string[];
  blurCalls: number;
  disconnectCalls: number;
}

/**
 * The stand-in for `@novnc/novnc` (real noVNC needs a browser and a server).
 * Hoisted so the `vi.mock` factory below can reference it.
 */
const { FakeRFB, rfbInstances } = vi.hoisted(() => {
  const rfbInstances: FakeRfb[] = [];
  class FakeRFB extends EventTarget implements FakeRfb {
    scaleViewport = false;
    resizeSession = false;
    focusOnClick = false;
    ctrlAltDelCalls = 0;
    pasted: string[] = [];
    blurCalls = 0;
    disconnectCalls = 0;

    constructor(
      readonly target: HTMLElement,
      readonly url: string,
    ) {
      super();
      rfbInstances.push(this);
    }

    sendCtrlAltDel(): void {
      this.ctrlAltDelCalls += 1;
    }

    clipboardPasteFrom(text: string): void {
      this.pasted.push(text);
    }

    blur(): void {
      this.blurCalls += 1;
    }

    disconnect(): void {
      this.disconnectCalls += 1;
    }
  }
  return { FakeRFB, rfbInstances };
});

vi.mock('next/navigation', () => ({
  useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }),
  useParams: () => ({ vmId: 'vm-1' }),
}));

// Same specifier the component dynamic-imports, so the mock is the module it loads.
vi.mock('@novnc/novnc', () => ({ default: FakeRFB }));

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
  rfbInstances.length = 0;
  vi.stubGlobal('WebSocket', FakeWebSocket);
});

const lastRfb = (): FakeRfb | undefined => rfbInstances.at(-1);

/** Renders the console page, selects the Graphical tab, waits for the RFB session. */
async function openGraphicalConsole(): Promise<FakeRfb> {
  render(<ConsoleView api={fakeApi()} />, { wrapper: Providers });
  await userEvent.click(await screen.findByRole('tab', { name: 'Graphical' }));
  await waitFor(() => expect(rfbInstances).toHaveLength(1));
  return lastRfb() as FakeRfb;
}

describe('GraphicalConsole', () => {
  it('connects to the graphical console URL', async () => {
    const rfb = await openGraphicalConsole();
    expect(rfb.url).toBe('ws://localhost:3000/console/vm-1?kind=graphical');
    expect(rfb.target.getAttribute('aria-label')).toBe('Graphical console');
    expect(rfb.scaleViewport).toBe(true);
    expect(rfb.resizeSession).toBe(false);
    expect(rfb.focusOnClick).toBe(true);
  });

  it('Ctrl+Alt+Del button calls sendCtrlAltDel', async () => {
    const rfb = await openGraphicalConsole();
    await userEvent.click(screen.getByRole('button', { name: 'Ctrl+Alt+Del' }));
    expect(rfb.ctrlAltDelCalls).toBe(1);
  });

  it('paste dialog sends the text', async () => {
    const rfb = await openGraphicalConsole();
    await userEvent.click(screen.getByRole('button', { name: 'Paste text' }));
    const dialog = await screen.findByRole('dialog', { name: 'Paste text' });
    await userEvent.type(within(dialog).getByRole('textbox'), 'hello guest');
    await userEvent.click(within(dialog).getByRole('button', { name: 'Send' }));
    expect(rfb.pasted).toEqual(['hello guest']);
  });

  it('switching to Serial disconnects the graphical session', async () => {
    const rfb = await openGraphicalConsole();
    await userEvent.click(screen.getByRole('tab', { name: 'Serial' }));
    expect(rfb.disconnectCalls).toBe(1);
  });

  it('Ctrl+] leaves the console', async () => {
    const rfb = await openGraphicalConsole();
    // The RFB target is the container div the capture-phase listener sits on.
    act(() => {
      rfb.target.dispatchEvent(
        new KeyboardEvent('keydown', {
          key: ']',
          ctrlKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    expect(lastRfb()?.blurCalls).toBe(1);
    expect(document.activeElement?.getAttribute('role')).toBe('tab');
  });

  it('disconnect shows Reconnect', async () => {
    await openGraphicalConsole();
    act(() => {
      lastRfb()?.dispatchEvent(new CustomEvent('disconnect'));
    });
    expect(await screen.findByText(/Disconnected/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Reconnect' })).toBeTruthy();
  });
});