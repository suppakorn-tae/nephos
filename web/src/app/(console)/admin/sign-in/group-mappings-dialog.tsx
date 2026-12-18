// OIDC group mappings dialog: load, edit, save and clear a provider's mappings (ACC-03).

'use client';

import { useRef, useState } from 'react';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { PlusIcon, TrashIcon } from '@/components/ui/icons';
import type { components } from '@/api/schema';

type ProviderView = components['schemas']['ProviderView'];
type ProjectView = components['schemas']['ProjectView'];

const ROLES = [
  { value: 'owner', label: 'Owner' },
  { value: 'member', label: 'Member' },
  { value: 'viewer', label: 'Viewer' },
] as const;

interface MappingRow {
  key: string;
  group_name: string;
  project_id: string;
  role: string;
}

interface GroupMappingsDialogProps {
  providers: ProviderView[];
}

export function GroupMappingsDialog({ providers }: GroupMappingsDialogProps) {
  const client = createNephosClient({ baseUrl: '' });
  const nextKey = useRef(0);
  const [isOpen, setIsOpen] = useState(false);
  const [provider, setProvider] = useState<ProviderView | null>(null);
  const [projects, setProjects] = useState<ProjectView[]>([]);
  const [rows, setRows] = useState<MappingRow[]>([]);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);

  function newRow(): MappingRow {
    return { key: String(++nextKey.current), group_name: '', project_id: '', role: 'member' };
  }

  function setRow(key: string, patch: Partial<Pick<MappingRow, 'group_name' | 'project_id' | 'role'>>) {
    setRows((current) =>
      current.map((row) => (row.key === key ? { ...row, ...patch } : row)),
    );
  }

  async function loadProjects() {
    try {
      const { data, error } = await client.GET('/api/projects');
      if (error) throw new Error(error.error);
      setProjects(data ?? []);
    } catch {
      toast.error('Projects could not be loaded.');
    }
  }

  async function loadMappings(p: ProviderView) {
    setRows([]);
    setLoading(true);
    try {
      const { data, error } = await client.GET('/api/auth/providers/{id}/group-mappings', {
        params: { path: { id: p.id } },
      });
      if (error) throw new Error(error.error);
      setRows(
        (data?.mappings ?? []).map((m) => ({
          key: String(++nextKey.current),
          group_name: m.group_name,
          project_id: m.project_id,
          role: m.role,
        })),
      );
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Mappings could not be loaded.');
    } finally {
      setLoading(false);
    }
  }

  function handleOpen() {
    setProvider(null);
    setRows([]);
    setProjects([]);
    setIsOpen(true);
  }

  function handleProviderChange(key: string | number | null) {
    const id = key == null ? null : String(key);
    const next = id ? providers.find((p) => p.id === id) ?? null : null;
    setProvider(next);
    setRows([]);
    setProjects([]);
    if (next) {
      loadProjects();
      loadMappings(next);
    }
  }

  function validate(): string | null {
    const seen = new Set<string>();
    for (const row of rows) {
      const name = row.group_name.trim();
      if (!name) return 'Group name is required for every mapping.';
      if (new TextEncoder().encode(name).length > 256) {
        return 'Group name must be 1-256 UTF-8 bytes.';
      }
      if (/[\u0000-\u001f\u007f]/.test(name)) {
        return 'Group name must not contain control characters.';
      }
      if (!row.project_id) return 'Project is required for every mapping.';
      if (!row.role) return 'Role is required for every mapping.';
      const identity = `${name}|${row.project_id}`;
      if (seen.has(identity)) return 'Duplicate group mapping.';
      seen.add(identity);
    }
    return null;
  }

  async function handleSave() {
    const problem = validate();
    if (problem) {
      toast.error(problem);
      return;
    }
    if (!provider) return;
    setSaving(true);
    try {
      const body = {
        mappings: rows.map(({ group_name, project_id, role }) => ({ group_name, project_id, role })),
      };
      const { data, error } = await client.PUT('/api/auth/providers/{id}/group-mappings', {
        params: { path: { id: provider.id } },
        body,
      });
      if (error) throw new Error(error.error);
      setRows(
        (data?.mappings ?? []).map((m) => ({
          key: String(++nextKey.current),
          group_name: m.group_name,
          project_id: m.project_id,
          role: m.role,
        })),
      );
      toast.success('Group mappings saved');
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Save failed.');
    } finally {
      setSaving(false);
    }
  }

  async function handleClear() {
    if (!provider) return;
    setSaving(true);
    try {
      const { error } = await client.PUT('/api/auth/providers/{id}/group-mappings', {
        params: { path: { id: provider.id } },
        body: { mappings: [] },
      });
      if (error) throw new Error(error.error);
      setRows([]);
      toast.success('Group mappings cleared');
    } catch (error) {
      toast.error(error instanceof Error ? error.message : 'Clear failed.');
    } finally {
      setSaving(false);
    }
  }

  return (
    <>
      <Button onPress={handleOpen}>Manage group mappings</Button>
      <Modal isOpen={isOpen} onOpenChange={setIsOpen} size="lg">
        <Dialog
          title="Group mappings"
          footer={
            <>
              <Button variant="secondary" onPress={() => setIsOpen(false)} isDisabled={saving}>
                Cancel
              </Button>
              <Button
                variant="danger"
                onPress={handleClear}
                isDisabled={saving || !provider || rows.length === 0}
                isPending={saving}
              >
                Clear
              </Button>
              <Button onPress={handleSave} isDisabled={saving || !provider} isPending={saving}>
                Save
              </Button>
            </>
          }
        >
          <Select
            label="Provider"
            selectedKey={provider?.id ?? null}
            onSelectionChange={handleProviderChange}
            items={providers}
          >
            {(p) => <SelectItem key={p.id} id={p.id}>{p.name}</SelectItem>}
          </Select>
          {provider ? (
            <>
              <p className="text-sm text-fg-secondary">
                Changes take effect on the next successful login through this provider.
              </p>
              {loading ? (
                <p>Loading mappings…</p>
              ) : (
                <div className="flex flex-col gap-2">
                  {rows.map((row) => (
                    <div key={row.key} className="flex flex-col sm:flex-row sm:items-end gap-2">
                      <TextField
                        label="Group name"
                        value={row.group_name}
                        onChange={(v) => setRow(row.key, { group_name: v })}
                        placeholder="lab-ml"
                        description="Exact, case-sensitive group name from the OIDC token."
                      />
                      <Select
                        label="Project"
                        selectedKey={row.project_id || null}
                        onSelectionChange={(k) => setRow(row.key, { project_id: String(k ?? '') })}
                        items={projects}
                      >
                        {(p) => <SelectItem key={p.id} id={p.id}>{p.name}</SelectItem>}
                      </Select>
                      <Select
                        label="Role"
                        selectedKey={row.role || null}
                        onSelectionChange={(k) => setRow(row.key, { role: String(k ?? '') })}
                        items={ROLES}
                      >
                        {(r) => <SelectItem key={r.value} id={r.value}>{r.label}</SelectItem>}
                      </Select>
                      <Button
                        variant="secondary"
                        size="sm"
                        aria-label="Remove mapping"
                        onPress={() => setRows((current) => current.filter((r) => r.key !== row.key))}
                      >
                        <TrashIcon className="size-4" />
                      </Button>
                    </div>
                  ))}
                  {rows.length === 0 && (
                    <p className="text-fg-muted">No mappings. Add one below, or clear to remove all.</p>
                  )}
                  <Button variant="secondary" onPress={() => setRows([...rows, newRow()])}>
                    <PlusIcon className="size-4" />
                    Add mapping
                  </Button>
                </div>
              )}
            </>
          ) : (
            <p className="text-fg-muted">Select a provider to view and edit its group mappings.</p>
          )}
        </Dialog>
      </Modal>
    </>
  );
}
