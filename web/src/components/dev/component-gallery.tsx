'use client';

import { useEffect, useState, type ReactNode } from 'react';
import { ThemeSwitcher } from '@/components/theme-switcher';
import {
  Badge,
  Button,
  ComboBox,
  ConfirmDialog,
  DataTable,
  IconButton,
  MenuButton,
  MenuItem,
  MenuSeparator,
  NumberField,
  OverflowMenu,
  Select,
  SelectItem,
  Skeleton,
  SkeletonRows,
  Slider,
  StatusBadge,
  StepProgress,
  Tab,
  TabList,
  TabPanel,
  Tabs,
  TextField,
  Time,
  Toaster,
  toast,
  type DataTableColumn,
  type Status,
  type Step,
} from '@/components/ui';
import { CloseIcon, PlusIcon } from '@/components/ui/icons';
import { formatMiB } from '@/lib/format';

/**
 * Dev-only gallery (`/dev/components`) of the component kit. Switch the theme
 * at the top to review light, dark and system. Sample data only.
 */

interface MachineRow {
  id: string;
  name: string;
  status: Status;
  memoryMiB: number;
  host: string;
  createdAt: string;
}

const MACHINES: MachineRow[] = [
  {
    id: 'dev-1',
    name: 'dev-1',
    status: 'running',
    memoryMiB: 8192,
    host: 'node-1',
    createdAt: '2026-12-05T14:31:00Z',
  },
  {
    id: 'ci-runner',
    name: 'ci-runner',
    status: 'attention',
    memoryMiB: 2048,
    host: 'node-2',
    createdAt: '2026-12-01T09:12:00Z',
  },
  {
    id: 'train-3',
    name: 'train-3',
    status: 'starting',
    memoryMiB: 65536,
    host: 'node-2',
    createdAt: '2026-12-06T01:02:00Z',
  },
  {
    id: 'db-1',
    name: 'db-1',
    status: 'stopped',
    memoryMiB: 4096,
    host: 'node-1',
    createdAt: '2026-11-20T18:45:00Z',
  },
  {
    id: 'old-1',
    name: 'old-1',
    status: 'failed',
    memoryMiB: 1024,
    host: 'node-1',
    createdAt: '2026-10-02T03:00:00Z',
  },
];

const COLUMNS: DataTableColumn<MachineRow>[] = [
  { id: 'name', header: 'Name', isRowHeader: true, cell: (r) => r.name, sortValue: (r) => r.name },
  {
    id: 'status',
    header: 'Status',
    cell: (r) => <StatusBadge status={r.status} />,
    sortValue: (r) => r.status,
  },
  {
    id: 'memory',
    header: 'Memory',
    align: 'end',
    cell: (r) => formatMiB(r.memoryMiB),
    sortValue: (r) => r.memoryMiB,
  },
  { id: 'host', header: 'Host', cell: (r) => r.host, sortValue: (r) => r.host },
  {
    id: 'created',
    header: 'Created',
    cell: (r) => <Time value={r.createdAt} relative />,
    sortValue: (r) => r.createdAt,
  },
];

const HOSTS = [
  { id: 'auto', name: 'Automatic', note: 'Least-used host with room' },
  { id: 'node-1', name: 'node-1', note: '8 of 48 vCPU, 54 GiB free' },
  { id: 'node-2', name: 'node-2', note: '10 of 24 vCPU, 30 GiB free' },
];

const STEP_NAMES = [
  'Reserve an address',
  'Clone the image',
  'Resize the disk',
  'Start the Virtual Machine',
];

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-4 border border-border bg-layer p-6">
      <h2 className="text-base font-semibold text-fg">{title}</h2>
      {children}
    </section>
  );
}

