// Builds the WebSocket URL of a Virtual Machine console session (issue #51).

export type ConsoleKind = 'serial' | 'graphical';

/** The slice of `window.location` the URL builder needs; tests pass a fake. */
export interface LocationLike {
  readonly protocol: string;
  readonly host: string;
}

/**
 * `wss://` on https pages, `ws://` otherwise. The host comes from
 * `NEXT_PUBLIC_NEPHOS_WS_ORIGIN` when set (dev: the API on :8080), else from
 * the page host (prod: same origin, Caddy proxies `/console` to the API).
 * Refusals (401/403/404/409/503) happen before the upgrade, so the browser
 * only ever sees a failed connect.
 */
export function consoleUrl(
  vmId: string,
  kind: ConsoleKind,
  loc: LocationLike = window.location,
): string {
  const scheme = loc.protocol === 'https:' ? 'wss' : 'ws';
  const host = process.env.NEXT_PUBLIC_NEPHOS_WS_ORIGIN ?? loc.host;
  return `${scheme}://${host}/console/${vmId}?kind=${kind}`;
}