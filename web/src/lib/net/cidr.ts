// IPv4 and CIDR helpers for the networking pages: parse, validate, compare and lay out the VPC address map.

/**
 * Everything here is pure and dependency-free so the address map, the
 * "next free /24" suggestion and the overlap check can be unit-tested in Node.
 * Values stay as plain numbers (an IPv4 address is at most 2^32-1, well inside
 * the safe-integer range), so no 32-bit bitwise coercion is used anywhere —
 * that keeps `/8` and `/0` ranges correct.
 */

/** The block size the console hands out when adding a subnet (hi-fi: /24). */
export const DEFAULT_BLOCK_PREFIX = 24;

/** Hard cap on how many blocks the address map lays out before summarising. */
export const MAX_MAP_BLOCKS = 512;

export interface IPv4Address {
  /** Canonical dotted-quad text, e.g. `172.16.4.0`. */
  readonly text: string;
  /** Numeric value of the address, `0 … 2^32-1`. */
  readonly value: number;
}

/** A parsed, canonical network block (`a.b.c.d/pp` with the network address). */
export interface Cidr {
  /** Canonical `network/prefix` text. */
  readonly cidr: string;
  /** Canonical network address text. */
  readonly networkText: string;
  readonly network: number;
  readonly broadcast: number;
  readonly prefix: number;
  /** Total addresses in the block, `2^(32-prefix)`. */
  readonly size: number;
  /** First assignable host address, or `null` when the block has none (/31, /32). */
  readonly firstUsable: number | null;
  /** Last assignable host address, or `null` when the block has none (/31, /32). */
  readonly lastUsable: number | null;
  /** Number of assignable host addresses. */
  readonly usable: number;
}

/** One cell of the address map: a `/24` block inside the VPC range. */
export interface AddressBlock {
  readonly cidr: string;
  readonly network: number;
  readonly broadcast: number;
  /** The subnet occupying this block, or `null` when the block is free. */
  readonly subnet: AddressBlockSubnet | null;
}

export interface AddressBlockSubnet {
  readonly id: string;
  readonly name: string;
}

function sizeFor(prefix: number): number {
  // 2^(32-prefix). prefix is validated 0…32 before this is called.
  return Math.pow(2, 32 - prefix);
}

function intToText(value: number): string {
  const a = Math.floor(value / 2 ** 24) % 256;
  const b = Math.floor(value / 2 ** 16) % 256;
  const c = Math.floor(value / 2 ** 8) % 256;
  const d = value % 256;
  return `${a}.${b}.${c}.${d}`;
}

/**
 * Parse a dotted-quad IPv4 address. Returns `null` for anything that is not
 * four dot-separated integers in `0…255` (no leading `+`, no empty octet, no
 * `256`, no whitespace).
 */
export function parseIpv4(text: string): IPv4Address | null {
  if (typeof text !== 'string') return null;
  const parts = text.trim().split('.');
  if (parts.length !== 4) return null;
  let value = 0;
  for (const part of parts) {
    if (part.length === 0 || part.length > 3) return null;
    if (!/^[0-9]+$/.test(part)) return null;
    const octet = Number.parseInt(part, 10);
    if (!Number.isInteger(octet) || octet < 0 || octet > 255) return null;
    value = value * 256 + octet;
  }
  return { text: intToText(value), value };
}

/** Dotted-quad text of a numeric address, or `''` when it is out of range. */
export function ipv4Text(value: number): string {
  if (!Number.isInteger(value) || value < 0 || value >= 2 ** 32) return '';
  return intToText(value);
}

/**
 * Parse and canonicalise a CIDR block, e.g. `172.16.4.10/24` becomes
 * `172.16.4.0/24`. Returns `null` when the address or the prefix is invalid.
 */
export function parseCidr(raw: string): Cidr | null {
  if (typeof raw !== 'string') return null;
  const [ipPart, prefixPart, ...rest] = raw.trim().split('/');
  if (rest.length > 0 || prefixPart === undefined) return null;
  if (!/^[0-9]+$/.test(prefixPart)) return null;
  const prefix = Number.parseInt(prefixPart, 10);
  if (!Number.isInteger(prefix) || prefix < 0 || prefix > 32) return null;
  const ip = parseIpv4(ipPart ?? '');
  if (!ip) return null;

  const size = sizeFor(prefix);
  const network = Math.floor(ip.value / size) * size;
  const broadcast = network + size - 1;

  // /31 and /32 are point-to-point / host routes with no assignable range.
  const hasUsable = prefix <= 30;
  const firstUsable = hasUsable ? network + 1 : null;
  const lastUsable = hasUsable ? broadcast - 1 : null;
  const usable = hasUsable ? size - 2 : 0;

  const networkText = intToText(network);
  return {
    cidr: `${networkText}/${prefix}`,
    networkText,
    network,
    broadcast,
    prefix,
    size,
    firstUsable,
    lastUsable,
    usable,
  };
}

/** True when `raw` is a syntactically valid, canonical-or-normalisable CIDR block. */
export function isValidCidr(raw: string): boolean {
  return parseCidr(raw) !== null;
}

/** True when the two blocks share at least one address. */
export function cidrsOverlap(a: Cidr, b: Cidr): boolean {
  return a.network <= b.broadcast && b.network <= a.broadcast;
}

/** True when `inner` lies entirely inside `outer` (equal blocks count as inside). */
export function cidrContains(outer: Cidr, inner: Cidr): boolean {
  return outer.network <= inner.network && inner.broadcast <= outer.broadcast;
}

function alignDown(value: number, size: number): number {
  return Math.floor(value / size) * size;
}

