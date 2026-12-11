// Profile page client component: name, time zone, theme, SSH keys (AUTH-07, UX-07, UX-09, KEY-03).

'use client';

import { useState, useTransition, FormEvent } from 'react';
import { Toaster, toast } from '@/components/ui/toast';
import { Button } from '@/components/ui/button';
import { TextField } from '@/components/ui/text-field';
import { Select, SelectItem } from '@/components/ui/select';
import { ConfirmDialog } from '@/components/ui/dialog';
import { SshKeysSection } from './ssh-keys-section';
import { SecuritySection } from './security-section';
import { Tab, TabList, TabPanel, Tabs } from '@/components/ui/tabs';
import type { components } from '@/api/schema';
import { createNephosClient, DEFAULT_API_URL } from '@/api/client';

type UserView = components['schemas']['ProfileView'];
type ThemeMode = components['schemas']['ThemeMode'];

interface ProfilePageClientProps {
  initialUser: UserView;
}

interface ProfileFormData {
  first_name: string;
  last_name: string;
  timezone: string;
  theme: ThemeMode;
}

// Common IANA time zones for the selector
const COMMON_TIMEZONES: ReadonlyArray<{ value: string; label: string }> = [
  { value: '', label: 'Default (server setting)' },
  { value: 'Asia/Bangkok', label: 'Asia/Bangkok (UTC+7)' },
  { value: 'UTC', label: 'UTC (UTC+0)' },
  { value: 'America/New_York', label: 'America/New_York (UTC-5/-4)' },
  { value: 'America/Chicago', label: 'America/Chicago (UTC-6/-5)' },
  { value: 'America/Denver', label: 'America/Denver (UTC-7/-6)' },
  { value: 'America/Los_Angeles', label: 'America/Los_Angeles (UTC-8/-7)' },
  { value: 'Europe/London', label: 'Europe/London (UTC+0/+1)' },
  { value: 'Europe/Paris', label: 'Europe/Paris (UTC+1/+2)' },
  { value: 'Europe/Berlin', label: 'Europe/Berlin (UTC+1/+2)' },
  { value: 'Asia/Tokyo', label: 'Asia/Tokyo (UTC+9)' },
  { value: 'Asia/Shanghai', label: 'Asia/Shanghai (UTC+8)' },
  { value: 'Asia/Singapore', label: 'Asia/Singapore (UTC+8)' },
  { value: 'Australia/Sydney', label: 'Australia/Sydney (UTC+10/+11)' },
  { value: 'Pacific/Auckland', label: 'Pacific/Auckland (UTC+12/+13)' },
];

// Theme options for the Select component
const THEME_OPTIONS: ReadonlyArray<{ value: ThemeMode; label: string }> = [
  { value: 'system', label: 'System' },
  { value: 'light', label: 'Light' },
  { value: 'dark', label: 'Dark' },
];

