'use client';

// Sign-in form: username + password, the second-factor challenge stage for
// enrolled accounts (authenticator code or recovery code), OIDC provider
// buttons from the API, a theme button, and errors that say what to do.
// Keyboard and screen-reader friendly (React Aria Components throughout; no
// native controls). Credentials travel only in the server action's request
// body, never in URLs.

import { useCallback, useEffect, useRef, useState, useActionState } from 'react';
import { useRouter } from 'next/navigation';
import { Input, Label, Radio, RadioGroup } from 'react-aria-components';
import { useTheme } from '@/components/theme-provider';
import { toast } from '@/components/ui/toast';
import { Button } from '@/components/ui/button';
import { Menu, MenuItem, MenuTrigger } from '@/components/ui/menu';
import { Tooltip, TooltipTrigger } from '@/components/ui/tooltip';
import { inputBase } from '@/components/ui/field';
import { MoonIcon, SunIcon } from '@/components/shell/icons';
import { isThemePreference } from '@/lib/theme';
import { signIn, signInWithOidc, submitTotpFactor } from './actions';
import type { OidcProvider } from '../providers';

/** The password step, or the second-factor challenge a `202` opens. */
type Stage = 'password' | 'challenge';
/** Which factor the challenge stage submits — exactly one per submission. */
type FactorMode = 'code' | 'recovery';

/** Fallback when the `202` answer omits the TTL; the server TTL is authoritative. */
const DEFAULT_CHALLENGE_TTL_SECONDS = 300;

/** `m:ss` for the countdown nicety; the server TTL stays authoritative. */
function formatCountdown(totalSeconds: number): string {
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = String(totalSeconds % 60).padStart(2, '0');
  return `${minutes}:${seconds}`;
}

/**
 * Countdown to the challenge TTL. A client nicety only — every submission is
 * still checked server-side, so a missed expiry just produces a stale 401.
 */
function ChallengeCountdown({
  ttlSeconds,
  onExpire,
}: {
  ttlSeconds: number;
  onExpire: () => void;
}) {
  const [deadline] = useState(() => Date.now() + ttlSeconds * 1000);
  const [remaining, setRemaining] = useState(ttlSeconds);

  useEffect(() => {
    const timer = setInterval(() => {
      const left = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      setRemaining(left);
      if (left === 0) {
        clearInterval(timer);
        onExpire();
      }
    }, 1000);
    return () => clearInterval(timer);
  }, [deadline, onExpire]);

  return (
    <p aria-live="polite" className="mb-4 text-xs text-fg-muted">
      This challenge expires in {formatCountdown(remaining)}.
    </p>
  );
}

