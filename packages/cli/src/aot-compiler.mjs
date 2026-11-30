// Compile-Time AOT JSX/TSX Compiler for Keel Dual-Path Architecture.
// Transforms JSX inside `// @keel-aot` files (or when `--aot` is enabled) into:
//   - Module-top `__keelAot.precompileStyle(tag, className)` (resolved via real Stylo 0.24)
//   - Module-top `__keelAot.registerTemplate([...])` (flat opcode array — ZERO JSON)
//   - Direct fine-grained slot patchers (`patchText`, `patchStyleId`, `patchClass`, `patchAttr`)
//     and direct event attachment via `slotNodeId` — bypassing React/VDOM/Fiber completely.
// Non-marked files and components rendering PascalCase React/Radix elements pass through untouched.

import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);

const AOT_PRAGMA_RE = /(?:\/\/|\/\*)\s*@keel-aot\b/;

const SVG_TAGS = new Set([
  'svg', 'path', 'circle', 'rect', 'line', 'polyline', 'polygon',
  'ellipse', 'g', 'defs', 'linearGradient', 'radialGradient', 'stop',
  'clipPath', 'mask', 'use', 'symbol', 'text', 'tspan',
]);

const OP_OPEN_EL = 1;
const OP_CLOSE_EL = 2;
const OP_TEXT = 3;

let _babel = null;
function loadBabel() {
  if (!_babel) {
    _babel = require('@babel/core');
  }
  return _babel;
}

function normalizeJsxText(raw) {
  if (!raw) return '';
  if (!raw.includes('\n')) return raw;
  const lines = raw.split(/\r\n|\n|\r/);
  const cleaned = [];
  for (let i = 0; i < lines.length; i++) {
    let line = lines[i].replace(/\t/g, ' ');
    if (i !== 0) line = line.replace(/^[ ]+/, '');
    if (i !== lines.length - 1) line = line.replace(/[ ]+$/, '');
    if (line.length > 0) cleaned.push(line);
  }
  return cleaned.join(' ');
}

function isStaticIntrinsicJsx(node) {
  if (!node || node.type !== 'JSXElement') return false;
  const name = node.openingElement.name;
  if (name.type !== 'JSXIdentifier') return false;
  // Intrinsic HTML/SVG tags start with a lowercase ASCII letter.
  if (!/^[a-z]/.test(name.name)) return false;

  for (const attr of node.openingElement.attributes) {
    if (attr.type !== 'JSXAttribute') return false; // Skip spread attributes `{...props}`
    if (attr.name.type !== 'JSXIdentifier') return false;
  }

  for (const child of node.children) {
    if (child.type === 'JSXElement') {
      if (!isStaticIntrinsicJsx(child)) return false;
    } else if (child.type === 'JSXFragment' || child.type === 'JSXSpreadChild') {
      return false;
    }
  }
  return true;
}

function extractStaticString(node) {
  if (!node) return null;
  if (node.type === 'StringLiteral') return node.value;
  if (node.type === 'JSXExpressionContainer') {
    const expr = node.expression;
    if (expr.type === 'StringLiteral') return expr.value;
    if (expr.type === 'NumericLiteral') return String(expr.value);
    if (expr.type === 'TemplateLiteral' && expr.expressions.length === 0) {
      return expr.quasis.map((q) => q.value.cooked ?? q.value.raw).join('');
    }
  }
  return null;
}

