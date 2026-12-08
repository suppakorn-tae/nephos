// "Add subnet" dialog: suggests the next free /24 in the VPC and blocks any block that is taken.

'use client';

import { useMemo, useState, type FormEvent } from 'react';
import type { SubnetView } from '@/api/networking';
import { createSubnet } from '@/api/networking';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import {
  cidrContains,
  cidrsOverlap,
  isValidCidr,
  nextFreeBlock,
  parseCidr,
  type Cidr,
} from '@/lib/net/cidr';

interface SnatOption {
  id: 'on' | 'off';
  label: string;
}

const SNAT_OPTIONS: SnatOption[] = [
  { id: 'on', label: 'Enabled — machines reach the home LAN' },
  { id: 'off', label: 'Disabled — keep traffic inside the VPC' },
];

/**
 * Adding a subnet does two things the requirements call out: it *suggests the
 * next free /24* (`nextFreeBlock`) and it *refuses any block that overlaps* an
 * existing one. The person may also type any other free block; the field says
 * plainly what is wrong until the value is valid, never via `alert`.
 */
export function AddSubnetDialog({
  projectId,
  vpcId,
  vpcCidr,
  subnets,
  onCreated,
}: {
  projectId: string;
  vpcId: string;
  vpcCidr: string;
  subnets: readonly SubnetView[];
  onCreated: () => void;
}) {
  const [isOpen, setIsOpen] = useState(false);
  const [name, setName] = useState('');
  const [cidr, setCidr] = useState('');
  const [snat, setSnat] = useState<'on' | 'off'>('on');
  const [pending, setPending] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [submitted, setSubmitted] = useState(false);

  const range = parseCidr(vpcCidr);
  const existing = useMemo(
    () =>
      subnets
        .map((subnet) => parseCidr(subnet.cidr))
        .filter((block): block is Cidr => block !== null),
    [subnets],
  );
  const suggestion = useMemo(
    () => (range ? nextFreeBlock(range, existing) : null),
    // `existing` is rebuilt with `subnets`, so these two track the same input.
    [range, existing],
  );

  // Prefill the block we suggest each time the dialog opens.
  function open() {
    setName('');
    setCidr(suggestion ?? '');
    setSnat('on');
    setSubmitError(null);
    setSubmitted(false);
    setIsOpen(true);
  }

  const overlap = useMemo(() => {
    const block = parseCidr(cidr);
    if (!block) return null;
    for (const subnet of subnets) {
      const other = parseCidr(subnet.cidr);
      if (other && cidrsOverlap(block, other)) return subnet;
    }
    return null;
  }, [cidr, subnets]);

  function cidrError(): string | undefined {
    if (submitted && cidr.trim() === '') return 'Enter a CIDR block, e.g. 172.16.4.0/24.';
    if (cidr.trim() !== '' && !isValidCidr(cidr))
      return 'Enter a valid IPv4 block such as 172.16.4.0/24.';
    const block = parseCidr(cidr);
    if (!block) return undefined;
    if (range && !cidrContains(range, block)) return `Must lie inside the VPC range ${range.cidr}.`;
    if (overlap) return `Already used by ${overlap.name} (${overlap.cidr}).`;
    return undefined;
  }

  const trimmedName = name.trim();
  const formValid =
    trimmedName !== '' && cidr.trim() !== '' && isValidCidr(cidr) && cidrError() === undefined;

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    setSubmitted(true);
    setSubmitError(null);
    if (!formValid) return;

    setPending(true);
    const result = await createSubnet(projectId, vpcId, {
      name: trimmedName,
      cidr: parseCidr(cidr)?.cidr ?? cidr.trim(),
      gateway_ip: null,
      snat: snat === 'on',
    });
    setPending(false);

    if (result.error) {
      setSubmitError(
        result.error.unavailable
          ? 'The subnet service is not available yet — it arrives with the subnet provider.'
          : result.error.message,
      );
      return;
    }

    setIsOpen(false);
    toast.success('Subnet added', `${trimmedName} · ${parseCidr(cidr)?.cidr ?? cidr}`);
    onCreated();
  }

  return (
    <>
      <Button onPress={open}>Add subnet</Button>
      <Modal isOpen={isOpen} onOpenChange={(next) => !pending && setIsOpen(next)} size="md">
        <Dialog
          title="Add subnet"
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button type="submit" form="add-subnet-form" isPending={pending}>
                Add subnet
              </Button>
            </>
          }
        >
          <form id="add-subnet-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            <p className="text-sm text-fg-secondary">
              Add a block inside the VPC range{' '}
              <code className="font-mono text-fg">{vpcCidr || '—'}</code>. We suggest the next free
              /24; you can pick any free block.
            </p>

            <TextField
              label="Name"
              placeholder="subnet-a"
              value={name}
              onChange={setName}
              autoComplete="off"
              autoFocus
              errorMessage={submitted && trimmedName === '' ? 'Give the subnet a name.' : undefined}
            />

            <div className="flex flex-col gap-1.5">
              <TextField
                label="CIDR block"
                placeholder="172.16.4.0/24"
                value={cidr}
                onChange={setCidr}
                autoComplete="off"
                errorMessage={cidrError()}
                className="w-full"
              />
              <div className="flex flex-wrap items-center gap-2 text-xs text-fg-secondary">
                {suggestion ? (
                  <>
                    <span>
                      Next free: <code className="font-mono text-fg">{suggestion}</code>
                    </span>
                    <Button
                      variant="ghost"
                      size="sm"
                      onPress={() => {
                        setSubmitted(false);
                        setCidr(suggestion);
                      }}
                    >
                      Use this block
                    </Button>
                  </>
                ) : (
                  <span>No free /24 left in this range.</span>
                )}
              </div>
            </div>

            <Select
              label="Source NAT (SNAT)"
              description="When enabled, machines in this subnet can reach the home LAN."
              value={snat}
              onChange={(key) => key && setSnat(key as 'on' | 'off')}
              items={SNAT_OPTIONS}
            >
              {(item) => (
                <SelectItem key={item.id} id={item.id} textValue={item.label}>
                  {item.label}
                </SelectItem>
              )}
            </Select>

            {submitError ? (
              <p role="alert" className="text-xs font-medium text-(--ui-danger)">
                {submitError}
              </p>
            ) : null}
          </form>
        </Dialog>
      </Modal>
    </>
  );
}
