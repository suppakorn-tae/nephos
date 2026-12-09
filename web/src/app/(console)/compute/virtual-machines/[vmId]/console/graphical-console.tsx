// Graphical console tab: a noVNC client over the /console/{vm}?kind=graphical VNC relay.

'use client';

import { useEffect, useId, useRef, useState } from 'react';
import type RFB from '@novnc/novnc';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { consoleUrl } from './console-url';
import type { ConsoleStatus } from './serial-terminal';

export interface GraphicalConsoleProps {
  vmId: string;
  onStatus: (status: ConsoleStatus) => void;
  /** Moves focus out of the viewer (Ctrl+]), e.g. to the tab list. */
  onLeave: () => void;
}

/**
 * The proxy answers Proxmox's VNC challenge itself and presents the browser an
 * RFB server without a password, so noVNC connects without credentials.
 */
export function GraphicalConsole({ vmId, onStatus, onLeave }: GraphicalConsoleProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  /** The live RFB session, so the toolbar buttons can reach it from outside the effect. */
  const rfbRef = useRef<RFB | null>(null);
  const [fitToWindow, setFitToWindow] = useState(true);
  const [pasteOpen, setPasteOpen] = useState(false);
  const [pasteText, setPasteText] = useState('');
  const pasteFieldId = useId();

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;
    onStatus({ kind: 'connecting' });

    // Ctrl+] in the capture phase, before noVNC sees the key, leaves the viewer.
    function onKeyDown(event: KeyboardEvent) {
      if (event.ctrlKey && !event.shiftKey && event.key === ']') {
        event.preventDefault();
        rfbRef.current?.blur();
        onLeave();
      }
    }
    container.addEventListener('keydown', onKeyDown, true);

    let disposed = false;
    void (async () => {
      // noVNC touches `window` when the module loads, so import it client-side.
      const { default: RFBClass } = await import('@novnc/novnc');
      if (disposed) return;
      const rfb = new RFBClass(container, consoleUrl(vmId, 'graphical'));
      rfb.scaleViewport = true;
      rfb.resizeSession = false;
      rfb.focusOnClick = true;
      rfbRef.current = rfb;

      rfb.addEventListener('connect', () => onStatus({ kind: 'connected' }));
      rfb.addEventListener('disconnect', () => {
        onStatus({ kind: 'disconnected', reason: 'The console connection closed.' });
      });
      rfb.addEventListener('securityfailure', (event) => {
        const reason = (event as CustomEvent<{ reason?: string }>).detail?.reason;
        onStatus({
          kind: 'disconnected',
          reason: reason
            ? `Security negotiation failed: ${reason}`
            : 'Security negotiation failed.',
        });
      });
    })();

    return () => {
      disposed = true;
      container.removeEventListener('keydown', onKeyDown, true);
      rfbRef.current?.disconnect();
      rfbRef.current = null;
    };
  }, [vmId, onStatus, onLeave]);

  function toggleFit() {
    const next = !fitToWindow;
    setFitToWindow(next);
    if (rfbRef.current) rfbRef.current.scaleViewport = next;
  }

  function sendCtrlAltDel() {
    rfbRef.current?.sendCtrlAltDel();
  }

  function sendPaste() {
    rfbRef.current?.clipboardPasteFrom(pasteText);
    setPasteOpen(false);
    setPasteText('');
  }

  return (
    <div className="flex flex-col gap-2">
      <div
        ref={containerRef}
        aria-label="Graphical console"
        className="h-[26rem] overflow-hidden rounded-sm border border-border"
        style={{ backgroundColor: '#10131a' }}
      />
      <div className="flex flex-wrap items-center gap-3">
        <Button size="sm" onPress={sendCtrlAltDel}>
          Ctrl+Alt+Del
        </Button>
        <Button size="sm" onPress={() => setPasteOpen(true)}>
          Paste text
        </Button>
        <Button size="sm" aria-pressed={fitToWindow} onPress={toggleFit}>
          Fit to window
        </Button>
        <p className="text-xs text-fg-muted">Ctrl+] leaves the console.</p>
      </div>

      <Modal isOpen={pasteOpen} onOpenChange={setPasteOpen} size="md">
        <Dialog
          title="Paste text"
          footer={
            <>
              <Button size="sm" onPress={() => setPasteOpen(false)}>
                Cancel
              </Button>
              <Button size="sm" variant="primary" onPress={sendPaste}>
                Send
              </Button>
            </>
          }
        >
          <div className="flex flex-col gap-2">
            <label htmlFor={pasteFieldId} className="text-sm text-fg">
              Text to send to the console
            </label>
            <textarea
              id={pasteFieldId}
              value={pasteText}
              onChange={(event) => setPasteText(event.target.value)}
              rows={4}
              className={
                'w-full resize-y rounded-sm border border-border-strong bg-layer-2 p-3 ' +
                'font-mono text-xs leading-5 text-fg outline-none ' +
                'focus:border-focus focus:outline-2 focus:-outline-offset-2 focus:outline-focus'
              }
            />
            <p className="text-xs text-fg-muted">
              Sent through the VNC clipboard. The guest must accept clipboard
              updates; if the paste does not arrive, type the text on the console
              keyboard.
            </p>
          </div>
        </Dialog>
      </Modal>
    </div>
  );
}