function makeBabelAotPlugin(stats) {
  return function keelAotBabelPlugin({ types: t }) {
    const hoistedDecls = [];
    const styleVarByKey = new Map();
    let styleCounter = 0;
    let templateCounter = 0;

    function getOrCreateStyleId(tag, className) {
      const key = `${tag}\0${className}`;
      const existing = styleVarByKey.get(key);
      if (existing) return t.identifier(existing);

      const varName = `__aot_s${styleCounter++}`;
      styleVarByKey.set(key, varName);
      stats.precompiledStyles++;

      const call = t.callExpression(
        t.memberExpression(
          t.memberExpression(t.identifier('globalThis'), t.identifier('__keelAot')),
          t.identifier('precompileStyle'),
        ),
        [t.stringLiteral(tag), t.stringLiteral(className)],
      );
      hoistedDecls.push(
        t.variableDeclaration('const', [t.variableDeclarator(t.identifier(varName), call)]),
      );
      return t.identifier(varName);
    }

    function compileJsxElement(rootJsx) {
      const ops = [];
      const statements = [];
      let nextSlot = 0;
      const ctxId = t.identifier('__ctx');

      function emitEffect(bodyStmt) {
        statements.push(
          t.expressionStatement(
            t.callExpression(t.memberExpression(ctxId, t.identifier('effect')), [
              t.arrowFunctionExpression([], t.blockStatement([bodyStmt])),
            ]),
          ),
        );
      }

      function walkEl(el) {
        const tag = el.openingElement.name.name;
        const isSvg = SVG_TAGS.has(tag) ? 1 : 0;
        const staticAttrs = [];
        const pendingBindings = [];
        let styleIdExpr = t.numericLiteral(-1);
        let hasInlineStyle = false;
        let needsSlot = false;

        for (const attr of el.openingElement.attributes) {
          const attrName = attr.name.name;

          if (/^on[A-Z]/.test(attrName) && attr.value?.type === 'JSXExpressionContainer') {
            needsSlot = true;
            const eventName = attrName.slice(2).toLowerCase();
            pendingBindings.push({
              kind: 'event',
              eventName,
              expr: attr.value.expression,
            });
            continue;
          }

          if (attrName === 'ref' && attr.value?.type === 'JSXExpressionContainer') {
            needsSlot = true;
            pendingBindings.push({ kind: 'ref', expr: attr.value.expression });
            continue;
          }

          if (attrName === 'className' || attrName === 'class') {
            const staticCls = extractStaticString(attr.value);
            if (staticCls !== null) {
              styleIdExpr = getOrCreateStyleId(tag, staticCls);
            } else if (attr.value?.type === 'JSXExpressionContainer') {
              const expr = attr.value.expression;
              if (expr.type === 'ConditionalExpression') {
                const cTrue = extractStaticString(expr.consequent);
                const cFalse = extractStaticString(expr.alternate);
                if (cTrue !== null && cFalse !== null) {
                  needsSlot = true;
                  const sidTrue = getOrCreateStyleId(tag, cTrue);
                  const sidFalse = getOrCreateStyleId(tag, cFalse);
                  styleIdExpr = sidFalse;
                  pendingBindings.push({
                    kind: 'styleIdTernary',
                    test: expr.test,
                    sidTrue,
                    sidFalse,
                  });
                  continue;
                }
              }
              needsSlot = true;
              pendingBindings.push({ kind: 'class', expr });
            }
            continue;
          }

          if (attrName === 'style') {
            hasInlineStyle = true;
          }

          if (attr.value === null) {
            staticAttrs.push([attrName, '']);
            continue;
          }

          const staticVal = extractStaticString(attr.value);
          if (staticVal !== null) {
            staticAttrs.push([attrName, staticVal]);
            continue;
          }

          if (attr.value.type === 'JSXExpressionContainer') {
            needsSlot = true;
            pendingBindings.push({
              kind: 'attr',
              name: attrName,
              expr: attr.value.expression,
            });
          }
        }

        if (hasInlineStyle) {
          styleIdExpr = t.numericLiteral(-1);
        }

        const slotIdx = needsSlot ? nextSlot++ : -1;
        ops.push(
          t.numericLiteral(OP_OPEN_EL),
          t.stringLiteral(tag),
          t.numericLiteral(isSvg),
          t.numericLiteral(slotIdx),
          styleIdExpr,
          t.numericLiteral(staticAttrs.length),
        );
        for (const [k, v] of staticAttrs) {
          ops.push(t.stringLiteral(k), t.stringLiteral(v));
        }

        for (const b of pendingBindings) {
          if (b.kind === 'event') {
            statements.push(
              t.expressionStatement(
                t.callExpression(t.memberExpression(ctxId, t.identifier('on')), [
                  t.numericLiteral(slotIdx),
                  t.stringLiteral(b.eventName),
                  b.expr,
                ]),
              ),
            );
          } else if (b.kind === 'ref') {
            const refCall = t.callExpression(
              t.memberExpression(ctxId, t.identifier('slotElement')),
              [t.numericLiteral(slotIdx)],
            );
            const refTmp = t.identifier(`__ref_${slotIdx}`);
            statements.push(
              t.variableDeclaration('const', [t.variableDeclarator(refTmp, b.expr)]),
              t.ifStatement(
                t.binaryExpression('===', t.unaryExpression('typeof', refTmp), t.stringLiteral('function')),
                t.expressionStatement(t.callExpression(refTmp, [refCall])),
                t.ifStatement(
                  t.logicalExpression(
                    '&&',
                    refTmp,
                    t.binaryExpression('===', t.unaryExpression('typeof', refTmp), t.stringLiteral('object')),
                  ),
                  t.expressionStatement(
                    t.assignmentExpression(
                      '=',
                      t.memberExpression(refTmp, t.identifier('current')),
                      refCall,
                    ),
                  ),
                ),
              ),
            );
          } else if (b.kind === 'styleIdTernary') {
            emitEffect(
              t.expressionStatement(
                t.callExpression(t.memberExpression(ctxId, t.identifier('patchStyleId')), [
                  t.numericLiteral(slotIdx),
                  t.conditionalExpression(b.test, b.sidTrue, b.sidFalse),
                ]),
              ),
            );
          } else if (b.kind === 'class') {
            emitEffect(
              t.expressionStatement(
                t.callExpression(t.memberExpression(ctxId, t.identifier('patchClass')), [
                  t.numericLiteral(slotIdx),
                  b.expr,
                ]),
              ),
            );
          } else if (b.kind === 'attr') {
            emitEffect(
              t.expressionStatement(
                t.callExpression(t.memberExpression(ctxId, t.identifier('patchAttr')), [
                  t.numericLiteral(slotIdx),
                  t.stringLiteral(b.name),
                  b.expr,
                ]),
              ),
            );
          }
        }

        for (const child of el.children) {
          if (child.type === 'JSXText') {
            const txt = normalizeJsxText(child.value);
            if (txt.length > 0) {
              ops.push(t.numericLiteral(OP_TEXT), t.stringLiteral(txt), t.numericLiteral(-1));
            }
          } else if (child.type === 'JSXElement') {
            walkEl(child);
          } else if (child.type === 'JSXExpressionContainer') {
            const expr = child.expression;
            if (expr.type === 'JSXEmptyExpression') continue;
            if (expr.type === 'StringLiteral' || expr.type === 'NumericLiteral') {
              ops.push(
                t.numericLiteral(OP_TEXT),
                t.stringLiteral(String(expr.value)),
                t.numericLiteral(-1),
              );
              continue;
            }
            const textSlot = nextSlot++;
            ops.push(t.numericLiteral(OP_TEXT), t.stringLiteral(''), t.numericLiteral(textSlot));
            emitEffect(
              t.expressionStatement(
                t.callExpression(t.memberExpression(ctxId, t.identifier('patchText')), [
                  t.numericLiteral(textSlot),
                  expr,
                ]),
              ),
            );
          }
        }

        ops.push(t.numericLiteral(OP_CLOSE_EL));
      }

      walkEl(rootJsx);
      stats.templates++;
      stats.slots += nextSlot;

      const tmplVar = `__aot_t${templateCounter++}`;
      const regCall = t.callExpression(
        t.memberExpression(
          t.memberExpression(t.identifier('globalThis'), t.identifier('__keelAot')),
          t.identifier('registerTemplate'),
        ),
        [t.arrayExpression(ops)],
      );
      hoistedDecls.push(
        t.variableDeclaration('const', [t.variableDeclarator(t.identifier(tmplVar), regCall)]),
      );

      const parentId = t.identifier('__parent');
      return t.arrowFunctionExpression(
        [parentId],
        t.callExpression(
          t.memberExpression(
            t.memberExpression(t.identifier('globalThis'), t.identifier('keelAot')),
            t.identifier('mountAot'),
          ),
          [
            parentId,
            t.identifier(tmplVar),
            t.arrowFunctionExpression([ctxId], t.blockStatement(statements)),
          ],
        ),
      );
    }

    return {
      visitor: {
        JSXElement(jsxPath) {
          // Only transform top-level JSX roots (never nested JSX elements twice).
          if (jsxPath.parentPath.isJSXElement() || jsxPath.parentPath.isJSXFragment()) {
            return;
          }
          if (!isStaticIntrinsicJsx(jsxPath.node)) {
            return;
          }
          const compiled = compileJsxElement(jsxPath.node);
          jsxPath.replaceWith(compiled);
        },
        Program: {
          exit(programPath) {
            if (hoistedDecls.length === 0) return;
            const body = programPath.node.body;
            let insertAt = 0;
            while (insertAt < body.length && body[insertAt].type === 'ImportDeclaration') {
              insertAt++;
            }
            body.splice(insertAt, 0, ...hoistedDecls);
          },
        },
      },
    };
  };
}

