// Tests the sidebar navigation: service grouping, owned and disabled kinds, unique hrefs, active links.
import { describe, expect, it } from 'vitest';
import { STATIC_KINDS, type KindEntry } from './kinds';
import { allNavItems, buildNav, buildServiceGroups, isActivePath } from './nav';

describe('buildNav', () => {
  it('groups the kinds by service in the hi-fi order, with the project sections after', () => {
    const groups = buildNav(STATIC_KINDS);
    expect(groups.map((g) => g.title)).toEqual([
      'Compute',
      'Storage',
      'Networking',
      'Identity & Access',
      'Observability',
      'Project',
    ]);
    expect(groups[0]?.items.map((i) => i.label)).toEqual(['Virtual Machines', 'Images', 'Devices']);
    expect(groups[2]?.items.map((i) => i.label)).toEqual([
      'VPC Networks',
      'Subnets',
      'Security Groups',
      'Pseudo-public IPs',
      'Public Endpoints',
      'Tailscale',
    ]);
  });

  it('hides owned and disabled kinds (no page of their own)', () => {
    const labels = allNavItems(buildNav(STATIC_KINDS)).map((i) => i.label);
    expect(labels).not.toContain('Gateways');

    const disabled: KindEntry = { ...STATIC_KINDS[0]!, enabled: false };
    const compute = buildServiceGroups([disabled]).find((g) => g.id === 'compute');
    expect(compute?.items.map((i) => i.label)).toEqual(['Images', 'Devices']);
  });

  it('adds a new kind and a new service without code changes (ARC-11)', () => {
    const functions: KindEntry = {
      kind: 'function',
      service: 'serverless',
      display_name: 'Functions',
      owned_only: false,
      enabled: true,
    };
    const groups = buildNav([...STATIC_KINDS, functions]);
    const titles = groups.map((g) => g.title);
    expect(titles.indexOf('Serverless')).toBe(titles.indexOf('Networking') + 1);
    expect(groups.find((g) => g.id === 'serverless')?.items).toEqual([
      { id: 'function', label: 'Functions', href: '/function' },
    ]);
  });

  it('gives every link a unique href', () => {
    const hrefs = allNavItems(buildNav(STATIC_KINDS)).map((i) => i.href);
    expect(new Set(hrefs).size).toBe(hrefs.length);
  });
});

describe('service page urls', () => {
  it('puts every service link at /<service>/<page>', () => {
    for (const group of buildServiceGroups(STATIC_KINDS)) {
      for (const item of group.items) {
        expect(item.href.startsWith(`/${group.id}/`), item.href).toBe(true);
      }
    }
  });
});

describe('isActivePath', () => {
  it('matches a page and the pages below it, but the Dashboard only itself', () => {
    expect(isActivePath('/virtual-machines', '/virtual-machines')).toBe(true);
    expect(isActivePath('/virtual-machines/abc', '/virtual-machines')).toBe(true);
    expect(isActivePath('/virtual-machines-old', '/virtual-machines')).toBe(false);
    expect(isActivePath('/virtual-machines', '/')).toBe(false);
    expect(isActivePath('/', '/')).toBe(true);
  });
});
