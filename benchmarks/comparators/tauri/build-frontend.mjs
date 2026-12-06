#!/usr/bin/env node
/**
 * Builds the byte-identical React 18 production bundle from `examples/bench-compare`
 * into `benchmarks/comparators/tauri/dist/` for embedding in the Tauri v2 desktop app.
 *
 * Uses the EXACT same esbuild options as `scripts/bench-compare.mjs`.
 */

import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../../..');
const appDir = path.join(repoRoot, 'examples/bench-compare');
const distDir = path.join(__dirname, 'dist');

function findGitCommonRoot() {
  const res = spawnSync('git', ['rev-parse', '--git-common-dir'], {
    cwd: repoRoot,
    encoding: 'utf8',
  });
  if (res.status === 0 && res.stdout.trim()) {
    const commonDir = path.resolve(repoRoot, res.stdout.trim());
    return path.dirname(commonDir);
  }
  return repoRoot;
}

const commonRoot = findGitCommonRoot();
const searchRoots = Array.from(new Set([repoRoot, commonRoot]));

function resolveEsbuild() {
  for (const root of searchRoots) {
    const candidate = path.join(root, 'node_modules/esbuild/lib/main.js');
    if (fs.existsSync(candidate)) {
      const req = createRequire(import.meta.url);
      return req(candidate);
    }
  }
  const req = createRequire(import.meta.url);
  return req('esbuild');
}

function sha256(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex');
}

async function main() {
  const esbuild = resolveEsbuild();
  const entryFile = path.join(appDir, 'src/main.tsx');
  const nodePaths = [];
  for (const root of searchRoots) {
    for (const rel of ['examples/react-tailwind/node_modules', 'node_modules']) {
      const p = path.join(root, rel);
      if (fs.existsSync(p)) nodePaths.push(p);
    }
  }

  fs.rmSync(distDir, { recursive: true, force: true });
  fs.mkdirSync(distDir, { recursive: true });

  const stdRes = await esbuild.build({
    entryPoints: [entryFile],
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'browser',
    target: ['es2022'],
    outdir: distDir,
    entryNames: 'bundle',
    jsx: 'automatic',
    minify: true,
    define: { 'process.env.NODE_ENV': '"production"' },
    loader: { '.css': 'css' },
    nodePaths,
    legalComments: 'none',
    logLevel: 'warning',
  });

  const stdJs = stdRes.outputFiles.find((f) => f.path.endsWith('.js'));
  const stdCss = stdRes.outputFiles.find((f) => f.path.endsWith('.css'));
  if (!stdJs || !stdCss) {
    throw new Error('esbuild did not emit bundle.js and bundle.css');
  }

  fs.writeFileSync(path.join(distDir, 'bundle.js'), stdJs.contents);
  fs.writeFileSync(path.join(distDir, 'bundle.css'), stdCss.contents);
  fs.writeFileSync(
    path.join(distDir, 'index.html'),
    `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Comparative UI Benchmark</title>
  <link rel="stylesheet" href="/bundle.css" />
</head>
<body>
  <div id="root"></div>
  <script src="/bundle.js"></script>
</body>
</html>
`,
  );

  const manifest = {
    jsBytes: stdJs.contents.length,
    cssBytes: stdCss.contents.length,
    jsSha256: sha256(stdJs.contents),
    cssSha256: sha256(stdCss.contents),
  };
  fs.writeFileSync(path.join(distDir, 'bundle-meta.json'), JSON.stringify(manifest, null, 2) + '\n');

  console.log(
    `[tauri-frontend] Built dist/bundle.js (${(manifest.jsBytes / 1024).toFixed(1)} KB, sha256=${manifest.jsSha256.slice(0, 12)}) ` +
      `& dist/bundle.css (${(manifest.cssBytes / 1024).toFixed(1)} KB, sha256=${manifest.cssSha256.slice(0, 12)})`,
  );
}

main().catch((err) => {
  console.error('[tauri-frontend] FAILED:', err);
  process.exit(1);
});
