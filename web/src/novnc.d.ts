// Minimal TypeScript declarations for @novnc/novnc 1.7, which ships no types.
// Only the parts the Graphical console tab (issue #233) uses are declared.

declare module '@novnc/novnc' {
  /** Options accepted by the `RFB` constructor (`core/rfb.js`). */
  export interface RFBOptions {
    credentials?: { username?: string; password?: string; target?: string };
    shared?: boolean;
    repeaterID?: string;
    wsProtocols?: string[];
  }

  /** The noVNC RFB client; an `EventTarget` firing `connect`, `disconnect` and `securityfailure`. */
  export default class RFB extends EventTarget {
    constructor(target: HTMLElement, url: string, options?: RFBOptions);

    /** Scale the framebuffer to fit the container instead of clipping it. */
    scaleViewport: boolean;
    /** Ask the guest to resize its desktop to the container. */
    resizeSession: boolean;
    /** Give the canvas keyboard focus when it is clicked. */
    focusOnClick: boolean;

    /** Send Ctrl+Alt+Del to the guest. */
    sendCtrlAltDel(): void;
    /** Paste text through the VNC clipboard (extended clipboard, else synthesised keys). */
    clipboardPasteFrom(text: string): void;
    /** Give up keyboard focus on the canvas. */
    blur(): void;
    /** Close the connection cleanly. */
    disconnect(): void;
  }
}