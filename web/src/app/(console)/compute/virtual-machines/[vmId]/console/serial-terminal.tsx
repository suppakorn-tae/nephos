// Serial console tab: an xterm.js terminal wired to the /console WebSocket relay.

'use client';

import { useEffect, useRef } from 'react';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import '@xterm/xterm/css/xterm.css';
import { Button } from '@/components/ui/button';
import { consoleUrl } from './console-url';

/** Connection state of the serial console, shown by the page. */
export type ConsoleStatus =
  | { readonly kind: 'connecting' }
  | { readonly kind: 'connected' }
  | { readonly kind: 'disconnected'; readonly reason: string };

/** Shown when the socket closes before the console ever opened. */
export const CANNOT_OPEN_MESSAGE =
  'Could not open the console. The Virtual Machine must be running, have a serial port, and you need write access.';

export interface SerialTerminalProps {
  vmId: string;
  onStatus: (status: ConsoleStatus) => void;
  /** Moves focus out of the terminal (Ctrl+]), e.g. to the tab list. */
  onLeave: () => void;
}

/** A calm, console-like dark palette; the terminal stays dark in both themes. */
const TERMINAL_THEME = {
  background: '#10131a',
  foreground: '#e6e8ee',
  cursor: '#e6e8ee',
  selectionBackground: '#3d4fe066',
};

export function SerialTerminal({ vmId, onStatus, onLeave }: SerialTerminalProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  /** The live input sender, so the Paste button can reach it from outside the effect. */
  const sendRef = useRef<(data: string) => void>(() => {});

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;
    onStatus({ kind: 'connecting' });

    const term = new Terminal({
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
      fontSize: 13,
      cursorBlink: false,
      scrollback: 1000,
      theme: TERMINAL_THEME,
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(container);
    fit.fit();

    const ws = new WebSocket(consoleUrl(vmId, 'serial'));
    ws.binaryType = 'arraybuffer';
    let opened = false;
    let closedByUs = false;

    const sendInput = (data: string) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(new TextEncoder().encode(data));
    };
    const sendResize = () => {
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'resize', cols: term.cols, rows: term.rows }));
      }
    };
    sendRef.current = sendInput;

    const input = term.onData(sendInput);
    ws.onopen = () => {
      opened = true;
      onStatus({ kind: 'connected' });
    };
    ws.onmessage = (event) => {
      term.write(new Uint8Array(event.data as ArrayBuffer));
    };
    ws.onclose = () => {
      if (closedByUs) return;
      onStatus(
        opened
          ? { kind: 'disconnected', reason: 'The console connection closed.' }
          : { kind: 'disconnected', reason: CANNOT_OPEN_MESSAGE },
      );
    };
    ws.onerror = () => {
      // The close event that follows carries the reason.
    };

    const observer = new ResizeObserver(() => {
      fit.fit();
      sendResize();
    });
    observer.observe(container);

    term.attachCustomKeyEventHandler((event) => {
      // Ctrl+] leaves the terminal so keyboard users can reach the page again.
      if (event.ctrlKey && !event.shiftKey && event.key === ']') {
        event.preventDefault();
        onLeave();
        return false;
      }
      if (event.ctrlKey && event.shiftKey && event.key.toLowerCase() === 'c') {
        const selection = term.getSelection();
        if (selection) void navigator.clipboard?.writeText(selection);
        return false;
      }
      if (event.ctrlKey && event.shiftKey && event.key.toLowerCase() === 'v') {
        void navigator.clipboard?.readText().then(sendInput);
        return false;
      }
      return true;
    });

    return () => {
      closedByUs = true;
      observer.disconnect();
      input.dispose();
      ws.close();
      term.dispose();
    };
  }, [vmId, onStatus, onLeave]);

  function pasteFromClipboard() {
    void navigator.clipboard?.readText().then((text) => sendRef.current(text));
  }

  return (
    <div className="flex flex-col gap-2">
      <div
        ref={containerRef}
        aria-label="Serial terminal"
        className="h-[26rem] overflow-hidden rounded-sm border border-border p-2"
        style={{ backgroundColor: TERMINAL_THEME.background }}
      />
      <div className="flex flex-wrap items-center gap-3">
        <Button size="sm" variant="secondary" onPress={pasteFromClipboard}>
          Paste
        </Button>
        <p className="text-xs text-fg-muted">
          Ctrl+] leaves the terminal. Ctrl+Shift+C copies the selection, Ctrl+Shift+V pastes.
        </p>
      </div>
    </div>
  );
}