// Edits the ordered inbound and outbound rules of a VPC firewall.
'use client';

import { useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';
import { isValidCidr } from '@/lib/net/cidr';

type Rule = components['schemas']['RuleView'];
type Firewall = components['schemas']['VpcFirewallView'];
type Direction = 'inbound' | 'outbound';
const path = '/api/projects/{id}/vpcs/{vpc_id}/firewall' as const;
const actions = [{ id: 'accept', label: 'Allow' }, { id: 'drop', label: 'Drop' }, { id: 'reject', label: 'Reject' }];
const protocols = [{ id: 'any', label: 'Any protocol' }, { id: 'tcp', label: 'TCP' }, { id: 'udp', label: 'UDP' }, { id: 'icmp', label: 'ICMP' }];
const blank = (): Rule => ({ action: 'accept', protocol: 'any', peer: null, ports: null, comment: null });

function sentence(rule: Rule, direction: Direction) {
  const action = actions.find((item) => item.id === rule.action)?.label;
  const protocol = rule.protocol === 'any' ? 'all traffic' : rule.protocol.toUpperCase();
  return `${action} ${protocol}${rule.ports ? ` ${rule.ports}` : ''} ${direction === 'inbound' ? 'from' : 'to'} ${rule.peer || 'anywhere'}`;
}
function validPorts(value: string) {
  if (!value) return true;
  if (!/^\d+(?:-\d+)?$/.test(value)) return false;
  const parts = value.split('-');
  const start = Number(parts[0]);
  const end = Number(parts[1] ?? parts[0]);
  return start >= 1 && end <= 65535 && start <= end;
}

export function FirewallEditor({ projectId, vpcId }: { projectId: string; vpcId: string }) {
  const [firewall, setFirewall] = useState<Firewall | null>(null);
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);
  const [reload, setReload] = useState(0);
  const [edit, setEdit] = useState<{ direction: Direction; index: number | null; rule: Rule } | null>(null);
  const [submitted, setSubmitted] = useState(false);
  const [dirty, setDirty] = useState(false);
  const params = { path: { id: projectId, vpc_id: vpcId } };

  useEffect(() => {
    let live = true;
    createNephosClient({ baseUrl: '' }).GET(path, { params: { path: { id: projectId, vpc_id: vpcId } }, credentials: 'include' })
      .then(({ data, error }) => { if (live) { if (data) setFirewall(data); else setError(error?.error ?? 'Could not load firewall rules.'); } })
      .catch(() => { if (live) setError('Could not reach the firewall service.'); });
    return () => { live = false; };
  }, [projectId, vpcId, reload]);

  function change(direction: Direction, rules: Rule[]) {
    setFirewall((current) => current && { ...current, [direction]: rules });
    setDirty(true);
    setError('');
  }
  function saveRule() {
    if (!edit || !firewall) return;
    setSubmitted(true);
    const { rule, direction, index } = edit;
    if ((rule.peer && !isValidCidr(rule.peer)) || !validPorts(rule.ports ?? '') || (rule.ports && !['tcp', 'udp'].includes(rule.protocol))) return;
    const rules = [...firewall[direction]];
    const clean = { ...rule, peer: rule.peer?.trim() || null, ports: rule.ports?.trim() || null, comment: rule.comment?.trim() || null };
    if (index === null) rules.push(clean); else rules[index] = clean;
    change(direction, rules);
    setEdit(null);
  }
  async function save() {
    if (!firewall) return;
    setPending(true); setError('');
    try {
      const result = await createNephosClient({ baseUrl: '' }).PUT(path, { params, body: { inbound: firewall.inbound, outbound: firewall.outbound }, credentials: 'include' });
      if (result.data) { setFirewall(result.data); setDirty(false); }
      else setError(result.error?.error ?? 'Could not save firewall rules.');
    } catch { setError('Could not reach the firewall service.'); }
    finally { setPending(false); }
  }
  function begin(direction: Direction, index: number | null) {
    if (!firewall) return;
    const rule = index === null ? blank() : firewall[direction][index];
    if (!rule) return;
    setSubmitted(false);
    setEdit({ direction, index, rule: { ...rule } });
  }
  function update(rule: Partial<Rule>) { setEdit((current) => current && { ...current, rule: { ...current.rule, ...rule } }); }

  return <section aria-label="Firewall" className="flex flex-col gap-4">
    <div><h2 className="text-lg font-semibold text-fg">Firewall</h2>
      {firewall && <p className="text-sm text-fg-secondary">Default: {firewall.defaults}</p>}</div>
    {error && <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>}
    {!firewall && (error ? <Button variant="secondary" onPress={() => { setError(''); setReload((v) => v + 1); }}>Try again</Button> : <p role="status">Loading firewall rules…</p>)}
    {firewall && <>
      {(['inbound', 'outbound'] as const).map((direction) => <div key={direction} className="flex flex-col gap-2 rounded-sm border border-border p-4">
        <h3 className="font-semibold capitalize">{direction} rules</h3>
        {firewall[direction].length === 0 && <p className="text-sm text-fg-secondary">No {direction} rules. The default applies.</p>}
        <ol className="flex flex-col gap-2">{firewall[direction].map((rule, index) => <li key={index} className="flex flex-wrap items-center justify-between gap-2 border-b border-border py-2">
          <span>{sentence(rule, direction)}{rule.comment ? ` — ${rule.comment}` : ''}</span>
          <span className="flex flex-wrap gap-1">
            <Button variant="ghost" size="sm" aria-label={`Edit ${direction} rule ${index + 1}`} isDisabled={pending || !!edit} onPress={() => begin(direction, index)}>Edit</Button>
            <Button variant="ghost" size="sm" aria-label={`Delete ${direction} rule ${index + 1}`} isDisabled={pending || !!edit} onPress={() => change(direction, firewall[direction].filter((_, i) => i !== index))}>Delete</Button>
            {([-1, 1] as const).map((offset) => <Button key={offset} variant="ghost" size="sm" aria-label={`Move ${direction} rule ${index + 1} ${offset === -1 ? 'up' : 'down'}`} isDisabled={pending || !!edit || index + offset < 0 || index + offset >= firewall[direction].length} onPress={() => { const rules = [...firewall[direction]]; const [moved] = rules.splice(index, 1); if (moved) rules.splice(index + offset, 0, moved); change(direction, rules); }}>{offset === -1 ? '↑' : '↓'}</Button>)}
          </span>
        </li>)}</ol>
        <div><Button variant="secondary" size="sm" isDisabled={pending || !!edit} onPress={() => begin(direction, null)}>Add {direction} rule</Button></div>
      </div>)}
      {edit && <div className="flex flex-col gap-3 rounded-sm border border-border p-4" role="group" aria-label={`${edit.index === null ? 'Add' : 'Edit'} ${edit.direction} rule`}>
        <h3 className="font-semibold">{edit.index === null ? 'Add' : 'Edit'} {edit.direction} rule</h3>
        <Select label="Action" value={edit.rule.action} onChange={(key) => key && update({ action: key as Rule['action'] })} items={actions}>{(item) => <SelectItem id={item.id}>{item.label}</SelectItem>}</Select>
        <Select label="Protocol" value={edit.rule.protocol} onChange={(key) => key && update({ protocol: key as Rule['protocol'] })} items={protocols}>{(item) => <SelectItem id={item.id}>{item.label}</SelectItem>}</Select>
        <TextField label={edit.direction === 'inbound' ? 'Source CIDR' : 'Destination CIDR'} description="Leave blank for anywhere." value={edit.rule.peer ?? ''} onChange={(peer) => update({ peer })} isInvalid={submitted && !!edit.rule.peer && !isValidCidr(edit.rule.peer)} errorMessage="Enter a valid IPv4 CIDR." />
        <TextField label="Ports" description="Optional single port or range for TCP or UDP." value={edit.rule.ports ?? ''} onChange={(ports) => update({ ports })} isInvalid={submitted && (!validPorts(edit.rule.ports ?? '') || (!!edit.rule.ports && !['tcp', 'udp'].includes(edit.rule.protocol)))} errorMessage="Enter a valid port or range (1–65535) with TCP or UDP." />
        <TextField label="Comment" value={edit.rule.comment ?? ''} onChange={(comment) => update({ comment })} />
        <div className="flex gap-2"><Button onPress={saveRule}>Apply rule</Button><Button variant="secondary" onPress={() => setEdit(null)}>Cancel</Button></div>
      </div>}
      <div><Button onPress={save} isPending={pending} isDisabled={!dirty || !!edit}>Save firewall rules</Button></div>
    </>}
  </section>;
}