function LiveSteps() {
  const [current, setCurrent] = useState(1);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    if (failed || current >= STEP_NAMES.length) return;
    const id = setTimeout(() => setCurrent((value) => value + 1), 1800);
    return () => clearTimeout(id);
  }, [current, failed]);
  const steps: Step[] = STEP_NAMES.map((label, index) => ({
    id: label,
    label,
    state:
      index < current ? 'done' : index === current ? (failed ? 'failed' : 'running') : 'pending',
    detail:
      index === current && failed
        ? 'No space on node-1. Free some space or pick another host.'
        : undefined,
  }));
  return (
    <div className="flex flex-col gap-4">
      <StepProgress label="Creating dev-2" steps={steps} />
      <div className="flex gap-2">
        <Button
          size="sm"
          onPress={() => {
            setCurrent(1);
            setFailed(false);
          }}
        >
          Restart
        </Button>
        <Button size="sm" onPress={() => setFailed(true)} isDisabled={current >= STEP_NAMES.length}>
          Fail current step
        </Button>
      </div>
    </div>
  );
}

export function ComponentGallery() {
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [plainOpen, setPlainOpen] = useState(false);
  const [size, setSize] = useState(100);
  const [loading, setLoading] = useState(false);

  return (
    <main className="mx-auto flex max-w-5xl flex-col gap-6 px-6 py-10">
      <header className="flex flex-wrap items-end justify-between gap-6">
        <div>
          <h1 className="text-3xl font-semibold tracking-tight">Components</h1>
          <p className="mt-1 text-sm text-fg-secondary">
            Dev only. Switch the theme to review light and dark.
          </p>
        </div>
        <ThemeSwitcher />
      </header>

      <Section title="Buttons">
        <div className="flex flex-wrap items-center gap-3">
          <Button variant="primary">Create Virtual Machine</Button>
          <Button variant="secondary">Cancel</Button>
          <Button variant="tertiary">Details</Button>
          <Button variant="ghost">Learn more</Button>
          <Button variant="danger">Delete</Button>
          <Button variant="primary" isDisabled>
            Disabled
          </Button>
          <Button
            variant="primary"
            isPending={loading}
            onPress={() => {
              setLoading(true);
              setTimeout(() => setLoading(false), 2000);
            }}
          >
            {loading ? 'Saving' : 'Save (shows spinner)'}
          </Button>
          <IconButton aria-label="Refresh list" shortcut="R">
            <PlusIcon />
          </IconButton>
          <IconButton aria-label="Close" variant="secondary">
            <CloseIcon />
          </IconButton>
        </div>
      </Section>

      <Section title="Dialogs and toasts">
        <div className="flex flex-wrap gap-3">
          <Button onPress={() => setPlainOpen(true)}>Confirm (plain)</Button>
          <Button variant="danger" onPress={() => setConfirmOpen(true)}>
            Delete (typed name)
          </Button>
          <Button onPress={() => toast.success('Ready in 74 s', 'dev-1 is running on node-1.')}>
            Success toast
          </Button>
          <Button
            onPress={() =>
              toast.error(
                'Attach failed',
                'dev-1 is on node-1 and data-2 is on node-2. Move the volume first.',
              )
            }
          >
            Error toast
          </Button>
          <Button
            onPress={() => toast.warning('No NVIDIA driver picked', 'CUDA apps will not run.')}
          >
            Warning toast
          </Button>
          <Button onPress={() => toast.info('Backup started')}>Info toast</Button>
        </div>
        <ConfirmDialog
          isOpen={plainOpen}
          onOpenChange={setPlainOpen}
          title="Restart dev-1?"
          description="The Virtual Machine restarts and running programs stop."
          confirmLabel="Restart"
          onConfirm={() => {
            toast.success('Restarting dev-1');
          }}
        />
        <ConfirmDialog
          isOpen={confirmOpen}
          onOpenChange={setConfirmOpen}
          tone="danger"
          title="Delete dev-1?"
          description="The Virtual Machine and its boot disk are removed. Snapshots are kept."
          confirmName="dev-1"
          confirmLabel="Delete Virtual Machine"
          onConfirm={async () => {
            await new Promise((resolve) => setTimeout(resolve, 800));
            toast.success('Deleted dev-1');
          }}
        />
      </Section>

      <Section title="Menus">
        <div className="flex items-center gap-3">
          <MenuButton label="Actions" onAction={(key) => toast.info(`Chose ${String(key)}`)}>
            <MenuItem id="resize">Resize</MenuItem>
            <MenuItem id="save-image">Save as image</MenuItem>
            <MenuItem id="move">Move to host</MenuItem>
            <MenuSeparator />
            <MenuItem id="delete" destructive>
              Delete
            </MenuItem>
          </MenuButton>
          <OverflowMenu
            label="Actions for dev-1"
            onAction={(key) => toast.info(`Chose ${String(key)}`)}
          >
            <MenuItem id="restart">Restart</MenuItem>
            <MenuItem id="stop">Stop</MenuItem>
          </OverflowMenu>
        </div>
      </Section>

      <Section title="Forms">
        <div className="grid gap-6 md:grid-cols-2">
          <TextField
            label="Name"
            placeholder="machine-20261205-1926"
            description="Leave empty for a generated name"
          />
          <TextField
            label="Subnet"
            defaultValue="10.10.40.0/24"
            isInvalid
            errorMessage="Already used by subnet-a. Pick another range."
          />
          <NumberField
            label="Size"
            unit="GiB"
            value={size}
            onChange={setSize}
            minValue={1}
            maxValue={4096}
            description={`Disk: ${formatMiB(size * 1024)}`}
          />
          <Slider label="vCPU" minValue={1} maxValue={16} defaultValue={4} />
          <Select label="Host" items={HOSTS} defaultSelectedKey="auto">
            {(host) => (
              <SelectItem id={host.id} description={host.note} textValue={host.name}>
                {host.name}
              </SelectItem>
            )}
          </Select>
          <ComboBox
            label="Image"
            placeholder="Search images"
            defaultItems={[
              { id: 'u24', name: 'Ubuntu 24.04 LTS' },
              { id: 'd12', name: 'Debian 12' },
              { id: 'f41', name: 'Fedora 41' },
            ]}
          >
            {(image) => <SelectItem id={image.id}>{image.name}</SelectItem>}
          </ComboBox>
          <TextField label="Disabled" isDisabled defaultValue="read only" />
        </div>
      </Section>

      <Section title="Status and badges">
        <div className="flex flex-wrap gap-3">
          {(['running', 'stopped', 'starting', 'attention', 'failed', 'disabled'] as const).map(
            (s) => (
              <StatusBadge key={s} status={s} />
            ),
          )}
        </div>
        <div className="flex flex-wrap gap-3">
          <Badge>Linux</Badge>
          <Badge tone="info">Beta</Badge>
          <Badge tone="success">Healthy</Badge>
          <Badge tone="warning">Quota 90%</Badge>
          <Badge tone="danger">Expired</Badge>
        </div>
      </Section>

      <Section title="Table (sortable, empty state, loading)">
        <DataTable
          aria-label="Virtual Machines"
          columns={COLUMNS}
          rows={MACHINES}
          defaultSort={{ column: 'name', direction: 'ascending' }}
          emptyState={{ title: 'No Virtual Machines' }}
        />
        <DataTable
          aria-label="Empty Virtual Machines"
          columns={COLUMNS}
          rows={[]}
          emptyState={{
            title: 'No Virtual Machines yet',
            description: 'Pick an image and a size. Everything else has a default.',
            action: (
              <Button variant="primary" size="sm">
                Create Virtual Machine
              </Button>
            ),
          }}
        />
        <DataTable
          aria-label="Loading Virtual Machines"
          columns={COLUMNS}
          rows={[]}
          isLoading
          emptyState={{ title: 'None' }}
        />
      </Section>

      <Section title="Tabs">
        <Tabs>
          <TabList aria-label="Virtual Machine">
            <Tab id="overview">Overview</Tab>
            <Tab id="disks">Disks</Tab>
            <Tab id="network">Network</Tab>
          </TabList>
          <TabPanel id="overview">Overview content.</TabPanel>
          <TabPanel id="disks">Disks content.</TabPanel>
          <TabPanel id="network">Network content.</TabPanel>
        </Tabs>
      </Section>

      <Section title="Live steps and skeletons">
        <LiveSteps />
        <div className="flex flex-col gap-3">
          <Skeleton className="h-6 w-48" />
          <SkeletonRows rows={3} label="Loading details" />
        </div>
      </Section>

      <Toaster />
    </main>
  );
}
