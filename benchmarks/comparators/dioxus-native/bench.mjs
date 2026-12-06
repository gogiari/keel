#!/usr/bin/env node
/**
 * Standalone Release Benchmark Runner for Dioxus Native (Blitz) Comparator
 *
 * Builds (if needed or with --build) and benchmarks BOTH backends under identical
 * release conditions (n=20 timed runs after 1 warm-up):
 *   1. Default GPU backend: `gpu` -> `dioxus-native/vello-gpu` (anyrender_vello_gpu / WGPU Metal)
 *   2. CPU backend: `cpu-softbuffer` -> `dioxus-native/vello-cpu-softbuffer` (anyrender_vello_cpu + softbuffer)
 *
 * Usage:
 *   node benchmarks/comparators/dioxus-native/bench.mjs [--runs 20] [--build]
 */

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const projectDir = __dirname;
const resultsPath = path.join(projectDir, 'results.json');

const VIEWPORT = { width: 960, height: 680 };

function parseArgs(argv) {
  let runs = 20;
  let forceBuild = false;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--runs' && argv[i + 1]) {
      runs = Math.max(1, Number.parseInt(argv[++i], 10) || 20);
    } else if (a.startsWith('--runs=')) {
      runs = Math.max(1, Number.parseInt(a.slice('--runs='.length), 10) || 20);
    } else if (a === '--build') {
      forceBuild = true;
    }
  }
  return { runs, forceBuild };
}

const { runs: RUNS, forceBuild: FORCE_BUILD } = parseArgs(process.argv.slice(2));

function percentile(sorted, p) {
  if (!sorted.length) return null;
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100));
  return sorted[idx];
}

function summarize(values, includeSamples = true) {
  const clean = values.filter((v) => typeof v === 'number' && Number.isFinite(v));
  const sorted = [...clean].sort((a, b) => a - b);
  if (!sorted.length) {
    return { n: 0, p50: null, p95: null, min: null, max: null, mean: null };
  }
  const sum = sorted.reduce((acc, v) => acc + v, 0);
  const out = {
    n: sorted.length,
    p50: +percentile(sorted, 50).toFixed(3),
    p95: +percentile(sorted, 95).toFixed(3),
    min: +sorted[0].toFixed(3),
    max: +sorted[sorted.length - 1].toFixed(3),
    mean: +(sum / sorted.length).toFixed(3),
  };
  if (includeSamples) {
    out.samples = clean.map((v) => +v.toFixed(3));
  }
  return out;
}

function runOrDie(cmd, args, opts = {}) {
  const res = spawnSync(cmd, args, { cwd: projectDir, encoding: 'utf8', ...opts });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    const detail = [res.stdout, res.stderr].filter(Boolean).join('\n').trim();
    throw new Error(`Command failed (${res.status}): ${cmd} ${args.join(' ')}\n${detail}`);
  }
  return res;
}

/**
 * Measures RSS of a process AND its entire descendant process tree via `ps -eo pid=,ppid=,rss=`.
 * Matches scripts/bench-compare.mjs methodology.
 */
function measureProcessTreeRss(rootPid) {
  const res = spawnSync('ps', ['-eo', 'pid=,ppid=,rss='], { encoding: 'utf8' });
  if (res.status !== 0) return { mainMb: null, treeMb: null, processCount: 0, pids: [] };
  const childrenByParent = new Map();
  const rssByPid = new Map();
  for (const line of res.stdout.split('\n')) {
    const parts = line.trim().split(/\s+/);
    if (parts.length < 3) continue;
    const pid = Number(parts[0]);
    const ppid = Number(parts[1]);
    const rssKb = Number(parts[2]);
    if (!Number.isFinite(pid) || !Number.isFinite(ppid) || !Number.isFinite(rssKb)) continue;
    rssByPid.set(pid, rssKb);
    if (!childrenByParent.has(ppid)) childrenByParent.set(ppid, []);
    childrenByParent.get(ppid).push(pid);
  }
  if (!rssByPid.has(rootPid)) {
    return { mainMb: null, treeMb: null, processCount: 0, pids: [] };
  }
  const visited = [];
  const queue = [rootPid];
  const seen = new Set([rootPid]);
  while (queue.length) {
    const cur = queue.shift();
    visited.push(cur);
    for (const child of childrenByParent.get(cur) ?? []) {
      if (!seen.has(child)) {
        seen.add(child);
        queue.push(child);
      }
    }
  }
  const mainKb = rssByPid.get(rootPid) ?? 0;
  const treeKb = visited.reduce((acc, pid) => acc + (rssByPid.get(pid) ?? 0), 0);
  return {
    mainMb: mainKb / 1024,
    treeMb: treeKb / 1024,
    processCount: visited.length,
    pids: visited,
  };
}

