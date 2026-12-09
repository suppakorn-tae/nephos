// Advanced section of the Create Virtual Machine page: a collapsed disclosure
// with the CPU type and, for admins with hosts, the pinned host (VM-10).

'use client';

import { useId, useState } from 'react';
import { Button } from '@/components/ui/button';
import { cn } from '@/components/ui/cn';
import { ChevronDownIcon } from '@/components/ui/icons';
import { Select, SelectItem } from '@/components/ui/select';
import type { HostView } from './create-vm-api';
import type { CreateVmForm as CreateVmFormState } from './create-vm-model';

const CPU_TYPES: { id: CreateVmFormState['cpuType']; label: string }[] = [
  { id: 'x86-64-v3', label: 'x86-64-v3 (portable, default)' },
  { id: 'host', label: 'Host CPU (fastest, ties the Virtual Machine to matching hosts)' },
];

/** The "No preference" entry plus one entry per host; maintenance hosts are disabled (VM-10). */
interface HostOption {
  id: string;
  label: string;
  maintenance: boolean;
}

function hostOptions(hosts: HostView[]): HostOption[] {
  return [
    { id: 'none', label: 'No preference', maintenance: false },
    ...hosts.map((host) => ({ id: host.id, label: host.name, maintenance: host.maintenance })),
  ];
}

export interface AdvancedSectionProps {
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
  /** The hosts `hosts()` returned; empty (non-admins) hides the pinned host Select. */
  hosts: HostView[];
}

/**
 * Collapsed by default so the three-click path stays three clicks (UX-01).
 * The pinned host Select appears only when the installation returned hosts,
 * which happens for administrators only (VM-10).
 */
export function AdvancedSection({ form, onChange, hosts }: AdvancedSectionProps) {
  const [open, setOpen] = useState(false);
  const panelId = useId();
  const options = hostOptions(hosts);

  return (
    <section className="rounded-sm border border-border bg-layer">
      <h2>
        <Button
          variant="ghost"
          className="w-full rounded-none px-4 py-3"
          aria-expanded={open}
          aria-controls={open ? panelId : undefined}
          onPress={() => setOpen(!open)}
        >
          <span className="flex w-full items-center justify-between gap-3">
            <span className="text-base font-semibold text-fg">Advanced</span>
            <ChevronDownIcon
              className={cn(
                'size-4 shrink-0 text-fg-secondary motion-safe:transition-transform',
                open && 'rotate-180',
              )}
            />
          </span>
        </Button>
      </h2>
      {open ? (
        <div id={panelId} className="flex flex-col gap-4 border-t border-border px-4 py-4">
          <Select
            label="CPU type"
            items={CPU_TYPES}
            selectedKey={form.cpuType}
            onChange={(id) => onChange({ ...form, cpuType: String(id) as CreateVmFormState['cpuType'] })}
            className="sm:max-w-md"
          >
            {(option) => (
              <SelectItem id={option.id} textValue={option.label}>
                {option.label}
              </SelectItem>
            )}
          </Select>

          {hosts.length === 0 ? null : (
            <Select
              label="Pinned host"
              description="Hosts in maintenance take no new Virtual Machines."
              items={options}
              selectedKey={form.pinnedHostId ?? 'none'}
              onChange={(id) =>
                onChange({ ...form, pinnedHostId: id === 'none' ? null : String(id) })
              }
              className="sm:max-w-md"
            >
              {(option) => (
                <SelectItem
                  id={option.id}
                  textValue={option.label}
                  isDisabled={option.maintenance}
                >
                  {option.label}
                </SelectItem>
              )}
            </Select>
          )}
        </div>
      ) : null}
    </section>
  );
}