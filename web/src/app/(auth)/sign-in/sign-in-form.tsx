'use client';

// Sign-in form: username + password, OIDC provider buttons from the API, a theme
// button, and errors that say what to do. Keyboard and screen-reader friendly
// (React Aria Components throughout; no native controls).

import { useActionState, useCallback } from 'react';
import { useRouter } from 'next/navigation';
import { Input, Label } from 'react-aria-components';
import { useTheme } from '@/components/theme-provider';
import { toast } from '@/components/ui/toast';
import { Button } from '@/components/ui/button';
import { Menu, MenuItem, MenuTrigger } from '@/components/ui/menu';
import { Tooltip, TooltipTrigger } from '@/components/ui/tooltip';
import { inputBase } from '@/components/ui/field';
import { MoonIcon, SunIcon } from '@/components/shell/icons';
import { isThemePreference } from '@/lib/theme';
import { signIn, signInWithOidc } from './actions';
import type { OidcProvider } from '../providers';

export function SignInForm({ providers }: { providers: readonly OidcProvider[] }) {
  const { preference, resolvedTheme, setPreference } = useTheme();
  const router = useRouter();
  const [state, formAction, isPending] = useActionState(signIn, null);

  const handleProvider = useCallback(
    async (id: string) => {
      const result = await signInWithOidc(id);
      if (result.error) {
        toast.error('Sign-in provider unavailable', result.error);
        return;
      }
      if (result.authorizeUrl) {
        router.push(result.authorizeUrl);
      }
    },
    [router],
  );

  return (
    <div className="flex min-h-screen w-full items-center justify-center bg-bg px-4">
      <form
        action={formAction}
        className="w-full max-w-md rounded-sm border border-border-2 bg-layer p-6 shadow-(--ui-shadow)"
      >
        <div className="mb-6">
          <h1 className="text-2xl font-semibold text-fg">Sign in</h1>
          <p className="text-sm text-fg-muted">Sign in to Nephos.</p>
        </div>

        {state?.error && (
          <div
            role="alert"
            className="mb-4 rounded-sm border border-(--ui-danger) bg-(--ui-danger-bg) px-3 py-2 text-sm text-(--ui-danger)"
          >
            {state.error}
          </div>
        )}

        <div className="flex flex-col gap-1.5 mb-4">
          <Label htmlFor="username">Username</Label>
          <Input
            id="username"
            name="username"
            autoComplete="username"
            autoFocus
            required
            className={inputBase}
          />
        </div>

        <div className="flex flex-col gap-1.5 mb-6">
          <Label htmlFor="password">Password</Label>
          <Input
            id="password"
            name="password"
            type="password"
            autoComplete="current-password"
            required
            className={inputBase}
          />
        </div>

        <Button variant="primary" size="md" className="mt-6 w-full" isDisabled={isPending}>
          {isPending ? 'Signing in…' : 'Sign in'}
        </Button>

        {providers.length > 0 && (
          <div className="mt-6">
            <div className="relative">
              <span className="absolute inset-0 flex items-center">
                <span className="w-full border-t border-border" />
              </span>
              <span className="relative flex justify-center text-xs text-fg-muted bg-layer px-2">
                or sign in with
              </span>
            </div>
            <div className="mt-4 flex flex-wrap gap-2">
              {providers.map((provider) => (
                <Button
                  key={provider.id}
                  variant="secondary"
                  size="sm"
                  onClick={() => handleProvider(provider.id)}
                  className="w-full text-left"
                >
                  {provider.name}
                </Button>
              ))}
            </div>
          </div>
        )}

        <div className="mt-6">
          <MenuTrigger>
            <TooltipTrigger delay={400}>
              <Button aria-label="Theme" variant="ghost" size="sm" className="w-full">
                {resolvedTheme === 'dark' ? <MoonIcon /> : <SunIcon />}
              </Button>
              <Tooltip>Theme</Tooltip>
            </TooltipTrigger>
            <Menu
              selectionMode="single"
              selectedKeys={[preference]}
              onSelectionChange={(keys) => {
                const [next] = [...keys];
                if (isThemePreference(next)) setPreference(next);
              }}
            >
              <MenuItem id="system">System</MenuItem>
              <MenuItem id="light">Light</MenuItem>
              <MenuItem id="dark">Dark</MenuItem>
            </Menu>
          </MenuTrigger>
        </div>
      </form>
    </div>
  );
}