/**
 * Compiles a JSX/TSX module containing `// @keel-aot` (or when `forceAot` is true)
 * into zero-VDOM `__keelAot` template registration and fine-grained slot patchers.
 */
export function compileAotSource(source, filename = 'component.tsx', opts = {}) {
  const forceAot = Boolean(opts.forceAot);
  const stats = { templates: 0, precompiledStyles: 0, slots: 0 };

  if (!forceAot && !AOT_PRAGMA_RE.test(source)) {
    return { code: source, transformed: false, stats };
  }

  const babel = loadBabel();
  const ext = path.extname(filename).toLowerCase();
  const parserPlugins = ext === '.ts'
    ? ['typescript']
    : ext === '.tsx'
      ? ['jsx', 'typescript']
      : ['jsx'];

  const result = babel.transformSync(source, {
    filename,
    babelrc: false,
    configFile: false,
    parserOpts: { plugins: parserPlugins },
    plugins: [makeBabelAotPlugin(stats)],
  });

  return {
    code: result?.code ?? source,
    transformed: stats.templates > 0,
    stats,
  };
}

const VIRTUAL_AOT_MODULE = `
import React from 'react';
const rt = globalThis.keelAot;
export const OP = rt.OP;
export const createSignal = rt.createSignal;
export const createEffect = rt.createEffect;
export const batch = rt.batch;
export const mountAot = rt.mountAot;
export const slotElement = rt.slotElement;
export const createAotIsland = rt.createAotIsland;
export const AotIsland = rt.createAotIsland(React);
export const registerTemplate = rt.registerTemplate;
export const precompileStyle = rt.precompileStyle;
export const patchText = rt.patchText;
export const patchAttr = rt.patchAttr;
export const patchClass = rt.patchClass;
export const patchStyleId = rt.patchStyleId;
export const slotNodeId = rt.slotNodeId;
export const dispose = rt.dispose;
`;

