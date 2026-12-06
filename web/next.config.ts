// Next.js build and runtime settings.

import type { NextConfig } from 'next';

const nextConfig: NextConfig = {
  // Node.js server output; the Docker image (NFR-05) builds on this later.
  output: 'standalone',
  reactStrictMode: true,
};

export default nextConfig;
