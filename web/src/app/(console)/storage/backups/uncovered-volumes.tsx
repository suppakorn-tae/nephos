// The STO-08 warning: block volumes no backup covers, because no Virtual
// Machine is attached to them (vzdump backs a Virtual Machine's disks).

import type { UncoveredVolumeView } from './backup-api';
import { StatusWarningIcon } from '@/components/ui/icons';
import { formatGiB } from '@/lib/format';

export interface UncoveredVolumesWarningProps {
  volumes: readonly UncoveredVolumeView[];
}

/**
 * A warning banner listing the project's uncovered block volumes. Rendered
 * only when there is at least one; `role="status"` so screen readers hear it
 * without stealing focus.
 */
export function UncoveredVolumesWarning({ volumes }: UncoveredVolumesWarningProps) {
  if (volumes.length === 0) return null;
  const plural = volumes.length === 1 ? 'volume' : 'volumes';
  return (
    <section
      role="status"
      aria-label="Volumes not covered by backups"
      className="flex flex-col gap-3 rounded-sm border border-border bg-layer px-4 py-3"
    >
      <div className="flex items-start gap-3">
        <StatusWarningIcon className="mt-0.5 shrink-0 text-(--ui-warning)" />
        <div className="flex flex-col gap-1">
          <p className="text-sm font-semibold text-fg">
            {volumes.length} block {plural} {volumes.length === 1 ? 'is' : 'are'} not covered by any
            backup
          </p>
          <p className="text-sm text-fg-secondary">
            A backup covers a volume only while a Virtual Machine is attached to it. Attach these
            volumes, or accept that they have no backup.
          </p>
        </div>
      </div>
      <ul className="flex flex-col gap-1 pl-8">
        {volumes.map((volume) => (
          <li key={volume.id} className="text-sm text-fg">
            <span className="font-medium">{volume.name}</span>{' '}
            <span className="text-fg-muted">· {formatGiB(volume.size_gib)}</span>
          </li>
        ))}
      </ul>
    </section>
  );
}