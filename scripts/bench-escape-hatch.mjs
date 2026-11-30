#!/usr/bin/env node
/**
 * Keel Rust-Native Escape Hatch Release Benchmark
 *
 * Builds `keel_escape_bench` in `--release` mode and compares:
 *   - Pure JS in V8 (SHA-256 + buffer transform + 4x parallel batch)
 *   - Keel Rust-Native Escape Hatch (Zero-Copy SharedArrayBuffer + OS Worker Threadpool)
 * reporting p50/p95 latency, throughput (MB/s), V8 GC heap growth, and OS threadpool telemetry.
 */
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');

const args = process.argv.slice(2);
let runs = 20;
let sizeMb = 4;
let skipBuild = false;
let jsonOut = false;

for (let i = 0; i < args.length; i++) {
  if (args[i] === '--runs' && args[i + 1]) runs = Number(args[++i]) || 20;
  else if (args[i] === '--size-mb' && args[i + 1]) sizeMb = Number(args[++i]) || 4;
  else if (args[i] === '--skip-build') skipBuild = true;
  else if (args[i] === '--json') jsonOut = true;
}

function runOrDie(cmd, cmdArgs, opts = {}) {
  const res = spawnSync(cmd, cmdArgs, { cwd: repoRoot, encoding: 'utf8', ...opts });
  if (res.status !== 0) {
    console.error(`Command failed: ${cmd} ${cmdArgs.join(' ')}`);
    if (res.stdout) console.error(res.stdout);
    if (res.stderr) console.error(res.stderr);
    process.exit(res.status ?? 1);
  }
  return res;
}

if (!skipBuild) {
  if (!jsonOut) {
    console.log('[bench-escape-hatch] building release binary (keel_escape_bench)...');
  }
  runOrDie(
    'cargo',
    ['build', '--release', '-p', 'keel-js', '--bin', 'keel_escape_bench'],
    { stdio: jsonOut ? 'pipe' : 'inherit' },
  );
}

const benchBin = path.join(repoRoot, 'target/release/keel_escape_bench');
const binArgs = ['--runs', String(runs), '--size-mb', String(sizeMb)];
if (jsonOut) binArgs.push('--json');

runOrDie(benchBin, binArgs, { stdio: 'inherit' });
