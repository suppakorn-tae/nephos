// Colour-independent address map of a VPC range: which /24 blocks a subnet holds and which are free.

'use client';

import type { SubnetView } from '@/api/networking';
import { cn } from '@/components/ui/cn';
import { StatusCheckIcon, StatusHollowIcon } from '@/components/ui/icons';
import {
  MAX_MAP_BLOCKS,
  layoutAddressMap,
  parseCidr,
  type Cidr,
} from '@/lib/net/cidr';

// — The map itself ---------------------------------------------------------------------------

/**
 * Renders the VPC's address space as a grid of `/24` blocks so a person can see
 * where the room is before adding a subnet. Colour only reinforces the state —
 * every block also carries its CIDR, a distinct glyph and a word ("in use by
 * subnet-a" / "free"), so the map stays readable without colour (WCAG 2.2 AA,
 * 1.4.1). The whole region has an accessible name and every block an accessible
 * description.
 */
export function AddressMap({
  vpcCidr,
  subnets,
}: {
  vpcCidr: string;
  subnets: readonly SubnetView[];
}) {
  const range = parseCidr(vpcCidr);
  if (!range) {
    return (
      <p className="text-sm text-fg-secondary">
        The range <code className="font-mono">{vpcCidr || '—'}</code> is not a valid IPv4 block,
        so it cannot be mapped.
      </p>
    );
  }

  const parsed: Cidr[] = [];
  const names = new Map<string, { id: string; name: string }>();
  for (const subnet of subnets) {
    const block = parseCidr(subnet.cidr);
    if (!block) continue;
    parsed.push(block);
    names.set(block.cidr, { id: subnet.id, name: subnet.name });
  }

  const map = layoutAddressMap(range, parsed, names, 24, MAX_MAP_BLOCKS);
  const used = map.blocks.filter((block) => block.subnet !== null).length;
  const free = map.total - used;

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h3 className="text-sm font-semibold text-fg" id={`map-${range.cidr}`}>
          Address map
        </h3>
        <p className="text-sm text-fg-secondary">
          {used} of {map.total} /24 blocks in use
          <span className="text-fg-muted"> · {Math.max(free, 0)} free</span>
        </p>
      </div>

      <Legend />

      <ul
        role="list"
        aria-label={`Address map of ${range.cidr}: ${used} of ${map.total} blocks in use`}
        className="grid grid-cols-[repeat(auto-fill,minmax(9rem,1fr))] gap-2"
      >
        {map.blocks.map((block) => {
          const inUse = block.subnet !== null;
          const label = inUse
            ? `${block.cidr}: in use by ${block.subnet?.name}`
            : `${block.cidr}: free`;
          return (
            <li
              key={block.cidr}
              role="listitem"
              aria-label={label}
              className={cn(
                'flex flex-col gap-0.5 rounded-sm px-2.5 py-2 text-sm outline-none',
                inUse
                  ? 'border border-border-strong bg-layer-3 text-fg'
                  : 'border border-dashed border-border bg-layer text-fg-secondary',
              )}
            >
              <span className="flex items-center gap-1.5 font-medium">
                <StatusGlyph inUse={inUse} />
                <code className="font-mono text-xs">{block.cidr}</code>
              </span>
              <span className={cn('truncate text-xs', inUse ? 'text-fg-secondary' : 'text-fg-muted')}>
                {inUse ? block.subnet?.name : 'Free'}
              </span>
            </li>
          );
        })}
      </ul>

      {map.truncated ? (
        <p className="text-xs text-fg-muted" role="note">
          Showing the first {MAX_MAP_BLOCKS} of {map.total} blocks — the range is too large to map
          in full. The counts above are complete.
        </p>
      ) : null}
    </div>
  );
}

function StatusGlyph({ inUse }: { inUse: boolean }) {
  // Filled check for "in use", hollow ring for "free": the shape, not the hue, carries the state.
  return inUse ? (
    <StatusCheckIcon className="size-3.5 shrink-0 text-accent-text" aria-hidden="true" />
  ) : (
    <StatusHollowIcon className="size-3.5 shrink-0 text-fg-muted" aria-hidden="true" />
  );
}

function Legend() {
  return (
    <div
      className="flex flex-wrap items-center gap-x-5 gap-y-2 rounded-sm border border-border bg-layer-2 px-3 py-2 text-xs text-fg-secondary"
      aria-label="Map legend"
    >
      <span className="flex items-center gap-1.5">
        <span
          aria-hidden="true"
          className="inline-flex size-4 items-center justify-center rounded-sm border border-border-strong bg-layer-3"
        >
          <StatusCheckIcon className="size-3 text-accent-text" />
        </span>
        In use by a subnet
      </span>
      <span className="flex items-center gap-1.5">
        <span
          aria-hidden="true"
          className="inline-flex size-4 items-center justify-center rounded-sm border border-dashed border-border bg-layer"
        />
        Free
      </span>
    </div>
  );
}
