// Edit form, releases list and delete for one image source
// (PATCH / DELETE /api/images/sources/{id}).

'use client';

import { useEffect, useState, type FormEvent } from 'react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { ConfirmDialog, Dialog, Modal } from '@/components/ui/dialog';
import { NumberField, TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { Skeleton } from '@/components/ui/skeleton';
import { TrashIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import { toast } from '@/components/ui/toast';
import type { components } from '@/api/schema';

type SourceView = components['schemas']['SourceView'];
type FamilyView = components['schemas']['FamilyView'];

export interface SourcePanelProps {
  /** The source being edited; `null` keeps the panel closed. */
  source: SourceView | null;
  onOpenChange: (open: boolean) => void;
  onSaved: (source: SourceView) => void;
  /** Runs after the API deleted the source; the parent drops the row. */
  onDeleted: (id: string) => void;
}

/** The editable form state; strings for selects, empty string for "no value". */
interface SourceForm {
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
  default_release_id: string;
}

function formFromSource(source: SourceView): SourceForm {
  return {
    name: source.name,
    distro: source.distro,
    source_kind: source.source_kind,
    index_url: source.index_url ?? '',
    track: source.track,
    update_rule: source.update_rule,
    keep_builds: source.keep_builds,
    offered: source.offered,
    default_login_user: source.default_login_user,
    enabled: source.enabled ? 'true' : 'false',
    default_release_id: source.default_release_id ?? '',
  };
}

function validateForm(form: SourceForm): Record<string, string> {
  const errors: Record<string, string> = {};
  if (!form.name.trim()) errors.name = 'Name is required';
  if (!form.distro.trim()) errors.distro = 'Distro is required';
  if (form.keep_builds == null || form.keep_builds < 0) {
    errors.keep_builds = 'Kept builds must be 0 or more';
  }
  if (form.offered == null || form.offered < 0) {
    errors.offered = 'Offered must be 0 or more';
  }
  return errors;
}

/** The releases of the source, with the default one marked (IMG-02). */
function ReleasesList({
  releases,
  isLoading,
  error,
}: {
  releases: FamilyView[] | null;
  isLoading: boolean;
  error: string | null;
}) {
  return (
    <section className="flex flex-col gap-2" aria-label="Releases">
      <h3 className="text-sm font-semibold text-fg">Releases</h3>
      {error ? <p className="text-sm text-(--ui-danger)">{error}</p> : null}
      {isLoading ? (
        <div className="flex flex-col gap-2" role="status" aria-label="Loading releases">
          <Skeleton className="h-8 w-full" />
          <Skeleton className="h-8 w-full" />
        </div>
      ) : null}
      {releases && releases.length === 0 ? (
        <p className="text-sm text-fg-muted">
          No releases yet. The tracker pulls them once the source is enabled.
        </p>
      ) : null}
      <ul className="flex flex-col gap-1">
        {releases?.map((release) => (
          <li
            key={release.id}
            className="flex items-center justify-between gap-3 rounded-sm border border-border bg-layer-2 px-3 py-2"
          >
            <span className="flex items-center gap-2 text-sm">
              <span className="font-medium">{release.display_name}</span>
              {release.codename ? <span className="text-fg-muted">({release.codename})</span> : null}
            </span>
            <span className="flex items-center gap-2">
              {release.is_default ? <Badge tone="info">Default</Badge> : null}
              {release.offered ? null : <Badge tone="neutral">Not offered</Badge>}
            </span>
          </li>
        ))}
      </ul>
    </section>
  );
}

export function SourcePanel({ source, onOpenChange, onSaved, onDeleted }: SourcePanelProps) {
  // The parent keys this panel by source id, so a fresh mount always starts
  // from the source being edited.
  const [form, setForm] = useState<SourceForm | null>(() =>
    source ? formFromSource(source) : null,
  );
  const [formErrors, setFormErrors] = useState<Record<string, string>>({});
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [confirmingDelete, setConfirmingDelete] = useState(false);
  const [releases, setReleases] = useState<FamilyView[] | null>(null);
  const [releasesLoading, setReleasesLoading] = useState(source != null);
  const [releasesError, setReleasesError] = useState<string | null>(null);

  const client = createNephosClient({ baseUrl: '' });

  // Load the releases once per mounted (keyed) source.
  useEffect(() => {
    if (!source) return;
    let cancelled = false;
    client
      .GET('/api/images/sources/{id}/releases', { params: { path: { id: source.id } } })
      .then(({ data, error }) => {
        if (cancelled) return;
        setReleasesLoading(false);
        if (error) setReleasesError(error.error);
        else setReleases(data ?? []);
      });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (!source || !form) return;
    const errors = validateForm(form);
    if (Object.keys(errors).length > 0) {
      setFormErrors(errors);
      return;
    }
    setFormErrors({});
    setIsSubmitting(true);
    try {
      const { data, error } = await client.PATCH('/api/images/sources/{id}', {
        params: { path: { id: source.id } },
        body: {
          name: form.name.trim(),
          distro: form.distro.trim(),
          source_kind: form.source_kind,
          index_url: form.index_url.trim() || null,
          track: form.track,
          update_rule: form.update_rule,
          keep_builds: form.keep_builds ?? 0,
          offered: form.offered ?? 0,
          default_login_user: form.default_login_user.trim() || null,
          enabled: form.enabled === 'true',
          default_release_id: form.default_release_id || null,
        },
      });
      if (error) throw new Error(error.error);
      toast.success('Source updated', source.name);
      onSaved(data!);
    } catch (caught) {
      toast.error(caught instanceof Error ? caught.message : 'Something went wrong');
    } finally {
      setIsSubmitting(false);
    }
  }

  /**
   * Deletes the source. Throws on an API error so the confirm dialog shows
   * it inline (e.g. the source no longer exists) and stays open for a retry.
   */
  async function handleDelete() {
    if (!source) return;
    const { error } = await client.DELETE('/api/images/sources/{id}', {
      params: { path: { id: source.id } },
    });
    if (error) throw new Error(error.error);
    toast.success('Source deleted', source.name);
    onDeleted(source.id);
  }

  const releaseItems = [
    { value: '', label: 'None' },
    ...(releases ?? []).map((release) => ({
      value: release.id,
      label: release.is_default ? `${release.display_name} (default)` : release.display_name,
    })),
  ];

  return (
    <>
      <Modal isOpen={!!source && !!form} onOpenChange={onOpenChange} size="lg">
        <Dialog
          title={source ? `Edit source: ${source.name}` : 'Edit source'}
          footer={
            source && form ? (
              <>
                <Button
                  variant="danger"
                  className="mr-auto"
                  onPress={() => setConfirmingDelete(true)}
                  isDisabled={isSubmitting}
                >
                  <TrashIcon className="size-4" />
                  Delete
                </Button>
                <Button
                  variant="secondary"
                  onPress={() => onOpenChange(false)}
                  isDisabled={isSubmitting}
                >
                  Cancel
                </Button>
                <Button type="submit" form="source-form" isPending={isSubmitting}>
                  Save
                </Button>
              </>
            ) : null
          }
        >
          {source && form ? (
            <form id="source-form" onSubmit={handleSubmit} className="flex flex-col gap-4">
              <div className="grid grid-cols-2 gap-4">
                <TextField
                  label="Name"
                  value={form.name}
                  onChange={(v) => setForm({ ...form, name: v == null ? '' : String(v) })}
                  errorMessage={formErrors.name}
                  isRequired
                />
                <TextField
                  label="Distro"
                  value={form.distro}
                  onChange={(v) => setForm({ ...form, distro: v == null ? '' : String(v) })}
                  errorMessage={formErrors.distro}
                  description="Shown in the release picker, e.g. ubuntu"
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
                  isRequired
                />
                <NumberField
                  label="Kept builds"
                  value={form.keep_builds ?? undefined}
                  onChange={(v) => setForm({ ...form, keep_builds: v })}
                  errorMessage={formErrors.keep_builds}
                  minValue={0}
                  description="How many builds per release are kept"
                  isRequired
                />
              </div>
              <TextField
                label="Default login user"
                value={form.default_login_user}
                onChange={(v) => setForm({ ...form, default_login_user: v == null ? '' : String(v) })}
                description="The default login user for images built from this source"
              />
              <Select
                label="Default release"
                value={form.default_release_id}
                onChange={(v) => setForm({ ...form, default_release_id: v == null ? '' : String(v) })}
                items={releaseItems}
                isDisabled={releasesLoading || !!releasesError}
              >
                {(item) => <SelectItem id={item.value} textValue={item.label}>{item.label}</SelectItem>}
              </Select>

              <ReleasesList
                releases={releases}
                isLoading={releasesLoading}
                error={releasesError}
              />
            </form>
          ) : null}
        </Dialog>
      </Modal>

      <ConfirmDialog
        isOpen={confirmingDelete && !!source}
        onOpenChange={(open) => !open && setConfirmingDelete(false)}
        title="Delete source"
        description={
          <>
            <p>
              Delete <strong>{source?.name}</strong>? This removes the source along with the
              releases and builds pulled from it. Existing Virtual Machines keep running.
            </p>
          </>
        }
        confirmLabel="Delete"
        tone="danger"
        confirmName={source?.name ?? ''}
        onConfirm={handleDelete}
      />
    </>
  );
}