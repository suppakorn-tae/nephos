// Members & Roles page: manage project members and their roles.

'use client';

import { useState, useEffect, type FormEvent } from 'react';
import { DataTable, EmptyStateProps, DataTableColumn } from '@/components/ui/table';
import { Button } from '@/components/ui/button';
import { TextField } from '@/components/ui/text-field';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { Autocomplete, SearchField, Input, ListBox, ListBoxItem } from 'react-aria-components';
import { PlusIcon, UserIcon, TrashIcon, EditIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import { useProject } from '@/components/shell/project-provider';
import { useRouter } from 'next/navigation';
import type { Key } from 'react-aria-components';

interface MemberRow {
  id: string; // user_id
  username: string;
  role: 'owner' | 'member' | 'viewer';
}

interface UserOption {
  id: string;
  username: string;
  first_name: string;
  last_name: string;
}

interface RoleOption {
  id: 'owner' | 'member' | 'viewer';
  label: string;
}

function RoleBadge({ role }: { role: MemberRow['role'] }) {
  const variants = {
    owner: 'bg-accent-soft text-accent-text border-accent-text',
    member: 'bg-(--ui-btn) text-(color:--ui-btn-fg)',
    viewer: 'bg-layer-3 text-fg-muted border-border',
  };
  const labels = { owner: 'Owner', member: 'Member', viewer: 'Viewer' };
  return (
    <span className={`inline-flex items-center px-2 py-0.5 rounded text-xs font-medium border ${variants[role]}`}>
      {labels[role]}
    </span>
  );
}

function AddMemberDialog({
  projectId,
  currentMembers,
  onAdded,
}: {
  projectId: string;
  currentMembers: MemberRow[];
  onAdded: () => void;
}) {
  const [isOpen, setIsOpen] = useState(false);
  const [search, setSearch] = useState('');
  const [selectedUser, setSelectedUser] = useState<UserOption | null>(null);
  const [role, setRole] = useState<'member' | 'viewer'>('member');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [users, setUsers] = useState<UserOption[]>([]);
  const router = useRouter();

  const filteredUsers = users.filter(
    (u) =>
      !currentMembers.some((m) => m.id === u.id) &&
      u.username.toLowerCase().includes(search.toLowerCase())
  );

  // Role options as objects for Select component
  const roleOptions: RoleOption[] = [
    { id: 'member', label: 'Member (read/write)' },
    { id: 'viewer', label: 'Viewer (read-only)' },
  ];

  async function loadUsers() {
    const client = createNephosClient({ baseUrl: '' });
    const { data, error: err } = await client.GET('/api/admin/users');
    if (!err && data) {
      setUsers(data);
    }
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (!selectedUser) return;
    setPending(true);
    setError(null);

    const client = createNephosClient({ baseUrl: '' });
    const { error: err } = await client.POST('/api/projects/{id}/members/{user_id}', {
      params: { path: { id: projectId, user_id: selectedUser.id } },
      body: { role },
    });

    if (err) {
      setError('error' in err ? err.error : 'Failed to add member');
      setPending(false);
      return;
    }

    setPending(false);
    setIsOpen(false);
    setSelectedUser(null);
    setSearch('');
    onAdded();
    router.refresh();
  }

  return (
    <>
      <Button onPress={() => { loadUsers(); setIsOpen(true); }}>
        <PlusIcon className="size-4" aria-hidden="true" />
        Add Member
      </Button>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="md">
        <Dialog
          title="Add Member"
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button type="submit" form="add-member-form" isDisabled={!selectedUser || pending} isPending={pending}>
                Add
              </Button>
            </>
          }
        >
          <form id="add-member-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            <Autocomplete>
              <SearchField aria-label="Search users" autoFocus className="border-b border-border p-2">
                <Input
                  placeholder="Search users by username or name"
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  className="h-8 w-full rounded-sm border border-border-strong bg-layer-2 px-2 text-sm text-fg outline-none placeholder:text-fg-muted focus-visible:outline-2 focus-visible:outline-focus"
                />
              </SearchField>
              <ListBox
                aria-label="Users"
                items={filteredUsers}
                onSelectionChange={(keys) => {
                  if (keys === 'all') {
                    setSelectedUser(null);
                    return;
                  }
                  const key = keys.size > 0 ? keys.values().next().value : undefined;
                  if (key) {
                    const user = filteredUsers.find((u) => u.id === key);
                    setSelectedUser(user ?? null);
                  } else {
                    setSelectedUser(null);
                  }
                }}
                className="max-h-60 overflow-auto p-1 outline-none"
                renderEmptyState={() => <div className="px-3 py-2 text-sm text-fg-muted">No matching users.</div>}
              >
                {(item) => (
                  <ListBoxItem
                    id={item.id}
                    textValue={item.username}
                    className="flex cursor-pointer items-center gap-2 rounded-sm px-3 py-2 text-sm text-fg outline-none data-[focused]:bg-hover data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-focus"
                  >
                    <UserIcon className="shrink-0 size-4 text-fg-muted" />
                    <div className="flex-1 min-w-0 flex-col">
                      <span className="truncate font-medium">{item.username}</span>
                      <span className="text-xs text-fg-muted truncate">
                        {item.first_name} {item.last_name}
                      </span>
                    </div>
                  </ListBoxItem>
                )}
              </ListBox>
            </Autocomplete>

            <Select
              value={role}
              onChange={(key: Key | null) => key && setRole(key as 'member' | 'viewer')}
              items={roleOptions}
              label="Role"
            >
              {(item) => (
                <SelectItem key={item.id} id={item.id} textValue={item.id}>
                  {item.label}
                </SelectItem>
              )}
            </Select>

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

function ChangeRoleDialog({
  member,
  onChanged,
}: {
  member: MemberRow;
  onChanged: () => void;
}) {
  const [isOpen, setIsOpen] = useState(false);
  const [role, setRole] = useState(member.role);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const router = useRouter();
  const { project } = useProject();
  const projectId = project?.id;

  // Role options as objects for Select component
  const roleOptions: RoleOption[] = [
    { id: 'owner', label: 'Owner' },
    { id: 'member', label: 'Member' },
    { id: 'viewer', label: 'Viewer' },
  ];

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (role === member.role || !projectId) {
      setIsOpen(false);
      return;
    }
    setPending(true);
    setError(null);

    const client = createNephosClient({ baseUrl: '' });
    const { error: err } = await client.PATCH('/api/projects/{id}/members/{user_id}', {
      params: { path: { id: projectId, user_id: member.id } },
      body: { role },
    });

    if (err) {
      setError('error' in err ? err.error : 'Failed to change role');
      setPending(false);
      return;
    }

    setPending(false);
    setIsOpen(false);
    onChanged();
    router.refresh();
  }

  return (
    <>
      <Button variant="ghost" size="sm" onPress={() => setIsOpen(true)} className="text-fg-secondary">
        <EditIcon className="size-3.5" aria-hidden="true" />
      </Button>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="sm">
        <Dialog
          title="Change Role"
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button type="submit" form="change-role-form" isDisabled={role === member.role || pending} isPending={pending}>
                Save
              </Button>
            </>
          }
        >
          <form id="change-role-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            <p>Change role for <strong>{member.username}</strong> from <strong>{member.role}</strong> to:</p>
            <Select
              value={role}
              onChange={(key: Key | null) => key && setRole(key as 'owner' | 'member' | 'viewer')}
              items={roleOptions}
              label="Role"
            >
              {(item) => (
                <SelectItem key={item.id} id={item.id} textValue={item.id}>
                  {item.label}
                </SelectItem>
              )}
            </Select>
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

function RemoveMemberDialog({
  member,
  onRemoved,
}: {
  member: MemberRow;
  onRemoved: () => void;
}) {
  const [isOpen, setIsOpen] = useState(false);
  const [typed, setTyped] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const router = useRouter();
  const { project } = useProject();
  const projectId = project?.id;

  const matches = typed === member.username;

  async function handleConfirm() {
    setPending(true);
    setError(null);

    if (!projectId) return;

    const client = createNephosClient({ baseUrl: '' });
    const { error: err } = await client.DELETE('/api/projects/{id}/members/{user_id}', {
      params: { path: { id: projectId, user_id: member.id } },
    });

    if (err) {
      setError('error' in err ? err.error : 'Failed to remove member');
      setPending(false);
      return;
    }

    setPending(false);
    setIsOpen(false);
    setTyped('');
    onRemoved();
    router.refresh();
  }

  return (
    <>
      <Button variant="ghost" size="sm" onPress={() => setIsOpen(true)} className="text-(--ui-danger)">
        <TrashIcon className="size-3.5" aria-hidden="true" />
      </Button>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="sm" isDismissable={!pending}>
        <Dialog
          title="Remove Member"
          role="alertdialog"
          hideCloseButton
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={pending}>
                Cancel
              </Button>
              <Button variant="danger" type="submit" form="remove-member-form" isDisabled={!matches} isPending={pending}>
                Remove
              </Button>
            </>
          }
        >
          <form id="remove-member-form" onSubmit={(e) => { e.preventDefault(); handleConfirm(); }} className="flex flex-col gap-4">
            <p>Remove <strong>{member.username}</strong> from this project? They will lose access to all resources.</p>
            <TextField
              label={`Type ${member.username} to confirm`}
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

const columns: DataTableColumn<MemberRow>[] = [
  {
    id: 'username',
    header: 'Username',
    cell: (row: MemberRow) => (
      <div className="flex items-center gap-2">
        <UserIcon className="shrink-0 size-4 text-fg-muted" />
        <span className="font-medium">{row.username}</span>
      </div>
    ),
    isRowHeader: true,
    sortValue: (row: MemberRow) => row.username,
  },
  {
    id: 'role',
    header: 'Role',
    cell: (row: MemberRow) => <RoleBadge role={row.role} />,
    sortValue: (row: MemberRow) => row.role,
    width: '20%',
  },
  {
    id: 'actions',
    header: '',
    cell: (row: MemberRow) => (
      <div className="flex items-center justify-end gap-1">
        {row.role !== 'owner' && <ChangeRoleDialog member={row} onChanged={() => {}} />}
        {row.role !== 'owner' && <RemoveMemberDialog member={row} onRemoved={() => {}} />}
      </div>
    ),
    align: 'end',
    width: '1%',
  },
];

const emptyState: EmptyStateProps = {
  title: 'No members',
  description: 'Add members to give them access to this project.',
  action: null,
};

export default function MembersPage() {
  const { project } = useProject();
  const projectId = project?.id;
  const [rows, setRows] = useState<MemberRow[]>([]);
  const [isLoading, setIsLoading] = useState(true);

  // Fetch members on mount
  useEffect(() => {
    if (!projectId) {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setIsLoading(false);
      return;
    }
    const client = createNephosClient({ baseUrl: '' });
    client.GET('/api/projects/{id}/members', {
      params: { path: { id: projectId } },
    }).then(({ data, error }) => {
      if (!error && data) {
        setRows(
          (data as { user_id: string; username: string; role: string }[]).map((m) => ({
            id: m.user_id,
            username: m.username,
            role: m.role as MemberRow['role'],
          })),
        );
      }
      setIsLoading(false);
    });
  }, [projectId]);

  const handleMemberChange = () => {
    // router.refresh() will re-fetch server data
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between gap-4">
        <div>
          <h1 className="text-2xl font-semibold text-fg">Members &amp; Roles</h1>
          <p className="text-sm text-fg-secondary">Manage who has access to this project and what they can do.</p>
        </div>
        <AddMemberDialog projectId={projectId ?? ''} currentMembers={rows} onAdded={handleMemberChange} />
      </div>

      <DataTable<MemberRow>
        aria-label="Project members"
        columns={columns}
        rows={rows}
        emptyState={emptyState}
        isLoading={isLoading}
        defaultSort={{ column: 'username', direction: 'ascending' }}
      />
    </div>
  );
}