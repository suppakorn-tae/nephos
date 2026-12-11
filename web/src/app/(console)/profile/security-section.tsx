// Security section of the profile page: enrol, confirm and disable TOTP (AUTH-05, EP-08, NFR-02).

'use client';

import { useEffect, useState, type FormEvent } from 'react';
import { useRouter } from 'next/navigation';
import { QRCodeCanvas } from 'qrcode.react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { toast } from '@/components/ui/toast';
import { AlertCircleIcon, CopyIcon, LockIcon, StatusCheckIcon } from '@/components/ui/icons';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';

type TotpStatus = components['schemas']['TotpStatusView'];

const STATUS_PATH = '/api/profile/security/totp';
const ENROL_PATH = `${STATUS_PATH}/enrol`;
const CONFIRM_PATH = `${STATUS_PATH}/confirm`;
const DISABLE_PATH = `${STATUS_PATH}/disable`;

// Same-origin client: deploy/Caddyfile serves `/api` and the dashboard from one
// origin (architecture.md AD-02 — "one cookie and no CORS"), so the browser sends
// the session cookie and accepts the API's Set-Cookie itself. That preserves the
// session rotation on confirm and the clear on disable. Plain openapi-fetch, no
// custom fetch wrapper, so the header-stripping bug class of #670/#679 is absent.
function browserClient() {
  return createNephosClient({ baseUrl: window.location.origin });
}

interface OtpauthParts { issuer: string; account: string; secret: string; }

