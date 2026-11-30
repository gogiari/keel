#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import esbuild from 'esbuild';
import { findEntry, repoRoot, resolveAppDir } from '../src/paths.mjs';
import { dev } from '../src/dev.mjs';
import { devtoolsCommand } from '../src/devtools-client.mjs';

const [cmd, ...rest] = process.argv.slice(2);

async function bundleApp(appArg = 'examples/react-tailwind') {
  const appDir = resolveAppDir(appArg);
  const outDir = path.join(appDir, '.keel');
  fs.mkdirSync(outDir, { recursive: true });
  const entry = findEntry(appDir);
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
  return { appDir, outDir };
}

function usage() {
  console.log(`Usage:
  keel bundle [app-dir]                           production bundle to <app-dir>/.keel
  keel dev [app-dir] [--port 7878] [--no-build] [--release] [--offscreen <png>]
                                                  run native shell with Fast Refresh HMR
  keel dt <command> [key=value ...] [--port 7878] query running app devtools API
  keel bench [app-dir] [...shell-args]            bundle and run release benchmark
  keel compat [--only <task>] [--release]         run Chrome vs Keel compatibility harness`);
}

try {
  switch (cmd) {
    case 'bundle': {
      const [appArg = 'examples/react-tailwind'] = rest;
      await bundleApp(appArg);
      break;
    }
    case 'bench': {
      const [appArg = 'examples/react-tailwind', ...shellRest] = rest;
      const { outDir } = await bundleApp(appArg);
      const bundleJs = path.join(outDir, 'bundle.js');
      const bundleCss = path.join(outDir, 'bundle.css');
      const args = ['run', '--release', '-p', 'keel-shell', '--', '--bundle', bundleJs];
      if (fs.existsSync(bundleCss)) args.push('--css', bundleCss);
      args.push('--bench', ...shellRest);
      const res = spawnSync('cargo', args, { cwd: repoRoot, stdio: 'inherit' });
      process.exit(res.status ?? 1);
      break;
    }
    case 'dev': {
      await dev(rest);
      break;
    }
    case 'dt': {
      await devtoolsCommand(rest);
      break;
    }
    case 'compat': {
      const script = path.join(repoRoot, 'scripts/compat.mjs');
      if (!fs.existsSync(script)) {
        throw new Error(`compat harness not found at ${path.relative(repoRoot, script)}`);
      }
      const res = spawnSync(process.execPath, [script, ...rest], { cwd: repoRoot, stdio: 'inherit' });
      process.exit(res.status ?? 1);
      break;
    }
    default: {
      usage();
      process.exit(cmd ? 1 : 0);
    }
  }
} catch (err) {
  console.error(`keel: ${err.message}`);
  process.exit(1);
}
