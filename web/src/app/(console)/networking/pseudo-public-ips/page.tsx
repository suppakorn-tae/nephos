// Public IP inventory for the selected project.

'use client';

import { useProject } from '@/components/shell/project-provider';
import { PublicIps } from './public-ips';

export default function PublicIpsPage() {
  const { project } = useProject();
  return project ? <PublicIps key={project.id} projectId={project.id} /> : (
    <div className="flex flex-col gap-4">
      <h1 className="text-2xl font-semibold text-fg">Public IPs</h1>
      <p className="text-sm text-fg-secondary">Select a project to view its public IPs.</p>
    </div>
  );
}
