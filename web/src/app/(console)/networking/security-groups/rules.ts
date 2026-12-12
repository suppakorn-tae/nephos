// Security group rule fields, validation and sentence formatting.
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { parseCidr } from '@/lib/net/cidr';

export type Group = components['schemas']['ResourceView'];
export type Direction = 'in' | 'out';
export type Rule = {
  direction: Direction;
  action: components['schemas']['ActionView'];
  protocol: components['schemas']['ProtocolView'];
  peer_cidr: string | null;
  peer_group_id: string | null;
  ports: string | null;
  comment: string | null;
};

export const actions = { accept: 'Allow', drop: 'Drop', reject: 'Reject' };
export const protocols = { any: 'Any protocol', tcp: 'TCP', udp: 'UDP', icmp: 'ICMP' };

export const api = () => createNephosClient({ baseUrl: window.location.origin });
export const collection = '/api/projects/{id}/{kind}';
export const resource = '/api/projects/{id}/{kind}/{resource_id}';
export const projectPath = (id: string) => ({ id, kind: 'secgroup' });

export function blankRule(direction: Direction): Rule {
  return { direction, action: 'accept', protocol: 'any', peer_cidr: null, peer_group_id: null, ports: null, comment: null };
}

function validPorts(ports: string) {
  const match = /^(\d+)(?:-(\d+))?$/.exec(ports);
  if (!match) return false;
  const start = Number(match[1]);
  const end = Number(match[2] ?? match[1]);
  return start >= 1 && end <= 65535 && start <= end;
}

export function ruleErrors(rule: Rule, peers: Group[]) {
  return {
    cidr: !!rule.peer_cidr && !parseCidr(rule.peer_cidr),
    group: !!rule.peer_group_id && !peers.some((peer) => peer.id === rule.peer_group_id),
    ports: !!rule.ports && (!['tcp', 'udp'].includes(rule.protocol) || !validPorts(rule.ports)),
    comment: !!rule.comment && (!/^[ -~]{1,150}$/.test(rule.comment) || rule.comment !== rule.comment.trim()),
  };
}

// Reject unknown fields so a replacement cannot silently discard an unsupported rule.
export function readRules(spec: unknown): Rule[] {
  const rules = (spec as { rules?: unknown } | null)?.rules;
  if (!spec || Object.keys(spec).length !== 1 || !Array.isArray(rules) || !rules.every(isRule)) {
    throw new Error('The security group rules are unavailable or use an unsupported format.');
  }
  return rules;
}

function isRule(value: unknown): value is Rule {
  if (!value || typeof value !== 'object') return false;
  const rule = value as Record<string, unknown>;
  const fields = Object.keys(blankRule('in'));
  return Object.keys(rule).length === fields.length && fields.every((field) => Object.hasOwn(rule, field)) &&
    (rule.direction === 'in' || rule.direction === 'out') &&
    typeof rule.action === 'string' && Object.hasOwn(actions, rule.action) &&
    typeof rule.protocol === 'string' && Object.hasOwn(protocols, rule.protocol) &&
    [rule.peer_cidr, rule.peer_group_id, rule.ports, rule.comment].every((field) => field === null || (typeof field === 'string' && field !== '')) &&
    !(rule.peer_cidr && rule.peer_group_id);
}

export function sentence(rule: Rule, peers: Group[]) {
  const protocol = rule.protocol === 'any' ? 'all traffic' : protocols[rule.protocol];
  const ports = rule.ports ? ` on port ${rule.ports}` : '';
  const route = rule.direction === 'in' ? 'from' : 'to';
  const peer = rule.peer_group_id
    ? peers.find(({ id }) => id === rule.peer_group_id)?.name ?? 'an unavailable security group'
    : rule.peer_cidr ?? 'anywhere';
  return `${actions[rule.action]} ${protocol}${ports} ${route} ${peer}`;
}

export function errorMessage(error: unknown, fallback: string) {
  return error instanceof Error && !(error instanceof TypeError) ? error.message : fallback;
}
