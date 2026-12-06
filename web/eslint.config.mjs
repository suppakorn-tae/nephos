// ESLint setup: Next.js rules plus the Nephos no-native-controls rule.

import { defineConfig, globalIgnores } from 'eslint/config';
import nextVitals from 'eslint-config-next/core-web-vitals';
import nextTypescript from 'eslint-config-next/typescript';
import noNativeControls from './eslint/no-native-controls.mjs';

export default defineConfig([
  ...nextVitals,
  ...nextTypescript,
  {
    name: 'nephos/rules',
    files: ['**/*.{js,jsx,mjs,ts,tsx,mts,cts}'],
    plugins: {
      nephos: {
        rules: { 'no-native-controls': noNativeControls },
      },
    },
    rules: {
      // AGENTS.md (Web): no native alert/confirm/prompt, no native <select>.
      'nephos/no-native-controls': 'error',
      // Keep unused values visible while the scaffold grows.
      '@typescript-eslint/no-unused-vars': [
        'error',
        { argsIgnorePattern: '^_', varsIgnorePattern: '^_' },
      ],
      'no-console': ['warn', { allow: ['warn', 'error'] }],
    },
  },
  globalIgnores([
    // Build output and generated declarations.
    '.next/**',
    'out/**',
    'build/**',
    'next-env.d.ts',
    'node_modules/**',
  ]),
]);