#!/usr/bin/env node
/**
 * Standalone GPUI Comparative Benchmark Runner (n=20, 1 warm-up, stripped release)
 *
 * Mirrors the exact measurement methodology of `scripts/bench-compare.mjs`:
 *   1. Binary size on disk (stripped release)
 *   2. Cold Start — Windowed / First Paint:
 *      - Live windowed TCP control server (`--control-port`, polling until `frames >= 1 && counterText === "Clicks: 0"`, apples-to-apples with Keel/Webviewless)
 *      - Direct first-frame exit (`--exit-after-first-frame`, zero TCP polling overhead + internal `firstFrameMs`)
 *   3. Live RSS — Process Tree (`ps -eo pid=,ppid=,rss=`, idle after first paint across n=20 runs + live after 21 clicks)
 *   4. Interaction Latency (1 warm-up + n=20 timed clicks, verifying every increment up to `Clicks: 21`):
 *      - Engine internal (`--bench-clicks 20`: `clickToSceneMs` = dispatch→state→render→layout→paint, `clickToPresentMs` = dispatch→Metal present)
 *      - End-to-End IPC (`--control-port`: TCP click RPC + wait for next presented frame, apples-to-apples with Keel DevTools TCP)
 *
 * Usage:
 *   node benchmarks/comparators/gpui/bench.mjs [--runs 20] [--out benchmarks/comparators/gpui/results.json]
 */

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const gpuiDir = __dirname;
const binPath = path.join(gpuiDir, 'target/release/keel-bench-gpui');
const VIEWPORT = { width: 960, height: 680 };

function parseArgs(argv) {
  let runs = 20;
  let outPath = path.join(gpuiDir, 'results.json');
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--runs' && argv[i + 1]) {
      runs = Math.max(1, Number.parseInt(argv[++i], 10) || 20);
    } else if (a.startsWith('--runs=')) {
      runs = Math.max(1, Number.parseInt(a.slice('--runs='.length), 10) || 20);
    } else if (a === '--out' && argv[i + 1]) {
      outPath = path.resolve(argv[++i]);
    } else if (a.startsWith('--out=')) {
      outPath = path.resolve(a.slice('--out='.length));
    }
  }
  return { runs, outPath };
}

const { runs: RUNS, outPath: OUT_PATH } = parseArgs(process.argv.slice(2));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function percentile(sorted, p) {
  if (!sorted.length) return null;
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100));
  return sorted[idx];
}

function summarize(values) {
  const clean = values
    .filter((v) => typeof v === 'number' && Number.isFinite(v))
    .sort((a, b) => a - b);
  if (!clean.length) return { n: 0, p50: null, p95: null, min: null, max: null, mean: null };
  const sum = clean.reduce((acc, v) => acc + v, 0);
  return {
    n: clean.length,
    p50: +percentile(clean, 50).toFixed(3),
    p95: +percentile(clean, 95).toFixed(3),
    min: +clean[0].toFixed(3),
    max: +clean[clean.length - 1].toFixed(3),
    mean: +(sum / clean.length).toFixed(3),
  };
}

function runOrDie(cmd, args, opts = {}) {
  const res = spawnSync(cmd, args, { cwd: gpuiDir, encoding: 'utf8', ...opts });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    const detail = [res.stdout, res.stderr].filter(Boolean).join('\n').trim();
    throw new Error(`Command failed (${res.status}): ${cmd} ${args.join(' ')}\n${detail}`);
  }
  return res;
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

function ctrlRequest(port, payload, timeoutMs = 15000) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ host: '127.0.0.1', port }, () => {
      socket.write(JSON.stringify(payload) + '\n');
    });
    let buf = '';
    const timer = setTimeout(() => {
      socket.destroy();
      reject(new Error(`control timeout (${payload.cmd} on port ${port})`));
    }, timeoutMs);
    socket.on('data', (d) => {
      buf += d;
      const nl = buf.indexOf('\n');
      if (nl >= 0) {
        clearTimeout(timer);
        socket.end();
        try {
          resolve(JSON.parse(buf.slice(0, nl)));
        } catch (e) {
          reject(e);
        }
      }
    });
    socket.on('error', (e) => {
      clearTimeout(timer);
      reject(e);
    });
  });
}

