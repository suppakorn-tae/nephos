import type { Metadata } from 'next';
import { notFound } from 'next/navigation';
import { ComponentGallery } from '@/components/dev/component-gallery';

export const metadata: Metadata = { title: 'Components' };

// Never ship the gallery: it exists only for `next dev` and local review.
export const dynamic = 'force-dynamic';

export default function ComponentsDevPage() {
  if (process.env.NODE_ENV === 'production') notFound();
  return <ComponentGallery />;
}
