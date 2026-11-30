// After React Refresh's transform, wrap capitalized components so a render
// throw is caught by `globalThis.__keel_guard` (packages/runtime-js/src/render-guard.js).
// Anonymous JSX callbacks (list items) are left alone: they are not components.
import { createRequire } from 'node:module';

let babelTypes = null;
function getTypes() {
  if (!babelTypes) {
    babelTypes = createRequire(import.meta.url)('@babel/core').types;
  }
  return babelTypes;
}

export function renderGuardPlugin(fileLabel) {
  const seen = new Map();
  return {
    name: 'keel-render-guard',
    visitor: {
      'FunctionDeclaration|FunctionExpression|ArrowFunctionExpression'(path) {
        const name = componentName(path);
        if (!name || !/^[A-Z]/.test(name)) return;
        if (path.node.async || path.node.generator) return;
        const n = (seen.get(name) ?? 0) + 1;
        seen.set(name, n);
        const id = n === 1 ? `${fileLabel}:${name}` : `${fileLabel}:${name}#${n}`;
        wrapFunction(path, id);
      },
    },
  };
}

function componentName(path) {
  if (path.node.id?.type === 'Identifier') return path.node.id.name;
  const parent = path.parentPath;
  if (parent?.isVariableDeclarator() && parent.node.id.type === 'Identifier') return parent.node.id.name;
  return null;
}

function wrapFunction(path, id) {
  const t = getTypes();
  const node = path.node;
  const cloned = t.cloneNode(node.body, true);
  const innerBody = t.isBlockStatement(cloned) ? cloned : t.blockStatement([t.returnStatement(cloned)]);
  const inner = t.arrowFunctionExpression([], innerBody);
  const call = t.callExpression(
    t.memberExpression(t.identifier('globalThis'), t.identifier('__keel_guard')),
    [t.stringLiteral(id), inner],
  );
  node.body = t.blockStatement([t.returnStatement(call)]);
}