export function ProfilePageClient({ initialUser }: ProfilePageClientProps) {
  const [user, setUser] = useState<UserView>(initialUser);
  const [isPending, startTransition] = useTransition();
  const [deleteSshKeyDialog, setDeleteSshKeyDialog] = useState<{
    isOpen: boolean;
    keyName: string;
    keyId: string;
  }>({ isOpen: false, keyName: '', keyId: '' });
  const [formData, setFormData] = useState<ProfileFormData>({
    first_name: initialUser.first_name,
    last_name: initialUser.last_name,
    timezone: initialUser.timezone ?? '',
    theme: initialUser.theme,
  });
  const [errors, setErrors] = useState<Partial<Record<keyof ProfileFormData, string>>>({});

  const validateForm = (data: ProfileFormData): Partial<Record<keyof ProfileFormData, string>> => {
    const newErrors: Partial<Record<keyof ProfileFormData, string>> = {};
    if (!data.first_name.trim()) newErrors.first_name = 'First name is required';
    if (!data.last_name.trim()) newErrors.last_name = 'Last name is required';
    return newErrors;
  };

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();

    const validationErrors = validateForm(formData);
    if (Object.keys(validationErrors).length > 0) {
      setErrors(validationErrors);
      return;
    }
    setErrors({});

    startTransition(async () => {
      try {
        const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
        const response = await client.PATCH('/api/profile', {
          body: {
            first_name: formData.first_name,
            last_name: formData.last_name,
            timezone: formData.timezone,
            theme: formData.theme,
          },
          headers: {
            'Content-Type': 'application/json',
          },
        });

        if (response.error) {
          const message = (response.error as { detail?: string }).detail ?? 'Failed to update profile';
          toast.error('Update failed', message);
          return;
        }

        if (response.data) {
          setUser(response.data);
          toast.success('Profile updated', 'Your preferences have been saved.');
        }
      } catch {
        toast.error('Update failed', 'Cannot reach the API. Please try again later.');
      }
    });
  };

  const handleChange = (name: keyof ProfileFormData, value: React.Key | null) => {
    if (value === null) return;
    const stringValue = String(value);
    setFormData((prev) => ({ ...prev, [name]: stringValue }));
    // Clear error when user starts typing
    if (errors[name]) {
      setErrors((prev) => ({ ...prev, [name]: undefined }));
    }
  };

  const handleDeleteSshKey = async (keyId: string, keyName: string) => {
    try {
      const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
      const response = await client.DELETE('/api/profile/ssh-keys/{id}', {
        params: { path: { id: keyId } },
      });

      if (response.error) {
        toast.error('Delete failed', 'Could not remove the SSH key.');
        return;
      }

      // Refresh SSH keys section by updating user state
      // The SSH keys section will refetch on its own
      toast.success('SSH key removed', `"${keyName}" has been deleted.`);
    } catch {
      toast.error('Delete failed', 'Cannot reach the API. Please try again later.');
    }
  };

  return (
    // The preferences form wraps only the preferences panel: the Security
    // section (TOTP) lives outside it, so its forms never submit preferences.
    <div className="flex flex-col gap-6">
      <Toaster />
      <Tabs defaultSelectedKey="preferences" className="w-full">
        <TabList className="border-b border-border">
          <Tab id="preferences" className="px-4 py-2 text-sm font-medium">
            Preferences
          </Tab>
          <Tab id="ssh-keys" className="px-4 py-2 text-sm font-medium">
            SSH Keys
          </Tab>
        </TabList>

        <TabPanel id="preferences" className="py-4">
          <form onSubmit={handleSubmit} className="flex flex-col gap-4 max-w-2xl">
            <h2 className="text-lg font-semibold text-fg">Name</h2>
            <div className="grid gap-4 sm:grid-cols-2">
              <TextField
                label="First name"
                name="first_name"
                value={formData.first_name}
                onChange={(v) => handleChange('first_name', v)}
                placeholder="First name"
                errorMessage={errors.first_name}
                isRequired
              />
              <TextField
                label="Last name"
                name="last_name"
                value={formData.last_name}
                onChange={(v) => handleChange('last_name', v)}
                placeholder="Last name"
                errorMessage={errors.last_name}
                isRequired
              />
            </div>

            <h2 className="text-lg font-semibold text-fg pt-4">Time Zone</h2>
            <Select<{ value: string; label: string }>
              label="Time zone"
              name="timezone"
              value={formData.timezone}
              onChange={(v) => handleChange('timezone', v)}
              placeholder="Select a time zone"
              items={COMMON_TIMEZONES}
              errorMessage={errors.timezone}
            >
              {(item: { value: string; label: string }) => (
                <SelectItem key={item.value} textValue={item.value}>
                  {item.label}
                </SelectItem>
              )}
            </Select>
            <p className="text-xs text-fg-secondary">
              When empty, the server default ({user.timezone ?? 'Asia/Bangkok'}) is used.
              Times in the dashboard are shown in your zone.
            </p>

            <h2 className="text-lg font-semibold text-fg pt-4">Theme</h2>
            <Select<{ value: ThemeMode; label: string }>
              label="Theme"
              name="theme"
              value={formData.theme}
              onChange={(v) => handleChange('theme', v)}
              items={THEME_OPTIONS}
              errorMessage={errors.theme}
            >
              {(item: { value: ThemeMode; label: string }) => (
                <SelectItem key={item.value} textValue={item.value}>
                  {item.label}
                </SelectItem>
              )}
            </Select>
            <p className="text-xs text-fg-secondary">
              System follows your operating system preference.
            </p>

            <div className="flex justify-end pt-4">
              <Button type="submit" isPending={isPending}>
                Save changes
              </Button>
            </div>
          </form>
        </TabPanel>

        <TabPanel id="ssh-keys" className="py-4">
          <SshKeysSection
            onDeleteKey={(keyId, keyName) => {
              setDeleteSshKeyDialog({ isOpen: true, keyName, keyId });
            }}
          />
        </TabPanel>
      </Tabs>

      {/* Dedicated security section, mounted OUTSIDE the preferences form so
          the TOTP forms can never submit the preferences (AUTH-05). */}
      <SecuritySection />

      <ConfirmDialog
        isOpen={deleteSshKeyDialog.isOpen}
        onOpenChange={(open) => setDeleteSshKeyDialog((prev) => ({ ...prev, isOpen: open }))}
        title="Delete SSH key"
        description={<>Are you sure you want to delete the SSH key <strong>{deleteSshKeyDialog.keyName}</strong>? This cannot be undone.</>}
        confirmLabel="Delete"
        tone="danger"
        confirmName={deleteSshKeyDialog.keyName}
        onConfirm={() => handleDeleteSshKey(deleteSshKeyDialog.keyId, deleteSshKeyDialog.keyName)}
      />
    </div>
  );
}