async function killProcess(proc, timeoutMs = 3000) {
  if (!proc || proc.exitCode !== null || proc.killed) return;
  await new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    proc.once('exit', finish);
    try {
      proc.kill('SIGTERM');
    } catch {
      finish();
      return;
    }
    const timer = setTimeout(() => {
      try {
        proc.kill('SIGKILL');
      } catch {
        // ignore
      }
      setTimeout(finish, 200);
    }, timeoutMs);
  });
}

function readLockVersions() {
  const lockPath = path.join(projectDir, 'Cargo.lock');
  if (!fs.existsSync(lockPath)) return {};
  const text = fs.readFileSync(lockPath, 'utf8');
  const wanted = new Set([
    'dioxus-native',
    'dioxus-native-dom',
    'dioxus-vdom',
    'blitz-shell',
    'blitz-dom',
    'blitz-paint',
    'anyrender',
    'anyrender_vello_gpu',
    'anyrender_vello_cpu',
    'vello_gpu',
    'vello_cpu',
    'softbuffer_window_renderer',
    'wgpu',
    'winit',
    'stylo',
    'taffy',
    'parley',
  ]);
  const versions = {};
  const blocks = text.split('[[package]]');
  for (const block of blocks) {
    const nameMatch = block.match(/^name = "([^"]+)"/m);
    const verMatch = block.match(/^version = "([^"]+)"/m);
    if (nameMatch && verMatch && wanted.has(nameMatch[1])) {
      // Cargo.lock sorts multiple versions ascending; keeping the latest reflects the active vello-gpu dependency (e.g. wgpu 30.0.2).
      versions[nameMatch[1]] = verMatch[1];
    }
  }
  return versions;
}

