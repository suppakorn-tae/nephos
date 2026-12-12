// Unit tests for the resize panel's pure logic (issue #749): the pending
// change, the client-side restart notice and the field bounds.

import { describe, expect, it } from 'vitest';
import {
  currentSizeLine,
  currentSizeOf,
  formatMemory,
  pendingResize,
  resizeFieldError,
  resizeNeedsRestart,
  type CurrentSize,
  type SizeFields,
} from './resize-model';

const CURRENT: CurrentSize = { vcpu: 4, memory_mib: 8192, boot_disk_gib: 40 };

function fields(over: Partial<SizeFields> = {}): SizeFields {
  return { vcpu: 4, memory_mib: 8192, boot_disk_gib: 40, ...over };
}

describe('currentSizeOf', () => {
  it('reads the three sizes out of the free-form spec', () => {
    expect(currentSizeOf({ vcpu: 4, memory_mib: 8192, boot_disk_gib: 40, login_user: 'ubuntu' })).toEqual(CURRENT);
  });

  it('missing or malformed fields are null', () => {
    expect(currentSizeOf({})).toEqual({ vcpu: null, memory_mib: null, boot_disk_gib: null });
    expect(currentSizeOf(null)).toEqual({ vcpu: null, memory_mib: null, boot_disk_gib: null });
    expect(currentSizeOf({ vcpu: 'four' }).vcpu).toBeNull();
  });
});

describe('pendingResize', () => {
  it('sends only the fields that changed', () => {
    expect(pendingResize(CURRENT, fields({ vcpu: 8 }))).toEqual({ vcpu: 8 });
    expect(pendingResize(CURRENT, fields({ memory_mib: 16384, boot_disk_gib: 80 }))).toEqual({
      memory_mib: 16384,
      boot_disk_gib: 80,
    });
  });

  it('is null when nothing changed or a field is empty', () => {
    expect(pendingResize(CURRENT, fields())).toBeNull();
    expect(pendingResize(CURRENT, fields({ vcpu: null }))).toBeNull();
  });

  it('ignores a field with no current value to compare against', () => {
    expect(pendingResize({ vcpu: null, memory_mib: 8192, boot_disk_gib: 40 }, fields({ vcpu: 8 }))).toBeNull();
  });
});

describe('resizeNeedsRestart', () => {
  it('a vCPU shrink needs a restart', () => {
    expect(resizeNeedsRestart(CURRENT, { vcpu: 2 })).toBe(true);
  });

  it('a memory shrink needs a restart', () => {
    expect(resizeNeedsRestart(CURRENT, { memory_mib: 4096 })).toBe(true);
  });

  it('growth does not need one', () => {
    expect(resizeNeedsRestart(CURRENT, { vcpu: 8, memory_mib: 16384 })).toBe(false);
  });

  it('a boot-disk-only grow does not need one', () => {
    expect(resizeNeedsRestart(CURRENT, { boot_disk_gib: 80 })).toBe(false);
  });

  it('growth together with a memory shrink does', () => {
    expect(resizeNeedsRestart(CURRENT, { vcpu: 8, memory_mib: 2048 })).toBe(true);
  });
});

describe('resizeFieldError', () => {
  it('refuses vCPUs outside 1 to 32 (CAP-03)', () => {
    expect(resizeFieldError(CURRENT, fields({ vcpu: 0 }))).toMatch(/between 1 and 32/);
    expect(resizeFieldError(CURRENT, fields({ vcpu: 33 }))).toMatch(/between 1 and 32/);
  });

  it('refuses memory off the 256 MiB grid', () => {
    expect(resizeFieldError(CURRENT, fields({ memory_mib: 300 }))).toMatch(/256 MiB steps/);
    expect(resizeFieldError(CURRENT, fields({ memory_mib: 128 }))).toMatch(/256 MiB steps/);
  });

  it('refuses a boot-disk shrink (the API refuses it too)', () => {
    expect(resizeFieldError(CURRENT, fields({ boot_disk_gib: 20 }))).toMatch(/cannot shrink/);
  });

  it('accepts a valid grow', () => {
    expect(resizeFieldError(CURRENT, fields({ vcpu: 8, memory_mib: 16384, boot_disk_gib: 80 }))).toBeNull();
    expect(resizeFieldError(CURRENT, fields())).toBeNull();
  });
});

describe('formatMemory and currentSizeLine', () => {
  it('uses binary units', () => {
    expect(formatMemory(512)).toBe('512 MiB');
    expect(formatMemory(2048)).toBe('2 GiB');
    expect(formatMemory(8192)).toBe('8 GiB');
  });

  it('builds the Now line under the dialog title', () => {
    expect(currentSizeLine(CURRENT)).toBe('4 vCPU · 8 GiB · 40 GiB');
    expect(currentSizeLine({ vcpu: 2, memory_mib: null, boot_disk_gib: 20 })).toBe('2 vCPU · 20 GiB');
  });
});