/** Parse an `otpauth://totp/…` URI client-side for the manual-entry display. */
function parseOtpauth(uri: string): OtpauthParts | null {
  try {
    const url = new URL(uri);
    if (url.protocol !== 'otpauth:') return null;
    const secret = url.searchParams.get('secret') ?? '';
    const label = decodeURIComponent(url.pathname).replace(/^\//, '');
    let issuer = url.searchParams.get('issuer') ?? '';
    let account = label;
    const colon = label.indexOf(':');
    if (colon !== -1) {
      account = label.slice(colon + 1);
      if (!issuer) issuer = label.slice(0, colon);
    }
    return { issuer, account, secret };
  } catch {
    return null;
  }
}

function clock(seconds: number): string {
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
}

/** Rate-limit (429) message, honouring Retry-After when the API sends one. */
function limitedMessage(response: Response): string {
  const header = response.headers.get('Retry-After');
  const seconds = header === null ? NaN : Number(header);
  if (!Number.isFinite(seconds)) return 'Too many attempts. Please wait a moment and try again.';
  const n = Math.max(1, Math.ceil(seconds));
  return `Too many attempts. Try again in ${n} second${n === 1 ? '' : 's'}.`;
}

function apiMessage(error: unknown, fallback: string): string {
  return (error as { error?: string } | undefined)?.error ?? fallback;
}

export function SecuritySection() {
  const [status, setStatus] = useState<TotpStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [enrolOpen, setEnrolOpen] = useState(false);
  const [disableOpen, setDisableOpen] = useState(false);

  async function loadStatus() {
    try {
      const { data, error, response } = await browserClient().GET(STATUS_PATH, {});
      if (error || !data) {
        setStatus(null);
        setLoadError(response.status === 401 ? 'Your session has ended. Please sign in again.' : 'Could not load the security status.');
      } else {
        setStatus(data);
        setLoadError(null);
      }
    } catch {
      setStatus(null);
      setLoadError('Cannot reach the API. Please try again later.');
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    // loadStatus is async and only calls setState after await.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void loadStatus();
  }, []);

  return (
    <section aria-labelledby="security-heading" className="flex flex-col gap-4 max-w-3xl">
      <div className="flex items-center justify-between gap-3">
        <h2 id="security-heading" className="flex items-center gap-2 text-lg font-semibold text-fg">
          <LockIcon className="text-fg-secondary" aria-hidden="true" /> Security
        </h2>
        {status && !loading && (status.enabled
          ? <Badge tone="success" icon={<StatusCheckIcon aria-hidden="true" />}>Authenticator on</Badge>
          : <Badge tone="neutral">Authenticator off</Badge>)}
      </div>

      <div aria-live="polite" className="flex flex-col gap-4">
        {loading ? (
          <p className="text-sm text-fg-secondary">Loading security settings…</p>
        ) : loadError ? (
          <div role="alert" className="flex items-start gap-2 rounded-sm border border-border bg-layer p-3 text-sm text-fg">
            <AlertCircleIcon className="mt-0.5 shrink-0 text-(--ui-danger)" aria-hidden="true" />
            <span className="flex-1">{loadError}</span>
            <Button variant="secondary" size="sm" onPress={() => void loadStatus()}>Retry</Button>
          </div>
        ) : status && !status.available ? (
          <p className="rounded-sm border border-border bg-layer p-3 text-sm text-fg-secondary">
            Authenticator apps are not available for this account. It signs in without a local password,
            so there is no TOTP factor to manage here.
          </p>
        ) : status && status.enabled ? (
          <div className="flex flex-col gap-3 rounded-sm border border-border bg-layer p-4">
            <p className="text-sm text-fg-secondary">
              Two-factor authentication is on. Every sign-in asks for a code from your authenticator app.
              Disabling it ends all sessions and revokes all API tokens.
            </p>
            <Button variant="danger" onPress={() => setDisableOpen(true)}>Disable authenticator…</Button>
          </div>
        ) : status ? (
          <div className="flex flex-col gap-3 rounded-sm border border-border bg-layer p-4">
            <p className="text-sm text-fg-secondary">
              Add a second factor: scan a QR code with your authenticator app, then confirm a code. You will
              get recovery codes to sign in with if you lose your device.
            </p>
            <Button variant="primary" onPress={() => setEnrolOpen(true)}>Set up authenticator…</Button>
          </div>
        ) : null}
      </div>

      <EnrolmentDialog isOpen={enrolOpen} onOpenChange={setEnrolOpen} onActivated={() => void loadStatus()} />
      <DisableDialog isOpen={disableOpen} onOpenChange={setDisableOpen} />
    </section>
  );
}

type EnrolStep = 'password' | 'verify' | 'recovery';

function EnrolmentDialog({ isOpen, onOpenChange, onActivated }: {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  onActivated: () => void;
}) {
  const [step, setStep] = useState<EnrolStep>('password');
  const [password, setPassword] = useState('');
  const [uri, setUri] = useState<string | null>(null);
  const [expiresAt, setExpiresAt] = useState<number | null>(null);
  const [secondsLeft, setSecondsLeft] = useState<number | null>(null);
  const [code, setCode] = useState('');
  const [recoveryCodes, setRecoveryCodes] = useState<string[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [expired, setExpired] = useState(false);
  const [pending, setPending] = useState(false);

  // Dismissal discards every secret: the URI, seed, password and codes only ever
  // live in this transient state and are cleared when the dialog closes.
  function discard() {
    setPassword(''); setUri(null); setExpiresAt(null); setSecondsLeft(null);
    setCode(''); setRecoveryCodes(null); setError(null); setExpired(false); setStep('password');
  }

  function handleOpenChange(open: boolean) {
    if (!open) discard();
    onOpenChange(open);
  }

  // Enrolment countdown (expires_in 600), shown while the verify step is open.
  useEffect(() => {
    if (expiresAt === null || step !== 'verify') return;
    const tick = () => setSecondsLeft(Math.max(0, Math.round((expiresAt - Date.now()) / 1000)));
    tick();
    const id = window.setInterval(tick, 1000);
    return () => window.clearInterval(id);
  }, [expiresAt, step]);

  async function startEnrolment(event: FormEvent) {
    event.preventDefault();
    setPending(true); setError(null);
    try {
      const { data, error: apiError, response } = await browserClient().POST(ENROL_PATH, { body: { password } });
      if (response.status === 429) { setError(limitedMessage(response)); return; }
      if (apiError || !data) {
        setError(response.status === 401
          ? 'That password is not correct. Please try again.'
          : response.status === 409
            ? 'Two-factor authentication is already enabled, or your password must be changed before you can enrol.'
            : apiMessage(apiError, 'Could not start the enrolment.'));
        return;
      }
      setPassword(''); // never hold the password past the request
      setUri(data.otpauth_uri);
      setExpiresAt(Date.now() + data.expires_in * 1000);
      setStep('verify');
    } catch {
      setError('Cannot reach the API. Please try again later.');
    } finally {
      setPending(false);
    }
  }

  async function confirmCode(event: FormEvent) {
    event.preventDefault();
    setPending(true); setError(null);
    try {
      const { data, error: apiError, response } = await browserClient().POST(CONFIRM_PATH, { body: { code } });
      if (response.status === 429) { setError(limitedMessage(response)); return; }
      if (apiError || !data) {
        if (response.status === 409) {
          setExpired(true);
          setError('This enrolment has expired or is no longer valid. Start again to get a new QR code.');
        } else if (response.status === 401) {
          setError('That code is not correct. Check your authenticator app and try again.');
        } else {
          setError(apiMessage(apiError, 'Could not confirm the code.'));
        }
        return;
      }
      // 200: the factor is active and the session cookie was rotated by Set-Cookie.
      setCode(''); setUri(null); setExpiresAt(null); setSecondsLeft(null);
      setRecoveryCodes(data.recovery_codes);
      setStep('recovery');
      onActivated();
    } catch {
      setError('Cannot reach the API. Please try again later.');
    } finally {
      setPending(false);
    }
  }

  const parts = uri ? parseOtpauth(uri) : null;
  const titles: Record<EnrolStep, string> = {
    password: 'Set up authenticator app',
    verify: 'Scan the QR code',
    recovery: 'Save your recovery codes',
  };

  return (
    <Modal isOpen={isOpen} onOpenChange={handleOpenChange} isDismissable={!pending} size="md">
      <Dialog title={titles[step]} hideCloseButton={step === 'recovery'}>
        {step === 'password' && (
          <form onSubmit={startEnrolment} className="flex flex-col gap-4">
            <p className="text-sm text-fg-secondary">
              Enter your current password to start. The QR code and secret are shown once and are never
              stored by the dashboard.
            </p>
            <TextField label="Current password" type="password" value={password} onChange={setPassword}
              autoComplete="current-password" isRequired isDisabled={pending} />
            {error && <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>}
            <div className="flex justify-end gap-2">
              <Button variant="secondary" type="button" onPress={() => handleOpenChange(false)} isDisabled={pending}>Cancel</Button>
              <Button variant="primary" type="submit" isPending={pending}>Start enrolment</Button>
            </div>
          </form>
        )}

        {step === 'verify' && uri && (expired ? (
          <div className="flex flex-col gap-4">
            <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>
            <div className="flex justify-end"><Button variant="primary" onPress={discard}>Start again</Button></div>
          </div>
        ) : (
          <form onSubmit={confirmCode} className="flex flex-col gap-4">
            <p className="text-sm text-fg-secondary">
              Scan the QR code with your authenticator app, or enter the key manually.
              {secondsLeft !== null && secondsLeft > 0 && (
                <> This enrolment expires in <strong>{clock(secondsLeft)}</strong>.</>
              )}
            </p>
            <div className="flex justify-center rounded-sm border border-border bg-white p-3">
              <div role="img" aria-label="QR code with your enrolment secret. Enter the key manually below if you cannot scan it.">
                <QRCodeCanvas value={uri} size={168} bgColor="#FFFFFF" fgColor="#000000" aria-hidden="true" />
              </div>
            </div>
            {parts && (
              <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 rounded-sm border border-border bg-layer-2 p-3 text-sm">
                <dt className="text-fg-muted">Issuer</dt><dd className="text-fg font-mono break-all">{parts.issuer || '—'}</dd>
                <dt className="text-fg-muted">Account</dt><dd className="text-fg font-mono break-all">{parts.account || '—'}</dd>
                <dt className="text-fg-muted">Key</dt><dd className="text-fg font-mono break-all">{parts.secret || '—'}</dd>
              </dl>
            )}
            <TextField label="Code from your authenticator app" value={code} onChange={setCode}
              inputMode="numeric" autoComplete="one-time-code" isRequired isDisabled={pending} description="Six digits." />
            {error && <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>}
            <div className="flex justify-end gap-2">
              <Button variant="secondary" type="button" onPress={() => handleOpenChange(false)} isDisabled={pending}>Cancel</Button>
              <Button variant="primary" type="submit" isPending={pending}>Confirm and enable</Button>
            </div>
          </form>
        ))}

        {step === 'recovery' && recoveryCodes && (
          <div className="flex flex-col gap-4">
            <p role="status" className="text-sm text-fg">
              <strong>Authenticator app enabled.</strong> Save these recovery codes now — they are shown
              <strong> once</strong> and are the only way to sign in if you lose your device. Recovery codes
              are for signing in only.
            </p>
            <ul className="grid grid-cols-2 gap-2">
              {recoveryCodes.map((recovery) => (
                <li key={recovery} className="rounded-sm border border-border bg-layer-2 px-2 py-1 text-center font-mono text-sm text-fg">
                  {recovery}
                </li>
              ))}
            </ul>
            <div className="flex justify-end gap-2">
              <Button variant="secondary" onPress={() => {
                void navigator.clipboard?.writeText(recoveryCodes.join('\n'))
                  .then(() => toast.success('Copied', 'Recovery codes copied to clipboard.'))
                  .catch(() => toast.error('Copy failed', 'Could not copy to clipboard.'));
              }}>
                <CopyIcon aria-hidden="true" /> Copy all
              </Button>
              <Button variant="primary" onPress={() => handleOpenChange(false)}>I&rsquo;ve saved my codes</Button>
            </div>
          </div>
        )}
      </Dialog>
    </Modal>
  );
}

function DisableDialog({ isOpen, onOpenChange }: { isOpen: boolean; onOpenChange: (open: boolean) => void }) {
  const router = useRouter();
  const [password, setPassword] = useState('');
  const [code, setCode] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);

  function discard() { setPassword(''); setCode(''); setError(null); }
  function handleOpenChange(open: boolean) {
    if (!open) discard();
    onOpenChange(open);
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    setPending(true); setError(null);
    try {
      const { error: apiError, response } = await browserClient().POST(DISABLE_PATH, { body: { password, code } });
      if (response.status === 204) {
        // The API cleared the session cookie and revoked every session and token:
        // send the user back to sign-in.
        discard();
        onOpenChange(false);
        router.push('/sign-in');
        return;
      }
      if (response.status === 429) { setError(limitedMessage(response)); return; }
      if (apiError) {
        if (response.status === 401) setError('Your password or code is not correct. Nothing was disabled.');
        else if (response.status === 409) setError('The authenticator app is already disabled.');
        else setError(apiMessage(apiError, 'Could not disable the authenticator app.'));
        return;
      }
    } catch {
      setError('Cannot reach the API. Please try again later.');
    } finally {
      setPending(false);
    }
  }

  return (
    <Modal isOpen={isOpen} onOpenChange={handleOpenChange} isDismissable={!pending} size="md">
      <Dialog title="Disable authenticator app" hideCloseButton>
        <form onSubmit={submit} className="flex flex-col gap-4">
          <p className="text-sm text-fg-secondary">
            Disabling the authenticator app ends every session and revokes all API tokens. You will be signed
            out. Enter your current password and a fresh code from your authenticator app. A recovery code
            cannot disable the factor.
          </p>
          <TextField label="Current password" type="password" value={password} onChange={setPassword}
            autoComplete="current-password" isRequired isDisabled={pending} />
          <TextField label="Code from your authenticator app" value={code} onChange={setCode}
            inputMode="numeric" autoComplete="one-time-code" isRequired isDisabled={pending} description="A fresh six-digit code." />
          {error && <p role="alert" className="text-sm text-(--ui-danger)">{error}</p>}
          <div className="flex justify-end gap-2">
            <Button variant="secondary" type="button" onPress={() => handleOpenChange(false)} isDisabled={pending}>Cancel</Button>
            <Button variant="danger" type="submit" isPending={pending}>Disable</Button>
          </div>
        </form>
      </Dialog>
    </Modal>
  );
}