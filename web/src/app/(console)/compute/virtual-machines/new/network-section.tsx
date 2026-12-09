// Subnet picker for the Create Virtual Machine page: the project's subnets in
// a Select with a "No internet" badge, and an empty state that links to the
// Subnets page (VM-01).

'use client';

import Link from 'next/link';
import { Badge } from '@/components/ui/badge';
import { Select, SelectItem } from '@/components/ui/select';
import type { CreateVmData, CreateVmForm as CreateVmFormState } from './create-vm-model';

export interface NetworkSectionProps {
  data: CreateVmData;
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
}

/** The option text: "<name> · <cidr> · <vpc_name>". */
function subnetLabel(name: string, cidr: string, vpcName: string): string {
  return `${name} · ${cidr} · ${vpcName}`;
}

export function NetworkSection({ data, form, onChange }: NetworkSectionProps) {
  return (
    <section aria-labelledby="create-vm-network" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-network" className="text-base font-semibold text-fg">
          Network
        </h2>
        <p className="text-sm text-fg-secondary">
          The subnet the Virtual Machine joins; it belongs to a VPC in this project.
        </p>
      </div>

      {data.subnets.length === 0 ? (
        <p className="text-sm text-fg-secondary">
          This project has no subnets yet.{' '}
          <Link
            href="/networking/subnets"
            className="font-medium text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
          >
            Create a subnet
          </Link>{' '}
          first.
        </p>
      ) : (
        <Select
          label="Subnet"
          items={data.subnets}
          selectedKey={form.subnetId || null}
          onChange={(id) => onChange({ ...form, subnetId: String(id) })}
          className="sm:max-w-md"
        >
          {(subnet) => (
            <SelectItem
              id={subnet.id}
              textValue={subnetLabel(subnet.name, subnet.cidr, subnet.vpc_name)}
            >
              <span className="flex min-w-0 items-center gap-2">
                <span className="truncate">
                  {subnetLabel(subnet.name, subnet.cidr, subnet.vpc_name)}
                </span>
                {subnet.internet_access ? null : <Badge tone="neutral">No internet</Badge>}
              </span>
            </SelectItem>
          )}
        </Select>
      )}
    </section>
  );
}