async function waitFor(fn, timeoutMs = 15000, intervalMs = 5, label = 'condition') {
  const t0 = performance.now();
  let lastErr = null;
  for (;;) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (e) {
      lastErr = e;
    }
    if (performance.now() - t0 > timeoutMs) {
      throw new Error(`Timed out waiting for ${label}${lastErr ? `: ${lastErr.message}` : ''}`);
    }
    await sleep(intervalMs);
  }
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
      } catch { /* ignore */ }
      setTimeout(finish, 200);
    }, timeoutMs);
  });
}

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

function parseMaxRssMb(stderr) {
  const m = stderr.match(/(\d+)\s+maximum resident set size/i);
  if (!m) return NaN;
  const val = Number(m[1]);
  // macOS `/usr/bin/time -l` reports bytes
  return process.platform === 'darwin' ? val / (1024 * 1024) : val / 1024;
}

function parseLastJsonLine(stdout) {
  const lines = stdout
    .split('\n')
    .map((l) => l.trim())
    .filter((l) => l.startsWith('{') && l.endsWith('}'));
  if (!lines.length) throw new Error(`No JSON output found in stdout:\n${stdout}`);
  return JSON.parse(lines[lines.length - 1]);
}

function collectEnv() {
  const rustc = spawnSync('rustc', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';
  const swVers =
    process.platform === 'darwin'
      ? spawnSync('sw_vers', ['-productVersion'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown'
      : os.release();
  const cpus = os.cpus();
  return {
    timestamp: new Date().toISOString(),
    os: `${process.platform === 'darwin' ? 'macOS' : process.platform} ${swVers} (${os.arch()})`,
    cpu: `${cpus[0]?.model ?? 'unknown'} (${cpus.length} cores)`,
    ramGb: +(os.totalmem() / 1024 ** 3).toFixed(1),
    rustc,
    node: process.version,
    gpuiCrate: 'gpui 0.2.2 (default-features = false, macOS Metal + CoreText)',
    viewport: VIEWPORT,
    runs: RUNS,
    warmup: 1,
  };
}

async function main() {
  if (!fs.existsSync(binPath)) {
    throw new Error(`Release binary not found at ${binPath}. Run 'cargo build --release' in ${gpuiDir}.`);
  }

  const stat = fs.statSync(binPath);
  const binaryBytes = stat.size;
  const binaryMb = +(binaryBytes / (1024 * 1024)).toFixed(3);
  const env = collectEnv();

  console.log(`[bench-gpui] Binary: ${binPath} (${binaryMb} MB)`);

  // 0. Functional verification of ALL interactions (tab switch, increment, add row)
  console.log('[bench-gpui] Verifying tabs, counter increment, and dynamic row append...');
  const verifyRes = runOrDie(binPath, ['--verify-all']);
  const verifyJson = parseLastJsonLine(verifyRes.stdout);
  if (!verifyJson.ok) {
    throw new Error(`GPUI --verify-all failed: ${JSON.stringify(verifyJson)}`);
  }
  console.log(`  -> Verified: ${verifyJson.statusLine}`);

  // 1. Cold Start — Direct First Paint (`--exit-after-first-frame`, 1 warm-up + RUNS)
  console.log(`[bench-gpui] [1/4] Cold Start (direct --exit-after-first-frame, n=${RUNS})...`);
  const directArgs = [
    '--width', String(VIEWPORT.width),
    '--height', String(VIEWPORT.height),
    '--exit-after-first-frame',
  ];
  const warmDirect = parseLastJsonLine(runOrDie(binPath, directArgs).stdout);
  if (warmDirect.counterText !== 'Clicks: 0' || !warmDirect.incrementRect) {
    throw new Error(`Warmup first frame failed: ${JSON.stringify(warmDirect)}`);
  }

  const directWallMs = [];
  const directInternalMs = [];
  const directMaxRssMb = [];
  for (let i = 0; i < RUNS; i++) {
    const t0 = performance.now();
    const res = runOrDie('/usr/bin/time', ['-l', binPath, ...directArgs]);
    const elapsed = performance.now() - t0;
    const payload = parseLastJsonLine(res.stdout);
    if (payload.counterText !== 'Clicks: 0') {
      throw new Error(`Unexpected initial counter on run ${i + 1}: ${payload.counterText}`);
    }
    directWallMs.push(elapsed);
    directInternalMs.push(payload.firstFrameMs);
    directMaxRssMb.push(parseMaxRssMb(res.stderr));
  }

  // 2. Cold Start — Live Windowed + Control TCP + Live Process-Tree RSS (1 warm-up + RUNS)
  //    Directly mirrors Keel/Webviewless windowed measurement in scripts/bench-compare.mjs
  console.log(`[bench-gpui] [2/4] Cold Start & Live Idle RSS (windowed --control-port, n=${RUNS})...`);
  const windowedWallMs = [];
  const windowedInternalMs = [];
  const liveIdleRssTreeMb = [];
  const liveIdleRssMainMb = [];
  const liveAfterClicksRssTreeMb = [];
  const liveProcessCounts = [];

  const runWindowedOnce = async (record) => {
    const port = await getFreePort();
    const t0 = performance.now();
    const proc = spawn(
      binPath,
      [
        '--width', String(VIEWPORT.width),
        '--height', String(VIEWPORT.height),
        '--title', 'GPUI Bench Compare',
        '--control-port', String(port),
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    );
    let stderr = '';
    proc.stderr.on('data', (d) => { stderr += d; });
    try {
      const ready = await waitFor(
        async () => {
          const s = await ctrlRequest(port, { cmd: 'stats' }, 2000);
          if (!s.ok || (s.frames ?? 0) < 1) return null;
          if (s.counterText !== 'Clicks: 0' || !s.incrementRect) return null;
          return s;
        },
        15000,
        5,
        'GPUI windowed first frame',
      );
      const elapsed = performance.now() - t0;
      const idleTreeRss = measureProcessTreeRss(proc.pid);

      // Perform 5 verified clicks so after-clicks RSS also has an n=20 p50/p95 distribution
      const r = ready.incrementRect;
      const cx = r.x + r.w * 0.5;
      const cy = r.y + r.h * 0.5;
      let prevFrames = ready.frames;
      for (let c = 1; c <= 5; c++) {
        const res = await ctrlRequest(port, { cmd: 'click', x: cx, y: cy }, 2000);
        if (!res.ok) throw new Error(`click ${c} failed in RSS pass: ${JSON.stringify(res)}`);
        const st = await waitFor(
          async () => {
            const s = await ctrlRequest(port, { cmd: 'stats' }, 2000);
            return s.frames > prevFrames && s.counterText === `Clicks: ${c}` ? s : null;
          },
          5000,
          2,
          `GPUI RSS pass click ${c}`,
        );
        prevFrames = st.frames;
      }
      const afterClicksTreeRss = measureProcessTreeRss(proc.pid);

      if (record) {
        windowedWallMs.push(elapsed);
        if (typeof ready.firstFrameMs === 'number') windowedInternalMs.push(ready.firstFrameMs);
        liveIdleRssTreeMb.push(idleTreeRss.treeMb);
        liveIdleRssMainMb.push(idleTreeRss.mainMb);
        liveAfterClicksRssTreeMb.push(afterClicksTreeRss.treeMb);
        liveProcessCounts.push(idleTreeRss.processCount);
      }
      try {
        await ctrlRequest(port, { cmd: 'quit' }, 1000);
      } catch { /* ignore */ }
    } catch (e) {
      throw new Error(`GPUI windowed boot failed: ${e.message}\n${stderr}`);
    } finally {
      await killProcess(proc);
    }
  };

  await runWindowedOnce(false); // 1 warm-up
  for (let i = 0; i < RUNS; i++) {
    await runWindowedOnce(true);
  }

  // 3. Engine-Internal Interaction Latency (`--bench-clicks RUNS`, 1 warm-up click + RUNS timed clicks)
  console.log(`[bench-gpui] [3/4] Engine-Internal Click Latency (--bench-clicks ${RUNS}, 1 warm-up)...`);
  // Run 1 warm-up invocation first, then timed invocation
  runOrDie(binPath, ['--bench-clicks', '3', '--warmup-clicks', '1']);
  const internalRes = runOrDie(binPath, [
    '--width', String(VIEWPORT.width),
    '--height', String(VIEWPORT.height),
    '--warmup-clicks', '1',
    '--bench-clicks', String(RUNS),
  ]);
  const internalJson = parseLastJsonLine(internalRes.stdout);
  const expectedFinal = `Clicks: ${RUNS + 1}`;
  if (internalJson.verifiedCounterAfter !== expectedFinal) {
    throw new Error(
      `Engine-internal click verification failed: expected "${expectedFinal}", got "${internalJson.verifiedCounterAfter}"`,
    );
  }

  // 4. End-to-End IPC Click Roundtrip + Post-Click Live RSS (1 warm-up + RUNS timed clicks)
  //    Directly mirrors Keel DevTools TCP click roundtrip in scripts/bench-compare.mjs
  console.log(`[bench-gpui] [4/4] End-to-End IPC Click Roundtrip + Post-Click RSS (n=${RUNS})...`);
  const ipcPort = await getFreePort();
  const ipcProc = spawn(
    binPath,
    [
      '--width', String(VIEWPORT.width),
      '--height', String(VIEWPORT.height),
      '--title', 'GPUI Bench Interaction',
      '--control-port', String(ipcPort),
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );
  let ipcErr = '';
  ipcProc.stderr.on('data', (d) => { ipcErr += d; });

  const ipcRpcOnlyMs = [];
  const ipcRoundtripMs = [];
  const ipcSceneMs = [];
  const ipcPresentMs = [];
  let rssBeforeClicks = null;
  let rssAfterClicks = null;
  let ipcVerifiedCounter = null;
  let ipcVerifiedStatus = null;

  try {
    const ready = await waitFor(
      async () => {
        const s = await ctrlRequest(ipcPort, { cmd: 'stats' }, 2000);
        if (!s.ok || (s.frames ?? 0) < 1 || s.counterText !== 'Clicks: 0' || !s.incrementRect) {
          return null;
        }
        return s;
      },
      15000,
      5,
      'GPUI IPC session ready',
    );
    rssBeforeClicks = measureProcessTreeRss(ipcProc.pid);
    const r = ready.incrementRect;
    const clickX = r.x + r.w * 0.5;
    const clickY = r.y + r.h * 0.5;

    // 1 warm-up click
    const warmFramesBefore = ready.frames;
    const warmClick = await ctrlRequest(ipcPort, { cmd: 'click', x: clickX, y: clickY });
    if (!warmClick.ok) throw new Error(`GPUI warmup click failed: ${JSON.stringify(warmClick)}`);
    await waitFor(
      async () => {
        const s = await ctrlRequest(ipcPort, { cmd: 'stats' });
        return s.frames > warmFramesBefore && s.counterText === 'Clicks: 1' ? s : null;
      },
      5000,
      2,
      'GPUI warmup click frame',
    );

    // RUNS timed clicks
    for (let i = 0; i < RUNS; i++) {
      const expected = `Clicks: ${i + 2}`;
      const framesBefore = (await ctrlRequest(ipcPort, { cmd: 'stats' })).frames;
      const t0 = performance.now();
      const clickRes = await ctrlRequest(ipcPort, { cmd: 'click', x: clickX, y: clickY });
      const rpcElapsed = performance.now() - t0;
      if (!clickRes.ok) throw new Error(`GPUI click ${i + 1} failed: ${JSON.stringify(clickRes)}`);
      ipcRpcOnlyMs.push(rpcElapsed);

      const afterFrame = await waitFor(
        async () => {
          const s = await ctrlRequest(ipcPort, { cmd: 'stats' });
          return s.frames > framesBefore ? s : null;
        },
        5000,
        1,
        `GPUI frame after click ${i + 1}`,
      );
      ipcRoundtripMs.push(performance.now() - t0);
      if (typeof afterFrame.lastFrameSceneMs === 'number') {
        ipcSceneMs.push(afterFrame.lastFrameSceneMs);
      }
      if (typeof afterFrame.lastFramePresentMs === 'number') {
        ipcPresentMs.push(afterFrame.lastFramePresentMs);
      }
      if (afterFrame.counterText !== expected) {
        throw new Error(
          `GPUI counter mismatch on click ${i + 1}: expected "${expected}", got "${afterFrame.counterText}"`,
        );
      }
      ipcVerifiedCounter = afterFrame.counterText;
      ipcVerifiedStatus = afterFrame.statusLine;
    }

    rssAfterClicks = measureProcessTreeRss(ipcProc.pid);
    try {
      await ctrlRequest(ipcPort, { cmd: 'quit' }, 1000);
    } catch { /* ignore */ }
  } catch (e) {
    throw new Error(`GPUI IPC click benchmark failed: ${e.message}\n${ipcErr}`);
  } finally {
    await killProcess(ipcProc);
  }

  // Also sample live post-click RSS across RUNS independent short sessions (5 clicks each) or report both idle n=20 and post-21-clicks RSS
  const results = {
    comparator: 'gpui',
    env,
    binary: {
      path: 'benchmarks/comparators/gpui/target/release/keel-bench-gpui',
      bytes: binaryBytes,
      mb: binaryMb,
      stripped: true,
      profile: { optLevel: 3, lto: 'thin', strip: true, codegenUnits: 1 },
    },
    verification: {
      verifyAll: verifyJson,
      internalClickCounterAfter: internalJson.verifiedCounterAfter,
      ipcClickCounterAfter: ipcVerifiedCounter,
      ipcStatusAfter: ipcVerifiedStatus,
    },
    coldStart: {
      windowedE2eWallMs: summarize(windowedWallMs),
      windowedInternalFirstFrameMs: summarize(windowedInternalMs),
      directExitWallMs: summarize(directWallMs),
      directInternalFirstFrameMs: summarize(directInternalMs),
      raw: {
        windowedWallMs,
        windowedInternalMs,
        directWallMs,
        directInternalMs,
      },
    },
    memoryRssMb: {
      liveIdleProcessTree: summarize(liveIdleRssTreeMb),
      liveIdleMainOnly: summarize(liveIdleRssMainMb),
      liveAfter5ClicksProcessTree: summarize(liveAfterClicksRssTreeMb),
      directExitMaxRss: summarize(directMaxRssMb),
      liveProcessCount: summarize(liveProcessCounts),
      sessionBeforeClicksMb: rssBeforeClicks?.treeMb ? +rssBeforeClicks.treeMb.toFixed(3) : null,
      sessionAfter21ClicksMb: rssAfterClicks?.treeMb ? +rssAfterClicks.treeMb.toFixed(3) : null,
      sessionAfter21ClicksProcessCount: rssAfterClicks?.processCount ?? null,
      raw: {
        liveIdleRssTreeMb,
        liveAfterClicksRssTreeMb,
        directMaxRssMb,
      },
    },
    interactionMs: {
      engineClickToScene: summarize(internalJson.clickToSceneMs),
      engineClickToPresent: summarize(internalJson.clickToPresentMs),
      ipcClickToNextFrame: summarize(ipcRoundtripMs),
      ipcRpcOnly: summarize(ipcRpcOnlyMs),
      ipcInternalScene: summarize(ipcSceneMs),
      ipcInternalPresent: summarize(ipcPresentMs),
      raw: {
        engineClickToSceneMs: internalJson.clickToSceneMs,
        engineClickToPresentMs: internalJson.clickToPresentMs,
        ipcRoundtripMs,
        ipcRpcOnlyMs,
      },
    },
  };

  fs.writeFileSync(OUT_PATH, JSON.stringify(results, null, 2) + '\n');

  console.log('\n=== GPUI Comparative Benchmark Summary (n=' + RUNS + ', stripped release) ===');
  console.log(`Binary size (stripped):          ${results.binary.mb.toFixed(2)} MB (${results.binary.bytes} bytes)`);
  console.log(
    `Cold Start — Windowed (TCP e2e): p50=${results.coldStart.windowedE2eWallMs.p50.toFixed(2)} / p95=${results.coldStart.windowedE2eWallMs.p95.toFixed(2)} / min=${results.coldStart.windowedE2eWallMs.min.toFixed(2)} ms`,
  );
  console.log(
    `Cold Start — Direct exit wall:   p50=${results.coldStart.directExitWallMs.p50.toFixed(2)} / p95=${results.coldStart.directExitWallMs.p95.toFixed(2)} / min=${results.coldStart.directExitWallMs.min.toFixed(2)} ms (internal p50=${results.coldStart.directInternalFirstFrameMs.p50.toFixed(2)} ms)`,
  );
  console.log(
    `Live RSS — Idle (tree):          p50=${results.memoryRssMb.liveIdleProcessTree.p50.toFixed(1)} / p95=${results.memoryRssMb.liveIdleProcessTree.p95.toFixed(1)} MB (${results.memoryRssMb.liveProcessCount.p50} proc)`,
  );
  console.log(
    `Live RSS — After 5 clicks (n=${RUNS}): p50=${results.memoryRssMb.liveAfter5ClicksProcessTree.p50.toFixed(1)} / p95=${results.memoryRssMb.liveAfter5ClicksProcessTree.p95.toFixed(1)} MB`,
  );
  console.log(
    `Live RSS — After 21 clicks:      ${results.memoryRssMb.sessionAfter21ClicksMb?.toFixed(1)} MB (before: ${results.memoryRssMb.sessionBeforeClicksMb?.toFixed(1)} MB)`,
  );
  console.log(
    `Max RSS — Direct exit (/time):   p50=${results.memoryRssMb.directExitMaxRss.p50.toFixed(1)} / p95=${results.memoryRssMb.directExitMaxRss.p95.toFixed(1)} MB`,
  );
  console.log(
    `Click — Engine (click→scene):    p50=${results.interactionMs.engineClickToScene.p50.toFixed(3)} / p95=${results.interactionMs.engineClickToScene.p95.toFixed(3)} / min=${results.interactionMs.engineClickToScene.min.toFixed(3)} ms`,
  );
  console.log(
    `Click — Engine (click→present):  p50=${results.interactionMs.engineClickToPresent.p50.toFixed(3)} / p95=${results.interactionMs.engineClickToPresent.p95.toFixed(3)} / min=${results.interactionMs.engineClickToPresent.min.toFixed(3)} ms`,
  );
  console.log(
    `Click — IPC (click→next frame):  p50=${results.interactionMs.ipcClickToNextFrame.p50.toFixed(2)} / p95=${results.interactionMs.ipcClickToNextFrame.p95.toFixed(2)} / min=${results.interactionMs.ipcClickToNextFrame.min.toFixed(2)} ms (RPC p50=${results.interactionMs.ipcRpcOnly.p50.toFixed(2)} ms)`,
  );
  console.log(`Saved JSON: ${OUT_PATH}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
