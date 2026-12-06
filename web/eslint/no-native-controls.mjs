/**
 * Nephos ESLint rule: never use the browser's `alert`, `confirm` or `prompt`,
 * and never a native `<select>` (AGENTS.md, Web). Use our React Aria Components
 * dialogs, menus, toasts and selects instead.
 *
 * @typedef {import('eslint').Rule.RuleModule} RuleModule
 */

/** @type {ReadonlySet<string>} */
const BANNED_GLOBALS = new Set(['alert', 'confirm', 'prompt']);

/** @type {ReadonlySet<string>} */
const GLOBAL_OBJECTS = new Set(['window', 'globalThis', 'self']);

/** @type {RuleModule} */
const noNativeControls = {
  meta: {
    type: 'problem',
    docs: {
      description:
        'Disallow native alert/confirm/prompt and native <select>; use Nephos React Aria components.',
      recommended: true,
    },
    schema: [],
    messages: {
      call: 'Do not use the native `{{name}}()`. Use a Nephos dialog, confirm or toast component instead.',
      select:
        'Do not use a native <select>. Use the React Aria Components select/listbox instead.',
    },
  },

  create(context) {
    return {
      CallExpression(node) {
        const { callee } = node;
        if (callee.type === 'Identifier' && BANNED_GLOBALS.has(callee.name)) {
          context.report({ node, messageId: 'call', data: { name: callee.name } });
          return;
        }
        if (
          callee.type === 'MemberExpression' &&
          !callee.computed &&
          callee.object.type === 'Identifier' &&
          GLOBAL_OBJECTS.has(callee.object.name) &&
          callee.property.type === 'Identifier' &&
          BANNED_GLOBALS.has(callee.property.name)
        ) {
          context.report({ node, messageId: 'call', data: { name: callee.property.name } });
        }
      },

      JSXOpeningElement(node) {
        if (node.name.type === 'JSXIdentifier' && node.name.name === 'select') {
          context.report({ node, messageId: 'select' });
        }
      },
    };
  },
};

export default noNativeControls;