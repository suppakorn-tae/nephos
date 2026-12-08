// Placeholder for sidebar pages that later issues build; unknown URLs stay 404.

import { notFound } from 'next/navigation';
import { loadKinds } from '@/components/shell/kinds';
import { allNavItems, buildNav } from '@/components/shell/nav';

/**
 * Every link in the sidebar resolves to a page. Real pages, such as
 * `(console)/compute/virtual-machines/page.tsx`, take precedence over this one; until
 * they exist the visitor sees an honest "not built yet" instead of a 404.
 */
export default async function PlaceholderPage({
  params,
}: {
  params: Promise<{ segments: string[] }>;
}) {
  const { segments } = await params;
  const href = `/${segments.join('/')}`;
  const item = allNavItems(buildNav(await loadKinds())).find((entry) => entry.href === href);
  if (!item) notFound();

  return (
    <div className="flex flex-col gap-2">
      <h1 className="text-2xl font-semibold text-fg">{item.label}</h1>
      <p className="text-sm text-fg-secondary">This page is not built yet.</p>
    </div>
  );
}
