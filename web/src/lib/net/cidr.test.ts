// Unit tests for the IPv4/CIDR helpers that drive the address map and the add-subnet validation.

import { describe, expect, it } from 'vitest';
import {
  cidrContains,
  cidrsOverlap,
  countBlocks,
  describeSubnet,
  isValidCidr,
  layoutAddressMap,
  nextFreeBlock,
  parseCidr,
  parseIpv4,
  subnetAddressing,
} from './cidr';

describe('parseIpv4', () => {
  it('accepts a dotted quad', () => {
    const value = 172 * 2 ** 24 + 16 * 2 ** 16 + 4 * 2 ** 8 + 10;
    expect(parseIpv4('172.16.4.10')).toEqual({ text: '172.16.4.10', value });
  });
  it('rejects out-of-range and malformed input', () => {
    expect(parseIpv4('256.0.0.1')).toBeNull();
    expect(parseIpv4('1.2.3')).toBeNull();
    expect(parseIpv4('1.2.3.4.5')).toBeNull();
    expect(parseIpv4('01.2.3.4')?.text).toBe('1.2.3.4'); // leading zero is still a number
    expect(parseIpv4('1.2.3.')).toBeNull();
    expect(parseIpv4('')).toBeNull();
    expect(parseIpv4(' 10.10.40.1 ')).not.toBeNull(); // surrounding space is trimmed
  });
});

describe('parseCidr', () => {
  it('canonicalises host bits down to the network address', () => {
    const block = parseCidr('172.16.4.10/24');
    expect(block?.cidr).toBe('172.16.4.0/24');
    expect(block?.broadcast).toBe(172 * 2 ** 24 + 16 * 2 ** 16 + 4 * 2 ** 8 + 255);
    expect(block?.usable).toBe(254);
  });
  it('reports no assignable range for /31 and /32', () => {
    expect(parseCidr('10.0.0.0/31')?.usable).toBe(0);
    expect(parseCidr('10.0.0.5/32')?.usable).toBe(0);
  });
  it('keeps very large ranges accurate (no 32-bit overflow)', () => {
    const block = parseCidr('10.0.0.0/8');
    expect(block?.network).toBe(10 * 2 ** 24);
    expect(block?.broadcast).toBe(10 * 2 ** 24 + 2 ** 24 - 1);
    expect(block?.size).toBe(2 ** 24);
  });
  it('rejects invalid blocks', () => {
    expect(isValidCidr('172.16.4.0/33')).toBe(false);
    expect(isValidCidr('172.16.4.0/')).toBe(false);
    expect(isValidCidr('172.16.4.0/24/24')).toBe(false);
    expect(isValidCidr('not a cidr')).toBe(false);
    expect(isValidCidr('172.16.4.0/24')).toBe(true);
  });
});

describe('overlap and containment', () => {
  it('detects overlapping blocks', () => {
    const a = parseCidr('172.16.4.0/24')!;
    const b = parseCidr('172.16.4.128/25')!;
    const c = parseCidr('172.16.5.0/24')!;
    expect(cidrsOverlap(a, b)).toBe(true);
    expect(cidrsOverlap(a, c)).toBe(false);
  });
  it('knows when one block sits inside another', () => {
    const range = parseCidr('172.16.0.0/20')!;
    const inner = parseCidr('172.16.8.0/24')!;
    const outside = parseCidr('172.17.0.0/24')!;
    expect(cidrContains(range, inner)).toBe(true);
    expect(cidrContains(range, outside)).toBe(false);
    expect(cidrContains(range, range)).toBe(true);
  });
});

describe('countBlocks', () => {
  it('counts the /24 blocks in a /20 range', () => {
    expect(countBlocks(parseCidr('172.16.0.0/20')!)).toBe(16);
  });
  it('is one for an exact /24 range', () => {
    expect(countBlocks(parseCidr('172.16.4.0/24')!)).toBe(1);
  });
  it('refuses blocks larger than the range', () => {
    expect(countBlocks(parseCidr('192.168.0.16/28')!, 24)).toBeNull();
  });
});