/**
 * Count how many `blockPrefix` blocks fit inside `range`. Returns `null` when
 * the block is larger than the range (a `/24` map cannot cover a `/26` VPC).
 */
export function countBlocks(range: Cidr, blockPrefix = DEFAULT_BLOCK_PREFIX): number | null {
  if (blockPrefix < range.prefix) return null;
  const blockSize = sizeFor(blockPrefix);
  if (range.size % blockSize !== 0) return null;
  return Math.round(range.size / blockSize);
}

interface BlockScan {
  readonly blocks: AddressBlock[];
  readonly total: number;
  readonly truncated: boolean;
}

function subnetFor(
  block: { network: number; broadcast: number },
  subnets: readonly Cidr[],
  names: ReadonlyMap<string, AddressBlockSubnet>,
): AddressBlockSubnet | null {
  for (const subnet of subnets) {
    if (subnet.network <= block.broadcast && block.network <= subnet.broadcast) {
      return names.get(subnet.cidr) ?? { id: subnet.cidr, name: subnet.cidr };
    }
  }
  return null;
}

/**
 * Lay the VPC range out as a row of `blockPrefix` blocks and mark which ones a
 * subnet already occupies. This is the data behind the address map.
 *
 * The list is capped at `limit` (default {@link MAX_MAP_BLOCKS}); `total` is
 * always the true count and `truncated` says whether the caller must show a
 * "too large to map" note instead of pretending the list is complete.
 */
export function layoutAddressMap(
  range: Cidr,
  subnets: readonly Cidr[],
  names: ReadonlyMap<string, AddressBlockSubnet> = new Map(),
  blockPrefix = DEFAULT_BLOCK_PREFIX,
  limit = MAX_MAP_BLOCKS,
): BlockScan {
  const total = countBlocks(range, blockPrefix);
  if (total === null) return { blocks: [], total: 0, truncated: false };

  const blockSize = sizeFor(blockPrefix);
  const blocks: AddressBlock[] = [];
  const rendered = Math.min(total, limit);
  for (let index = 0; index < rendered; index += 1) {
    const network = range.network + index * blockSize;
    const broadcast = network + blockSize - 1;
    const block = { network, broadcast };
    blocks.push({
      cidr: `${intToText(network)}/${blockPrefix}`,
      network,
      broadcast,
      subnet: subnetFor(block, subnets, names),
    });
  }
  return { blocks, total, truncated: total > rendered };
}

/**
 * Suggest the next free block in the VPC range, the way the hi-fi "Add subnet"
 * dialog does: pick the block just after the highest allocated one and, if that
 * is taken, keep walking upward; only then wrap to the start of the range. This
 * keeps new subnets contiguous at the top of the VPC instead of scattering them.
 *
 * `existing` are the CIDRs already in use (the other subnets). Returns `null`
 * when no aligned, non-overlapping block fits (the range is full or too small).
 */
export function nextFreeBlock(
  range: Cidr,
  existing: readonly Cidr[],
  blockPrefix = DEFAULT_BLOCK_PREFIX,
): string | null {
  const total = countBlocks(range, blockPrefix);
  if (total === null || total === 0) return null;

  const blockSize = sizeFor(blockPrefix);

  // Blocks that collide with an existing allocation, by their aligned index.
  const taken = new Set<number>();
  for (const subnet of existing) {
    if (subnet.broadcast < range.network || subnet.network > range.broadcast) continue;
    const firstIndex = Math.floor(alignDown(subnet.network, blockSize) / blockSize);
    const lastIndex = Math.floor(subnet.broadcast / blockSize);
    const rangeFirst = Math.floor(range.network / blockSize);
    for (let i = firstIndex; i <= lastIndex; i += 1) {
      if (i >= rangeFirst) taken.add(i - rangeFirst);
    }
  }

  const highestAllocated = [...taken].reduce((max, i) => (i > max ? i : max), -1);
  const start = highestAllocated + 1;

  for (let step = 0; step < total; step += 1) {
    const index = (start + step) % total;
    if (!taken.has(index)) {
      return `${intToText(range.network + index * blockSize)}/${blockPrefix}`;
    }
  }
  return null;
}

/** Reserved / assignable addresses of one subnet, for the detail header. */
export interface SubnetAddressing {
  readonly network: string;
  readonly broadcast: string;
  readonly gateway: string | null;
  readonly firstUsable: string | null;
  readonly lastUsable: string | null;
  readonly usable: number;
}

/**
 * Describe how one subnet block is addressed. The gateway defaults to the
 * first assignable address (the SDN convention) unless `gatewayHint` says
 * otherwise; `null` is passed through so the caller can show "—".
 */
export function subnetAddressing(
  subnet: Cidr,
  gatewayHint: string | null = null,
): SubnetAddressing {
  const fallback = subnet.firstUsable === null ? null : intToText(subnet.firstUsable);
  const gateway = gatewayHint && parseIpv4(gatewayHint) ? gatewayHint : fallback;
  return {
    network: subnet.networkText,
    broadcast: intToText(subnet.broadcast),
    gateway,
    firstUsable: subnet.firstUsable === null ? null : intToText(subnet.firstUsable),
    lastUsable: subnet.lastUsable === null ? null : intToText(subnet.lastUsable),
    usable: subnet.usable,
  };
}

/** `172.16.4.0/24 · 254 free` style label used across the networking pages. */
export function describeSubnet(cidr: string, free: number | null): string {
  const freeText = free === null ? '' : ` · ${free} free`;
  return `${cidr}${freeText}`;
}
