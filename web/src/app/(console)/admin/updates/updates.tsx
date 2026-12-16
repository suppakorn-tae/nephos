// Show running versions, the newest release, and start a check or an update.
'use client';

import { useState } from 'react';
import { useRouter } from 'next/navigation';
import Link from 'next/link';
import { createNephosClient, DEFAULT_API_URL } from '@/api/client';
import type { components } from '@/api/schema';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Dialog, Modal } from '@/components/ui/dialog';
import { Time } from '@/components/ui/time';
import { compareVersions } from './version';

export type UpdatesOverview = components['schemas']['UpdatesOverview'];
type Release = components['schemas']['ReleaseView'];

const RUN_HREF = '/admin/updates/run';
const client = () => createNephosClient({ baseUrl: DEFAULT_API_URL });

export function Updates({ initialOverview }: { initialOverview: UpdatesOverview | undefined }) {
  const router = useRouter();
  const [release, setRelease] = useState<Release | null | undefined>(initialOverview?.latest_release);
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState('');
  const [confirming, setConfirming] = useState(false);
  const [starting, setStarting] = useState(false);
  const [startError, setStartError] = useState('');

  if (!initialOverview) {
    return <div className="flex flex-col gap-6">
      <h1 className="text-2xl font-semibold text-fg">Updates</h1>
      <p role="alert" className="text-(--ui-danger)">Updates could not be loaded.</p>
    </div>;
  }
  const { panel_version: panelVersion, agents, active_run: activeRun } = initialOverview;
  const available = release != null && compareVersions(release.version, panelVersion) > 0;

  async function check() {
    if (checking) return;
    setChecking(true);
    setCheckError('');
    try {
      const result = await client().POST('/api/admin/updates/check');
      if (!result.response.ok) {
        setCheckError(result.error?.error ?? 'Could not check for updates. Please try again.');
        return;
      }
      setRelease(result.data?.latest_release ?? null);
    } catch {
      setCheckError('Could not check for updates. Please try again.');
    } finally {
      setChecking(false);
    }
  }

  async function start() {
    if (starting || !release) return;
    setStarting(true);
    setStartError('');
    try {
      const result = await client().POST('/api/admin/updates/runs', { body: { target_version: release.version } });
      if (result.response.ok || result.response.status === 409) {
        router.push(RUN_HREF);
        return;
      }
      setConfirming(false);
      setStartError(result.error?.error ?? 'Could not start the update. Please try again.');
    } catch {
      setConfirming(false);
      setStartError('Could not start the update. Please try again.');
    } finally {
      setStarting(false);
    }
  }

  return <div className="flex flex-col gap-6">
    <h1 className="text-2xl font-semibold text-fg">Updates</h1>
    {activeRun && <div role="status" className="flex flex-wrap items-center justify-between gap-3 rounded-sm border border-border bg-layer px-5 py-4">
      <p className="text-fg">An update to {activeRun.target_version} is in progress</p>
      <Link href={RUN_HREF} className="text-accent-text underline">View the update run</Link>
    </div>}

    <section aria-label="Versions" className="rounded-sm border border-border bg-layer">
      <h2 className="border-b border-border px-5 py-4 font-semibold text-fg">Versions</h2>
      <div className="border-b border-border px-5 py-4">
        <h3 className="text-sm text-fg-muted">Panel</h3>
        <p className="text-fg">{panelVersion}</p>
      </div>
      {agents.length === 0 ? <p className="px-5 py-4 text-sm text-fg-muted">No hosts are registered.</p> :
        <table className="w-full text-left text-sm">
          <thead className="text-fg-muted"><tr>
            <th scope="col" className="px-5 py-2 font-medium">Host</th>
            <th scope="col" className="px-5 py-2 font-medium">Agent version</th>
            <th scope="col" className="px-5 py-2 font-medium">Last seen</th>
          </tr></thead>
          <tbody>{agents.map((agent) => {
            const behind = release != null && agent.agent_version != null && compareVersions(agent.agent_version, release.version) < 0;
            return <tr key={agent.host_id} className="border-t border-border">
              <th scope="row" className="px-5 py-2 font-medium text-fg">{agent.name}</th>
              <td className="px-5 py-2 text-fg">
                <span className="mr-2">{agent.agent_version ?? 'Not reported'}</span>
                {behind && <Badge tone="warning">Behind</Badge>}
              </td>
              <td className="px-5 py-2 text-fg">{agent.agent_seen_at ? <Time value={agent.agent_seen_at} relative /> : 'Never'}</td>
            </tr>;
          })}</tbody>
        </table>}
    </section>

    <section aria-label="Newest release" className="rounded-sm border border-border bg-layer">
      <h2 className="border-b border-border px-5 py-4 font-semibold text-fg">Newest release</h2>
      <div className="flex flex-col gap-3 px-5 py-4">
        {release ? <>
          <p className="text-fg"><span className="font-medium">{release.version}</span>
            <span className="text-fg-muted"> published <Time value={release.published_at} /></span></p>
          <p className="whitespace-pre-wrap wrap-anywhere text-sm text-fg">{release.notes}</p>
        </> : <p className="text-sm text-fg-muted">No verified release is known yet.</p>}
        <div className="flex flex-wrap items-center gap-3">
          {available ? <Badge tone="info">Update available</Badge> : <Badge tone="success">Up to date</Badge>}
          <Button size="sm" isPending={checking} onPress={() => void check()}>Check now</Button>
          {available && !activeRun && <Button size="sm" variant="primary" onPress={() => { setStartError(''); setConfirming(true); }}>Update</Button>}
        </div>
        {checkError && <p role="alert" className="text-(--ui-danger)">{checkError}</p>}
        {startError && <p role="alert" className="text-(--ui-danger)">{startError}</p>}
      </div>
    </section>

    {confirming && release && <Modal isOpen onOpenChange={(open) => { if (!open && !starting) setConfirming(false); }} isDismissable={!starting} isKeyboardDismissDisabled={starting}>
      <Dialog title={`Update to ${release.version}`} hideCloseButton footer={<>
        <Button variant="secondary" onPress={() => setConfirming(false)} isDisabled={starting}>Cancel</Button>
        <Button variant="primary" isPending={starting} onPress={() => void start()}>Start update</Button>
      </>}>
        <p>Update the panel to version {release.version}? The panel restarts during the run, so the dashboard is unavailable for a short time.</p>
      </Dialog>
    </Modal>}
  </div>;
}
