// Test doubles for the console page: a fake WebSocket, xterm Terminal and FitAddon.

/** A `KeyboardEvent`-shaped object for the custom key handler. */
export type KeyPress = {
  key: string;
  ctrlKey?: boolean;
  shiftKey?: boolean;
};

/** Stand-in for `@xterm/xterm`'s Terminal (jsdom has no canvas). */
export class FakeTerminal {
  static instances: FakeTerminal[] = [];

  cols = 80;
  rows = 24;
  /** Decoded strings passed to `write`, in order. */
  written: string[] = [];
  selection = '';
  disposed = false;
  keyHandler: ((event: KeyboardEvent) => boolean) | null = null;
  private dataHandlers: ((data: string) => void)[] = [];

  constructor(readonly options: Record<string, unknown> = {}) {
    FakeTerminal.instances.push(this);
  }

  loadAddon(addon: unknown): void {
    if (addon instanceof FakeFitAddon) addon.terminal = this;
  }

  open(_element: HTMLElement): void {}

  onData(handler: (data: string) => void): { dispose: () => void } {
    this.dataHandlers.push(handler);
    return {
      dispose: () => {
        this.dataHandlers = this.dataHandlers.filter((h) => h !== handler);
      },
    };
  }

  write(data: string | Uint8Array): void {
    this.written.push(typeof data === 'string' ? data : new TextDecoder().decode(data));
  }

  attachCustomKeyEventHandler(handler: (event: KeyboardEvent) => boolean): void {
    this.keyHandler = handler;
  }

  getSelection(): string {
    return this.selection;
  }

  dispose(): void {
    this.disposed = true;
  }

  /** Test helper: type as the user would (fires the `onData` handlers). */
  type(data: string): void {
    for (const handler of [...this.dataHandlers]) handler(data);
  }

  /** Test helper: run a key through the custom key event handler. */
  press(event: KeyPress): { handled: boolean; prevented: boolean } {
    let prevented = false;
    const domEvent = {
      key: event.key,
      ctrlKey: event.ctrlKey ?? false,
      shiftKey: event.shiftKey ?? false,
      preventDefault: () => {
        prevented = true;
      },
    } as unknown as KeyboardEvent;
    const handled = this.keyHandler?.(domEvent) ?? true;
    return { handled, prevented };
  }
}

/** Stand-in for `@xterm/addon-fit`'s FitAddon; `fit()` reports its own size. */
export class FakeFitAddon {
  static instances: FakeFitAddon[] = [];

  /** The size `fit()` gives the terminal. */
  cols = 100;
  rows = 40;
  calls = 0;
  terminal: FakeTerminal | null = null;

  constructor() {
    FakeFitAddon.instances.push(this);
  }

  fit(): void {
    this.calls += 1;
    if (this.terminal) {
      this.terminal.cols = this.cols;
      this.terminal.rows = this.rows;
    }
  }

  dispose(): void {}
}

/** Stand-in for the browser `WebSocket`; tests drive `open`, `emit`, `fail`. */
export class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;

  readyState = FakeWebSocket.CONNECTING;
  binaryType = '';
  /** Frames sent by the page, in order: binary input or resize JSON. */
  sent: (Uint8Array | string)[] = [];
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: unknown) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;

  constructor(readonly url: string) {
    FakeWebSocket.instances.push(this);
  }

  send(data: Uint8Array | string): void {
    this.sent.push(data);
  }

  close(): void {
    if (this.readyState === FakeWebSocket.CLOSED) return;
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code: 1006 });
  }

  /** Test helper: the connection opens. */
  open(): void {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.({});
  }

  /** Test helper: a binary output frame arrives from the server. */
  emit(bytes: Uint8Array): void {
    const buffer = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
    this.onmessage?.({ data: buffer });
  }

  /** Test helper: the socket fails, e.g. refused before the upgrade. */
  fail(): void {
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
}

/** Clears every fake so tests start from a blank slate. */
export function resetConsoleFakes(): void {
  FakeTerminal.instances = [];
  FakeFitAddon.instances = [];
  FakeWebSocket.instances = [];
}

export const lastTerminal = (): FakeTerminal | undefined => FakeTerminal.instances.at(-1);
export const lastFitAddon = (): FakeFitAddon | undefined => FakeFitAddon.instances.at(-1);
export const lastSocket = (): FakeWebSocket | undefined => FakeWebSocket.instances.at(-1);