function detectEnvironment() {
  const cpuModel = os.cpus()[0]?.model ?? 'unknown';
  const cpuCores = os.cpus().length;
  const memGb = +(os.totalmem() / 1024 ** 3).toFixed(1);
  let osVersion = `${os.platform()} ${os.release()}`;
  if (process.platform === 'darwin') {
    const pv = spawnSync('sw_vers', ['-productVersion'], { encoding: 'utf8' });
    if (pv.status === 0) osVersion = `macOS ${pv.stdout.trim()} (${os.arch()})`;
  }
  const rustc = spawnSync('rustc', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';
  const cargo = spawnSync('cargo', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';
  return {
    os: osVersion,
    cpu: `${cpuModel} (${cpuCores} cores)`,
    memoryGb: memGb,
    node: process.version,
    rustc,
    cargo,
  };
}

/**
 * Spawns binary and waits for a stdout line starting with `markerPrefix`.
 * Resolves `{ elapsedMs, payload, rss, proc }` BEFORE killing the process so caller can inspect/kill cleanly.
 */
function runUntilMarker(binPath, args, markerPrefix, timeoutMs = 20000) {
  return new Promise((resolve, reject) => {
    const t0 = performance.now();
    const proc = spawn(binPath, args, {
      cwd: projectDir,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdoutBuf = '';
    let stderrBuf = '';
    let settled = false;

    const timer = setTimeout(async () => {
      if (settled) return;
      settled = true;
      await killProcess(proc);
      reject(
        new Error(
          `Timed out waiting for ${markerPrefix} from ${path.basename(binPath)} ${args.join(' ')}\nstdout:\n${stdoutBuf}\nstderr:\n${stderrBuf}`,
        ),
      );
    }, timeoutMs);

    const finishOk = (payload) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      const elapsedMs = performance.now() - t0;
      const rss = measureProcessTreeRss(proc.pid);
      resolve({ elapsedMs, payload, rss, proc });
    };

    proc.stdout.on('data', (chunk) => {
      stdoutBuf += chunk.toString('utf8');
      const lines = stdoutBuf.split('\n');
      for (const line of lines) {
        if (line.startsWith(markerPrefix)) {
          const jsonStr = line.slice(markerPrefix.length).trim();
          try {
            const payload = JSON.parse(jsonStr);
            finishOk(payload);
            return;
          } catch (e) {
            if (!settled) {
              settled = true;
              clearTimeout(timer);
              reject(new Error(`Failed to parse ${markerPrefix}: ${e.message}\nLine: ${line}`));
            }
            return;
          }
        }
      }
    });

    proc.stderr.on('data', (chunk) => {
      stderrBuf += chunk.toString('utf8');
    });

    proc.once('exit', (code, signal) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(
          new Error(
            `${path.basename(binPath)} exited prematurely (code=${code}, signal=${signal}) before ${markerPrefix}\nstdout:\n${stdoutBuf}\nstderr:\n${stderrBuf}`,
          ),
        );
      }
    });
  });
}

async function benchBackend(spec) {
  console.log(`\n[dioxus-bench] === Backend: ${spec.id} (${spec.label}) ===`);

  if (FORCE_BUILD || !fs.existsSync(spec.binPath)) {
    console.log(`[dioxus-bench] Building ${spec.id}: ${spec.buildCmd}`);
    runOrDie('cargo', spec.cargoBuildArgs, { stdio: 'inherit' });
    fs.copyFileSync(path.join(projectDir, 'target/release/dioxus-native-bench'), spec.binPath);
  }

  const stat = fs.statSync(spec.binPath);
  const binaryBytes = stat.size;
  const binaryMb = +(binaryBytes / (1024 * 1024)).toFixed(2);
  console.log(`[dioxus-bench] Binary size: ${binaryMb} MB (${binaryBytes} bytes)`);

  // 1. Functional verification (--bench-clicks 2 --verify-all --exit-after-clicks)
  const verifyRes = await runUntilMarker(
    spec.binPath,
    ['--bench-clicks', '2', '--verify-all', '--exit-after-clicks'],
    'BENCH_VERIFY_ALL',
  );
  await killProcess(verifyRes.proc);
  if (!verifyRes.payload.verified_tab_switch || !verifyRes.payload.verified_add_row) {
    throw new Error(`Functional verification failed for ${spec.id}: ${JSON.stringify(verifyRes.payload)}`);
  }
  console.log(
    `[dioxus-bench] Functional verify OK: counter=${verifyRes.payload.counter}, status="${verifyRes.payload.status_line}"`,
  );

  // 2. Cold Start — Windowed / First Paint + Live RSS Idle (1 warm-up + RUNS timed)
  {
    const warm = await runUntilMarker(spec.binPath, ['--bench-cold'], 'BENCH_FIRST_PAINT');
    await killProcess(warm.proc);
  }

  const coldWallMs = [];
  const coldInternalMs = [];
  const firstRenderMs = [];
  const idleRssTreeMb = [];
  const idleRssMainMb = [];
  const idleProcCounts = [];
  let domNodes = null;
  let btnRect = null;
  let viewportPhysical = null;
  let scale = null;

  for (let i = 0; i < RUNS; i++) {
    const run = await runUntilMarker(spec.binPath, ['--bench-cold'], 'BENCH_FIRST_PAINT');
    await killProcess(run.proc);
    if (run.payload.counter !== 'Clicks: 0') {
      throw new Error(`Unexpected counter on first paint: ${run.payload.counter}`);
    }
    coldWallMs.push(run.elapsedMs);
    coldInternalMs.push(run.payload.first_paint_ms);
    firstRenderMs.push(run.payload.first_render_ms);
    idleRssTreeMb.push(run.rss.treeMb);
    idleRssMainMb.push(run.rss.mainMb);
    idleProcCounts.push(run.rss.processCount);
    domNodes = run.payload.dom_nodes;
    btnRect = run.payload.btn_increment_rect;
    viewportPhysical = run.payload.viewport_physical;
    scale = run.payload.scale;
  }

  // 3. Interaction Latency (1 warm-up click + RUNS timed clicks) + Live RSS After Clicks (1 warm-up + RUNS runs)
  {
    const warmClick = await runUntilMarker(spec.binPath, ['--bench-clicks', String(RUNS)], 'BENCH_CLICKS_DONE');
    await killProcess(warmClick.proc);
  }

  const afterClicksRssTreeMb = [];
  const afterClicksRssMainMb = [];
  const afterClicksProcCounts = [];

  let canonicalClicks = null;
  const pooledEventLoopMs = [];
  const pooledEngineWorkMs = [];
  const pooledDispatchPollMs = [];
  const pooledRedrawMs = [];
  const pooledRenderMs = [];

  for (let i = 0; i < RUNS; i++) {
    const run = await runUntilMarker(spec.binPath, ['--bench-clicks', String(RUNS)], 'BENCH_CLICKS_DONE');
    await killProcess(run.proc);
    const expectedCounter = `Clicks: ${RUNS + 1}`;
    if (run.payload.counter !== expectedCounter) {
      throw new Error(`Click verification failed on run ${i + 1}: expected ${expectedCounter}, got ${run.payload.counter}`);
    }
    afterClicksRssTreeMb.push(run.rss.treeMb);
    afterClicksRssMainMb.push(run.rss.mainMb);
    afterClicksProcCounts.push(run.rss.processCount);

    if (i === 0) {
      canonicalClicks = run.payload;
    }
    pooledEventLoopMs.push(...run.payload.event_loop_ms);
    pooledEngineWorkMs.push(...run.payload.engine_work_ms);
    pooledDispatchPollMs.push(...run.payload.dispatch_poll_ms);
    pooledRedrawMs.push(...run.payload.redraw_ms);
    pooledRenderMs.push(...run.payload.render_ms);
  }

  const coldSummary = summarize(coldWallMs);
  const idleRssSummary = summarize(idleRssTreeMb);
  const afterRssSummary = summarize(afterClicksRssTreeMb);
  const clickEventLoopSummary = summarize(canonicalClicks.event_loop_ms);
  const clickEngineSummary = summarize(canonicalClicks.engine_work_ms);
  const pooledEventLoopSummary = summarize(pooledEventLoopMs, false);
  const pooledEngineSummary = summarize(pooledEngineWorkMs, false);

  console.log(
    `[dioxus-bench] ${spec.id} results (n=${RUNS}):\n` +
      `  Binary (stripped): ${binaryMb} MB\n` +
      `  Cold Start (windowed wall): p50=${coldSummary.p50} / p95=${coldSummary.p95} / min=${coldSummary.min} ms\n` +
      `  Live RSS Idle (tree):       p50=${idleRssSummary.p50} / p95=${idleRssSummary.p95} MB (procs=${idleProcCounts[0]})\n` +
      `  Live RSS After Clicks:      p50=${afterRssSummary.p50} / p95=${afterRssSummary.p95} MB (procs=${afterClicksProcCounts[0]})\n` +
      `  Click Event-Loop (n=${RUNS}):    p50=${clickEventLoopSummary.p50} / p95=${clickEventLoopSummary.p95} / min=${clickEventLoopSummary.min} ms (pooled n=${pooledEventLoopSummary.n}: p50=${pooledEventLoopSummary.p50} / p95=${pooledEventLoopSummary.p95} ms)\n` +
      `  Click Engine-Work (n=${RUNS}):   p50=${clickEngineSummary.p50} / p95=${clickEngineSummary.p95} / min=${clickEngineSummary.min} ms (pooled n=${pooledEngineSummary.n}: p50=${pooledEngineSummary.p50} / p95=${pooledEngineSummary.p95} ms)`,
  );

  return {
    id: spec.id,
    label: spec.label,
    cargoFeatures: spec.cargoFeatures,
    dioxusNativeFeatures: spec.dioxusNativeFeatures,
    buildCommand: spec.buildCmd,
    runColdCommand: `${spec.relBin} --bench-cold`,
    runClicksCommand: `${spec.relBin} --bench-clicks ${RUNS}`,
    binary: {
      path: spec.relBin,
      bytes: binaryBytes,
      mb: binaryMb,
    },
    domNodes,
    viewportPhysical,
    scale,
    btnIncrementRect: btnRect,
    functionalVerify: verifyRes.payload,
    coldStartWindowedWallMs: coldSummary,
    coldStartInternalFirstPaintMs: summarize(coldInternalMs),
    firstRenderMs: summarize(firstRenderMs),
    liveRssIdleMb: {
      ...idleRssSummary,
      mainOnly: summarize(idleRssMainMb, false),
      processCount: Math.max(...idleProcCounts),
    },
    liveRssAfterClicksMb: {
      ...afterRssSummary,
      mainOnly: summarize(afterClicksRssMainMb, false),
      processCount: Math.max(...afterClicksProcCounts),
    },
    interactionEventLoopMs: clickEventLoopSummary,
    interactionEngineWorkMs: clickEngineSummary,
    interactionBreakdown: {
      dispatchPollMs: summarize(canonicalClicks.dispatch_poll_ms),
      redrawMs: summarize(canonicalClicks.redraw_ms),
      renderMs: summarize(canonicalClicks.render_ms),
    },
    interactionPooledAcrossRuns: {
      runs: RUNS,
      clicksPerRun: RUNS,
      eventLoopMs: pooledEventLoopSummary,
      engineWorkMs: pooledEngineSummary,
      dispatchPollMs: summarize(pooledDispatchPollMs, false),
      redrawMs: summarize(pooledRedrawMs, false),
      renderMs: summarize(pooledRenderMs, false),
    },
  };
}

async function main() {
  const baseFeatures = [
    'prelude',
    'accessibility',
    'net',
    'html',
    'svg',
    'system-fonts',
    'file-dialog',
    'woff',
    'text-transform-icu',
    'apple-font-embolden',
  ];

  const backends = [
    {
      id: 'vello-gpu',
      label: 'Dioxus Native (Blitz + vello-gpu / WGPU Metal)',
      cargoFeatures: 'default (gpu -> dioxus-native/vello-gpu)',
      dioxusNativeFeatures: [...baseFeatures, 'vello-gpu'],
      cargoBuildArgs: ['build', '--release'],
      buildCmd: 'cargo build --release',
      binPath: path.join(projectDir, 'target/release/dioxus-native-bench-gpu'),
      relBin: 'benchmarks/comparators/dioxus-native/target/release/dioxus-native-bench-gpu',
    },
    {
      id: 'vello-cpu-softbuffer',
      label: 'Dioxus Native (Blitz + vello-cpu-softbuffer / CPU)',
      cargoFeatures: '--no-default-features --features cpu-softbuffer (dioxus-native/vello-cpu-softbuffer)',
      dioxusNativeFeatures: [...baseFeatures, 'vello-cpu-softbuffer'],
      cargoBuildArgs: ['build', '--release', '--no-default-features', '--features', 'cpu-softbuffer'],
      buildCmd: 'cargo build --release --no-default-features --features cpu-softbuffer',
      binPath: path.join(projectDir, 'target/release/dioxus-native-bench-cpu'),
      relBin: 'benchmarks/comparators/dioxus-native/target/release/dioxus-native-bench-cpu',
    },
  ];

  const env = detectEnvironment();
  const crates = readLockVersions();

  const backendResults = {};
  for (const spec of backends) {
    backendResults[spec.id] = await benchBackend(spec);
  }

  const report = {
    comparator: 'dioxus-native',
    timestamp: new Date().toISOString(),
    environment: env,
    methodology: {
      runs: RUNS,
      warmup: 1,
      viewport: VIEWPORT,
      profile: 'release (opt-level=3, lto=thin, strip=true)',
      rssMethod: 'Live process tree via `ps -eo pid=,ppid=,rss=` (main + all descendants)',
      coldStartMethod:
        'Node spawn -> stdout BENCH_FIRST_PAINT emitted immediately after WindowRenderer::render completes frame 1 with verified #counter-value == "Clicks: 0"',
      interactionMethod:
        '1 warm-up click + 20 timed clicks dispatching real Blitz UiEvent PointerMove + PointerDown + PointerUp at #btn-increment center -> Dioxus Signal -> VDom diff/patch -> Stylo restyle -> Taffy layout -> Parley text -> paint_scene -> WindowRenderer::render; verified #counter-value reaches "Clicks: 21"',
    },
    crates,
    backends: backendResults,
  };

  fs.writeFileSync(resultsPath, JSON.stringify(report, null, 2) + '\n');
  console.log(`\n[dioxus-bench] Saved raw results to ${resultsPath}`);
}

main().catch((err) => {
  console.error('[dioxus-bench] FAILED:', err);
  process.exit(1);
});
