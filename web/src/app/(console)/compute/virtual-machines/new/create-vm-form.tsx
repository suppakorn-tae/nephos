// Create Virtual Machine page shell: loads the lookup data, holds the form state
// and lays out the sections beside the sticky summary panel.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { useProject } from '@/components/shell/project-provider';
import { Skeleton } from '@/components/ui/skeleton';
import { LoadError } from '../vm-status';
import { createCreateVmApi, type ApiError, type CreateVmApi } from './create-vm-api';
import {
  defaultsFrom,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';
import { ImageSection } from './image-section';
import { NetworkSection } from './network-section';
import { ShapeSection } from './shape-section';
import { SummaryPanel } from './summary-panel';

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
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId) return;
    const seq = ++loadSeq.current;
    setStatus('loading');
    const [shapes, families, builds, subnets] = await Promise.all([
      api.shapes(),
      api.families(),
      api.builds(),
      api.subnets(projectId),
    ]);
    if (seq !== loadSeq.current) return;
    if (shapes.error || families.error || builds.error || subnets.error) {
      setError(shapes.error ?? families.error ?? builds.error ?? subnets.error ?? null);
      setStatus('error');
      return;
    }
    const loaded: CreateVmData = {
      series: shapes.data,
      families: families.data,
      builds: builds.data,
      subnets: subnets.data,
    };
    setData(loaded);
    setForm(defaultsFrom(loaded));
    setStatus('ready');
  }, [api, projectId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);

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
          <ShapeSection data={data} form={form} onChange={setForm} />
          <ImageSection data={data} form={form} onChange={setForm} />
          <NetworkSection data={data} form={form} onChange={setForm} />
          {/* LoginSection, AdvancedSection, submit (#211) */}
        </div>
        <div className="lg:sticky lg:top-16">
          <SummaryPanel data={data} form={form} />
        </div>
      </div>
    </div>
  );
}