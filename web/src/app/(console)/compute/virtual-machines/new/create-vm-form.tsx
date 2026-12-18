// Create Virtual Machine page shell: loads the lookup data, holds the form state
// and lays out the sections beside the sticky summary panel.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Skeleton } from '@/components/ui/skeleton';
import { TextField } from '@/components/ui/text-field';
import { LoadError } from '../vm-status';
import {
  createCreateVmApi,
  type ApiError,
  type CreateVmApi,
  type HostView,
  type SshKeyView,
} from './create-vm-api';
import {
  defaultsFrom,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';
import { AddonSection } from './addon-section';
import { AdvancedSection } from './advanced-section';
import { DeviceSection } from './device-section';
import { ImageSection } from './image-section';
import { LoginSection } from './login-section';
import { NetworkSection } from './network-section';
import { PrivateKeyDialog } from './private-key-dialog';
import { ShapeSection } from './shape-section';
import { StorageSection } from './storage-section';
import { SummaryPanel } from './summary-panel';
import { suggestName, useCreateVm } from './use-create-vm';

const defaultApi = createCreateVmApi();

/**
 * The project comes from the shell's selector; the subnets are that project's.
 * Everything loads once on mount (VM-01); a late load never overwrites a newer
 * one (loadSeq).
 */
export function CreateVmForm({ api = defaultApi }: { api?: CreateVmApi }) {
  const { project } = useProject();
  const projectId = project?.id ?? '';
  const [status, setStatus] = useState<'loading' | 'error' | 'ready'>('loading');
  const [data, setData] = useState<CreateVmData | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [form, setForm] = useState<CreateVmFormState | null>(null);
  // Hosts are admin-only, the device list may fail and saved keys may simply
  // be empty; a failure here degrades to "no options" instead of blocking the
  // page.
  const [hosts, setHosts] = useState<HostView[]>([]);
  const [savedKeys, setSavedKeys] = useState<SshKeyView[]>([]);
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId) return;
    const seq = ++loadSeq.current;
    setStatus('loading');
    const [shapes, families, builds, subnets, classes, hostList, deviceList, keyList, addonList] = await Promise.all([
      api.shapes(),
      api.families(),
      api.builds(),
      api.subnets(projectId),
      api.storageClasses(),
      api.hosts(),
      api.devices(projectId),
      api.savedKeys(),
      api.addons(),
    ]);
    if (seq !== loadSeq.current) return;
    // The boot disk needs a storage class, so its failure blocks the page too.
    const failed = shapes.error ?? families.error ?? builds.error ?? subnets.error ?? classes.error;
    if (failed || !shapes.data || !families.data || !builds.data || !subnets.data || !classes.data) {
      setError(failed);
      setStatus('error');
      return;
    }
    const loaded: CreateVmData = {
      series: shapes.data,
      families: families.data,
      builds: builds.data,
      subnets: subnets.data,
      storageClasses: classes.data,
      devices: deviceList.error ? [] : deviceList.data,
      // A failed catalog read only hides the optional add-on step.
      addons: addonList.error ? [] : addonList.data,
    };
    setData(loaded);
    setHosts(hostList.error ? [] : hostList.data);
    setSavedKeys(keyList.error ? [] : keyList.data);
    // A suggested name keeps the three-click path working (UX-01).
    const family =
      loaded.families.find((f) => f.is_default) ?? loaded.families.find((f) => f.offered) ?? null;
    setForm({ ...defaultsFrom(loaded), name: suggestName(family) });
    setStatus('ready');
  }, [api, projectId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);

  const { submitting, errors, keyPair, submit, closeKeyDialog, clearError } = useCreateVm({
    api,
    projectId,
    data,
    form,
  });

  if (!project) {
    return (
      <p className="text-sm text-fg-secondary">
        Pick a project from the switcher above to create a Virtual Machine.
      </p>
    );
  }

  if (status === 'loading') {
    return (
      <div
        role="status"
        aria-busy="true"
        aria-label="Loading"
        className="flex flex-col gap-6"
      >
        <Skeleton className="h-9 w-80" />
        <div className="grid grid-cols-1 items-start gap-6 lg:grid-cols-[minmax(0,1fr)_20rem]">
          <div className="flex flex-col gap-4">
            <Skeleton className="h-16 w-full" />
            <Skeleton className="h-40 w-full" />
            <Skeleton className="h-48 w-full" />
          </div>
          <Skeleton className="h-72 w-full" />
        </div>
      </div>
    );
  }

  if (status === 'error' && error) {
    return <LoadError error={error} onRetry={() => void load()} />;
  }

  if (!data || !form) return null;

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold text-fg">Create Virtual Machine</h1>
        <p className="text-sm text-fg-secondary">
          Pick an image and a size. Everything else has a default.
        </p>
      </div>
      <div className="grid grid-cols-1 items-start gap-6 lg:grid-cols-[minmax(0,1fr)_20rem]">
        <div className="flex min-w-0 flex-col gap-6">
          <TextField
            label="Name"
            value={form.name}
            onChange={(name) => {
              setForm({ ...form, name: String(name) });
              clearError('name');
            }}
            description="Lowercase letters, digits and hyphens; 1–63 characters."
            isInvalid={errors.name !== null}
            errorMessage={errors.name ?? undefined}
            autoComplete="off"
            className="sm:max-w-md"
          />
          <ShapeSection data={data} form={form} onChange={setForm} />
          <ImageSection data={data} form={form} onChange={setForm} />
          <AddonSection
            data={data}
            form={form}
            onChange={setForm}
            error={errors.addons}
            clearError={() => clearError('addons')}
          />
          <StorageSection
            data={data}
            form={form}
            onChange={setForm}
            error={errors.storageClass}
            clearError={() => clearError('storageClass')}
          />
          <NetworkSection data={data} form={form} onChange={setForm} />
          {/* The device pick places the Virtual Machine on the device's host,
              which needs the host pin; the pin is admin-only (VM-10, #190), so
              the pick is offered only where it can be honoured — the same
              signal (the hosts) the Advanced section uses. */}
          {hosts.length > 0 ? <DeviceSection data={data} form={form} onChange={setForm} /> : null}
          <LoginSection
            form={form}
            onChange={setForm}
            savedKeys={savedKeys}
            passwordError={errors.password}
            keysError={errors.keys}
            clearError={clearError}
          />
          <AdvancedSection form={form} onChange={setForm} hosts={hosts} />
        </div>
        <div className="lg:sticky lg:top-16">
          <SummaryPanel
            data={data}
            form={form}
            submitting={submitting}
            onSubmit={() => void submit()}
          />
        </div>
      </div>
      {keyPair ? (
        <PrivateKeyDialog
          privateKey={keyPair.privateKey}
          name={keyPair.name}
          onClose={closeKeyDialog}
        />
      ) : null}
    </div>
  );
}