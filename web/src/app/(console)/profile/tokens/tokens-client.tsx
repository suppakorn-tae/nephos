// Token list, creation and revocation for the signed-in profile.

'use client';

import { useEffect, useId, useState, type FormEvent } from 'react';
import Link from 'next/link';
import { createNephosClient } from '@/api/client';
import type { components } from '@/api/schema';
import { Button } from '@/components/ui/button';
import { Dialog, DialogTrigger, Modal, ConfirmDialog } from '@/components/ui/dialog';
import { Select, SelectItem } from '@/components/ui/select';
import { TextField } from '@/components/ui/text-field';
import { DataTable, type DataTableColumn } from '@/components/ui/table';
import { Time } from '@/components/ui/time';
import { Badge } from '@/components/ui/badge';

type Token = components['schemas']['ApiTokenView'];

const tokensPath = '/api/profile/tokens';
const expiries = [7, 30, 90, 365];

function browserClient() {
  return createNephosClient({ baseUrl: window.location.origin });
}

export function TokensClient() {
  const [tokens, setTokens] = useState<Token[]>([]);
  const [loadState, setLoadState] = useState<'loading' | 'ready' | 'error'>('loading');
  const [revision, setRevision] = useState(0);
  const [now, setNow] = useState(() => Date.now());
  const [revokeTarget, setRevokeTarget] = useState<Token | null>(null);

  function reload() {
    setLoadState('loading');
    setRevision((value) => value + 1);
  }

  useEffect(() => {
    const controller = new AbortController();
    async function load() {
      try {
        const { data } = await browserClient().GET(tokensPath, {
          cache: 'no-store',
          signal: controller.signal,
        });
        if (!data) throw new Error('Could not load API tokens.');
        if (controller.signal.aborted) return;
        setTokens(data);
        setNow(Date.now());
        setLoadState('ready');
      } catch {
        if (!controller.signal.aborted) setLoadState('error');
      }
    }
    void load();
    return () => controller.abort();
  }, [revision]);

  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 60_000);
    return () => window.clearInterval(timer);
  }, []);

  async function revoke(token: Token) {
    try {
      const { response } = await browserClient().DELETE('/api/profile/tokens/{id}', {
        params: { path: { id: token.id } },
      });
      if (!response.ok) throw new Error();
    } catch {
      throw new Error('Could not revoke the token. Try again.');
    }
    reload();
  }

  function status(token: Token) {
    if (token.revoked_at !== null) return 'Revoked';
    return Date.parse(token.expires_at) <= now ? 'Expired' : 'Active';
  }

  const columns: DataTableColumn<Token>[] = [
    { id: 'name', header: 'Name', isRowHeader: true, cell: (token) => token.name },
    { id: 'created', header: 'Created', cell: (token) => <Time value={token.created_at} /> },
    { id: 'expires', header: 'Expires', cell: (token) => <Time value={token.expires_at} /> },
    {
      id: 'last-used', header: 'Last used',
      cell: (token) => token.last_used_at ? <Time value={token.last_used_at} /> : 'Never',
    },
    {
      id: 'status', header: 'Status',
      cell: (token) => {
        const label = status(token);
        return <Badge tone={label === 'Active' ? 'success' : 'neutral'}>{label}</Badge>;
      },
    },
    {
      id: 'actions', header: 'Actions', align: 'end',
      cell: (token) => status(token) === 'Active' && (
        <Button
          size="sm"
          variant="danger"
          aria-label={`Revoke ${token.name}`}
          onPress={() => setRevokeTarget(token)}
        >
          Revoke
        </Button>
      ),
    },
  ];

  return (
    <section className="flex flex-col gap-4">
      <Link href="/profile" className="self-start rounded-sm text-sm text-accent-text underline">
        Profile
      </Link>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h1 className="text-2xl font-semibold text-fg">API tokens</h1>
        <CreateTokenDialog onCreated={reload} />
      </div>
      {loadState === 'error' ? (
        <div className="flex items-center gap-3">
          <p role="alert" className="text-sm text-(--ui-danger)">Could not load API tokens.</p>
          <Button variant="secondary" size="sm" onPress={reload}>Retry</Button>
        </div>
      ) : (
        <DataTable
          aria-label="API tokens"
          columns={columns}
          rows={tokens}
          isLoading={loadState === 'loading'}
          emptyState={{ title: 'No API tokens yet', description: 'Create a token to use the API from scripts.' }}
        />
      )}
      {revokeTarget && (
        <ConfirmDialog
          isOpen
          onOpenChange={(open) => { if (!open) setRevokeTarget(null); }}
          title="Revoke API token"
          description={<>Revoke <strong>{revokeTarget.name}</strong>? Scripts using this token will lose access.</>}
          confirmLabel="Revoke"
          tone="danger"
          onConfirm={() => revoke(revokeTarget)}
        />
      )}
    </section>
  );
}

