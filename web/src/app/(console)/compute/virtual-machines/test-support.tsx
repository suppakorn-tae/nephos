// Test helpers for the Virtual Machines pages: a fake API and a provider stack with a fake event stream.

import type { ReactNode } from 'react';
import { vi } from 'vitest';
import { LiveEventsProvider } from '@/components/shell/live-events-provider';
import { FakeEventSource } from '@/components/shell/fake-event-source';
import { ProjectProvider } from '@/components/shell/project-provider';
import { Toaster } from '@/components/ui/toast';
import type { ResourceDetail, ResourceView, VmApi } from './vm-api';

export const PROJECT = { id: '0190a000-0000-7000-8000-000000000001', name: 'demo' };

export const view = (over: Partial<ResourceView> = {}): ResourceView => ({
  id: 'vm-1',
  project_id: PROJECT.id,
  kind: 'vm',
  name: 'dev-1',
  phase: 'ready',
  generation: 1,
  observed_generation: 1,
  created_at: '2026-12-08T10:00:00Z',
  updated_at: '2026-12-08T10:05:00Z',
  ...over,
});

export const detail = (over: Partial<ResourceDetail> = {}): ResourceDetail => ({
  ...view(),
  conditions: [],
  rebuild_pending: false,
  spec: { vcpu: 2, memory_mib: 2048, boot_disk_gib: 20, login_user: 'ubuntu', desired_power: 'running' },
  ...over,
});

export function fakeApi(over: Partial<VmApi> = {}): VmApi {
  return {
    list: vi.fn(async () => ({ data: [view()], error: null })),
    get: vi.fn(async () => ({ data: detail(), error: null })),
    operation: vi.fn(async () => ({ data: null, error: { status: 404, message: 'none' } })),
    setPower: vi.fn(async () => ({ data: { operationId: 'op-1' }, error: null })),
    remove: vi.fn(async () => ({ data: { operationId: 'op-2' }, error: null })),
    ...over,
  };
}

export function Providers({ children }: { children: ReactNode }) {
  return (
    <ProjectProvider projects={[PROJECT]} initialProjectId={PROJECT.id}>
      <LiveEventsProvider createEventSource={(url) => new FakeEventSource(url)}>
        {children}
        <Toaster />
      </LiveEventsProvider>
    </ProjectProvider>
  );
}
