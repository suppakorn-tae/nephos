import { describe, expect, it } from 'vitest';
import type {
  BuildView,
  DeviceView,
  FamilyView,
  ShapeSeriesView,
  ShapeView,
  SubnetView,
} from './create-vm-api';
import {
  applyDevice,
  applyShape,
  buildsFor,
  defaultsFrom,
  deviceFor,
  eolDateLabel,
  formatMib,
  freeDevices,
  isBasic,
  isPastEol,
  resolvedBuild,
  toCreateBody,
  type CreateVmData,
} from './create-vm-model';

// One `n1` series: `medium` is the admin default (VM-02).
const SMALL: ShapeView = {
  id: 's-small',
  name: 'n1.small',
  series_code: 'n1',
  size: 'small',
  sort_order: 1,
  is_default: false,
  vcpu: 1,
  memory_mib: 1024,
};
const MEDIUM: ShapeView = {
  id: 's-medium',
  name: 'n1.medium',
  series_code: 'n1',
  size: 'medium',
  sort_order: 2,
  is_default: true,
  vcpu: 2,
  memory_mib: 4096,
};
const SERIES: ShapeSeriesView[] = [
  { code: 'n1', description: 'General purpose', sort_order: 1, shapes: [SMALL, MEDIUM] },
];

// `26.04` is the default release of its source (IMG-19).
const FAMILIES: FamilyView[] = [
  {
    id: 'f-2404',
    source_id: 'src-1',
    distro: 'ubuntu',
    release: '24.04',
    display_name: 'Ubuntu 24.04 LTS',
    eol_standard: null,
    offered: true,
    is_default: false,
    login_user: 'ubuntu',
    logo: 'ubuntu',
  },
  {
    id: 'f-2604',
    source_id: 'src-1',
    distro: 'ubuntu',
    release: '26.04',
    display_name: 'Ubuntu 26.04 LTS',
    eol_standard: null,
    offered: true,
    is_default: true,
    login_user: 'ubuntu',
    logo: 'ubuntu',
  },
];

// Deliberately out of order and mixed with hidden results (IMG-17).
const BUILDS: BuildView[] = [
  {
    id: 'b-full-old',
    release_id: 'f-2604',
    serial: '20261101',
    reason: 'new release',
    test_result: 'full',
    pulled_at: '2026-11-01T10:00:00Z',
    limitations: [],
  },
  {
    id: 'b-basic-new',
    release_id: 'f-2604',
    serial: '20261201',
    reason: 'security update',
    test_result: 'basic',
    pulled_at: '2026-12-01T10:00:00Z',
    limitations: ['Cloud-init was not confirmed to work.'],
  },
  {
    id: 'b-failed',
    release_id: 'f-2604',
    serial: '20261208',
    reason: 'security update',
    test_result: 'failed',
    pulled_at: '2026-12-08T10:00:00Z',
    limitations: [],
  },
  {
    id: 'b-pending',
    release_id: 'f-2604',
    serial: '20261209',
    reason: 'security update',
    test_result: 'pending',
    pulled_at: '2026-12-09T10:00:00Z',
    limitations: [],
  },
];

// The first subnet is not ready yet, so the default must skip it (VM-01).
const SUBNETS: SubnetView[] = [
  {
    id: 'n-provisioning',
    name: 'default',
    cidr: '172.16.5.0/24',
    vpc_id: 'vpc-1',
    vpc_name: 'main',
    phase: 'provisioning',
    internet_access: true,
  },
  {
    id: 'n-ready',
    name: 'web',
    cidr: '172.16.6.0/24',
    vpc_id: 'vpc-1',
    vpc_name: 'main',
    phase: 'ready',
    internet_access: false,
  },
];

// Two free devices on different hosts and one already attached to a Virtual
// Machine (DEV-03: only the free ones are pickable).
const DEVICES: DeviceView[] = [
  {
    id: 'd-gpu',
    host_id: 'h-1',
    pve_mapping: 'pci_0000_06_00',
    kind: 'gpu',
    name: 'NVIDIA GPU',
    holder_project_id: 'p-1',
    holder_project_name: 'demo',
    vm_id: null,
    vm_name: null,
  },
  {
    id: 'd-usb',
    host_id: 'h-2',
    pve_mapping: 'usb0',
    kind: 'usb',
    name: 'USB stick',
    holder_project_id: 'p-1',
    holder_project_name: 'demo',
    vm_id: null,
    vm_name: null,
  },
  {
    id: 'd-busy',
    host_id: 'h-1',
    pve_mapping: 'pci_0000_09_00',
    kind: 'pci',
    name: 'NVMe bridge',
    holder_project_id: 'p-1',
    holder_project_name: 'demo',
    vm_id: 'vm-9',
    vm_name: 'db-1',
  },
];

