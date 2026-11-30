#!/usr/bin/env node
/**
 * Keel Release Cold-Boot & Click Roundtrip Benchmark
 *
 * Compares `--no-snapshot` vs `--snapshot <base.snapshot>` across n=20 fresh release
 * subprocesses, collecting:
 *   - V8 boot+DOM (ms)
 *   - React eval (ms)
 *   - Total (no GPU) (ms)
 *   - Subprocess wall time (ms)
 *   - Max RSS (MB via `/usr/bin/time -l` on macOS or `/usr/bin/time -v` on Linux)
 * Plus `--bench` click roundtrip (Click -> React -> Stylo -> Taffy -> Scene, n=20).
 */
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');

const args = process.argv.slice(2);
let appRel = 'examples/react-tailwind';
let runs = 20;
let skipBuild = false;

for (let i = 0; i < args.length; i++) {
  if (args[i] === '--app' && args[i + 1]) appRel = args[++i];
  else if (args[i] === '--runs' && args[i + 1]) runs = Number(args[++i]) || 20;
  else if (args[i] === '--skip-build') skipBuild = true;
}

const appDir = path.resolve(repoRoot, appRel);
const bundleJs = path.join(appDir, '.keel/bundle.js');
const bundleCss = path.join(appDir, '.keel/bundle.css');
const snapshotPath = path.join(appDir, '.keel/base.snapshot');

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

if (!fs.existsSync(bundleJs) || !fs.existsSync(bundleCss)) {
  console.log(`[bench-boot] bundling ${appRel}...`);
  runOrDie('node', ['packages/cli/bin/keel.mjs', 'bundle', appRel], { stdio: 'inherit' });
}

if (!skipBuild) {
  console.log('[bench-boot] building release binaries (keel-shell + keel_snapshot)...');
  runOrDie(
    'cargo',
    [
      'build',
      '--release',
      '-p',
      'keel-shell',
      '-p',
      'keel-js',
      '--bin',
      'keel-shell',
      '--bin',
      'keel_snapshot',
    ],
    { stdio: 'inherit' },
  );
}

const shellBin = path.join(repoRoot, 'target/release/keel-shell');
const snapBin = path.join(repoRoot, 'target/release/keel_snapshot');

console.log(`[bench-boot] generating base V8 snapshot -> ${path.relative(repoRoot, snapshotPath)}...`);
runOrDie(snapBin, ['--out', snapshotPath], { stdio: 'inherit' });

function parseMetric(stdout, label) {
  const re = new RegExp(`${label}\\s*:\\s*([0-9.]+)\\s*ms`);
  const m = stdout.match(re);
  return m ? Number(m[1]) : NaN;
}

function parseMaxRssMb(stderr) {
  // macOS `/usr/bin/time -l`: "<bytes>  maximum resident set size"
  const mac = stderr.match(/(\d+)\s+maximum resident set size/i);
  if (mac) return Number(mac[1]) / (1024 * 1024);
  // Linux `/usr/bin/time -v`: "Maximum resident set size (kbytes): <kb>"
  const lin = stderr.match(/Maximum resident set size \(kbytes\):\s*(\d+)/i);
  if (lin) return Number(lin[1]) / 1024;
  return NaN;
}

function percentile(sorted, p) {
  if (sorted.length === 0) return NaN;
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100));
  return sorted[idx];
}

function summarize(values) {
  const clean = values.filter((v) => !Number.isNaN(v)).sort((a, b) => a - b);
  return {
    p50: percentile(clean, 50),
    p95: percentile(clean, 95),
    min: clean[0],
  };
}

function measureMode(modeName, extraShellArgs) {
  const isMac = process.platform === 'darwin';
  const timeFlag = isMac ? '-l' : '-v';
  const baseShellArgs = ['--bundle', bundleJs, '--headless', ...extraShellArgs];
  if (fs.existsSync(bundleCss)) baseShellArgs.push('--css', bundleCss);

  // 1 warm-up run for OS page cache fairness
  runOrDie(shellBin, baseShellArgs);

  const v8Boot = [];
  const reactEval = [];
  const totalNoGpu = [];
  const wallMs = [];
  const rssMb = [];

  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    const res = runOrDie('/usr/bin/time', [timeFlag, shellBin, ...baseShellArgs]);
    const elapsed = performance.now() - t0;

    wallMs.push(elapsed);
    v8Boot.push(parseMetric(res.stdout, 'V8 boot\\+DOM'));
    reactEval.push(parseMetric(res.stdout, 'React eval'));
    totalNoGpu.push(parseMetric(res.stdout, 'Total \\(no GPU\\)'));
    rssMb.push(parseMaxRssMb(res.stderr));
  }

  return {
    mode: modeName,
    v8Boot: summarize(v8Boot),
    reactEval: summarize(reactEval),
    totalNoGpu: summarize(totalNoGpu),
    wallMs: summarize(wallMs),
    rssMb: summarize(rssMb),
  };
}

const fmt = (s, unit = 'ms') =>
  `p50=${s.p50.toFixed(2)}${unit}  p95=${s.p95.toFixed(2)}${unit}  min=${s.min.toFixed(2)}${unit}`;

console.log(`\n[bench-boot] running n=${runs} cold subprocesses per mode on ${appRel} (release)...`);
const noSnap = measureMode('no-snapshot', ['--no-snapshot']);
const withSnap = measureMode('with-snapshot', ['--snapshot', snapshotPath]);

console.log('\n=== Cold Boot Comparison (release, n=' + runs + ') ===');
for (const r of [noSnap, withSnap]) {
  console.log(`\n[${r.mode}]`);
  console.log(`  V8 boot+DOM   : ${fmt(r.v8Boot)}`);
  console.log(`  React eval    : ${fmt(r.reactEval)}`);
  console.log(`  Total (no GPU): ${fmt(r.totalNoGpu)}`);
  console.log(`  Wall time     : ${fmt(r.wallMs)}`);
  console.log(`  Max RSS       : ${fmt(r.rssMb, 'MB')}`);
}

const v8Delta = noSnap.v8Boot.p50 - withSnap.v8Boot.p50;
const v8Speedup = noSnap.v8Boot.p50 / withSnap.v8Boot.p50;
console.log(
  `\n>>> V8 boot+DOM delta: -${v8Delta.toFixed(2)} ms (${v8Speedup.toFixed(2)}x faster p50)`,
);

// Also run `--bench` click roundtrip with snapshot
const benchArgs = ['--bundle', bundleJs, '--bench', '--snapshot', snapshotPath];
if (fs.existsSync(bundleCss)) benchArgs.push('--css', bundleCss);
console.log('\n=== Click Roundtrip (--bench, release, with-snapshot) ===');
runOrDie(shellBin, benchArgs, { stdio: 'inherit' });
