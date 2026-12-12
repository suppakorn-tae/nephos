// Pure resize-panel logic: the current size from the spec, the pending
// change (only the fields the person edited), and the client-side restart
// notice. The API sets `needs_restart` in the database on a shrink but does
// not put it on the wire (#748), so the notice is computed here.

import { specNumber } from '../vm-model';

/** The three sizes the resize panel edits, as the API's spec fields. */
export interface CurrentSize {
  readonly vcpu: number | null;
  readonly memory_mib: number | null;
  readonly boot_disk_gib: number | null;
}

/** A resize request: only the fields that change. The API merges the rest. */
export interface ResizeSpec {
  readonly vcpu?: number;
  readonly memory_mib?: number;
  readonly boot_disk_gib?: number;
}

/** The size fields as the NumberFields hold them: a value, or null when empty. */
export interface SizeFields {
  readonly vcpu: number | null;
  readonly memory_mib: number | null;
  readonly boot_disk_gib: number | null;
}

/** vCPUs: 1 to 32 (CAP-03, mirrored from the provider's spec validation). */
export const VCPU_MIN = 1;
export const VCPU_MAX = 32;
/** Memory: 256 MiB to 1 TiB in 256 MiB steps (the Create VM shape bounds). */
export const MEMORY_MIN_MIB = 256;
export const MEMORY_MAX_MIB = 1024 * 1024;
export const MEMORY_STEP_MIB = 256;
/** Boot disk: 1 GiB to 64 TiB, counted in GiB (the Create VM bounds). */
export const DISK_MIN_GIB = 1;
export const DISK_MAX_GIB = 64 * 1024;

/** The sizes the Virtual Machine has now, from its (free-form) spec. */
export function currentSizeOf(spec: unknown): CurrentSize {
  return {
    vcpu: specNumber(spec, 'vcpu'),
    memory_mib: specNumber(spec, 'memory_mib'),
    boot_disk_gib: specNumber(spec, 'boot_disk_gib'),
  };
}

/**
 * The pending resize: only the fields that differ from the current size.
 * `null` when nothing changed, so Apply stays disabled. A field with no
 * current value to compare against (missing from the spec) is not sent.
 */
export function pendingResize(current: CurrentSize, fields: SizeFields): ResizeSpec | null {
  const pending: { vcpu?: number; memory_mib?: number; boot_disk_gib?: number } = {};
  if (fields.vcpu !== null && current.vcpu !== null && fields.vcpu !== current.vcpu) {
    pending.vcpu = fields.vcpu;
  }
  if (fields.memory_mib !== null && current.memory_mib !== null && fields.memory_mib !== current.memory_mib) {
    pending.memory_mib = fields.memory_mib;
  }
  if (fields.boot_disk_gib !== null && current.boot_disk_gib !== null && fields.boot_disk_gib !== current.boot_disk_gib) {
    pending.boot_disk_gib = fields.boot_disk_gib;
  }
  return Object.keys(pending).length > 0 ? pending : null;
}

/**
 * Whether applying `pending` needs a restart first (VM-05): a vCPU or memory
 * shrink does; growth hot-plugs; the boot disk only grows. The API stores
 * the sticky flag but never sends it, so the panel computes the notice.
 */
export function resizeNeedsRestart(current: CurrentSize, pending: ResizeSpec): boolean {
  if (pending.vcpu !== undefined && current.vcpu !== null && pending.vcpu < current.vcpu) return true;
  if (pending.memory_mib !== undefined && current.memory_mib !== null && pending.memory_mib < current.memory_mib) {
    return true;
  }
  return false;
}

/**
 * The first client-side refusal, in user words with what to do (UX-03), or
 * `null` when the fields are acceptable. Mirrors the API's own checks so a
 * mistake is caught before the request: vCPU 1–32, memory in 256 MiB steps,
 * and the boot disk never shrinks ("the boot disk cannot shrink").
 */
export function resizeFieldError(current: CurrentSize, fields: SizeFields): string | null {
  if (fields.vcpu !== null) {
    if (!Number.isInteger(fields.vcpu) || fields.vcpu < VCPU_MIN || fields.vcpu > VCPU_MAX) {
      return `vCPUs must be between ${VCPU_MIN} and ${VCPU_MAX}.`;
    }
  }
  if (fields.memory_mib !== null) {
    const steps = (fields.memory_mib - MEMORY_MIN_MIB) / MEMORY_STEP_MIB;
    if (
      !Number.isFinite(fields.memory_mib) ||
      fields.memory_mib < MEMORY_MIN_MIB ||
      fields.memory_mib > MEMORY_MAX_MIB ||
      !Number.isInteger(steps)
    ) {
      return `Memory must be ${MEMORY_MIN_MIB} MiB to ${MEMORY_MAX_MIB / 1024} GiB in ${MEMORY_STEP_MIB} MiB steps.`;
    }
  }
  if (fields.boot_disk_gib !== null) {
    if (current.boot_disk_gib !== null && fields.boot_disk_gib < current.boot_disk_gib) {
      return 'The boot disk cannot shrink; pick the current size or larger.';
    }
    if (!Number.isInteger(fields.boot_disk_gib) || fields.boot_disk_gib < DISK_MIN_GIB || fields.boot_disk_gib > DISK_MAX_GIB) {
      return `The boot disk must be between ${DISK_MIN_GIB} GiB and ${DISK_MAX_GIB / 1024} TiB.`;
    }
  }
  return null;
}

/** "8 GiB" for 8192 MiB; binary units only (AGENTS.md). */
export function formatMemory(mib: number): string {
  if (mib < 1024) return `${mib} MiB`;
  const gib = (mib / 1024).toFixed(2).replace(/\.?0+$/, '');
  return `${gib} GiB`;
}

/** The "Now …" line under the dialog title: "4 vCPU · 8 GiB · 40 GiB". */
export function currentSizeLine(size: CurrentSize): string {
  const parts: string[] = [];
  if (size.vcpu !== null) parts.push(`${size.vcpu} vCPU`);
  if (size.memory_mib !== null) parts.push(formatMemory(size.memory_mib));
  if (size.boot_disk_gib !== null) parts.push(`${size.boot_disk_gib} GiB`);
  return parts.join(' · ');
}