function CreateTokenDialog({ onCreated }: { onCreated: () => void }) {
  const [open, setOpen] = useState(false);
  const [pending, setPending] = useState(false);
  return (
    <DialogTrigger isOpen={open} onOpenChange={setOpen}>
      <Button>Create token</Button>
      <Modal size="sm" isDismissable={!pending} isKeyboardDismissDisabled={pending}>
        {open && (
          <CreateTokenForm close={() => setOpen(false)} pending={pending} setPending={setPending} onCreated={onCreated} />
        )}
      </Modal>
    </DialogTrigger>
  );
}

function CreateTokenForm({ close, pending, setPending, onCreated }: {
  close: () => void;
  pending: boolean;
  setPending: (value: boolean) => void;
  onCreated: () => void;
}) {
  const formId = useId();
  const [name, setName] = useState('');
  const [expiry, setExpiry] = useState('30');
  const [nameError, setNameError] = useState('');
  const [createError, setCreateError] = useState('');
  const [secret, setSecret] = useState('');
  const [copyStatus, setCopyStatus] = useState('');

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (pending || secret) return;
    const trimmed = name.trim();
    if (trimmed.length === 0 || [...trimmed].length > 64) {
      setNameError('Enter a name with 1 to 64 characters.');
      return;
    }

    setPending(true);
    setCreateError('');
    try {
      const { data, response } = await browserClient().POST(tokensPath, {
        body: { name: trimmed, expires_in_days: Number(expiry) },
        cache: 'no-store',
      });
      if (!data) {
        setCreateError(response.status === 409
          ? 'A token with this name already exists.'
          : 'Could not create the token. Check the name and try again.');
        return;
      }
      setSecret(data.token);
      onCreated();
    } catch {
      setCreateError('Could not create the token. Try again.');
    } finally {
      setPending(false);
    }
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(secret);
      setCopyStatus('Token copied.');
    } catch {
      setCopyStatus('Could not copy automatically. Select the token and copy it manually.');
    }
  }

  return (
    <Dialog
      title={secret ? 'API token created' : 'Create token'}
      hideCloseButton
      footer={secret ? (
        <Button onPress={close}>Done</Button>
      ) : (
        <>
          <Button variant="secondary" onPress={close} isDisabled={pending}>Cancel</Button>
          <Button type="submit" form={formId} isPending={pending}>Create token</Button>
        </>
      )}
    >
      {secret ? (
        <div className="flex flex-col gap-3">
          <p role="status">Copy it now. You won&apos;t see it again.</p>
          <TextField label="Token" value={secret} isReadOnly autoFocus />
          <Button className="self-start" variant="secondary" onPress={copy}>Copy</Button>
          <p role="status" className="empty:hidden">{copyStatus}</p>
        </div>
      ) : (
        <form id={formId} onSubmit={submit} noValidate className="flex flex-col gap-4">
          <TextField
            label="Name"
            autoFocus
            isRequired
            isDisabled={pending}
            value={name}
            onChange={(value) => { setName(value); setNameError(''); }}
            isInvalid={Boolean(nameError)}
            errorMessage={nameError}
          />
          <Select
            label="Expiry"
            value={expiry}
            onChange={(key) => { if (key !== null) setExpiry(String(key)); }}
            isDisabled={pending}
          >
            {expiries.map((days) => <SelectItem id={String(days)} key={days}>{`${days} days`}</SelectItem>)}
          </Select>
          {createError && <p role="alert" className="text-(--ui-danger)">{createError}</p>}
        </form>
      )}
    </Dialog>
  );
}
