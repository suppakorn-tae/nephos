// Administrator workflow for adopting opted-in Virtual Machines.
'use client';

import { useEffect, useState } from 'react';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { ConfirmDialog } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { StepProgress } from '@/components/ui/step-progress';
import { TextField } from '@/components/ui/text-field';
import { stepsOf } from '../../compute/virtual-machines/vm-model';

type Candidate = components['schemas']['CandidateView'];
type Project = components['schemas']['ProjectView'];
type Subnet = components['schemas']['SubnetView'];
type Operation = components['schemas']['OperationView'];
type Active = { adoptionId: string; operationId: string; stage: 'prepare' | 'confirm' | 'rollback'; cidr?: string };
const client = () => createNephosClient({ baseUrl: window.location.origin });
const storageKey = 'nephos-adoption-active';

export function Adoptions() {
  const [candidates, setCandidates] = useState<Candidate[]>([]);
  const [projects, setProjects] = useState<Project[]>([]);
  const [subnets, setSubnets] = useState<Subnet[]>([]);
  const [candidate, setCandidate] = useState('');
  const [project, setProject] = useState('');
  const [subnet, setSubnet] = useState('');
  const [name, setName] = useState('');
  const [active, setActive] = useState<Active | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const [observedAt, setObservedAt] = useState(0);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [dialog, setDialog] = useState(false);

  useEffect(() => {
    let live = true;
    Promise.resolve().then(() => {
      try {
        const saved = JSON.parse(sessionStorage.getItem(storageKey) ?? 'null');
        if (live && saved && typeof saved.adoptionId === 'string' && typeof saved.operationId === 'string' && ['prepare', 'confirm', 'rollback'].includes(saved.stage)) setActive({ ...saved, cidr: typeof saved.cidr === 'string' ? saved.cidr : undefined });
      } catch { sessionStorage.removeItem(storageKey); }
    });
    Promise.all([client().GET('/api/admin/adoptions/candidates'), client().GET('/api/projects')]).then(([c, p]) => {
      if (!c.response.ok || !c.data || !p.response.ok || !p.data) throw new Error('Candidates or projects could not be loaded.');
      if (live) { setCandidates(c.data); setProjects(p.data.filter((item) => !item.deleting_at)); }
    }).catch(() => { if (live) setError('Candidates or projects could not be loaded.'); }).finally(() => { if (live) setLoading(false); });
    return () => { live = false; };
  }, []);

  useEffect(() => {
    if (!project) return;
    let live = true;
    client().GET('/api/projects/{id}/subnets', { params: { path: { id: project } } }).then((result) => {
      if (!result.response.ok || !result.data) throw new Error();
      if (live) setSubnets(result.data.filter((item) => item.phase === 'ready'));
    }).catch(() => { if (live) setError('Subnets could not be loaded.'); });
    return () => { live = false; };
  }, [project]);

  useEffect(() => {
    if (!active) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      try {
        const result = await client().GET('/api/operations/{id}', { params: { path: { id: active!.operationId } } });
        if (!result.response.ok || !result.data) throw new Error(result.error?.error ?? 'Operation could not be loaded.');
        if (live) { setOperation(result.data); setObservedAt(Date.now()); }
      } catch (e) { if (live) { setOperation(null); setError(e instanceof Error ? e.message : 'Operation could not be loaded.'); } }
      if (live) timer = setTimeout(poll, 3000);
    }
    poll();
    return () => { live = false; clearTimeout(timer); };
  }, [active]);

  function track(next: Active) {
    setOperation(null); setActive(next);
    sessionStorage.setItem(storageKey, JSON.stringify(next));
  }
  async function start() {
    if (!candidate || !project || !subnet || !name.trim() || busy) return;
    const chosen = subnets.find((item) => item.id === subnet);
    setBusy(true); setError('');
    try {
      const result = await client().POST('/api/admin/adoptions', { body: { source_vmid: Number(candidate), project_id: project, subnet_id: subnet, name: name.trim() } });
      if (!result.response.ok || !result.data) throw new Error(result.error?.error ?? 'Adoption could not be started.');
      track({ adoptionId: result.data.adoption_id, operationId: result.data.operation_id, stage: 'prepare', cidr: chosen?.cidr });
    } catch (e) { setError(e instanceof Error ? e.message : 'Adoption could not be started.'); } finally { setBusy(false); }
  }
  const ready = active?.stage === 'prepare' && operation?.action === 'adoption_prepare' && operation.status === 'succeeded' && operation.steps.some((step) => step.name === 'awaiting_confirm' && step.outcome === 'ok');
  async function decide(stage: 'confirm' | 'rollback') {
    if (!active || busy || (stage === 'confirm' && !ready)) return;
    setBusy(true); setError('');
    try {
      const params = { path: { id: active.adoptionId } };
      const result = stage === 'confirm' ? await client().POST('/api/admin/adoptions/{id}/confirm', { params }) : await client().POST('/api/admin/adoptions/{id}/rollback', { params });
      if (!result.response.ok || !result.data) throw new Error(result.error?.error ?? 'The decision could not be submitted.');
      track({ adoptionId: result.data.adoption_id, operationId: result.data.operation_id, stage, cidr: active.cidr });
      setDialog(false);
    } catch (e) { setError(e instanceof Error ? e.message : 'The decision could not be submitted.'); } finally { setBusy(false); }
  }
  const chosenSubnet = subnets.find((item) => item.id === subnet);
  const finished = active?.stage !== 'prepare' && operation?.status === 'succeeded';
  return <div className="flex min-w-0 flex-col gap-6">
    <div><h1 className="text-2xl font-semibold text-fg">Virtual Machine adoption</h1><p className="text-sm text-fg-muted">Move the original Virtual Machine into the Nephos pool in Proxmox first. Untagged Virtual Machines in the pool are eligible for adoption.</p></div>
    {error && <p role="alert" className="text-(--ui-danger)">{error}</p>}
    {active ? <section className="flex flex-col gap-4" aria-label="Adoption progress">
      <h2 className="text-lg font-semibold">Adoption progress</h2>
      <p>Operation: {operation?.status ?? 'Loading…'}</p>
      {operation?.error_message && <p role="alert">{operation.error_message} {operation.error_hint}</p>}
      {operation && <StepProgress label="Adoption progress" steps={stepsOf(operation, observedAt)} />}
      {active.stage === 'prepare' && <div className="flex gap-2"><Button isDisabled={!ready || busy} onPress={() => setDialog(true)}>Confirm adoption</Button><Button variant="secondary" isDisabled={busy} onPress={() => decide('rollback')}>Roll back</Button></div>}
      {finished && <Button variant="secondary" onPress={() => { sessionStorage.removeItem(storageKey); window.location.reload(); }}>Start another adoption</Button>}
    </section> : loading ? <p>Loading candidates…</p> : <section className="flex max-w-xl flex-col gap-4" aria-label="Start adoption">
      {candidates.length === 0 ? <p>No eligible Virtual Machines found.</p> : <Select label="Original Virtual Machine" selectedKey={candidate || null} onSelectionChange={(key) => { const value = String(key ?? ''); setCandidate(value); setName(candidates.find((item) => String(item.vmid) === value)?.name ?? ''); }}><>{candidates.map((item) => <SelectItem key={item.vmid} id={String(item.vmid)}>{`${item.name || 'Unnamed'} · ${item.node} · ${item.vmid} · ${item.status}`}</SelectItem>)}</></Select>}
      <Select label="Project" selectedKey={project || null} onSelectionChange={(key) => { setProject(String(key ?? '')); setSubnet(''); setSubnets([]); }}><>{projects.map((item) => <SelectItem key={item.id} id={item.id}>{item.name}</SelectItem>)}</></Select>
      <Select label="Subnet" selectedKey={subnet || null} onSelectionChange={(key) => setSubnet(String(key ?? ''))} isDisabled={!project}><>{subnets.map((item) => <SelectItem key={item.id} id={item.id}>{`${item.vpc_name} / ${item.name} (${item.cidr})`}</SelectItem>)}</></Select>
      {chosenSubnet && <div role="note" className="rounded-md border-l-4 border-l-(--ui-warning) bg-(--ui-warning-bg) p-3 text-sm text-fg"><p className="font-semibold">The copy gets a new address</p><p>{`The adopted Virtual Machine gets a new IP from ${chosenSubnet.cidr}. The original address is not kept. Update DNS, firewall rules and clients that use the old address.`}</p></div>}
      <TextField label="Virtual Machine name" value={name} onChange={setName} isRequired />
      <Button isDisabled={!candidate || !project || !subnet || !name.trim() || busy} onPress={start}>Start adoption</Button>
    </section>}
    {dialog && <ConfirmDialog isOpen onOpenChange={setDialog} title="Confirm adoption" description={`The original Virtual Machine will be stopped and deleted in Proxmox. Confirm that it was moved into the Nephos pool and that the copy is ready before continuing. The copy has a new IP${active?.cidr ? ` from ${active.cidr}` : ''}; update DNS, firewall rules and clients that use the old address.`} confirmLabel="Stop and delete original" tone="danger" onConfirm={() => decide('confirm')} />}
  </div>;
}