describe('layoutAddressMap', () => {
  const range = parseCidr('172.16.0.0/20')!;
  const subnets = [parseCidr('172.16.4.0/24')!, parseCidr('172.16.8.0/24')!];

  it('marks the used blocks and leaves the rest free', () => {
    const names = new Map([
      ['172.16.4.0/24', { id: 'a', name: 'subnet-a' }],
      ['172.16.8.0/24', { id: 'g', name: 'subnet-gpu' }],
    ]);
    const map = layoutAddressMap(range, subnets, names);
    expect(map.total).toBe(16);
    expect(map.truncated).toBe(false);
    expect(map.blocks).toHaveLength(16);
    expect(map.blocks.at(0)?.subnet).toBeNull();
    expect(map.blocks.at(0)?.cidr).toBe('172.16.0.0/24');
    expect(map.blocks.at(4)?.subnet).toEqual({ id: 'a', name: 'subnet-a' });
    expect(map.blocks.at(8)?.subnet?.name).toBe('subnet-gpu');
  });
  it('caps the laid-out blocks but still reports the true total', () => {
    const map = layoutAddressMap(range, [], new Map(), 24, 4);
    expect(map.blocks).toHaveLength(4);
    expect(map.total).toBe(16);
    expect(map.truncated).toBe(true);
  });
});

describe('nextFreeBlock', () => {
  it('suggests the block above the highest one in use (hi-fi: 172.16.9.0/24)', () => {
    const range = parseCidr('172.16.0.0/20')!;
    const existing = [parseCidr('172.16.4.0/24')!, parseCidr('172.16.8.0/24')!];
    expect(nextFreeBlock(range, existing)).toBe('172.16.9.0/24');
  });
  it('falls back to the first block of an empty range', () => {
    expect(nextFreeBlock(parseCidr('10.10.0.0/20')!, [])).toBe('10.10.0.0/24');
  });
  it('wraps to a gap below the highest block when the top is full', () => {
    const range = parseCidr('172.16.0.0/20')!; // blocks 0..15
    const existing = [
      parseCidr('172.16.1.0/24')!, // index 1 taken
      ...[15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2].map((i) =>
        parseCidr(`172.16.${i}.0/24`)!,
      ),
    ];
    // indexes 2..15 and 0? index 0 is free (only 1..15 taken).
    expect(nextFreeBlock(range, existing)).toBe('172.16.0.0/24');
  });
  it('ignores blocks outside the range and returns null when full', () => {
    const range = parseCidr('172.16.4.0/24')!; // a single /24
    expect(nextFreeBlock(range, [parseCidr('10.0.0.0/24')!])).toBe('172.16.4.0/24');
    expect(nextFreeBlock(range, [parseCidr('172.16.4.0/24')!])).toBeNull();
  });
  it('refuses to suggest when a block is larger than the range', () => {
    expect(nextFreeBlock(parseCidr('192.168.0.0/28')!, [])).toBeNull();
  });
});

describe('subnetAddressing', () => {
  it('defaults the gateway to the first usable address', () => {
    const addr = subnetAddressing(parseCidr('172.16.4.0/24')!);
    expect(addr.network).toBe('172.16.4.0');
    expect(addr.broadcast).toBe('172.16.4.255');
    expect(addr.gateway).toBe('172.16.4.1');
    expect(addr.firstUsable).toBe('172.16.4.1');
    expect(addr.lastUsable).toBe('172.16.4.254');
    expect(addr.usable).toBe(254);
  });
  it('honours a gateway hint and drops an unparseable one', () => {
    expect(subnetAddressing(parseCidr('172.16.4.0/24')!, '172.16.4.9').gateway).toBe('172.16.4.9');
    expect(subnetAddressing(parseCidr('172.16.4.0/24')!, 'nope').gateway).toBe('172.16.4.1');
  });
});

describe('describeSubnet', () => {
  it('renders the hi-fi free label', () => {
    expect(describeSubnet('172.16.4.0/24', 238)).toBe('172.16.4.0/24 · 238 free');
    expect(describeSubnet('172.16.4.0/24', null)).toBe('172.16.4.0/24');
  });
});
