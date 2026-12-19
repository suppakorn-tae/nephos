// Pure model for Create Virtual Machine: form defaults, build picking and the create request body.

import type {
  AddonView,
  BuildView,
  DeviceView,
  FamilyView,
  ShapeSeriesView,
  ShapeView,
  StorageClassView,
  SubnetView,
  WriteResourceRequest,
} from './create-vm-api';

/** One picked add-on; a null `version` takes the catalog default. */
export interface AddonPick {
  id: string;
  version: string | null;
}

/** How the login is done: a generated pair (KEY-02), saved profile keys (KEY-03) or pasted keys (KEY-01). */
export type LoginMode = 'generate' | 'saved' | 'upload';

export interface CreateVmForm {
  name: string;
  /** A ShapeView id; `flex` sizes keep the `n1.flex` shape id (VM-02). */
  shapeId: string;
  vcpu: number;
  memoryMib: number;
  bootDiskGib: number;
  /** A FamilyView id. */
  releaseId: string;
  /** 'latest' or a BuildView id (IMG-17). */
  buildId: 'latest' | string;
  subnetId: string;
  /** A StorageClassView id: where the boot disk lives (`boot_storage_class_id`). */
  storageClassId: string;
  loginMode: LoginMode;
  savedKeyIds: string[];
  uploadedKeys: string[];
  memberUserIds: string[];
  /** '' = no password login (KEY-04). */
  password: string;
  cpuType: 'x86-64-v3' | 'host';
  pinnedHostId: string | null;
  /** A DeviceView id; a picked device places the VM on the device's host (DEV-03). */
  deviceId: string | null;
  /** The picked add-ons in the order the person chose them (ADD-02). */
  addons: AddonPick[];
}

/** Everything the form needs, loaded once (VM-01, VM-02, IMG-17, IMG-19, DEV-03). */
export interface CreateVmData {
  series: ShapeSeriesView[];
  families: FamilyView[];
  builds: BuildView[];
  subnets: SubnetView[];
  storageClasses: StorageClassView[];
  devices: DeviceView[];
  /** The enabled add-on catalog; empty hides the add-on step. */
  addons: AddonView[];
}

/** Compare the UTC calendar date sent by the API with the user's local day. */
export function isPastEol(eol: string | null, today: Date = new Date()): boolean {
  if (!eol) return false;
  const localDate = [
    today.getFullYear(),
    String(today.getMonth() + 1).padStart(2, '0'),
    String(today.getDate()).padStart(2, '0'),
  ].join('-');
  return eol.slice(0, 10) < localDate;
}

/** Display the stored calendar date without shifting it into the user's zone. */
export function eolDateLabel(eol: string): string {
  const date = new Date(eol.slice(0, 10));
  return new Intl.DateTimeFormat('en-GB', {
    day: 'numeric',
    month: 'short',
    year: 'numeric',
    timeZone: 'UTC',
  }).format(date);
}

const GIB = 1024;
/** The boot disk every Create VM starts with (VM-01). */
const DEFAULT_BOOT_DISK_GIB = 20;

/** The default shape across all series, else the first shape, else none (VM-02). */
function defaultShape(series: readonly ShapeSeriesView[]): ShapeView | null {
  for (const s of series) {
    const shape = s.shapes.find((v) => v.is_default);
    if (shape) return shape;
  }
  return series[0]?.shapes[0] ?? null;
}

/**
 * The values a new form starts with (UX-01): the default shape and its sizes,
 * the default release (else the first offered one), `latest` build, the first
 * ready subnet (else the first), generated login, the portable CPU type.
 */
export function defaultsFrom(data: CreateVmData): CreateVmForm {
  const shape = defaultShape(data.series);
  const family =
    data.families.find((f) => f.is_default) ?? data.families.find((f) => f.offered) ?? null;
  const subnet = data.subnets.find((s) => s.phase === 'ready') ?? data.subnets[0] ?? null;
  return {
    name: '',
    shapeId: shape?.id ?? '',
    vcpu: shape?.vcpu ?? 0,
    memoryMib: shape?.memory_mib ?? 0,
    bootDiskGib: DEFAULT_BOOT_DISK_GIB,
    releaseId: family?.id ?? '',
    buildId: 'latest',
    subnetId: subnet?.id ?? '',
    storageClassId: (data.storageClasses.find((c) => c.is_default) ?? data.storageClasses[0])?.id ?? '',
    loginMode: 'generate',
    savedKeyIds: [],
    uploadedKeys: [],
    memberUserIds: [],
    password: '',
    cpuType: 'x86-64-v3',
    pinnedHostId: null,
    deviceId: null,
    addons: [],
  };
}

/**
 * The builds offered for a release (IMG-17): full and basic only — failed and
 * pending builds are hidden — newest first. With a device picked the offer is
 * Full builds only (DEV-03: a device needs a Full image).
 */
export function buildsFor(data: CreateVmData, releaseId: string, fullOnly = false): BuildView[] {
  const pulledAt = (build: BuildView) => {
    const t = Date.parse(build.pulled_at);
    return Number.isNaN(t) ? 0 : t;
  };
  return data.builds
    .filter(
      (b) =>
        b.release_id === releaseId &&
        (b.test_result === 'full' || (!fullOnly && b.test_result === 'basic')),
    )
    .sort((a, b) => pulledAt(b) - pulledAt(a));
}