const DATA: CreateVmData = {
  series: SERIES,
  families: FAMILIES,
  builds: BUILDS,
  subnets: SUBNETS,
  devices: DEVICES,
  storageClasses: [{ id: 'sc-fast', name: 'fast', is_default: true }],
  addons: [],
};

describe('create-vm-model', () => {
  it('checks the API end-of-life date at the local midnight boundary', () => {
    const endOfDay = new Date(2025, 4, 31, 23, 59, 59, 999);
    const nextDay = new Date(2025, 5, 1);
    expect(isPastEol(null, endOfDay)).toBe(false);
    expect(isPastEol('2025-05-30T00:00:00Z', endOfDay)).toBe(true);
    expect(isPastEol('2025-05-31T00:00:00Z', endOfDay)).toBe(false);
    expect(isPastEol('2025-06-01T00:00:00Z', endOfDay)).toBe(false);
    expect(isPastEol('2025-05-31T00:00:00Z', nextDay)).toBe(true);
  });

  it('formats the calendar day from either an API timestamp or a date-only value', () => {
    expect(eolDateLabel('2025-05-31T00:00:00Z')).toBe('31 May 2025');
    expect(eolDateLabel('2025-05-31')).toBe('31 May 2025');
  });

  it('defaults pick the default shape, default release, latest build and a ready subnet', () => {
    const form = defaultsFrom(DATA);
    expect(form.name).toBe('');
    expect(form.shapeId).toBe(MEDIUM.id);
    expect(form.vcpu).toBe(2);
    expect(form.memoryMib).toBe(4096);
    expect(form.bootDiskGib).toBe(20);
    expect(form.releaseId).toBe('f-2604');
    expect(form.buildId).toBe('latest');
    expect(form.subnetId).toBe('n-ready');
    expect(form.loginMode).toBe('generate');
    expect(form.savedKeyIds).toEqual([]);
    expect(form.uploadedKeys).toEqual([]);
    expect(form.memberUserIds).toEqual([]);
    expect(form.password).toBe('');
    expect(form.cpuType).toBe('x86-64-v3');
    expect(form.pinnedHostId).toBeNull();
    expect(form.deviceId).toBeNull();
  });

  it('buildsFor hides failed and pending builds, newest first', () => {
    expect(buildsFor(DATA, 'f-2604').map((b) => b.id)).toEqual(['b-basic-new', 'b-full-old']);
    expect(buildsFor(DATA, 'another-release')).toEqual([]);
  });

  it('latest resolves to the newest build; a basic build is flagged', () => {
    const form = defaultsFrom(DATA);
    const latest = resolvedBuild(DATA, form);
    expect(latest?.id).toBe('b-basic-new');
    expect(isBasic(latest)).toBe(true);

    const full = resolvedBuild(DATA, { ...form, buildId: 'b-full-old' });
    expect(full?.id).toBe('b-full-old');
    expect(isBasic(full)).toBe(false);
    expect(isBasic(null)).toBe(false);
  });

  it('freeDevices lists only the devices with no Virtual Machine (DEV-03)', () => {
    expect(freeDevices(DATA).map((d) => d.id)).toEqual(['d-gpu', 'd-usb']);
    expect(deviceFor(DATA, { ...defaultsFrom(DATA), deviceId: 'd-busy' })?.name).toBe(
      'NVMe bridge',
    );
    expect(deviceFor(DATA, defaultsFrom(DATA))).toBeNull();
    // An id that is not in the list resolves to null, never a throw.
    expect(deviceFor(DATA, { ...defaultsFrom(DATA), deviceId: 'd-gone' })).toBeNull();
  });

  it('a picked device places the VM on the device host and wins over the Advanced pin', () => {
    const form = { ...defaultsFrom(DATA), name: 'gpu-1', deviceId: 'd-gpu', pinnedHostId: 'h-2' };
    const spec = toCreateBody(form, DATA, null).spec as Record<string, unknown>;
    expect(spec.pinned_host_id).toBe('h-1');
    // Without a device the Advanced pin still goes out (VM-10).
    const pinned = { ...defaultsFrom(DATA), name: 'gpu-1', pinnedHostId: 'h-2' };
    expect((toCreateBody(pinned, DATA, null).spec as Record<string, unknown>).pinned_host_id).toBe(
      'h-2',
    );
    // With neither, no pin key at all.
    expect('pinned_host_id' in (toCreateBody(defaultsFrom(DATA), DATA, null).spec as object)).toBe(
      false,
    );
  });

  it('a picked device narrows the builds to Full (DEV-03)', () => {
    // Without a device both Full and Basic are offered (IMG-17).
    expect(buildsFor(DATA, 'f-2604').map((b) => b.id)).toEqual(['b-basic-new', 'b-full-old']);
    // With a device only Full builds are offered, newest first.
    expect(buildsFor(DATA, 'f-2604', true).map((b) => b.id)).toEqual(['b-full-old']);
    const withDevice = resolvedBuild(DATA, { ...defaultsFrom(DATA), deviceId: 'd-gpu' });
    expect(withDevice?.id).toBe('b-full-old');
    expect(isBasic(withDevice)).toBe(false);
  });

  it('applyDevice resets a build that a device no longer offers and keeps a Full one', () => {
    // A Basic build is not offered with a device: the pick falls back to latest.
    const basic = { ...defaultsFrom(DATA), buildId: 'b-basic-new' };
    const moved = applyDevice(basic, DATA, 'd-gpu');
    expect(moved.deviceId).toBe('d-gpu');
    expect(moved.buildId).toBe('latest');
    // A Full build survives the pick.
    const full = { ...defaultsFrom(DATA), buildId: 'b-full-old' };
    expect(applyDevice(full, DATA, 'd-gpu').buildId).toBe('b-full-old');
    // Clearing the device keeps the build and the rest of the form.
    const cleared = applyDevice(moved, DATA, null);
    expect(cleared.deviceId).toBeNull();
    expect(cleared.buildId).toBe('latest');
    expect(basic.buildId).toBe('b-basic-new');
  });

  it('applyShape fills vCPU and memory', () => {
    const form = defaultsFrom(DATA);
    const next = applyShape(form, SMALL);
    expect(next.shapeId).toBe('s-small');
    expect(next.vcpu).toBe(1);
    expect(next.memoryMib).toBe(1024);
    // The shape id moves with the preset, the rest of the form stays.
    expect(next.releaseId).toBe('f-2604');
    expect(next.subnetId).toBe('n-ready');
    expect(form.vcpu).toBe(2);
  });

  it('toCreateBody for generate mode sends the public key and no empty fields', () => {
    const form = { ...defaultsFrom(DATA), name: 'web-1' };
    const body = toCreateBody(form, DATA, 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 test@example.com');
    expect(body.name).toBe('web-1');
    const spec = body.spec as Record<string, unknown>;
    expect(spec).toEqual({
      image_build_id: 'b-basic-new',
      login_user: 'ubuntu',
      subnet_id: 'n-ready',
      shape_id: 's-medium',
      vcpu: 2,
      memory_mib: 4096,
      boot_disk_gib: 20,
      boot_storage_class_id: 'sc-fast',
      cpu_type: 'x86-64-v3',
      ssh_public_keys: ['ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 test@example.com'],
    });
    expect('ssh_key_ids' in spec).toBe(false);
    expect('member_key_user_ids' in spec).toBe(false);
    expect('password' in spec).toBe(false);
    expect('password_login' in spec).toBe(false);
    expect('pinned_host_id' in spec).toBe(false);
  });

  it('toCreateBody with a password sets password_login', () => {
    const form = { ...defaultsFrom(DATA), password: 's3cret-pass!' };
    const spec = toCreateBody(form, DATA, 'ssh-ed25519 AAAA test@example.com').spec as Record<
      string,
      unknown
    >;
    expect(spec.password).toBe('s3cret-pass!');
    expect(spec.password_login).toBe(true);
    expect(spec.login_user).toBe('ubuntu');
    expect(spec.ssh_public_keys).toEqual(['ssh-ed25519 AAAA test@example.com']);
  });

  it('formatMib uses MiB below 1 GiB and GiB above', () => {
    expect(formatMib(512)).toBe('512 MiB');
    expect(formatMib(2048)).toBe('2 GiB');
    expect(formatMib(1536)).toBe('1.5 GiB');
  });
});