const VIRTUAL_AOT_STANDALONE_MODULE = `
const rt = globalThis.keelAot;
export const OP = rt.OP;
export const createSignal = rt.createSignal;
export const createEffect = rt.createEffect;
export const batch = rt.batch;
export const mountAot = rt.mountAot;
export const slotElement = rt.slotElement;
export const createAotIsland = rt.createAotIsland;
export const AotIsland = rt.AotIsland;
export const registerTemplate = rt.registerTemplate;
export const precompileStyle = rt.precompileStyle;
export const patchText = rt.patchText;
export const patchAttr = rt.patchAttr;
export const patchClass = rt.patchClass;
export const patchStyleId = rt.patchStyleId;
export const slotNodeId = rt.slotNodeId;
export const dispose = rt.dispose;
`;

/**
 * esbuild plugin enabling Keel Compile-Time AOT JSX compilation and `keel/aot` virtual imports.
 * Non-marked files (including Radix UI / shadcn / third-party npm) pass through untouched.
 */
export function keelAotPlugin(options = {}) {
  const forceAot = Boolean(options.forceAot);
  const standalone = Boolean(options.standalone);
  const onStats = typeof options.onStats === 'function' ? options.onStats : null;

  return {
    name: 'keel-aot-compiler',
    setup(build) {
      // Virtual modules:
      // - `keel/aot` / `@keel/aot`: zero-React standalone bridge to snapshot `globalThis.keelAot`
      // - `keel/aot/react` / `@keel/aot/react`: React 18 Dual-Path `<AotIsland />` bound to `React`
      build.onResolve({ filter: /^(?:@?keel\/aot(?:\/react)?)$/ }, (args) => ({
        path: args.path,
        namespace: 'keel-aot-virtual',
        pluginData: { resolveDir: args.resolveDir },
      }));

      build.onLoad({ filter: /.*/, namespace: 'keel-aot-virtual' }, (args) => ({
        contents: args.path.endsWith('/react') || (!standalone && options.withReactIsland)
          ? VIRTUAL_AOT_MODULE
          : VIRTUAL_AOT_STANDALONE_MODULE,
        loader: 'js',
        resolveDir: args.pluginData?.resolveDir || process.cwd(),
      }));

      build.onLoad({ filter: /\.[jt]sx$/ }, async (args) => {
        if (args.path.includes(`${path.sep}node_modules${path.sep}`)) {
          return undefined;
        }
        const source = await fs.promises.readFile(args.path, 'utf8');
        if (!forceAot && !AOT_PRAGMA_RE.test(source)) {
          return undefined;
        }
        const out = compileAotSource(source, args.path, { forceAot });
        if (!out.transformed) {
          return undefined;
        }
        if (onStats) onStats(args.path, out.stats);
        const ext = path.extname(args.path).toLowerCase();
        return {
          contents: out.code,
          loader: ext === '.tsx' ? 'tsx' : 'jsx',
        };
      });
    },
  };
}
