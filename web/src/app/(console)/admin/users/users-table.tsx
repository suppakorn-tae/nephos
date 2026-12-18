// Admin users table with create, edit, reset password and reset TOTP actions.

'use client';

import { useState, type FormEvent } from 'react';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { ConfirmDialog } from '@/components/ui/dialog';
import { PlusIcon, KeyIcon, LockIcon, UserIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import type { components } from '@/api/schema';
import { ResetTotpDialog } from './reset-totp-dialog';

type UserView = components['schemas']['UserView'];

export interface UsersTableProps {
  initialUsers: UserView[];
}

function userColumns(
  onEdit: (user: UserView) => void,
  onResetPassword: (user: UserView) => void,
  onResetTotp: (user: UserView) => void,
): DataTableColumn<UserView>[] {
  return [
    {
      id: 'username',
      header: 'Username',
      cell: (row) => <span className="font-mono">{row.username}</span>,
      sortValue: (row) => row.username,
      isRowHeader: true,
    },
    {
      id: 'name',
      header: 'Name',
      cell: (row) => `${row.first_name} ${row.last_name}`,
      sortValue: (row) => `${row.first_name} ${row.last_name}`,
    },
    {
      id: 'email',
      header: 'Email',
      cell: (row) => row.email ?? <span className="text-fg-muted">—</span>,
      sortValue: (row) => row.email ?? '',
    },
    {
      id: 'admin',
      header: 'Admin',
      cell: (row) => <span className={row.is_admin ? 'text-accent-text' : 'text-fg-muted'}>{
        row.is_admin ? 'Yes' : 'No'
      }</span>,
      sortValue: (row) => (row.is_admin ? 0 : 1),
    },
    {
      id: 'disabled',
      header: 'Disabled',
      cell: (row) => <span className={row.disabled ? 'text-(--ui-danger)' : 'text-fg-muted'}>{
        row.disabled ? 'Yes' : 'No'
      }</span>,
      sortValue: (row) => (row.disabled ? 0 : 1),
    },
    {
      id: 'last_login',
      header: 'Last sign-in',
      cell: (row) => row.last_login_at ? new Date(row.last_login_at).toLocaleString() : <span className="text-fg-muted">Never</span>,
      sortValue: (row) => row.last_login_at ?? '',
    },
    {
      id: 'actions',
      header: 'Actions',
      cell: (row) => (
        <div className="flex items-center gap-2">
          <Button variant="ghost" size="sm" onPress={() => onEdit(row)}>
            <UserIcon className="size-4" />
            <span className="hidden sm:inline">Edit</span>
          </Button>
          <Button variant="ghost" size="sm" onPress={() => onResetPassword(row)}>
            <KeyIcon className="size-4" />
            <span className="hidden sm:inline">Reset</span>
          </Button>
          {row.has_password && (
            <Button
              variant="ghost"
              size="sm"
              onPress={() => onResetTotp(row)}
              aria-label="Reset TOTP"
            >
              <LockIcon className="size-4" />
              <span className="hidden sm:inline">Reset TOTP</span>
            </Button>
          )}
        </div>
      ),
      align: 'end',
      width: 320,
    },
  ];
}

export function UsersTable({ initialUsers }: UsersTableProps) {
  const [users, setUsers] = useState<UserView[]>(initialUsers);
  const [editUser, setEditUser] = useState<UserView | null>(null);
  const [resetUser, setResetUser] = useState<UserView | null>(null);
  const [resetTotpUser, setResetTotpUser] = useState<UserView | null>(null);
  const [showCreateDialog, setShowCreateDialog] = useState(false);

  // Form state for create/edit
  const [formData, setFormData] = useState({
    username: '',
    first_name: '',
    last_name: '',
    email: '',
    is_admin: false,
    disabled: false,
  });
  const [formErrors, setFormErrors] = useState<Record<string, string>>({});
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [resetPasswordResult, setResetPasswordResult] = useState<string | null>(null);

  const client = createNephosClient({ baseUrl: '' });

  function validateForm(data: typeof formData): Record<string, string> {
    const errors: Record<string, string> = {};
    if (!data.username.trim()) errors.username = 'Username is required';
    else if (!/^[a-z0-9._-]{2,32}$/.test(data.username.toLowerCase().trim())) {
      errors.username = '2-32 characters, lower-case letters, digits, . _ - only';
    }
    if (!data.first_name.trim()) errors.first_name = 'First name is required';
    if (!data.last_name.trim()) errors.last_name = 'Last name is required';
    if (data.email && !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(data.email)) {
      errors.email = 'Invalid email address';
    }
    return errors;
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    const errors = validateForm(formData);
    if (Object.keys(errors).length > 0) {
      setFormErrors(errors);
      return;
    }
    setFormErrors({});
    setIsSubmitting(true);
    try {
      if (editUser) {
        const { data, error } = await client.PATCH('/api/admin/users/{id}', {
          params: { path: { id: editUser.id } },
          body: {
            first_name: formData.first_name,
            last_name: formData.last_name,
            is_admin: formData.is_admin,
            disabled: formData.disabled,
          },
        });
        if (error) throw new Error(error.error);
        setUsers(users.map((u) => (u.id === editUser.id ? data! : u)));
        toast.success('User updated');
      } else {
        const { data, error } = await client.POST('/api/admin/users', {
          body: {
            username: formData.username.toLowerCase().trim(),
            first_name: formData.first_name,
            last_name: formData.last_name,
            email: formData.email || null,
            is_admin: formData.is_admin,
          },
        });
        if (error) throw new Error(error.error);
        setUsers([...users, data!.user].sort((a, b) => a.username.localeCompare(b.username)));
        toast.success(`User created. Password: ${data!.password}`);
        setResetPasswordResult(data!.password);
      }
      setShowCreateDialog(false);
      setEditUser(null);
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Something went wrong');
    } finally {
      setIsSubmitting(false);
    }
  }

  async function handleResetPassword(user: UserView) {
    try {
      const { data, error } = await client.POST('/api/admin/users/{id}/password', {
        params: { path: { id: user.id } },
      });
      if (error) throw new Error(error.error);
      setResetPasswordResult(data!.password);
      toast.success(`Password reset. New password: ${data!.password}`);
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Something went wrong');
    }
  }

  function openCreateDialog() {
    setFormData({ username: '', first_name: '', last_name: '', email: '', is_admin: false, disabled: false });
    setFormErrors({});
    setShowCreateDialog(true);
  }

  function openEditDialog(user: UserView) {
    setFormData({
      username: user.username,
      first_name: user.first_name,
      last_name: user.last_name,
      email: user.email ?? '',
      is_admin: user.is_admin,
      disabled: user.disabled,
    });
    setFormErrors({});
    setEditUser(user);
  }

  function closeDialogs() {
    setShowCreateDialog(false);
    setEditUser(null);
    setResetUser(null);
    setResetTotpUser(null);
    setResetPasswordResult(null);
  }

  const emptyState = {
    title: 'No users',
    description: 'Create the first user to get started.',
    action: (
      <Button onPress={openCreateDialog}>
        <PlusIcon className="size-4" />
        Create user
      </Button>
    ),
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between">
        <h1 className="text-2xl font-semibold text-fg">Users</h1>
        <Button onPress={openCreateDialog}>
          <PlusIcon className="size-4" />
          Create user
        </Button>
      </div>

      <DataTable
        aria-label="Users"
        columns={userColumns(openEditDialog, setResetUser, setResetTotpUser)}
        rows={users}
        emptyState={emptyState}
      />

      {/* Create/Edit Dialog */}
      <Modal isOpen={showCreateDialog || !!editUser} onOpenChange={closeDialogs} size="lg">
        <Dialog
          title={editUser ? 'Edit user' : 'Create user'}
          footer={
            <>
              <Button variant="secondary" onPress={closeDialogs} isDisabled={isSubmitting}>
                Cancel
              </Button>
              <Button type="submit" form="user-form" isPending={isSubmitting}>
                {editUser ? 'Save' : 'Create'}
              </Button>
            </>
          }
        >
          <form id="user-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            {!editUser && (
              <TextField
                label="Username"
                value={formData.username}
                onChange={(v) => setFormData({ ...formData, username: v })}
                errorMessage={formErrors.username}
                placeholder="jane.doe"
                autoComplete="username"
                isRequired
                autoFocus
                description="2-32 characters, lower-case letters, digits, . _ - only"
              />
            )}
            <div className="grid grid-cols-2 gap-4">
              <TextField
                label="First name"
                value={formData.first_name}
                onChange={(v) => setFormData({ ...formData, first_name: v })}
                errorMessage={formErrors.first_name}
                placeholder="Jane"
                isRequired
              />
              <TextField
                label="Last name"
                value={formData.last_name}
                onChange={(v) => setFormData({ ...formData, last_name: v })}
                errorMessage={formErrors.last_name}
                placeholder="Doe"
                isRequired
              />
            </div>
            <TextField
              label="Email"
              type="email"
              value={formData.email}
              onChange={(v) => setFormData({ ...formData, email: v })}
              errorMessage={formErrors.email}
              placeholder="jane@example.com"
              description="Optional contact address; never used to link a login"
            />
            <div className="grid grid-cols-2 gap-4">
              <Select
                label="Admin"
                value={formData.is_admin ? 'true' : 'false'}
                onChange={(v) => setFormData({ ...formData, is_admin: v === 'true' })}
                items={[
                  { value: 'true', label: 'Yes' },
                  { value: 'false', label: 'No' },
                ]}
              >
                {(item) => <SelectItem textValue={item.value}>{item.label}</SelectItem>}
              </Select>
              <Select
                label="Disabled"
                value={formData.disabled ? 'true' : 'false'}
                onChange={(v) => setFormData({ ...formData, disabled: v === 'true' })}
                items={[
                  { value: 'true', label: 'Yes' },
                  { value: 'false', label: 'No' },
                ]}
              >
                {(item) => <SelectItem textValue={item.value}>{item.label}</SelectItem>}
              </Select>
            </div>
            {resetPasswordResult && (
              <div className="p-3 rounded-sm bg-layer-2 border border-border text-sm">
                <p className="font-medium">Generated password (shown once):</p>
                <p className="font-mono break-all">{resetPasswordResult}</p>
                <p className="text-fg-muted mt-1">Copy it now — it will not be shown again.</p>
              </div>
            )}
          </form>
        </Dialog>
      </Modal>

      {/* Reset Password Confirmation */}
      <ConfirmDialog
        isOpen={!!resetUser}
        onOpenChange={(open) => !open && setResetUser(null)}
        title="Reset password"
        description={
          <>
            <p>This will generate a new password for <strong>{resetUser?.username}</strong>.</p>
            <p className="text-sm text-fg-muted mt-1">
              All their sessions will end and they must change the password at next sign-in.
            </p>
          </>
        }
        confirmLabel="Reset password"
        tone="default"
        onConfirm={() => { if (resetUser) handleResetPassword(resetUser); }}
      />

      {/* Reset TOTP Confirmation */}
      <ResetTotpDialog
        user={resetTotpUser}
        onOpenChange={(open) => !open && setResetTotpUser(null)}
      />
    </div>
  );
}
