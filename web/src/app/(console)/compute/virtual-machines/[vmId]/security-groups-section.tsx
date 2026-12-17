// "Security groups" section of the Virtual Machine page (#728): the attached
// groups in order, "Attach" from the project's other groups and "Detach". Each
// action PATCHes the full ordered `security_group_ids`; an empty list detaches
// all. Order changes are out of scope.
//
// Wording: "Virtual Machine", never "VM". React Aria Components only.

'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import Link from 'next/link';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Select, SelectItem } from '@/components/ui/select';
import { useLiveRefresh } from '../use-live-refresh';
import {
  createSecurityGroupsApi,
  type SecurityGroupView,
  type SecurityGroupsApi,
} from './security-groups-api';

const defaultApi = createSecurityGroupsApi();

/** The groups have no page of their own: the rule editor opens from the list. */
const GROUPS_HREF = '/networking/security-groups';

export function SecurityGroupsSection({
  projectId,
  vmId,
  api = defaultApi,
}: {
  projectId: string;
  vmId: string;
  api?: SecurityGroupsApi;
}) {
  const [ids, setIds] = useState<readonly string[] | null>(null);
  const [pending, setPending] = useState(false);
  const [groups, setGroups] = useState<readonly SecurityGroupView[]>([]);
  const [saving, setSaving] = useState(false);
  const [picking, setPicking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** Ordering guard: only the newest `load` may write state. */
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    if (!projectId || !vmId) return;
    const seq = ++loadSeq.current;
    const [attached, list] = await Promise.all([api.attached(projectId, vmId), api.groups(projectId)]);
    if (seq !== loadSeq.current) return;
    // A failed refresh keeps what we last had; it never changes the claim.
    if (attached.error) {
      setError(attached.error.message);
      return;
    }
    setIds(attached.data.ids);
    setPending(attached.data.pending);
    if (!list.error) setGroups(list.data);
    else setError(list.error.message);
  }, [api, projectId, vmId]);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void load();
  }, [load]);
  useLiveRefresh(() => void load());

  async function save(next: readonly string[]) {
    setSaving(true);
    setError(null);
    const result = await api.setGroups(projectId, vmId, next);
    setSaving(false);
    if (result.error) {
      setError(result.error.message);
      return;
    }
    setPicking(false);
    setIds(next);
    setPending(true);
    void load();
  }

  if (ids === null) {
    return error ? (
      <section aria-labelledby="secgroups-heading" className="flex flex-col gap-3">
        <h2 id="secgroups-heading" className="text-base font-semibold text-fg">
          Security groups
        </h2>
        <p role="alert" className="text-sm text-(--ui-danger)">
          {error}
        </p>
      </section>
    ) : null;
  }

  const nameOf = (id: string) => groups.find((group) => group.id === id)?.name;
  const available = groups.filter((group) => !ids.includes(group.id) && group.deleting_at == null);

  return (
    <section aria-labelledby="secgroups-heading" className="flex flex-col gap-3">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <h2 id="secgroups-heading" className="text-base font-semibold text-fg">
            Security groups
          </h2>
          <Badge tone={pending ? 'info' : 'success'}>{pending ? 'Pending' : 'Applied'}</Badge>
        </div>
        <Button
          variant="secondary"
          size="sm"
          isDisabled={saving || available.length === 0}
          onPress={() => setPicking((open) => !open)}
        >
          Attach
        </Button>
      </div>
      {ids.length === 0 ? (
        <p className="text-sm text-fg-secondary">No security groups. The VPC firewall still applies.</p>
      ) : (
        <ol className="flex max-w-xl flex-col divide-y divide-border rounded-sm border border-border">
          {ids.map((id) => {
            const name = nameOf(id);
            return (
              <li key={id} className="flex items-center justify-between gap-3 px-4 py-2 text-sm">
                {name ? (
                  <Link href={GROUPS_HREF} className="font-medium text-accent-text hover:underline">
                    {name}
                  </Link>
                ) : (
                  <span className="text-fg-secondary">{`Security group ${id}`}</span>
                )}
                <Button
                  variant="ghost"
                  size="sm"
                  isDisabled={saving}
                  aria-label={`Detach ${name ?? id}`}
                  onPress={() => void save(ids.filter((other) => other !== id))}
                >
                  Detach
                </Button>
              </li>
            );
          })}
        </ol>
      )}
      {picking && available.length > 0 ? (
        <Select
          label="Security group to attach"
          className="max-w-xl"
          items={available}
          isDisabled={saving}
          selectedKey={null}
          onSelectionChange={(key) => key && void save([...ids, String(key)])}
        >
          {(group) => <SelectItem id={group.id}>{group.name}</SelectItem>}
        </Select>
      ) : null}
      {error ? (
        <p role="alert" className="text-sm text-(--ui-danger)">
          {error}
        </p>
      ) : null}
    </section>
  );
}
