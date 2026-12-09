// Console page for one Virtual Machine: Serial/Graphical tabs, status line, reconnect.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import Link from 'next/link';
import { useParams } from 'next/navigation';
import { useProject } from '@/components/shell/project-provider';
import { Button } from '@/components/ui/button';
import { Tab, TabList, TabPanel, Tabs } from '@/components/ui';
import { createVmApi, type VmApi } from '../../vm-api';
import { GraphicalConsole } from './graphical-console';
import { SerialTerminal, type ConsoleStatus } from './serial-terminal';

const defaultApi = createVmApi();

function statusText(status: ConsoleStatus): string {
  switch (status.kind) {
    case 'connecting':
      return 'Connecting…';
    case 'connected':
      return 'Connected';
    case 'disconnected':
      return `Disconnected: ${status.reason}`;
  }
}

export function ConsoleView({ api = defaultApi }: { api?: VmApi }) {
  const { project } = useProject();
  const params = useParams<{ vmId: string }>();
  const vmId = params.vmId ?? '';
  const [name, setName] = useState<string | null>(null);
  const [status, setStatus] = useState<ConsoleStatus>({ kind: 'connecting' });
  /** Bumped by Reconnect; remounts the terminal with a fresh socket. */
  const [attempt, setAttempt] = useState(0);
  const tablistRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!project || !vmId) return;
    let live = true;
    void api.get(project.id, vmId).then((result) => {
      if (live && result.data) setName(result.data.name);
    });
    return () => {
      live = false;
    };
  }, [api, project, vmId]);

  useEffect(() => {
    document.title = `Console · ${name ?? 'Virtual Machine'}`;
  }, [name]);

  /** Ctrl+] in a console calls this: move focus to the selected tab. */
  const leaveTerminal = useCallback(() => {
    const list = tablistRef.current;
    if (!list) return;
    const selected = list.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]');
    (selected ?? list.querySelector<HTMLElement>('[role="tab"]'))?.focus();
  }, []);

  const label = name ?? 'Virtual Machine';

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <Link
          href={`/compute/virtual-machines/${vmId}`}
          className="w-fit text-sm text-accent-text outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus"
        >
          ← {label}
        </Link>
        <h1 className="text-2xl font-semibold text-fg">Console · {label}</h1>
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <p role="status" className="text-sm text-fg-secondary">
          {statusText(status)}
        </p>
        {status.kind === 'disconnected' ? (
          <Button
            size="sm"
            onPress={() => {
              setStatus({ kind: 'connecting' });
              setAttempt((n) => n + 1);
            }}
          >
            Reconnect
          </Button>
        ) : null}
      </div>

      <Tabs aria-label="Console kind">
        <div ref={tablistRef}>
          <TabList>
            <Tab id="serial">Serial</Tab>
            <Tab id="graphical">Graphical</Tab>
          </TabList>
        </div>
        <TabPanel id="serial" aria-label="Serial console">
          <SerialTerminal key={attempt} vmId={vmId} onStatus={setStatus} onLeave={leaveTerminal} />
        </TabPanel>
        <TabPanel id="graphical" aria-label="Graphical console">
          {/* Tabs mount only the selected panel, so switching disconnects the other console. */}
          <GraphicalConsole key={attempt} vmId={vmId} onStatus={setStatus} onLeave={leaveTerminal} />
        </TabPanel>
      </Tabs>
    </div>
  );
}