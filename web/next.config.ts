// Next.js build and runtime settings.

import type { NextConfig } from 'next';

const nextConfig: NextConfig = {
  // Node.js server output; the Docker image (NFR-05) builds on this later.
  output: 'standalone',
  reactStrictMode: true,
  // Console URLs are `/<service>/<page>`; keep the old flat bookmarks working.
  async redirects() {
    const moved: Record<string, string> = {
      '/vpc-networks': '/networking/vpc',
      '/subnets': '/networking/subnets',
      '/security-groups': '/networking/security-groups',
      '/pseudo-public-ips': '/networking/pseudo-public-ips',
      '/public-endpoints': '/networking/public-endpoints',
      '/tailscale': '/networking/tailscale',
      '/block-volumes': '/storage/block-volumes',
      '/snapshots': '/storage/snapshots',
      '/backups': '/storage/backups',
      '/images': '/compute/images',
      '/devices': '/compute/devices',
      '/virtual-machines': '/compute/virtual-machines',
    };
    return Object.entries(moved).flatMap(([from, to]) => [
      { source: from, destination: to, permanent: true },
      { source: `${from}/:path*`, destination: `${to}/:path*`, permanent: true },
    ]);
  },
};

export default nextConfig;
