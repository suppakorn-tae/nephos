// Login section of the Create Virtual Machine page (KEY-01..04): a generated
// key pair (default), saved profile keys or pasted public keys, plus the
// optional password. Member keys are out of scope for now.

'use client';

import Link from 'next/link';
import { Checkbox, CheckboxGroup, TextArea } from 'react-aria-components';
import { cn, focusRing } from '@/components/ui/cn';
import { CheckIcon } from '@/components/ui/icons';
import { Tab, TabList, TabPanel, Tabs } from '@/components/ui/tabs';
import { TextField } from '@/components/ui/text-field';
import {
  MAX_PASTED_KEYS,
  PASSWORD_MAX,
  PASSWORD_MIN,
} from './use-create-vm';
import type { SshKeyView } from './create-vm-api';
import type {
  CreateVmForm as CreateVmFormState,
  LoginMode,
} from './create-vm-model';

export interface LoginSectionProps {
  form: CreateVmFormState;
  onChange: (form: CreateVmFormState) => void;
  /** The user's saved profile keys (KEY-03); empty shows the profile link. */
  savedKeys: SshKeyView[];
  /** Submit-time field errors; they clear as the person types. */
  passwordError: string | null;
  keysError: string | null;
  clearError: (field: 'password' | 'keys') => void;
}

const PASTE_PLACEHOLDER =
  'ssh-ed25519 AAAA… user@laptop\nssh-ed25519 BBBB… ops@workstation';

function SavedKeyRow({ savedKey }: { savedKey: SshKeyView }) {
  return (
    <Checkbox
      value={savedKey.id}
      className={cn(
        'group flex cursor-pointer items-start gap-3 rounded-sm border border-border bg-layer p-3',
        'data-[hovered]:bg-hover data-[selected]:border-accent-text data-[selected]:bg-accent-soft',
        focusRing,
      )}
    >
      <span
        aria-hidden="true"
        className={cn(
          'mt-0.5 flex size-4 shrink-0 items-center justify-center rounded-[3px] border-2 border-border-strong',
          'group-data-[selected]:border-accent-text group-data-[selected]:bg-accent-text',
        )}
      >
        <CheckIcon className="size-3 text-layer opacity-0 group-data-[selected]:opacity-100" />
      </span>
      <span className="flex min-w-0 flex-col">
        <span className="truncate text-sm font-medium text-fg">{savedKey.name}</span>
        <span className="truncate text-xs text-fg-secondary">{savedKey.fingerprint}</span>
      </span>
    </Checkbox>
  );
}

/**
 * The three login ways are tabs (KEY-01); the selected tab is the `loginMode`.
 * The password below is optional and off by default (KEY-04): empty means no
 * password login.
 */
export function LoginSection({
  form,
  onChange,
  savedKeys,
  passwordError,
  keysError,
  clearError,
}: LoginSectionProps) {
  return (
    <section aria-labelledby="create-vm-login" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <h2 id="create-vm-login" className="text-base font-semibold text-fg">
          Login
        </h2>
        <p className="text-sm text-fg-secondary">
          How people sign in to the Virtual Machine.
        </p>
      </div>

      <Tabs
        aria-label="Login method"
        selectedKey={form.loginMode}
        onSelectionChange={(key) => onChange({ ...form, loginMode: String(key) as LoginMode })}
      >
        <TabList aria-label="Login method">
          <Tab id="generate">Generate a key</Tab>
          <Tab id="saved">Saved keys</Tab>
          <Tab id="upload">Paste a public key</Tab>
        </TabList>

        <TabPanel id="generate">
          <p className="text-sm text-fg-secondary">
            A new key pair is made when you create. You&apos;ll download the private key once.
          </p>
        </TabPanel>

        <TabPanel id="saved">
          {savedKeys.length === 0 ? (
            <p className="text-sm text-fg-secondary">
              You have no saved keys yet.{' '}
              <Link
                href="/profile"
                className="font-medium text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
              >
                Add a key in your profile
              </Link>{' '}
              to reuse it here.
            </p>
          ) : (
            <CheckboxGroup
              aria-label="Saved keys"
              value={form.savedKeyIds}
              onChange={(ids) => {
                onChange({ ...form, savedKeyIds: Array.from(ids as Iterable<string>) });
                clearError('keys');
              }}
              className="flex flex-col gap-2"
            >
              {savedKeys.map((savedKey) => (
                <SavedKeyRow key={savedKey.id} savedKey={savedKey} />
              ))}
            </CheckboxGroup>
          )}
          {keysError ? (
            <p role="alert" className="text-xs leading-4 font-medium text-(--ui-danger)">
              {keysError}
            </p>
          ) : null}
        </TabPanel>

        <TabPanel id="upload">
          <TextArea
            aria-label="Public keys"
            value={form.uploadedKeys.join('\n')}
            onChange={(text) => {
              onChange({ ...form, uploadedKeys: String(text).split('\n') });
              clearError('keys');
            }}
            placeholder={PASTE_PLACEHOLDER}
            rows={5}
            className={cn(
              'w-full rounded-sm border border-border-strong bg-layer px-3 py-2 font-mono text-xs text-fg outline-none',
              'placeholder:text-fg-muted data-[focused]:border-focus data-[focused]:outline-2 data-[focused]:-outline-offset-2 data-[focused]:outline-focus',
            )}
          />
          <p className="text-xs text-fg-muted">
            One key per line, up to {MAX_PASTED_KEYS} keys.
          </p>
          {keysError ? (
            <p role="alert" className="text-xs leading-4 font-medium text-(--ui-danger)">
              {keysError}
            </p>
          ) : null}
        </TabPanel>
      </Tabs>

      <TextField
        label="Password"
        type="password"
        value={form.password}
        onChange={(password) => {
          onChange({ ...form, password: String(password) });
          clearError('password');
        }}
        description={`${PASSWORD_MIN}–${PASSWORD_MAX} characters. Leave empty for no password login.`}
        isInvalid={passwordError !== null}
        errorMessage={passwordError ?? undefined}
        autoComplete="new-password"
        className="sm:max-w-md"
      />
    </section>
  );
}