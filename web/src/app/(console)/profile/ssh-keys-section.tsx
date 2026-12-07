// SSH keys section of the profile page (KEY-03).

'use client';

import { useEffect, useState } from 'react';
import { Button, IconButton } from '@/components/ui/button';
import { Dialog, DialogTrigger, Modal } from '@/components/ui/dialog';
import { TextField } from '@/components/ui/text-field';
import { PlusIcon, KeyIcon, TrashIcon, CopyIcon } from '@/components/ui/icons';
import { toast } from '@/components/ui/toast';
import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import type { components } from '@/api/schema';

type SshKeyView = components['schemas']['SshKeyView'];
type GenerateSshKeyResponse = components['schemas']['GenerateSshKeyResponse'];

interface SshKeysSectionProps {
  onDeleteKey: (keyId: string, keyName: string) => void;
}

export function SshKeysSection({ onDeleteKey }: SshKeysSectionProps) {
  const [keys, setKeys] = useState<SshKeyView[]>([]);
  const [isLoading, setIsLoading] = useState(true);
  const [isGenerating, setIsGenerating] = useState(false);
  const [generatedKey, setGeneratedKey] = useState<GenerateSshKeyResponse | null>(null);
  const [_showGenerateDialog, setShowGenerateDialog] = useState(false);
  const [_showAddDialog, setShowAddDialog] = useState(false);
  const [newKeyName, setNewKeyName] = useState('');
  const [newPublicKey, setNewPublicKey] = useState('');
  const [isAdding, setIsAdding] = useState(false);

  const loadKeys = async () => {
    try {
      const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
      const response = await client.GET('/api/profile/ssh-keys', {});
      if (response.data) {
        setKeys(response.data);
      }
    } catch {
      // Silently fail, user will see empty list
    } finally {
      setIsLoading(false);
    }
  };

  useEffect(() => {
    // loadKeys is async and only calls setState after await,
    // so setState is NOT called synchronously within the effect body.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    loadKeys();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const handleAddKey = async () => {
    if (!newKeyName.trim() || !newPublicKey.trim()) return;

    setIsAdding(true);
    try {
      const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
      const response = await client.POST('/api/profile/ssh-keys', {
        body: {
          name: newKeyName.trim(),
          public_key: newPublicKey.trim(),
        },
      });

      if (response.error) {
        const message = (response.error as { detail?: string }).detail ?? 'Failed to add SSH key';
        toast.error('Add failed', message);
        return;
      }

      if (response.data) {
        setKeys((prev) => [...prev, response.data!]);
        setNewKeyName('');
        setNewPublicKey('');
        setShowAddDialog(false);
        toast.success('SSH key added', 'Your public key has been saved.');
      }
    } catch {
      toast.error('Add failed', 'Cannot reach the API. Please try again later.');
    } finally {
      setIsAdding(false);
    }
  };

  const handleGenerateKey = async () => {
    setIsGenerating(true);
    try {
      const client = createNephosClient({ baseUrl: DEFAULT_API_URL });
      const response = await client.POST('/api/profile/ssh-keys/generate', {});

      if (response.error) {
        toast.error('Generate failed', 'Could not generate key pair.');
        return;
      }

      if (response.data) {
        setGeneratedKey(response.data);
        setShowGenerateDialog(false);
        toast.success('Key pair generated', 'The private key is shown once. Copy it now.');
      }
    } catch {
      toast.error('Generate failed', 'Cannot reach the API. Please try again later.');
    } finally {
      setIsGenerating(false);
    }
  };

  const handleDeleteKey = (keyId: string, keyName: string) => {
    onDeleteKey(keyId, keyName);
  };

  const copyToClipboard = async (text: string, label: string) => {
    try {
      await navigator.clipboard.writeText(text);
      toast.success('Copied', `${label} copied to clipboard.`);
    } catch {
      toast.error('Copy failed', 'Could not copy to clipboard.');
    }
  };

  if (isLoading) {
    return (
      <div className="flex items-center justify-center py-8">
        <div className="animate-pulse text-fg-secondary">Loading SSH keys…</div>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-4 max-w-3xl">
      <div className="flex items-center justify-between">
        <h2 className="text-lg font-semibold text-fg">SSH Keys</h2>
        <div className="flex gap-2">
          <DialogTrigger>
            <Button variant="secondary">
              <PlusIcon className="mr-1.5" /> Add key
            </Button>
            <Modal size="md">
              <Dialog
                title="Add SSH key"
                footer={
                  <>
                    <Button variant="secondary" onPress={() => setShowAddDialog(false)}>
                      Cancel
                    </Button>
                    <Button variant="primary" type="submit" form="add-ssh-key-form" isPending={isAdding}>
                      Add key
                    </Button>
                  </>
                }
              >
                <form id="add-ssh-key-form" onSubmit={(e) => { e.preventDefault(); handleAddKey(); }} className="flex flex-col gap-4">
                  <TextField
                    label="Name"
                    value={newKeyName}
                    onChange={setNewKeyName}
                    placeholder="my laptop"
                    isRequired
                    description="A name to identify this key"
                  />
                  <TextField
                    label="Public key"
                    value={newPublicKey}
                    onChange={setNewPublicKey}
                    placeholder="ssh-ed25519 AAAA... user@example.com"
                    isRequired
                    description="Paste your OpenSSH public key"
                  />
                </form>
              </Dialog>
            </Modal>
          </DialogTrigger>

          <DialogTrigger>
            <Button variant="tertiary">
              <KeyIcon className="mr-1.5" /> Generate
            </Button>
            <Modal size="md">
              <Dialog
                title="Generate SSH key pair"
                footer={
                  <>
                    <Button variant="secondary" onPress={() => setShowGenerateDialog(false)} isPending={isGenerating}>
                      Cancel
                    </Button>
                    <Button variant="primary" type="button" onPress={handleGenerateKey} isPending={isGenerating}>
                      Generate
                    </Button>
                  </>
                }
              >
                <div className="flex flex-col gap-4">
                  <p className="text-sm text-fg-secondary">
                    This creates a new ed25519 key pair. The private key is shown <strong>once</strong> and never stored.
                  </p>
                  {generatedKey && (
                    <div className="flex flex-col gap-2 p-3 bg-layer rounded-sm border border-border">
                      <div className="flex items-center justify-between">
                        <span className="text-xs text-fg-muted">Public key</span>
                        <IconButton
                          aria-label="Copy public key"
                          size="sm"
                          variant="ghost"
                          onPress={() => copyToClipboard(generatedKey.public_key, 'Public key')}
                        >
                          <CopyIcon />
                        </IconButton>
                      </div>
                      <pre className="text-xs text-fg font-mono bg-layer-2 p-2 rounded overflow-auto whitespace-pre-wrap">
                        {generatedKey.public_key}
                      </pre>

                      <div className="flex items-center justify-between pt-2">
                        <span className="text-xs text-fg-muted">Private key</span>
                        <IconButton
                          aria-label="Copy private key"
                          size="sm"
                          variant="ghost"
                          onPress={() => copyToClipboard(generatedKey.private_key, 'Private key')}
                        >
                          <CopyIcon />
                        </IconButton>
                      </div>
                      <pre className="text-xs text-fg font-mono bg-layer-2 p-2 rounded overflow-auto whitespace-pre-wrap">
                        {generatedKey.private_key}
                      </pre>

                      <p className="text-xs text-fg-muted">
                        Fingerprint: <code className="font-mono">{generatedKey.fingerprint}</code>
                      </p>
                    </div>
                  )}
                </div>
              </Dialog>
            </Modal>
          </DialogTrigger>
        </div>
      </div>

      {keys.length === 0 ? (
        <div className="flex flex-col items-center justify-center py-8 text-center border border-border rounded-sm">
          <KeyIcon className="size-12 text-fg-muted mb-3" />
          <p className="text-fg-secondary">No SSH keys yet</p>
          <p className="text-xs text-fg-muted mt-1">
            Add a public key or generate a new key pair to use with your Virtual Machines.
          </p>
        </div>
      ) : (
        <div className="space-y-2">
          {keys.map((key) => (
            <div
              key={key.id}
              className="flex items-center justify-between p-3 border border-border rounded-sm bg-layer"
            >
              <div className="flex items-center gap-3 min-w-0 flex-1">
                <KeyIcon className="text-fg-secondary shrink-0" />
                <div className="min-w-0">
                  <p className="font-medium text-fg truncate">{key.name}</p>
                  <p className="text-xs text-fg-secondary font-mono truncate">
                    {key.public_key.slice(0, 50)}…
                  </p>
                  <p className="text-xs text-fg-muted font-mono">
                    {key.fingerprint}
                  </p>
                </div>
              </div>
              <div className="flex items-center gap-2">
                <IconButton
                  aria-label="Copy public key"
                  size="sm"
                  variant="ghost"
                  onPress={() => copyToClipboard(key.public_key, 'Public key')}
                >
                  <CopyIcon />
                </IconButton>
                <IconButton
                  aria-label={`Delete ${key.name}`}
                  size="sm"
                  variant="danger"
                  onPress={() => handleDeleteKey(key.id, key.name)}
                >
                  <TrashIcon />
                </IconButton>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}