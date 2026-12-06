// Dashboard page of the console (placeholder until the project dashboard is built).

import type { Metadata } from 'next';

export const metadata: Metadata = { title: 'Dashboard' };

export default function DashboardPage() {
  return (
    <div className="flex flex-col gap-2">
      <h1 className="text-2xl font-semibold text-fg">Dashboard</h1>
      <p className="text-sm text-fg-secondary">
        The state of everything in this project will show up here.
      </p>
    </div>
  );
}