export function SignInForm({ providers }: { providers: readonly OidcProvider[] }) {
  const { preference, resolvedTheme, setPreference } = useTheme();
  const router = useRouter();
  const [state, formAction, isPending] = useActionState(signIn, null);
  const [factorState, factorAction, factorPending] = useActionState(submitTotpFactor, null);
  const [stage, setStage] = useState<Stage>('password');
  const [mode, setMode] = useState<FactorMode>('code');
  const [expired, setExpired] = useState(false);
  const [seenSignIn, setSeenSignIn] = useState<typeof state>(null);
  const [seenFactor, setSeenFactor] = useState<typeof factorState>(null);
  const factorInputRef = useRef<HTMLInputElement | null>(null);
  const restartButtonRef = useRef<HTMLButtonElement | null>(null);

  // The server answers drive the stage; adjust during render (not in an
  // effect) so the first paint of the new stage is already correct: a `202`
  // opens the challenge, a stale challenge (`401` + cleared pending) restarts
  // at the password step. Comparing against the last-seen answer keeps this
  // to one adjustment per answer.
  if (seenSignIn !== state) {
    setSeenSignIn(state);
    if (state?.totpRequired) {
      setStage('challenge');
      setExpired(false);
    }
  }
  if (seenFactor !== factorState) {
    setSeenFactor(factorState);
    if (factorState?.stale) setStage('password');
  }

  // Keyboard-first focus: the RadioGroup keeps focus on the radios, so move
  // it to the input of the factor that is now shown.
  useEffect(() => {
    if (stage === 'challenge') factorInputRef.current?.focus();
  }, [stage, mode]);

  const handleExpire = useCallback(() => {
    // Expiry disables the factor input; if it held focus, focus would drop to
    // <body>. Move it to the Start-over button first (N2 on PR #670).
    restartButtonRef.current?.focus();
    setExpired(true);
  }, []);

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

  /** Back to the password step: the pending challenge is gone or expired. */
  const restart = useCallback(() => {
    setStage('password');
    setMode('code');
    setExpired(false);
  }, []);

  const challengeError =
    factorState && !factorState.stale ? factorState.error : undefined;
  const passwordError =
    state?.error ?? (factorState?.stale ? factorState.error : undefined);

  return (
    <div className="flex min-h-screen w-full items-center justify-center bg-bg px-4">
      <form
        action={stage === 'challenge' ? factorAction : formAction}
        className="w-full max-w-md rounded-sm border border-border-2 bg-layer p-6 shadow-(--ui-shadow)"
      >
        <div className="mb-6">
          <h1 className="text-2xl font-semibold text-fg">
            {stage === 'challenge' ? 'Two-step verification' : 'Sign in'}
          </h1>
          <p className="text-sm text-fg-muted">
            {stage === 'challenge'
              ? 'Your password was correct. Enter the code from your authenticator app, or a recovery code.'
              : 'Sign in to Nephos.'}
          </p>
        </div>

        {stage === 'challenge' ? (
          <>
            {(challengeError || expired) && (
              <div
                role="alert"
                className="mb-4 rounded-sm border border-(--ui-danger) bg-(--ui-danger-bg) px-3 py-2 text-sm text-(--ui-danger)"
              >
                {expired
                  ? 'This verification challenge expired. Start over to sign in again.'
                  : challengeError}
              </div>
            )}

            {!expired && (
              <ChallengeCountdown
                ttlSeconds={state?.expiresIn ?? DEFAULT_CHALLENGE_TTL_SECONDS}
                onExpire={handleExpire}
              />
            )}

            <RadioGroup
              aria-label="Verification method"
              value={mode}
              onChange={(value) => setMode(value === 'recovery' ? 'recovery' : 'code')}
              orientation="horizontal"
              isDisabled={expired}
              className="mb-4 inline-flex w-fit gap-1 rounded-sm border border-border-2 bg-bg p-1"
            >
              <Radio
                value="code"
                className={({ isSelected, isHovered, isFocusVisible }) =>
                  [
                    'cursor-pointer rounded-sm px-3 py-1.5 text-sm outline-none transition-colors duration-150',
                    isSelected
                      ? 'bg-accent-soft font-medium text-accent-text ring-1 ring-accent'
                      : 'text-fg-secondary',
                    !isSelected && isHovered ? 'bg-hover text-fg' : '',
                    isFocusVisible ? 'outline-2 outline-offset-2 outline-focus' : '',
                  ]
                    .filter(Boolean)
                    .join(' ')
                }
              >
                Authenticator code
              </Radio>
              <Radio
                value="recovery"
                className={({ isSelected, isHovered, isFocusVisible }) =>
                  [
                    'cursor-pointer rounded-sm px-3 py-1.5 text-sm outline-none transition-colors duration-150',
                    isSelected
                      ? 'bg-accent-soft font-medium text-accent-text ring-1 ring-accent'
                      : 'text-fg-secondary',
                    !isSelected && isHovered ? 'bg-hover text-fg' : '',
                    isFocusVisible ? 'outline-2 outline-offset-2 outline-focus' : '',
                  ]
                    .filter(Boolean)
                    .join(' ')
                }
              >
                Recovery code
              </Radio>
            </RadioGroup>

            {mode === 'code' ? (
              <div className="flex flex-col gap-1.5 mb-6">
                <Label htmlFor="totp-code">Authentication code</Label>
                <Input
                  id="totp-code"
                  name="code"
                  ref={factorInputRef}
                  autoFocus
                  inputMode="text"
                  autoComplete="one-time-code"
                  required
                  disabled={expired}
                  className={inputBase}
                />
              </div>
            ) : (
              <div className="flex flex-col gap-1.5 mb-6">
                <Label htmlFor="recovery-code">Recovery code</Label>
                <Input
                  id="recovery-code"
                  name="recovery_code"
                  ref={factorInputRef}
                  autoFocus
                  autoComplete="off"
                  required
                  disabled={expired}
                  className={inputBase}
                />
              </div>
            )}

            <Button
              type="submit"
              variant="primary"
              size="md"
              className="w-full"
              isDisabled={factorPending || expired}
            >
              {factorPending ? 'Verifying…' : 'Verify and sign in'}
            </Button>

            {/* React 19 passes `ref` through as a prop; the shared Button
                type does not declare it, hence the spread (runtime forwards). */}
            <Button
              {...{ ref: restartButtonRef }}
              type="button"
              variant="secondary"
              size="sm"
              onClick={restart}
              className="mt-3 w-full"
            >
              {expired ? 'Start over' : 'Use my password instead'}
            </Button>
          </>
        ) : (
          <>
            {passwordError && (
              <div
                role="alert"
                className="mb-4 rounded-sm border border-(--ui-danger) bg-(--ui-danger-bg) px-3 py-2 text-sm text-(--ui-danger)"
              >
                {passwordError}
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

            <Button
              type="submit"
              variant="primary"
              size="md"
              className="mt-6 w-full"
              isDisabled={isPending}
            >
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
          </>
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
