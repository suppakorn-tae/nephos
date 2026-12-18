// Create form for a new image source (POST /api/images/sources).

'use client';

import { useState, type FormEvent } from 'react';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { NumberField, TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import type { components } from '@/api/schema';

type SourceView = components['schemas']['SourceView'];
type CreateSourceRequest = components['schemas']['CreateSourceRequest'];

export interface SourceCreateDialogProps {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  onCreated: (source: SourceView) => void;
}

/**
 * The create form state. The selects hold strings; the number fields hold
 * `null` when left empty, which lets the API apply its own defaults. The
 * prefilled values match those defaults (track `lts`, update rule
 * `releases_security`, 3 offered releases, 3 kept builds, enabled).
 */
interface SourceCreateForm {
  name: string;
  distro: string;
  source_kind: string;
  index_url: string;
  track: string;
  update_rule: string;
  keep_builds: number | null;
  offered: number | null;
  default_login_user: string;
  enabled: string;
}

const DEFAULT_FORM: SourceCreateForm = {
  name: '',
  distro: '',
  source_kind: 'ubuntu',
  index_url: '',
  track: 'lts',
  update_rule: 'releases_security',
  keep_builds: 3,
  offered: 3,
  default_login_user: '',
  enabled: 'true',
};

function validateForm(form: SourceCreateForm): Record<string, string> {
  const errors: Record<string, string> = {};
  if (!form.name.trim()) errors.name = 'Name is required';
  if (!form.distro.trim()) errors.distro = 'Distro is required';
  if (!form.default_login_user.trim()) {
    errors.default_login_user = 'Default login user is required';
  }
  if (form.keep_builds != null && form.keep_builds < 0) {
    errors.keep_builds = 'Kept builds must be 0 or more';
  }
  if (form.offered != null && form.offered < 0) {
    errors.offered = 'Offered must be 0 or more';
  }
  return errors;
}

/** The dialog body; the modal mounts it only while open, so it starts fresh. */
function SourceCreateFormBody({ onOpenChange, onCreated }: Omit<SourceCreateDialogProps, 'isOpen'>) {
  const [form, setForm] = useState<SourceCreateForm>(DEFAULT_FORM);
  const [formErrors, setFormErrors] = useState<Record<string, string>>({});
  const [isSubmitting, setIsSubmitting] = useState(false);

  const client = createNephosClient({ baseUrl: '' });

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    const errors = validateForm(form);
    if (Object.keys(errors).length > 0) {
      setFormErrors(errors);
      return;
    }
    setFormErrors({});
    setIsSubmitting(true);
    try {
      const body: CreateSourceRequest = {
        name: form.name.trim(),
        distro: form.distro.trim(),
        source_kind: form.source_kind,
        index_url: form.index_url.trim() || null,
        track: form.track,
        update_rule: form.update_rule,
        keep_builds: form.keep_builds,
        offered: form.offered,
        default_login_user: form.default_login_user.trim(),
        enabled: form.enabled === 'true',
        // A source being created has no releases yet; the tracker pulls them
        // once the source is enabled.
        default_release_id: null,
      };
      const { data, error } = await client.POST('/api/images/sources', { body });
      if (error) throw new Error(error.error);
      toast.success('Source added', body.name);
      onCreated(data!);
    } catch (caught) {
      toast.error(caught instanceof Error ? caught.message : 'Something went wrong');
      // Keep the dialog open so the person can fix the form and retry.
    } finally {
      setIsSubmitting(false);
    }
  }

  return (
    <Dialog
      title="Add source"
      footer={
        <>
          <Button variant="secondary" onPress={() => onOpenChange(false)} isDisabled={isSubmitting}>
            Cancel
          </Button>
          <Button type="submit" form="source-create-form" isPending={isSubmitting}>
            Add source
          </Button>
        </>
      }
    >
      <form id="source-create-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
        <div className="grid grid-cols-2 gap-4">
          <TextField
            label="Name"
            value={form.name}
            onChange={(v) => setForm({ ...form, name: v == null ? '' : String(v) })}
            errorMessage={formErrors.name}
            description="Unique name for this source"
            isRequired
            autoFocus
          />
          <TextField
            label="Distro"
            value={form.distro}
            onChange={(v) => setForm({ ...form, distro: v == null ? '' : String(v) })}
            errorMessage={formErrors.distro}
            description="Shown in the release picker, e.g. ubuntu"
            isRequired
          />
        </div>
        <div className="grid grid-cols-2 gap-4">
          <Select
            label="Source kind"
            value={form.source_kind}
            onChange={(v) => setForm({ ...form, source_kind: v == null ? '' : String(v) })}
            items={[
              { value: 'ubuntu', label: 'Ubuntu' },
              { value: 'debian', label: 'Debian' },
              { value: 'rocky', label: 'Rocky Linux' },
              { value: 'url', label: 'Custom URL' },
            ]}
            isRequired
          >
            {(item) => <SelectItem id={item.value} textValue={item.label}>{item.label}</SelectItem>}
          </Select>
          <Select
            label="Track"
            value={form.track}
            onChange={(v) => setForm({ ...form, track: v == null ? '' : String(v) })}
            items={[
              { value: 'lts', label: 'LTS only' },
              { value: 'stable', label: 'Stable' },
              { value: 'all', label: 'All' },
            ]}
          >
            {(item) => <SelectItem id={item.value} textValue={item.label}>{item.label}</SelectItem>}
          </Select>
        </div>
        <TextField
          label="Index URL"
          value={form.index_url}
          onChange={(v) => setForm({ ...form, index_url: v == null ? '' : String(v) })}
          placeholder="https://example.com/releases.json"
          description="Where the release index is fetched from, if the tracker reads it"
        />
        <div className="grid grid-cols-2 gap-4">
          <Select
            label="Update rule"
            value={form.update_rule}
            onChange={(v) => setForm({ ...form, update_rule: v == null ? '' : String(v) })}
            items={[
              { value: 'releases_security', label: 'Releases + security' },
              { value: 'manual', label: 'Manual' },
            ]}
          >
            {(item) => <SelectItem id={item.value} textValue={item.label}>{item.label}</SelectItem>}
          </Select>
          <Select
            label="Enabled"
            value={form.enabled}
            onChange={(v) => setForm({ ...form, enabled: v == null ? '' : String(v) })}
            items={[
              { value: 'true', label: 'Yes' },
              { value: 'false', label: 'No' },
            ]}
          >
            {(item) => <SelectItem id={item.value} textValue={item.value}>{item.label}</SelectItem>}
          </Select>
        </div>
        <div className="grid grid-cols-2 gap-4">
          <NumberField
            label="Offered releases"
            value={form.offered ?? undefined}
            onChange={(v) => setForm({ ...form, offered: v })}
            errorMessage={formErrors.offered}
            minValue={0}
            description="How many recent releases are offered for Create Virtual Machine"
          />
          <NumberField
            label="Kept builds"
            value={form.keep_builds ?? undefined}
            onChange={(v) => setForm({ ...form, keep_builds: v })}
            errorMessage={formErrors.keep_builds}
            minValue={0}
            description="How many builds per release are kept"
          />
        </div>
        <TextField
          label="Default login user"
          value={form.default_login_user}
          onChange={(v) => setForm({ ...form, default_login_user: v == null ? '' : String(v) })}
          errorMessage={formErrors.default_login_user}
          description="The default login user for images built from this source"
          isRequired
        />
        <Select
          label="Default release"
          value=""
          items={[{ value: '', label: 'None' }]}
          isDisabled
          description="A source being created has no releases yet"
        >
          {(item) => <SelectItem id={item.value} textValue={item.label}>{item.label}</SelectItem>}
        </Select>
      </form>
    </Dialog>
  );
}

/** The add-source dialog; the form mounts only while open, so it resets each time. */
export function SourceCreateDialog({ isOpen, onOpenChange, onCreated }: SourceCreateDialogProps) {
  return (
    <Modal isOpen={isOpen} onOpenChange={onOpenChange} size="lg">
      <SourceCreateFormBody onOpenChange={onOpenChange} onCreated={onCreated} />
    </Modal>
  );
}