#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import esbuild from 'esbuild';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../../..');

const [cmd, appArg = 'examples/react-tailwind', ...rest] = process.argv.slice(2);
const appDir = path.resolve(repoRoot, appArg);
const outDir = path.join(appDir, '.keel');

async function bundleApp() {
  fs.mkdirSync(outDir, { recursive: true });
  const entry = path.join(appDir, 'src/main.tsx');
  const t0 = performance.now();
  await esbuild.build({
    entryPoints: [entry],
    bundle: true,
    format: 'iife',
    platform: 'browser',
    target: ['es2022'],
    outfile: path.join(outDir, 'bundle.js'),
    define: {
      'process.env.NODE_ENV': '"production"',
    },
    loader: {
      '.css': 'css',
    },
    minify: false,
    sourcemap: false,
  });
  const ms = (performance.now() - t0).toFixed(1);
  console.log(`[keel] bundled ${path.relative(repoRoot, appDir)} in ${ms}ms -> ${path.relative(repoRoot, outDir)}`);
}

if (cmd === 'bundle') {
  await bundleApp();
} else if (cmd === 'dev' || cmd === 'bench') {
  await bundleApp();
  const bundleJs = path.join(outDir, 'bundle.js');
  const bundleCss = path.join(outDir, 'bundle.css');
  const args = ['run', '--release', '-p', 'keel-shell', '--', '--bundle', bundleJs];
  if (fs.existsSync(bundleCss)) args.push('--css', bundleCss);
  if (cmd === 'bench') args.push('--bench');
  args.push(...rest);
  const res = spawnSync('cargo', args, { cwd: repoRoot, stdio: 'inherit' });
  process.exit(res.status ?? 1);
} else {
  console.log('Usage: keel <bundle|dev|bench> [app-dir] [...shell-args]');
}
