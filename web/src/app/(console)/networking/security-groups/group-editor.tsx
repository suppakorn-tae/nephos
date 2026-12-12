// Edits a group's ordered inbound and outbound rules before submitting them together.
'use client';

import { useEffect, useState } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import { parseCidr } from '@/lib/net/cidr';
import {
  actions, api, blankRule, collection, errorMessage, projectPath, protocols,
  readRules, resource, ruleErrors, sentence, type Group, type Rule,
} from './rules';

type GroupDraft = { name: string; rules: Rule[] };
type RuleDraft = { rule: Rule; index: number | null };
type EditorProps = {
  projectId: string;
  group: Group | null;
  groups: Group[];
  onClose: () => void;
  onSaved: () => void;
};

export function GroupEditor({ projectId, group, groups, onClose, onSaved }: EditorProps) {
  const id = group?.id;
  const [initial, setInitial] = useState<GroupDraft | null>(group ? null : { name: '', rules: [] });
  const [error, setError] = useState('');
  const [version, setVersion] = useState(0);
  const [pending, setPending] = useState(false);
  const params = { path: projectPath(projectId) };
  const peers = groups.filter((row) => row.id !== id && !row.deleting_at && row.phase !== 'deleting');

  useEffect(() => {
    if (!id) return;
    const request = new AbortController();
    api().GET(resource, {
      params: { path: { ...projectPath(projectId), resource_id: id } }, signal: request.signal,
    }).then(({ data, error }) => {
      if (!data) throw new Error(error?.error ?? 'Could not load the security group.');
      if (data.deleting_at || data.phase === 'deleting') throw new Error('This security group is being deleted.');
      const rules = readRules(data.spec);
      if (!request.signal.aborted) {
        setInitial({ name: data.name, rules });
        setError('');
      }
    }).catch((cause) => {
      if (!request.signal.aborted) setError(errorMessage(cause, 'Could not load the security group.'));
    });
    return () => request.abort();
  }, [id, projectId, version]);

  async function save({ name, rules }: GroupDraft) {
    setPending(true);
    setError('');
    try {
      const client = api();
      const result = id ? await client.PATCH(resource, {
        params: { path: { ...params.path, resource_id: id } },
        body: { name, ...(rules !== initial?.rules && { spec: { rules } }) },
      }) : await client.POST(collection, { params, body: { name, spec: { rules } } });
      if (!result.response.ok) throw new Error(result.error?.error ?? 'Could not save the security group.');
      toast.success(result.response.status === 202 ? 'Security group change requested' : 'Security group saved');
      onSaved();
      onClose();
    } catch (cause) {
      setError(errorMessage(cause, 'Could not reach the Nephos API.'));
    } finally {
      setPending(false);
    }
  }

  return <Modal isOpen size="lg" isDismissable={!pending} isKeyboardDismissDisabled={pending}
    onOpenChange={(open) => { if (!open) onClose(); }}>
    <Dialog title={group ? `Edit security group · ${group.name}` : 'Create security group'} hideCloseButton>
      {error && <p role="alert" className="mb-3 text-sm text-(--ui-danger)">{error}</p>}
      {initial ? <EditorForm initial={initial} peers={peers} creating={!group} pending={pending}
        onClose={onClose} onSave={save} /> : <div className="flex items-center gap-3">
        {error ? <Button size="sm" onPress={() => { setError(''); setVersion((value) => value + 1); }}>Try again</Button> :
          <p role="status">Loading security group rules…</p>}
        <Button variant="secondary" size="sm" onPress={onClose}>Cancel</Button>
      </div>}
    </Dialog>
  </Modal>;
}

