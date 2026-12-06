// Tests for the no-native-controls ESLint rule.

import { RuleTester } from 'eslint';
import { describe, it } from 'vitest';
import noNativeControls from './no-native-controls.mjs';

// ESLint's RuleTester takes the test framework's `describe`/`it` from statics.
RuleTester.describe = describe;
RuleTester.it = it;

const ruleTester = new RuleTester({
  languageOptions: {
    ecmaVersion: 2022,
    sourceType: 'module',
    parserOptions: { ecmaFeatures: { jsx: true } },
  },
});

const banned = ['alert', 'confirm', 'prompt'];

ruleTester.run('no-native-controls', noNativeControls, {
  valid: [
    'showToast("Saved");',
    'const theme = new Map();',
    'const element = <Select aria-label="Theme" />;',
    'const element = <select-listbox />;',
  ],
  invalid: [
    ...banned.map((name) => ({
      code: `${name}("x");`,
      errors: [{ messageId: 'call', data: { name } }],
    })),
    ...banned.map((name) => ({
      code: `window.${name}("x");`,
      errors: [{ messageId: 'call', data: { name } }],
    })),
    {
      code: 'globalThis.prompt("x");',
      errors: [{ messageId: 'call', data: { name: 'prompt' } }],
    },
    {
      code: 'const element = <select aria-label="Host" />;',
      errors: [{ messageId: 'select' }],
    },
  ],
});