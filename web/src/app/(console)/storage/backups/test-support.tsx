// Test helpers for the Backups page: fixtures, a fake API and the provider
// stack the page needs (the project selector context).

import type { ReactNode } from 'react';
import { vi } from 'vitest';
import { ProjectProvider } from '@/components/shell/project-provider';
import type {
  BackupJobView,
  BackupPageApi,
  BackupView,
  ResourceView,
  RestoreView,
  UncoveredVolumeView,
} from './backup-api';

export const PROJECT = { id: '0190a000-0000-7000-8000-000000000002', name: 'demo' };

export const VM_DEV_ID = '0190a000-0000-7000-8000-0000000000a1';
export const VM_DB_ID = '0190a000-0000-7000-8000-0000000000a2';

export function vmView(over: Partial<ResourceView> = {}): ResourceView {
  return {
    id: VM_DEV_ID,
    project_id: PROJECT.id,
    kind: 'vm',
    name: 'dev-1',
    phase: 'ready',
    generation: 1,
    observed_generation: 1,
    created_at: '2026-12-01T10:00:00Z',
    updated_at: '2026-12-08T10:05:00Z',
    ...over,
  };
}

export function dbVmView(): ResourceView {
  return vmView({ id: VM_DB_ID, name: 'db-1' });
}

export function backupView(over: Partial<BackupView> = {}): BackupView {
  return {
    id: '0190a000-0000-7000-8000-0000000000b1',
    vm: VM_DEV_ID,
    vmid: 101,
    volid: 'backup-nfs:backup/vzdump-qemu-101-2026_12_05-03_12_00.vma.zst',
    size_bytes: 22 * 1024 ** 3,
    started_at: '2026-12-05T03:12:00Z',
    finished_at: '2026-12-05T03:41:00Z',
    stored: true,
    ...over,
  };
}

export function jobView(over: Partial<BackupJobView> = {}): BackupJobView {
  return {
    enabled: true,
    is_default: false,
    pve_job_id: null,
    retention: 2,
    schedule: '0 3 * * 0',
    storage: 'backup-nfs',
    ...over,
  };
}

export function uncoveredView(over: Partial<UncoveredVolumeView> = {}): UncoveredVolumeView {
  return {
    id: '0190a000-0000-7000-8000-0000000000c1',
    name: 'scratch',
    size_gib: 20,
    ...over,
  };
}

export function restoreView(over: Partial<RestoreView> = {}): RestoreView {
  return {
    vm: VM_DEV_ID,
    volid: backupView().volid,
    new_vmid: 201,
    message: 'Restored dev-1 as a new Virtual Machine at VMID 201; the original is untouched.',
    ...over,
  };
}

export function fakeApi(over: Partial<BackupPageApi> = {}): BackupPageApi {
  return {
    listVms: vi.fn(async () => ({ data: [vmView()], error: null })),
    listBackups: vi.fn(async () => ({ data: [backupView()], error: null })),
    backUpNow: vi.fn(async () => ({ data: backupView(), error: null })),
    restoreBackup: vi.fn(async () => ({ data: restoreView(), error: null })),
    listUncoveredVolumes: vi.fn(async () => ({ data: [], error: null })),
    getBackupJob: vi.fn(async () => ({ data: jobView(), error: null })),
    updateBackupJob: vi.fn(async () => ({ data: jobView(), error: null })),
    ...over,
  };
}

export function Providers({ children }: { children: ReactNode }) {
  return (
    <ProjectProvider projects={[PROJECT]} initialProjectId={PROJECT.id}>
      {children}
    </ProjectProvider>
  );
}