function EditorForm({ initial, peers, creating, pending, onClose, onSave }: {
  initial: GroupDraft;
  peers: Group[];
  creating: boolean;
  pending: boolean;
  onClose: () => void;
  onSave: (value: GroupDraft) => void;
}) {
  const [name, setName] = useState(initial.name);
  const [rules, setRules] = useState(initial.rules);
  const [draft, setDraft] = useState<RuleDraft | null>(null);
  const [submitted, setSubmitted] = useState(false);
  const validName = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(name);
  const changed = creating || name !== initial.name || rules !== initial.rules;
  const invalidRules = rules.some((rule) => Object.values(ruleErrors(rule, peers)).some(Boolean));
  const blocked = (creating || rules !== initial.rules) && invalidRules;

  function move(from: number, to: number) {
    setRules(rules.map((rule, index) => rules[index === from ? to : index === to ? from : index] ?? rule));
  }

  return <form className="flex flex-col gap-4" noValidate onSubmit={(event) => {
    event.preventDefault();
    if (pending || draft || !changed || blocked) return;
    setSubmitted(true);
    if (validName) onSave({ name, rules });
  }}>
    <TextField label="Name" value={name} onChange={setName} isDisabled={pending} isRequired
      isInvalid={submitted && !validName} errorMessage="Use 1–63 lowercase letters, digits or dashes. Start and end with a letter or digit."
      placeholder="sg-web" autoComplete="off" autoFocus />
    {(['in', 'out'] as const).map((direction) => {
      const entries = rules.flatMap((rule, index) => rule.direction === direction ? [{ rule, index }] : []);
      const label = direction === 'in' ? 'Inbound' : 'Outbound';
      return <section key={direction} aria-label={`${label} rules`} className="flex flex-col gap-2 rounded-sm border border-border p-4">
        <h3 className="font-semibold text-fg">{label} rules</h3>
        {entries.length ? <ol className="divide-y divide-border">
          {entries.map(({ rule, index }, position) => <li key={index} className="flex flex-wrap items-center justify-between gap-2 py-2">
            <div><p className="text-fg">{sentence(rule, peers)}</p>{rule.comment && <p>{rule.comment}</p>}</div>
            <div className="flex flex-wrap gap-1">
              <Button variant="ghost" size="sm" aria-label={`Edit ${label.toLowerCase()} rule ${position + 1}`}
                isDisabled={pending || !!draft} onPress={() => setDraft({ index, rule })}>Edit</Button>
              <Button variant="ghost" size="sm" aria-label={`Remove ${label.toLowerCase()} rule ${position + 1}`}
                isDisabled={pending || !!draft} onPress={() => setRules(rules.filter((_, i) => i !== index))}>Remove</Button>
              {entries.length > 1 && ([-1, 1] as const).map((offset) => {
                const neighbor = entries[position + offset];
                return <Button key={offset} variant="ghost" size="sm"
                  aria-label={`Move ${label.toLowerCase()} rule ${position + 1} ${offset < 0 ? 'up' : 'down'}`}
                  isDisabled={pending || !!draft || !neighbor} onPress={() => { if (neighbor) move(index, neighbor.index); }}>{offset < 0 ? '↑' : '↓'}</Button>;
              })}
            </div>
          </li>)}
        </ol> : <p>No {label.toLowerCase()} rules.</p>}
        {draft?.rule.direction === direction && <RuleForm rule={draft.rule} peers={peers} onCancel={() => setDraft(null)}
          onApply={(rule) => {
            setRules(draft.index === null ? [...rules, rule] : rules.map((current, index) => index === draft.index ? rule : current));
            setDraft(null);
          }} />}
        <div><Button variant="secondary" size="sm" isDisabled={pending || !!draft || entries.length >= 100}
          onPress={() => setDraft({ index: null, rule: blankRule(direction) })}>Add {label.toLowerCase()} rule</Button></div>
      </section>;
    })}
    {blocked && <p role="alert" className="text-(--ui-danger)">Review rules with invalid fields or unavailable peers before saving.</p>}
    <div className="flex justify-end gap-2 border-t border-border pt-4">
      <Button variant="secondary" onPress={onClose} isDisabled={pending}>Cancel</Button>
      <Button variant="primary" type="submit" isDisabled={!!draft || !changed || blocked} isPending={pending}>
        {creating ? 'Create security group' : 'Save changes'}
      </Button>
    </div>
  </form>;
}

