#!/usr/bin/env node
/**
 * Keel Dual-Path Release Benchmark:
 *   Path 1: Full Compat Path (React 18 VDOM + react-dom/client)
 *   Path 2: Compile-Time AOT Fast Path (Zero-VDOM Template + V8 Fast API + Stylo Precompiled Style IDs)
 *   Plus:   Dual-Path Coexistence check (React 18 Shell + <AotIsland> on One Arena DOM)
 *
 * Measures across n=20 fresh release subprocesses (with V8 base snapshot):
 *   - Bundle size (KB)
 *   - Cold Start wall time (ms) & Total (no GPU) (ms)
 *   - JS/React eval + Initial Mount (ms)
 *   - Stylo resolve (ms) & AOT precompiled style cache hits
 *   - 100-row update roundtrip (`--bench`, n=20: p50 / p95 / min)
 *   - Max RSS (MB via `/usr/bin/time`)
 */
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');

const args = process.argv.slice(2);
let runs = 20;
let skipBuild = false;

for (let i = 0; i < args.length; i++) {
  if (args[i] === '--runs' && args[i + 1]) runs = Number(args[++i]) || 20;
  else if (args[i] === '--skip-build') skipBuild = true;
}

const appRel = 'examples/aot-bench';
const appDir = path.resolve(repoRoot, appRel);
const reactOut = path.join(appDir, '.keel-react');
const aotOut = path.join(appDir, '.keel-aot');
const coexistOut = path.join(appDir, '.keel-coexist');
const snapshotPath = path.join(appDir, '.keel-base.snapshot');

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

console.log('[bench-aot] bundling Path 1 (React 18 VDOM), Path 2 (Compile-Time AOT), and Dual-Path Coexistence...');
runOrDie(
  'node',
  ['packages/cli/bin/keel.mjs', 'bundle', appRel, '--entry', 'src/react-entry.tsx', '--out', '.keel-react'],
  { stdio: 'inherit' },
);
runOrDie(
  'node',
  ['packages/cli/bin/keel.mjs', 'bundle', appRel, '--aot', '--entry', 'src/aot-entry.tsx', '--out', '.keel-aot'],
  { stdio: 'inherit' },
);
runOrDie(
  'node',
  ['packages/cli/bin/keel.mjs', 'bundle', appRel, '--entry', 'src/coexistence-entry.tsx', '--out', '.keel-coexist'],
  { stdio: 'inherit' },
);