/** The build a form means: `latest` resolves to the newest offered build. */
export function resolvedBuild(data: CreateVmData, form: CreateVmForm): BuildView | null {
  const offered = buildsFor(data, form.releaseId, form.deviceId !== null);
  if (form.buildId === 'latest') return offered[0] ?? null;
  return offered.find((b) => b.id === form.buildId) ?? null;
}

/** A basic build boots but cloud-init and the guest agent are unconfirmed (IMG-09). */
export function isBasic(build: BuildView | null): boolean {
  return build !== null && build.test_result === 'basic';
}

/** Chooses a shape and fills vCPU and memory; a `flex` size keeps the current values (VM-02). */
export function applyShape(form: CreateVmForm, shape: ShapeView): CreateVmForm {
  return {
    ...form,
    shapeId: shape.id,
    vcpu: shape.vcpu ?? form.vcpu,
    memoryMib: shape.memory_mib ?? form.memoryMib,
  };
}

/**
 * The devices the project may use for its Virtual Machines (DEV-03): the free
 * ones, a device with no Virtual Machine attached. A device that holds a VM is
 * not offered.
 */
export function freeDevices(data: CreateVmData): DeviceView[] {
  return data.devices.filter((device) => device.vm_id == null);
}

/** The device a form means: the picked one, or `null` when none is picked. */
export function deviceFor(data: CreateVmData, form: CreateVmForm): DeviceView | null {
  if (form.deviceId === null) return null;
  return data.devices.find((device) => device.id === form.deviceId) ?? null;
}

/**
 * Picks (or clears, with `null`) the device (DEV-03). A device needs a Full
 * image, so a picked device whose build is no longer offered — a Basic build —
 * falls back to `latest`; a Full build stays picked.
 */
export function applyDevice(
  form: CreateVmForm,
  data: CreateVmData,
  deviceId: string | null,
): CreateVmForm {
  const next = { ...form, deviceId };
  if (deviceId !== null && resolvedBuild(data, next) === null) {
    next.buildId = 'latest';
  }
  return next;
}

/**
 * The `POST /api/projects/{id}/vm` body (VM-01, KEY-01..04, DEV-03). The spec
 * keys must match the `FIELDS` the API accepts; empty arrays and nulls are
 * left out.
 */
export function toCreateBody(
  form: CreateVmForm,
  data: CreateVmData,
  generatedPublicKey: string | null,
): WriteResourceRequest {
  const spec: Record<string, unknown> = {};
  const build = resolvedBuild(data, form);
  if (build) {
    spec.image_build_id = build.id;
    // KEY-01: the API requires the login user; it is the image family's
    // default (the picker shows it), resolved through the build's release.
    const family = data.families.find((f) => f.id === build.release_id);
    if (family?.login_user) spec.login_user = family.login_user;
  }
  if (form.subnetId) spec.subnet_id = form.subnetId;
  if (form.shapeId) spec.shape_id = form.shapeId;
  spec.vcpu = form.vcpu;
  spec.memory_mib = form.memoryMib;
  spec.boot_disk_gib = form.bootDiskGib;
  if (form.storageClassId) spec.boot_storage_class_id = form.storageClassId;
  spec.cpu_type = form.cpuType;
  if (form.loginMode === 'saved' && form.savedKeyIds.length > 0) {
    spec.ssh_key_ids = form.savedKeyIds;
  }
  if (form.loginMode === 'upload' && form.uploadedKeys.length > 0) {
    spec.ssh_public_keys = form.uploadedKeys;
  }
  if (form.loginMode === 'generate' && generatedPublicKey) {
    spec.ssh_public_keys = [generatedPublicKey];
  }
  if (form.memberUserIds.length > 0) spec.member_key_user_ids = form.memberUserIds;
  if (form.password !== '') {
    spec.password = form.password;
    spec.password_login = true;
  }
  // A picked device places the Virtual Machine on the device's host (DEV-03);
  // the device's host wins over the Advanced pin, which writes the same field.
  const device = deviceFor(data, form);
  if (device) spec.pinned_host_id = device.host_id;
  else if (form.pinnedHostId !== null) spec.pinned_host_id = form.pinnedHostId;

  // No picks, no `addons` key (ADD-02); the order is the person's, the server
  // resolves the dependency order.
  if (form.addons.length > 0) {
    spec.addons = form.addons.map((pick) =>
      pick.version === null ? { id: pick.id } : { id: pick.id, version: pick.version },
    );
  }

  // An empty name is generated server-side.
  return form.name ? { name: form.name, spec } : { spec };
}

/** Binary units for the UI: MiB below 1 GiB, GiB above (512, 2048, 1536 → "512 MiB", "2 GiB", "1.5 GiB"). */
export function formatMib(mib: number): string {
  if (mib < GIB) return `${mib} MiB`;
  const gib = (mib / GIB).toFixed(2).replace(/\.?0+$/, '');
  return `${gib} GiB`;
}
