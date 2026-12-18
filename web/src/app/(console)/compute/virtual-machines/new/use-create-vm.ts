// Create Virtual Machine submit flow: local validation, the suggested name,
// key generation, the create call, the one-time key dialog state and the
// navigation to the new Virtual Machine (KEY-01..04, VM-08, UX-01).

'use client';

import { useRouter } from 'next/navigation';
import { useRef, useState } from 'react';
import { toast } from '@/components/ui/toast';
import type {
  CreateVmApi,
  FamilyView,
  GenerateSshKeyResponse,
} from './create-vm-api';
import {
  toCreateBody,
  type CreateVmData,
  type CreateVmForm as CreateVmFormState,
} from './create-vm-model';

/** The name rule: lowercase letters, digits and hyphens, 1–63 characters. */
const NAME_RE = /^[a-z0-9-]{1,63}$/;
/** KEY-04: the optional password runs 8–128 characters; empty means no password login. */
export const PASSWORD_MIN = 8;
export const PASSWORD_MAX = 128;
/** KEY-01: the paste box takes up to 20 keys, one per line. */
export const MAX_PASTED_KEYS = 20;

export interface CreateVmErrors {
  name: string | null;
  password: string | null;
  keys: string | null;
  storageClass: string | null;
  /** The admission 422 for the picked add-ons, shown on the add-on step. */
  addons: string | null;
}

export const NO_ERRORS: CreateVmErrors = { name: null, password: null, keys: null, storageClass: null, addons: null };

/** The pasted text as key lines: trimmed, empty lines dropped (KEY-01). */
export function parsePastedKeys(text: string): string[] {
  return text
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

/**
 * The local validation of the submit (VM-08): the name rule, the password rule
 * and the key choice. Errors show at the fields, never in an `alert()`.
 */
export function validate(form: CreateVmFormState): CreateVmErrors {
  const errors: CreateVmErrors = { ...NO_ERRORS };
  if (form.name === '') {
    errors.name = 'Enter a name for the Virtual Machine.';
  } else if (!NAME_RE.test(form.name)) {
    errors.name = 'Use 1–63 lowercase letters, digits and hyphens.';
  }
  if (
    form.password !== '' &&
    (form.password.length < PASSWORD_MIN || form.password.length > PASSWORD_MAX)
  ) {
    errors.password = `The password must be ${PASSWORD_MIN}–${PASSWORD_MAX} characters long.`;
  }
  if (form.storageClassId === '') {
    errors.storageClass = 'Choose where the boot disk is stored.';
  }
  if (form.loginMode === 'saved' && form.savedKeyIds.length === 0) {
    errors.keys = 'Choose at least one saved key.';
  }
  if (form.loginMode === 'upload') {
    const keys = parsePastedKeys(form.uploadedKeys.join('\n'));
    if (keys.length === 0) {
      errors.keys = 'Paste at least one public key, one per line.';
    } else if (keys.length > MAX_PASTED_KEYS) {
      errors.keys = `Paste at most ${MAX_PASTED_KEYS} keys, one per line.`;
    }
  }
  return errors;
}

const LETTERS = 'abcdefghijklmnopqrstuvwxyz';

function randomSuffix(): string {
  let suffix = '';
  for (let i = 0; i < 4; i++) {
    suffix += LETTERS.charAt(Math.floor(Math.random() * LETTERS.length));
  }
  return suffix;
}

/**
 * The default name suggestion (UX-01): `<release codename>-<4 random lowercase
 * letters>`, sanitised to the name rule so three clicks always work.
 */
export function suggestName(family: FamilyView | null): string {
  const base = (family?.codename || family?.release || family?.distro || 'vm')
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 58);
  return `${base === '' ? 'vm' : base}-${randomSuffix()}`;
}

export interface CreateVmKeyPair {
  privateKey: string;
  /** The Virtual Machine's name; the download is `<name>.pem` (KEY-02). */
  name: string;
}

export interface UseCreateVm {
  submitting: boolean;
  errors: CreateVmErrors;
  /** The one-time private key to show; set only when create succeeded with a generated pair. */
  keyPair: CreateVmKeyPair | null;
  submit: () => Promise<void>;
  /** Closes the key dialog and navigates to the new Virtual Machine. */
  closeKeyDialog: () => void;
  clearError: (field: keyof CreateVmErrors) => void;
}

/**
 * The submit state machine of the Create Virtual Machine page. The generated
 * private key lives only in this state and is discarded when the create fails
 * (KEY-02): it is never shown for a machine that was not created.
 */
export function useCreateVm({
  api,
  projectId,
  data,
  form,
}: {
  api: CreateVmApi;
  projectId: string;
  data: CreateVmData | null;
  form: CreateVmFormState | null;
}): UseCreateVm {
  const router = useRouter();
  const [submitting, setSubmitting] = useState(false);
  const [errors, setErrors] = useState<CreateVmErrors>(NO_ERRORS);
  const [keyPair, setKeyPair] = useState<CreateVmKeyPair | null>(null);
  const resourceId = useRef<string | null>(null);

  async function submit() {
    if (submitting || !data || !form || !projectId) return;
    const found = validate(form);
    // A new attempt starts with a clean add-on error; the API answers it again.
    setErrors(found);
    if (found.name !== null || found.password !== null || found.keys !== null || found.storageClass !== null) {
      return;
    }

    setSubmitting(true);
    let generated: GenerateSshKeyResponse | null = null;
    if (form.loginMode === 'generate') {
      const result = await api.generateKey();
      if (result.error) {
        setSubmitting(false);
        toast.error('The key pair could not be generated', result.error.message);
        return;
      }
      generated = result.data;
    }
    const result = await api.create(projectId, toCreateBody(form, data, generated?.public_key ?? null));
    setSubmitting(false);
    if (result.error) {
      // The generated key dies with the failed attempt: it is never shown (KEY-02).
      if (result.error.status === 422 && form.addons.length > 0) {
        // Admission refusals for the add-ons render on the step, not as a toast;
        // the form state survives for the retry.
        const message = result.error.message;
        setErrors((current) => ({ ...current, addons: message }));
        return;
      }
      toast.error('The Virtual Machine could not be created', result.error.message);
      if (result.error.status === 409) {
        setErrors((current) => ({ ...current, name: 'That name is taken in this project.' }));
      }
      return;
    }
    if (generated) {
      resourceId.current = result.data.resourceId;
      setKeyPair({ privateKey: generated.private_key, name: form.name });
    } else {
      router.push(`/compute/virtual-machines/${result.data.resourceId}`);
    }
  }

  function closeKeyDialog() {
    const id = resourceId.current;
    setKeyPair(null);
    resourceId.current = null;
    if (id) router.push(`/compute/virtual-machines/${id}`);
  }

  function clearError(field: keyof CreateVmErrors) {
    setErrors((current) => (current[field] === null ? current : { ...current, [field]: null }));
  }

  return { submitting, errors, keyPair, submit, closeKeyDialog, clearError };
}