if (!skipBuild) {
  console.log('[bench-aot] building release binaries (keel-shell + keel_snapshot)...');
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

console.log(`[bench-aot] generating base V8 snapshot -> ${path.relative(repoRoot, snapshotPath)}...`);
runOrDie(snapBin, ['--out', snapshotPath], { stdio: 'inherit' });

function parseMetric(stdout, label) {
  const re = new RegExp(`${label}\\s*:\\s*([0-9.]+)\\s*ms`);
  const m = stdout.match(re);
  return m ? Number(m[1]) : NaN;
}

function parseIntMetric(stdout, re) {
  const m = stdout.match(re);
  return m ? Number(m[1]) : 0;
}

function parseBenchLine(stdout) {
  const m = stdout.match(/p50:\s*([0-9.]+)\s*ms\s*\|\s*p95:\s*([0-9.]+)\s*ms\s*\|\s*min:\s*([0-9.]+)\s*ms/);
  if (!m) return { p50: NaN, p95: NaN, min: NaN };
  return { p50: Number(m[1]), p95: Number(m[2]), min: Number(m[3]) };
}

function parseMaxRssMb(stderr) {
  const mac = stderr.match(/(\d+)\s+maximum resident set size/i);
  if (mac) return Number(mac[1]) / (1024 * 1024);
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

function measurePath(name, outDir) {
  const bundleJs = path.join(outDir, 'bundle.js');
  const bundleCss = path.join(outDir, 'bundle.css');
  const bundleKb = fs.statSync(bundleJs).size / 1024;

  const isMac = process.platform === 'darwin';
  const timeFlag = isMac ? '-l' : '-v';
  const coldArgs = ['--bundle', bundleJs, '--css', bundleCss, '--headless', '--snapshot', snapshotPath];

  // Warm-up run for OS page cache fairness
  runOrDie(shellBin, coldArgs);

  const v8Boot = [];
  const evalMount = [];
  const styloMs = [];
  const totalNoGpu = [];
  const wallMs = [];
  const rssMb = [];
  let domNodes = 0;
  let initialAotHits = 0;

  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    const res = runOrDie('/usr/bin/time', [timeFlag, shellBin, ...coldArgs]);
    const elapsed = performance.now() - t0;

    wallMs.push(elapsed);
    v8Boot.push(parseMetric(res.stdout, 'V8 boot\\+DOM'));
    evalMount.push(parseMetric(res.stdout, 'React eval'));
    styloMs.push(parseMetric(res.stdout, 'Stylo resolve'));
    totalNoGpu.push(parseMetric(res.stdout, 'Total \\(no GPU\\)'));
    rssMb.push(parseMaxRssMb(res.stderr));
    domNodes = parseIntMetric(res.stdout, /DOM nodes\s*:\s*(\d+)/);
    initialAotHits = parseIntMetric(res.stdout, /AOT styles\s*:\s*\d+\s+precompiled,\s*(\d+)\s+cache hits/);
  }

  // 100-row interactive update roundtrip (`--bench`, n=20 clicks)
  const benchRes = runOrDie(shellBin, [
    '--bundle',
    bundleJs,
    '--css',
    bundleCss,
    '--bench',
    '--snapshot',
    snapshotPath,
  ]);
  const update = parseBenchLine(benchRes.stdout);
  const precompiledCount = parseIntMetric(benchRes.stdout, /AOT style hits:\s*(\d+)\s+precompiled/);
  const totalAotHits = parseIntMetric(benchRes.stdout, /AOT style hits:\s*\d+\s+precompiled,\s*(\d+)\s+total cache hits/);
  const counterAfter = (benchRes.stdout.match(/#counter-value after bench:\s*"([^"]+)"/) || [])[1] || '';

  return {
    name,
    bundleKb,
    domNodes,
    v8Boot: summarize(v8Boot),
    evalMount: summarize(evalMount),
    styloMs: summarize(styloMs),
    totalNoGpu: summarize(totalNoGpu),
    wallMs: summarize(wallMs),
    rssMb: summarize(rssMb),
    update,
    precompiledCount,
    initialAotHits,
    totalAotHits,
    counterAfter,
  };
}

const fmt = (s, unit = 'ms') =>
  `p50=${s.p50.toFixed(2)}${unit}  p95=${s.p95.toFixed(2)}${unit}  min=${s.min.toFixed(2)}${unit}`;

console.log(`\n[bench-aot] measuring n=${runs} cold subprocesses + 20x 100-row click roundtrips (release)...`);
const reactRes = measurePath('Path 1: React 18 VDOM (Full Compat)', reactOut);
const aotRes = measurePath('Path 2: Compile-Time AOT Fast Path', aotOut);

console.log('\n========================================================================');
console.log(` Keel Dual-Path 100-Row Dashboard Benchmark (release, n=${runs}, snapshot)`);
console.log('========================================================================');
for (const r of [reactRes, aotRes]) {
  console.log(`\n[${r.name}]`);
  console.log(`  Bundle JS size  : ${r.bundleKb.toFixed(1)} KB`);
  console.log(`  Arena DOM nodes : ${r.domNodes}`);
  console.log(`  V8 boot+DOM     : ${fmt(r.v8Boot)}`);
  console.log(`  Eval + Mount    : ${fmt(r.evalMount)}`);
  console.log(`  Stylo resolve   : ${fmt(r.styloMs)}`);
  console.log(`  Total (no GPU)  : ${fmt(r.totalNoGpu)}`);
  console.log(`  Cold wall time  : ${fmt(r.wallMs)}`);
  console.log(`  Max RSS         : ${fmt(r.rssMb, 'MB')}`);
  console.log(
    `  100-row update  : p50=${r.update.p50.toFixed(3)}ms  p95=${r.update.p95.toFixed(3)}ms  min=${r.update.min.toFixed(3)}ms  (counter=${r.counterAfter})`,
  );
  if (r.precompiledCount > 0 || r.totalAotHits > 0) {
    console.log(
      `  Stylo AOT cache : ${r.precompiledCount} precompiled styles | ${r.initialAotHits} mount hits | ${r.totalAotHits} total hits`,
    );
  }
}

const evalSpeedup = reactRes.evalMount.p50 / aotRes.evalMount.p50;
const styleSpeedup = reactRes.styloMs.p50 / aotRes.styloMs.p50;
const totalSpeedup = reactRes.totalNoGpu.p50 / aotRes.totalNoGpu.p50;
const updateSpeedup = reactRes.update.p50 / aotRes.update.p50;
const rssDelta = reactRes.rssMb.p50 - aotRes.rssMb.p50;

console.log('\n--- Speedup Summary (AOT Fast Path vs React 18 VDOM, p50) ---');
console.log(`  Bundle size     : ${reactRes.bundleKb.toFixed(1)} KB -> ${aotRes.bundleKb.toFixed(1)} KB (${(reactRes.bundleKb / aotRes.bundleKb).toFixed(1)}x smaller)`);
console.log(`  Eval + Mount    : ${evalSpeedup.toFixed(2)}x faster (${reactRes.evalMount.p50.toFixed(2)}ms -> ${aotRes.evalMount.p50.toFixed(2)}ms)`);
console.log(`  Stylo resolve   : ${styleSpeedup.toFixed(2)}x faster (${reactRes.styloMs.p50.toFixed(2)}ms -> ${aotRes.styloMs.p50.toFixed(2)}ms)`);
console.log(`  Total (no GPU)  : ${totalSpeedup.toFixed(2)}x faster (${reactRes.totalNoGpu.p50.toFixed(2)}ms -> ${aotRes.totalNoGpu.p50.toFixed(2)}ms)`);
console.log(`  100-row update  : ${updateSpeedup.toFixed(2)}x faster (${reactRes.update.p50.toFixed(3)}ms -> ${aotRes.update.p50.toFixed(3)}ms)`);
console.log(`  Max RSS delta   : ${rssDelta >= 0 ? '-' : '+'}${Math.abs(rssDelta).toFixed(2)} MB (${reactRes.rssMb.p50.toFixed(2)}MB -> ${aotRes.rssMb.p50.toFixed(2)}MB)`);

// Dual-Path Coexistence verification: React 18 Shell + <AotIsland> on One Arena DOM
console.log('\n--- Dual-Path Coexistence Verification (React 18 + <AotIsland>) ---');
const coexistRes = runOrDie(shellBin, [
  '--bundle',
  path.join(coexistOut, 'bundle.js'),
  '--css',
  path.join(coexistOut, 'bundle.css'),
  '--headless',
  '--snapshot',
  snapshotPath,
  '--click-id',
  'btn-react-shell',
  '--click-id',
  'btn-increment',
]);
const coexistCounter = (coexistRes.stdout.match(/#counter-value:\s*"([^"]+)"/) || [])[1] || '';
const coexistAotHits = parseIntMetric(coexistRes.stdout, /AOT styles\s*:\s*\d+\s+precompiled,\s*(\d+)\s+cache hits/);
console.log(`  Coexistence OK  : #counter-value=${coexistCounter}, Stylo AOT cache hits=${coexistAotHits}`);
if (coexistCounter !== 'tick=1' || coexistAotHits < 100) {
  console.error('Dual-Path coexistence verification failed!');
  console.error(coexistRes.stdout);
  process.exit(1);
}
