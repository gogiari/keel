// Production bundler for Keel apps (supports both React Full Compat Path and `--aot` / `// @keel-aot`).
import fs from 'node:fs';
import path from 'node:path';
import esbuild from 'esbuild';
import { findEntry, repoRoot, resolveAppDir } from './paths.mjs';
import { keelAotPlugin } from './aot-compiler.mjs';

export function parseBundleArgs(argv = []) {
  let appArg = 'examples/react-tailwind';
  let aot = false;
  let entryOverride = null;
  let outDirOverride = null;
  let positionalSeen = false;

  for (let i = 0; i < argv.length; i++) {
    const tok = argv[i];
    if (tok === '--aot') {
      aot = true;
    } else if (tok === '--entry' && argv[i + 1]) {
      entryOverride = argv[++i];
    } else if (tok === '--out' && argv[i + 1]) {
      outDirOverride = argv[++i];
    } else if (!tok.startsWith('--') && !positionalSeen) {
      appArg = tok;
      positionalSeen = true;
    }
  }

  return { appArg, aot, entryOverride, outDirOverride };
}

export async function bundleApp(appArg = 'examples/react-tailwind', options = {}) {
  const appDir = resolveAppDir(appArg);
  const outDir = options.outDirOverride
    ? path.resolve(appDir, options.outDirOverride)
    : path.join(appDir, '.keel');
  fs.mkdirSync(outDir, { recursive: true });

  const entry = options.entryOverride
    ? path.resolve(appDir, options.entryOverride)
    : findEntry(appDir);

  const aotTotals = { files: 0, templates: 0, precompiledStyles: 0, slots: 0 };
  const candidateNodePaths = [
    path.join(appDir, 'node_modules'),
    path.join(repoRoot, 'examples/react-tailwind/node_modules'),
    path.join(repoRoot, 'packages/cli/node_modules'),
    path.join(repoRoot, 'node_modules'),
  ].filter((p) => fs.existsSync(p));

  const t0 = performance.now();
  await esbuild.build({
    entryPoints: [entry],
    bundle: true,
    format: 'iife',
    platform: 'browser',
    target: ['es2022'],
    jsx: 'automatic',
    outfile: path.join(outDir, 'bundle.js'),
    nodePaths: candidateNodePaths,
    define: {
      'process.env.NODE_ENV': '"production"',
    },
    loader: {
      '.css': 'css',
    },
    plugins: [
      keelAotPlugin({
        forceAot: Boolean(options.aot),
        onStats(_file, st) {
          aotTotals.files++;
          aotTotals.templates += st.templates;
          aotTotals.precompiledStyles += st.precompiledStyles;
          aotTotals.slots += st.slots;
        },
      }),
    ],
    minify: false,
    sourcemap: false,
  });

  const ms = (performance.now() - t0).toFixed(1);
  const aotNote = aotTotals.files > 0
    ? ` [AOT: ${aotTotals.files} file(s), ${aotTotals.templates} template(s), ${aotTotals.precompiledStyles} precompiled style(s), ${aotTotals.slots} slot(s)]`
    : '';
  console.log(
    `[keel] bundled ${path.relative(repoRoot, appDir)} in ${ms}ms -> ${path.relative(repoRoot, outDir)}${aotNote}`,
  );
  return { appDir, outDir, aotTotals };
}
