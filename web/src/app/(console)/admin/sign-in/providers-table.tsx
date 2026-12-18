// Admin sign-in providers table with create, edit, toggle enabled, delete actions.

'use client';

import { useState, type FormEvent } from 'react';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { ConfirmDialog } from '@/components/ui/dialog';
import { PlusIcon, EditIcon, TrashIcon, EyeIcon, EyeOffIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import type { components } from '@/api/schema';

type ProviderView = components['schemas']['ProviderView'];

export interface ProvidersTableProps {
  initialProviders: ProviderView[];
}

function providerColumns(
  onEdit: (provider: ProviderView) => void,
  onToggleEnabled: (provider: ProviderView) => void,
  onDelete: (provider: ProviderView) => void
): DataTableColumn<ProviderView>[] {
  return [
    {
      id: 'name',
      header: 'Name',
      cell: (row) => <span className="font-medium">{row.name}</span>,
      sortValue: (row) => row.name,
      isRowHeader: true,
    },
    {
      id: 'issuer_url',
      header: 'Issuer URL',
      cell: (row) => <span className="font-mono text-sm max-w-xs truncate block">{row.issuer_url}</span>,
      sortValue: (row) => row.issuer_url,
    },
    {
      id: 'client_id',
      header: 'Client ID',
      cell: (row) => <span className="font-mono text-sm">{row.client_id}</span>,
      sortValue: (row) => row.client_id,
    },
    {
      id: 'enabled',
      header: 'Enabled',
      cell: (row) => (
        <Button
          variant={row.enabled ? 'secondary' : 'ghost'}
          size="sm"
          onPress={() => onToggleEnabled(row)}
        >
          {row.enabled ? (
            <>
              <EyeIcon className="size-4" />
              <span className="hidden sm:inline">Enabled</span>
            </>
          ) : (
            <>
              <EyeOffIcon className="size-4" />
              <span className="hidden sm:inline">Disabled</span>
            </>
          )}
        </Button>
      ),
      sortValue: (row) => (row.enabled ? 0 : 1),
      width: 130,
    },
    {
      id: 'auto_create_users',
      header: 'Auto-create users',
      cell: (row) => <span className={row.auto_create_users ? 'text-accent-text' : 'text-fg-muted'}>
        {row.auto_create_users ? 'Yes' : 'No'}
      </span>,
      sortValue: (row) => (row.auto_create_users ? 0 : 1),
    },
    {
      id: 'created_at',
      header: 'Created',
      cell: (row) => new Date(row.created_at).toLocaleString(),
      sortValue: (row) => row.created_at,
    },
    {
      id: 'actions',
      header: 'Actions',
      cell: (row) => (
        <div className="flex items-center gap-2">
          <Button variant="ghost" size="sm" onPress={() => onEdit(row)}>
            <EditIcon className="size-4" />
            <span className="hidden sm:inline">Edit</span>
          </Button>
          <Button variant="danger" size="sm" onPress={() => onDelete(row)}>
            <TrashIcon className="size-4" />
            <span className="hidden sm:inline">Delete</span>
          </Button>
        </div>
      ),
      align: 'end',
      width: 160,
    },
  ];
}

export function ProvidersTable({ initialProviders }: ProvidersTableProps) {
  const [providers, setProviders] = useState<ProviderView[]>(initialProviders);
  const [editProvider, setEditProvider] = useState<ProviderView | null>(null);
  const [deleteProvider, setDeleteProvider] = useState<ProviderView | null>(null);
  const [showCreateDialog, setShowCreateDialog] = useState(false);

  // Form state for create/edit
  const [formData, setFormData] = useState({
    name: '',
    issuer_url: '',
    client_id: '',
    client_secret: '',
    scopes: 'openid profile email',
    enabled: true,
    auto_create_users: false,
    groups_claim: '',
  });
  const [formErrors, setFormErrors] = useState<Record<string, string>>({});
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [showClientSecret, setShowClientSecret] = useState(false);

  const client = createNephosClient({ baseUrl: '' });

  function validateForm(data: typeof formData, isEdit: boolean): Record<string, string> {
    const errors: Record<string, string> = {};
    if (!data.name.trim()) errors.name = 'Name is required';
    if (!data.issuer_url.trim()) errors.issuer_url = 'Issuer URL is required';
    else if (!/^https?:\/\/.+/.test(data.issuer_url)) {
      errors.issuer_url = 'Must be a valid HTTP/HTTPS URL';
    }
    if (!data.client_id.trim()) errors.client_id = 'Client ID is required';
    if (!isEdit && !data.client_secret.trim()) errors.client_secret = 'Client secret is required';
    return errors;
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    const isEdit = !!editProvider;
    const errors = validateForm(formData, isEdit);
    if (Object.keys(errors).length > 0) {
      setFormErrors(errors);
      return;
    }
    setFormErrors({});
    setIsSubmitting(true);
    try {
      if (isEdit) {
        const updateBody: Record<string, string | boolean | null> = {
          name: formData.name,
          issuer_url: formData.issuer_url,
          client_id: formData.client_id,
          scopes: formData.scopes,
          enabled: formData.enabled,
          auto_create_users: formData.auto_create_users,
          groups_claim: formData.groups_claim || null,
        };
        if (formData.client_secret) {
          updateBody.client_secret = formData.client_secret;
        }
        const { data, error } = await client.PATCH('/api/auth/providers/{id}', {
          params: { path: { id: editProvider!.id } },
          body: updateBody,
        });
        if (error) throw new Error(error.error);
        setProviders(providers.map((p) => (p.id === editProvider!.id ? data! : p)));
        toast.success('Provider updated');
      } else {
        const { data, error } = await client.POST('/api/auth/providers', {
          body: {
            name: formData.name,
            issuer_url: formData.issuer_url,
            client_id: formData.client_id,
            client_secret: formData.client_secret,
            scopes: formData.scopes,
            enabled: formData.enabled,
            auto_create_users: formData.auto_create_users,
            groups_claim: formData.groups_claim || null,
          },
        });
        if (error) throw new Error(error.error);
        setProviders([...providers, data!].sort((a, b) => a.name.localeCompare(b.name)));
        toast.success('Provider created');
      }
      setShowCreateDialog(false);
      setEditProvider(null);
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Something went wrong');
    } finally {
      setIsSubmitting(false);
    }
  }

  async function handleToggleEnabled(provider: ProviderView) {
    try {
      const { data, error } = await client.PATCH('/api/auth/providers/{id}', {
        params: { path: { id: provider.id } },
        body: { enabled: !provider.enabled },
      });
      if (error) throw new Error(error.error);
      setProviders(providers.map((p) => (p.id === provider.id ? data! : p)));
      toast.success(`Provider ${!provider.enabled ? 'enabled' : 'disabled'}`);
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Something went wrong');
    }
  }

  async function handleDeleteProvider(provider: ProviderView) {
    try {
      const { error } = await client.DELETE('/api/auth/providers/{id}', {
        params: { path: { id: provider.id } },
      });
      if (error) throw new Error(error.error);
      setProviders(providers.filter((p) => p.id !== provider.id));
      toast.success('Provider deleted');
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Something went wrong');
    }
  }

  function openCreateDialog() {
    setFormData({
      name: '',
      issuer_url: '',
      client_id: '',
      client_secret: '',
      scopes: 'openid profile email',
      enabled: true,
      auto_create_users: false,
      groups_claim: '',
    });
    setFormErrors({});
    setShowClientSecret(false);
    setShowCreateDialog(true);
  }

  function openEditDialog(provider: ProviderView) {
    setFormData({
      name: provider.name,
      issuer_url: provider.issuer_url,
      client_id: provider.client_id,
      client_secret: '',
      scopes: provider.scopes,
      enabled: provider.enabled,
      auto_create_users: provider.auto_create_users,
      groups_claim: provider.groups_claim ?? '',
    });
    setFormErrors({});
    setShowClientSecret(false);
    setEditProvider(provider);
  }

  function closeDialogs() {
    setShowCreateDialog(false);
    setEditProvider(null);
  }

  const emptyState = {
    title: 'No sign-in providers',
    description: 'Configure an OIDC provider to allow users to sign in with their existing accounts.',
    action: (
      <Button onPress={openCreateDialog}>
        <PlusIcon className="size-4" />
        Add provider
      </Button>
    ),
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between">
        <h1 className="text-2xl font-semibold text-fg">Sign-in providers</h1>
        <Button onPress={openCreateDialog}>
          <PlusIcon className="size-4" />
          Add provider
        </Button>
      </div>

      <DataTable
        aria-label="Sign-in providers"
        columns={providerColumns(openEditDialog, handleToggleEnabled, handleDeleteProvider)}
        rows={providers}
        emptyState={emptyState}
      />

      {/* Create/Edit Dialog */}
      <Modal isOpen={showCreateDialog || !!editProvider} onOpenChange={closeDialogs} size="lg">
        <Dialog
          title={editProvider ? 'Edit provider' : 'Add provider'}
          footer={
            <>
              <Button variant="secondary" onPress={closeDialogs} isDisabled={isSubmitting}>
                Cancel
              </Button>
              <Button type="submit" form="provider-form" isPending={isSubmitting}>
                {editProvider ? 'Save' : 'Create'}
              </Button>
            </>
          }
        >
          <form id="provider-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
            <TextField
              label="Name"
              value={formData.name}
              onChange={(v) => setFormData({ ...formData, name: v })}
              errorMessage={formErrors.name}
              placeholder="Google"
              isRequired
              autoFocus
              description="Unique, human-facing name"
            />
            <TextField
              label="Issuer URL"
              type="url"
              value={formData.issuer_url}
              onChange={(v) => setFormData({ ...formData, issuer_url: v })}
              errorMessage={formErrors.issuer_url}
              placeholder="https://accounts.google.com"
              isRequired
              description="The OpenID Connect issuer URL (the discovery document's host)"
            />
            <TextField
              label="Client ID"
              value={formData.client_id}
              onChange={(v) => setFormData({ ...formData, client_id: v })}
              errorMessage={formErrors.client_id}
              placeholder="123456789-abc.apps.googleusercontent.com"
              isRequired
              description="The OAuth 2.0 client id"
            />
            <div className="relative">
              <TextField
                label="Client secret"
                type={showClientSecret ? 'text' : 'password'}
                value={formData.client_secret}
                onChange={(v) => setFormData({ ...formData, client_secret: v })}
                errorMessage={formErrors.client_secret}
                placeholder={editProvider ? 'Leave blank to keep current' : 'GOCSPX-...'}
                isRequired={!editProvider}
                description="The client secret, in plaintext. It is encrypted and stored; never returned again."
              />
              <Button
                variant="ghost"
                size="sm"
                className="absolute right-2 top-[38px]"
                onPress={() => setShowClientSecret(!showClientSecret)}
                type="button"
              >
                {showClientSecret ? <EyeOffIcon className="size-4" /> : <EyeIcon className="size-4" />}
              </Button>
            </div>
            <TextField
              label="Scopes"
              value={formData.scopes}
              onChange={(v) => setFormData({ ...formData, scopes: v })}
              placeholder="openid profile email"
              description="Scopes to request, e.g. openid profile email"
            />
            <TextField
              label="Groups claim"
              value={formData.groups_claim}
              onChange={(v) => setFormData({ ...formData, groups_claim: v })}
              placeholder="groups"
              description="Optional claim read for the user's groups (ACC-03)"
            />
            <div className="grid grid-cols-2 gap-4">
              <Select
                label="Enabled"
                value={formData.enabled ? 'true' : 'false'}
                onChange={(v) => setFormData({ ...formData, enabled: v === 'true' })}
                items={[
                  { value: 'true', label: 'Yes' },
                  { value: 'false', label: 'No' },
                ]}
              >
                {(item) => <SelectItem textValue={item.value}>{item.label}</SelectItem>}
              </Select>
              <Select
                label="Auto-create users"
                value={formData.auto_create_users ? 'true' : 'false'}
                onChange={(v) => setFormData({ ...formData, auto_create_users: v === 'true' })}
                items={[
                  { value: 'true', label: 'Yes' },
                  { value: 'false', label: 'No' },
                ]}
              >
                {(item) => <SelectItem textValue={item.value}>{item.label}</SelectItem>}
              </Select>
            </div>
          </form>
        </Dialog>
      </Modal>

      {/* Delete Confirmation */}
      <ConfirmDialog
        isOpen={!!deleteProvider}
        onOpenChange={(open) => !open && setDeleteProvider(null)}
        title="Delete provider"
        description={
          <>
            <p>Delete <strong>{deleteProvider?.name}</strong>?</p>
            <p className="text-sm text-fg-muted mt-1">
              This cannot be undone. A provider still referenced by linked identities cannot be deleted.
            </p>
          </>
        }
        confirmLabel="Delete"
        tone="danger"
        confirmName={deleteProvider?.name ?? ''}
        onConfirm={() => { if (deleteProvider) handleDeleteProvider(deleteProvider); }}
      />
    </div>
  );
}
