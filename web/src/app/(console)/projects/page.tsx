// Projects page: show selected project usage and manage projects.

'use client';

import { useState, useEffect, type FormEvent } from 'react';
import { useRouter } from 'next/navigation';
import { DataTable, EmptyStateProps, DataTableColumn } from '@/components/ui/table';
import { Button } from '@/components/ui/button';
import { TextField } from '@/components/ui/text-field';
import { Dialog, DialogTrigger, Modal } from '@/components/ui/dialog';
import { PlusIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import { useProject } from '@/components/shell/project-provider';
import { ProjectUsage } from './project-usage';

interface ProjectRow {
  id: string;
  name: string;
}

function CreateProjectDialog({ onCreated }: { onCreated: () => void }) {
  const [isOpen, setIsOpen] = useState(false);
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const router = useRouter();

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    setPending(true);
    setError(null);

    const client = createNephosClient({ baseUrl: '' });
    const { error: err } = await client.POST('/api/projects', {
      body: { name: name || undefined, description: description || undefined },
    });

    if (err) {
      setError('error' in err ? err.error : 'Failed to create project');
      setPending(false);
      return;
    }

    setPending(false);
    setIsOpen(false);
    setName('');
    setDescription('');
    onCreated();
    router.refresh();
  }

  return (
    <>
      {/* The trigger is controlled with the same `isOpen` as the Modal below:
          an uncontrolled trigger keeps its own open state, so closing the
          dialog programmatically leaves `aria-expanded="true"` and an
          `aria-controls` pointing at the unmounted overlay (#1028). */}
      <DialogTrigger isOpen={isOpen} onOpenChange={setIsOpen}>
        <Button onPress={() => setIsOpen(true)}>
          <PlusIcon className="size-4" aria-hidden="true" />
          New Project
        </Button>
      </DialogTrigger>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="md">
        <Dialog
          title="Create Project"
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button type="submit" form="create-project-form" isPending={pending}>
                Create
              </Button>
            </>
          }
        >
          <form id="create-project-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            <TextField
              label="Name"
              placeholder="Leave empty for generated name"
              value={name}
              onChange={setName}
              description="Unique project name. If omitted, a name will be generated."
            />
            <TextField
              label="Description"
              placeholder="Optional description"
              value={description}
              onChange={setDescription}
            />
            {error && (
              <p role="alert" className="text-xs font-medium text-(--ui-danger)">
                {error}
              </p>
            )}
          </form>
        </Dialog>
      </Modal>
    </>
  );
}

function DeleteProjectDialog({
  project,
  onDelete,
}: {
  project: ProjectRow;
  onDelete: () => void;
}) {
  const [isOpen, setIsOpen] = useState(false);
  const [typed, setTyped] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const router = useRouter();

  const matches = typed === project.name;

  async function handleConfirm() {
    setPending(true);
    setError(null);

    const client = createNephosClient({ baseUrl: '' });
    const { error: err } = await client.DELETE('/api/projects/{id}', {
      params: { path: { id: project.id } },
    });

    if (err) {
      setError('error' in err ? err.error : 'Failed to delete project');
      setPending(false);
      return;
    }

    setPending(false);
    setIsOpen(false);
    setTyped('');
    onDelete();
    router.refresh();
  }

  return (
    <>
      <Button variant="ghost" size="sm" onPress={() => setIsOpen(true)} className="text-(--ui-danger)">
        Delete
      </Button>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="sm" isDismissable={!pending}>
        <Dialog
          title="Delete Project"
          role="alertdialog"
          hideCloseButton
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button variant="danger" type="submit" form="delete-project-form" isDisabled={!matches} isPending={pending}>
                Delete
              </Button>
            </>
          }
        >
          <form id="delete-project-form" onSubmit={(e) => { e.preventDefault(); handleConfirm(); }} className="flex flex-col gap-4">
            <p>This will delete <strong>{project.name}</strong> and all its resources. This cannot be undone.</p>
            <TextField
              label={`Type ${project.name} to confirm`}
              value={typed}
              onChange={setTyped}
              autoComplete="off"
              autoFocus
              description="This cannot be undone."
            />
            {error && (
              <p role="alert" className="text-xs font-medium text-(--ui-danger)">
                {error}
              </p>
            )}
          </form>
        </Dialog>
      </Modal>
    </>
  );
}

const columns: DataTableColumn<ProjectRow>[] = [
  {
    id: 'name',
    header: 'Name',
    cell: (row: ProjectRow) => <span className="font-medium">{row.name}</span>,
    isRowHeader: true,
    sortValue: (row: ProjectRow) => row.name,
  },
  {
    id: 'id',
    header: 'ID',
    cell: (row: ProjectRow) => <code className="text-xs text-fg-muted">{row.id}</code>,
    sortValue: (row: ProjectRow) => row.id,
    width: '35%',
  },
  {
    id: 'actions',
    header: '',
    cell: (row: ProjectRow) => (
      <DeleteProjectDialog project={row} onDelete={() => {}} />
    ),
    align: 'end',
    width: '1%',
  },
];

const emptyState: EmptyStateProps = {
  title: 'No projects yet',
  description: 'Create your first project to start managing Virtual Machines and other resources.',
  action: null, // The Create button is in the header
};

export default function ProjectsPage() {
  const { projects, project } = useProject();
  const [rows, setRows] = useState<ProjectRow[]>([]);
  const router = useRouter();

  // Sync rows with projects prop; setState in useEffect is intentional sync
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setRows(projects.map((p) => ({ id: p.id, name: p.name })));
  }, [projects]);

  const handleCreate = () => {
    // The dialog will call router.refresh() which re-fetches server data
    router.refresh();
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between gap-4">
        <div>
          <h1 className="text-2xl font-semibold text-fg">Projects</h1>
          <p className="text-sm text-fg-secondary">Create and manage projects in this organization.</p>
        </div>
        <CreateProjectDialog onCreated={handleCreate} />
      </div>

      {project && <ProjectUsage key={project.id} project={project} />}

      <DataTable<ProjectRow>
        aria-label="Projects"
        columns={columns}
        rows={rows}
        emptyState={emptyState}
        defaultSort={{ column: 'name', direction: 'ascending' }}
      />
    </div>
  );
}