function RuleForm({ rule: initial, peers, onApply, onCancel }: {
  rule: Rule;
  peers: Group[];
  onApply: (rule: Rule) => void;
  onCancel: () => void;
}) {
  const [rule, setRule] = useState(initial);
  const [peerType, setPeerType] = useState(initial.peer_group_id ? 'group' : initial.peer_cidr ? 'cidr' : 'any');
  const [submitted, setSubmitted] = useState(false);
  const errors = ruleErrors(rule, peers);
  const hasPorts = rule.protocol === 'tcp' || rule.protocol === 'udp';
  const options = [
    { id: 'any', label: 'Anywhere' }, { id: 'cidr', label: 'IPv4 CIDR' }, { id: 'group', label: 'Security group' },
  ];

  function apply() {
    setSubmitted(true);
    const cidr = rule.peer_cidr ? parseCidr(rule.peer_cidr) : null;
    if (Object.values(errors).some(Boolean) || (peerType === 'group' && !rule.peer_group_id) ||
      (peerType === 'cidr' && !cidr)) return;
    onApply({ ...rule, peer_cidr: cidr?.cidr ?? null });
  }

  return <div role="group" aria-label="Rule fields" className="grid gap-3 rounded-sm border border-border bg-layer-2 p-3 sm:grid-cols-2">
    <Select autoFocus label="Action" value={rule.action} items={Object.entries(actions).map(([id, label]) => ({ id, label }))}
      onChange={(key) => key && setRule({ ...rule, action: key as Rule['action'] })}>
      {(item) => <SelectItem id={item.id}>{item.label}</SelectItem>}
    </Select>
    <Select label="Protocol" value={rule.protocol} items={Object.entries(protocols).map(([id, label]) => ({ id, label }))}
      onChange={(key) => key && setRule({ ...rule, protocol: key as Rule['protocol'], ports: key === 'tcp' || key === 'udp' ? rule.ports : null })}>
      {(item) => <SelectItem id={item.id}>{item.label}</SelectItem>}
    </Select>
    <Select label={rule.direction === 'in' ? 'Source type' : 'Destination type'} value={peerType} items={options}
      onChange={(key) => {
        if (!key) return;
        setPeerType(String(key));
        setRule({ ...rule, peer_cidr: null, peer_group_id: null });
      }}>
      {(item) => <SelectItem id={item.id}>{item.label}</SelectItem>}
    </Select>
    {peerType === 'cidr' && <TextField label="IPv4 CIDR" value={rule.peer_cidr ?? ''}
      onChange={(value) => setRule({ ...rule, peer_cidr: value || null })}
      isInvalid={submitted && (!rule.peer_cidr || errors.cidr)} errorMessage="Enter a valid IPv4 CIDR." placeholder="10.10.40.0/24" />}
    {peerType === 'group' && <Select label="Peer security group" value={rule.peer_group_id} items={peers}
      onChange={(key) => setRule({ ...rule, peer_group_id: key == null ? null : String(key) })}
      isInvalid={submitted && (!rule.peer_group_id || errors.group)} errorMessage="Choose an available security group in this project."
      description={peers.length ? undefined : 'No other security groups are available in this project.'}>
      {(peer) => <SelectItem id={peer.id}>{peer.name}</SelectItem>}
    </Select>}
    {hasPorts && <TextField label="Ports" value={rule.ports ?? ''} onChange={(value) => setRule({ ...rule, ports: value || null })}
      description="Optional single port or inclusive range." isInvalid={submitted && errors.ports}
      errorMessage="Enter a port or range from 1 to 65535." placeholder="443" />}
    <TextField label="Comment" value={rule.comment ?? ''} onChange={(value) => setRule({ ...rule, comment: value || null })}
      isInvalid={submitted && errors.comment} errorMessage="Use up to 150 printable ASCII characters without surrounding spaces." />
    <div className="flex gap-2 sm:col-span-2">
      <Button variant="primary" size="sm" onPress={apply}>Apply rule</Button>
      <Button size="sm" variant="secondary" onPress={onCancel}>Cancel rule</Button>
    </div>
  </div>;
}
