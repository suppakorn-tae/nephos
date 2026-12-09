// consoleUrl: the WebSocket URL contract from issue #51.

import { describe, expect, it } from 'vitest';
import { consoleUrl } from './console-url';

describe('consoleUrl', () => {
  it('consoleUrl uses wss on https and ws on http', () => {
    const id = '0190a000-0000-7000-8000-000000000001';
    expect(consoleUrl(id, 'serial', { protocol: 'https:', host: 'nephos.example.com' })).toBe(
      `wss://nephos.example.com/console/${id}?kind=serial`,
    );
    expect(consoleUrl(id, 'graphical', { protocol: 'https:', host: 'nephos.example.com' })).toBe(
      `wss://nephos.example.com/console/${id}?kind=graphical`,
    );
    expect(consoleUrl('vm-1', 'serial', { protocol: 'http:', host: 'localhost:3000' })).toBe(
      'ws://localhost:3000/console/vm-1?kind=serial',
    );
  });
});