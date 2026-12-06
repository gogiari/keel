#!/usr/bin/env node
/**
 * Standalone Tauri v2 Comparative Benchmark Runner
 *
 * Measures `benchmarks/comparators/tauri` (release build, WKWebView on macOS)
 * wrapping the byte-identical React 18 production bundle from `examples/bench-compare`:
 *   1. Binary size (stripped release) & macOS `.app` bundle size on disk
 *   2. Cold Start — Windowed / First Paint (e2e wall ms, p50 / p95 / min, n=20, 1 warm-up)
 *   3. Live RSS — BOTH Tauri main process AND associated macOS WKWebView XPC helpers
 *      (`com.apple.WebKit.WebContent`, `Networking`, `GPU`) attributed via pre/post PID delta,
 *      `lsappinfo` host-name check, and post-exit reaping verification.
 *   4. Interaction latency (1 warm-up + n=20):
 *      - In-page `click -> rAF` (apples-to-apples with Chrome `inPageClickToRafMs`)
 *      - In-page `click -> React commit + forced layout` (apples-to-apples with Chrome)
 *      - Host Rust IPC `eval(click) -> rAF -> invoke ack` (Rust monotonic Instant, apples-to-apples with CDP/DevTools IPC)
 *
 * Usage:
 *   node benchmarks/comparators/tauri/bench-tauri.mjs [--runs 20] [--build] [--out benchmarks/comparators/tauri/results.json]
 */

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../../..');
const srcTauriDir = path.join(__dirname, 'src-tauri');
const distDir = path.join(__dirname, 'dist');
const rawBinaryPath = path.join(srcTauriDir, 'target/release/tauri-bench-compare');
const appBundleDir = path.join(srcTauriDir, 'target/release/bundle/macos/Tauri Bench Compare.app');
const appBinaryPath = path.join(appBundleDir, 'Contents/MacOS/tauri-bench-compare');

const VIEWPORT = { width: 960, height: 680 };
const PRODUCT_NAME = 'Tauri Bench Compare';

function parseArgs(argv) {
  let runs = 20;
  let forceBuild = false;
  let outPath = path.join(__dirname, 'results.json');
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--runs' && argv[i + 1]) {
      runs = Math.max(1, Number.parseInt(argv[++i], 10) || 20);
    } else if (a.startsWith('--runs=')) {
      runs = Math.max(1, Number.parseInt(a.slice('--runs='.length), 10) || 20);
    } else if (a === '--build') {
      forceBuild = true;
    } else if (a === '--out' && argv[i + 1]) {
      outPath = path.resolve(process.cwd(), argv[++i]);
    } else if (a.startsWith('--out=')) {
      outPath = path.resolve(process.cwd(), a.slice('--out='.length));
    } else if (a === '-h' || a === '--help') {
      console.log(
        'Usage: node benchmarks/comparators/tauri/bench-tauri.mjs [--runs <N>] [--build] [--out <path>]',
      );
      process.exit(0);
    }
  }
  return { runs, forceBuild, outPath };
}

const { runs: RUNS, forceBuild: FORCE_BUILD, outPath: OUT_PATH } = parseArgs(process.argv.slice(2));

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
  const res = spawnSync(cmd, args, { encoding: 'utf8', ...opts });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    const detail = [res.stdout, res.stderr].filter(Boolean).join('\n').trim();
    throw new Error(`Command failed (${res.status}): ${cmd} ${args.join(' ')}\n${detail}`);
  }
  return res;
}

function fileSizeMb(p) {
  if (!fs.existsSync(p)) return null;
  return fs.statSync(p).size / (1024 * 1024);
}

function dirSizeMb(p) {
  if (!fs.existsSync(p)) return null;
  const r = spawnSync('du', ['-sk', p], { encoding: 'utf8' });
  if (r.status !== 0) return null;
  const kb = Number(r.stdout.trim().split(/\s+/)[0]);
  return Number.isFinite(kb) ? kb / 1024 : null;
}

function sha256File(p) {
  return crypto.createHash('sha256').update(fs.readFileSync(p)).digest('hex');
}

function detectTauriCrateVersion() {
  const lockPath = path.join(srcTauriDir, 'Cargo.lock');
  if (!fs.existsSync(lockPath)) return '2.x';
  const text = fs.readFileSync(lockPath, 'utf8');
  const m = text.match(/\[\[package\]\]\s+name = "tauri"\s+version = "([^"]+)"/);
  return m ? m[1] : '2.x';
}

function detectWryCrateVersion() {
  const lockPath = path.join(srcTauriDir, 'Cargo.lock');
  if (!fs.existsSync(lockPath)) return null;
  const text = fs.readFileSync(lockPath, 'utf8');
  const m = text.match(/\[\[package\]\]\s+name = "wry"\s+version = "([^"]+)"/);
  return m ? m[1] : null;
}

/**
 * Assembles a standard macOS `.app` bundle from the compiled release binary so we measure
 * BOTH the stripped Mach-O binary size and the `.app` bundle size on disk, and so macOS
 * LaunchServices attributes WKWebView XPC helpers to `"Tauri Bench Compare"`.
 */
function assembleMacAppBundle() {
  if (process.platform !== 'darwin') return;
  const contentsDir = path.join(appBundleDir, 'Contents');
  const macOsDir = path.join(contentsDir, 'MacOS');
  const resourcesDir = path.join(contentsDir, 'Resources');

  fs.rmSync(appBundleDir, { recursive: true, force: true });
  fs.mkdirSync(macOsDir, { recursive: true });
  fs.mkdirSync(resourcesDir, { recursive: true });

  fs.copyFileSync(rawBinaryPath, appBinaryPath);
  fs.chmodSync(appBinaryPath, 0o755);

  const iconSrc = path.join(srcTauriDir, 'icons/icon.png');
  if (fs.existsSync(iconSrc)) {
    fs.copyFileSync(iconSrc, path.join(resourcesDir, 'icon.png'));
  }

  const infoPlist = `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>English</string>
  <key>CFBundleDisplayName</key>
  <string>${PRODUCT_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>tauri-bench-compare</string>
  <key>CFBundleIdentifier</key>
  <string>dev.keel.bench-tauri</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${PRODUCT_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
  <key>CSResourcesFileMapped</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>LSRequiresCarbon</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
`;
  fs.writeFileSync(path.join(contentsDir, 'Info.plist'), infoPlist);
}

function ensureBuilt() {
  if (FORCE_BUILD || !fs.existsSync(path.join(distDir, 'bundle.js'))) {
    console.log('[bench-tauri] Building byte-identical React 18 frontend bundle...');
    runOrDie(process.execPath, [path.join(__dirname, 'build-frontend.mjs')], {
      cwd: repoRoot,
      stdio: 'inherit',
    });
  }
  if (FORCE_BUILD || !fs.existsSync(rawBinaryPath)) {
    console.log('[bench-tauri] Building Tauri v2 release binary...');
    runOrDie(
      'cargo',
      ['build', '--release', '--manifest-path', path.join(srcTauriDir, 'Cargo.toml')],
      { cwd: repoRoot, stdio: 'inherit' },
    );
  }
  assembleMacAppBundle();
}

// ---------------------------------------------------------------------------
// Process tree & macOS WKWebView XPC helper attribution
// ---------------------------------------------------------------------------
function listAllProcesses() {
  const res = spawnSync('ps', ['-eo', 'pid=,ppid=,rss=,command='], { encoding: 'utf8' });
  if (res.status !== 0) return [];
  const rows = [];
  for (const line of res.stdout.split('\n')) {
    const m = line.trim().match(/^(\d+)\s+(\d+)\s+(\d+)\s+(.+)$/);
    if (!m) continue;
    rows.push({
      pid: Number(m[1]),
      ppid: Number(m[2]),
      rssKb: Number(m[3]),
      command: m[4],
    });
  }
  return rows;
}

function classifyWebKitRole(command) {
  if (command.includes('com.apple.WebKit.WebContent')) return 'WebContent';
  if (command.includes('com.apple.WebKit.Networking')) return 'Networking';
  if (command.includes('com.apple.WebKit.GPU')) return 'GPU';
  if (command.includes('com.apple.WebKit.')) return 'OtherWebKit';
  return null;
}

function listWebKitProcesses(allProcs = listAllProcesses()) {
  const map = new Map();
  for (const p of allProcs) {
    const role = classifyWebKitRole(p.command);
    if (role) {
      map.set(p.pid, { ...p, role });
    }
  }
  return map;
}

function queryLsappinfoName(pid) {
  if (process.platform !== 'darwin') return null;
  const r = spawnSync('lsappinfo', ['info', '-only', 'name', '-pid', String(pid)], {
    encoding: 'utf8',
  });
  if (r.status !== 0) return null;
  const m = r.stdout.match(/"LSDisplayName"\s*=\s*"([^"]+)"/) || r.stdout.match(/^"([^"]+)"/);
  return m ? m[1] : r.stdout.trim() || null;
}

function measureDirectTreeRss(rootPid, allProcs = listAllProcesses()) {
  const childrenByParent = new Map();
  const byPid = new Map();
  for (const p of allProcs) {
    byPid.set(p.pid, p);
    if (!childrenByParent.has(p.ppid)) childrenByParent.set(p.ppid, []);
    childrenByParent.get(p.ppid).push(p.pid);
  }
  if (!byPid.has(rootPid)) {
    return { mainMb: null, directTreeMb: null, directCount: 0, directPids: [] };
  }
  const visited = [];
  const queue = [rootPid];
  const seen = new Set([rootPid]);
  while (queue.length) {
    const cur = queue.shift();
    visited.push(cur);
    for (const c of childrenByParent.get(cur) ?? []) {
      if (!seen.has(c)) {
        seen.add(c);
        queue.push(c);
      }
    }
  }
  const mainKb = byPid.get(rootPid)?.rssKb ?? 0;
  const directTreeKb = visited.reduce((acc, pid) => acc + (byPid.get(pid)?.rssKb ?? 0), 0);
  return {
    mainMb: mainKb / 1024,
    directTreeMb: directTreeKb / 1024,
    directCount: visited.length,
    directPids: visited,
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

/**
 * Attributes newly spawned WKWebView XPC helpers to our Tauri session:
 *   1. Captures all WebKit XPC processes present while Tauri is live that were NOT present pre-launch.
 *   2. Checks `lsappinfo` display name (macOS labels them "<AppName> 웹 콘텐츠" / "<AppName> Web Content" etc.).
 *   3. After Tauri exits, re-checks `ps` to confirm those helper PIDs exited with the session.
 * A candidate helper is attributed if it matches our app name via `lsappinfo` OR exited when Tauri exited.
 */
async function captureAndVerifySessionRss(proc, beforeWebKitPids, { settleMs = 150 } = {}) {
  if (settleMs > 0) await sleep(settleMs);
  const liveProcs = listAllProcesses();
  const direct = measureDirectTreeRss(proc.pid, liveProcs);
  const liveWebKit = listWebKitProcesses(liveProcs);

  const candidates = [];
  for (const [pid, info] of liveWebKit.entries()) {
    if (!beforeWebKitPids.has(pid)) {
      const displayName = queryLsappinfoName(pid);
      candidates.push({
        pid,
        role: info.role,
        rssMb: info.rssKb / 1024,
        displayName,
        command: info.command,
      });
    }
  }

  // Terminate Tauri process, wait briefly for launchd to reap its XPC helpers, then verify exit
  await killProcess(proc);
  let remainingAfterExit = new Set();
  for (let attempt = 0; attempt < 8; attempt++) {
    await sleep(100);
    const afterWebKit = listWebKitProcesses();
    remainingAfterExit = new Set(candidates.filter((c) => afterWebKit.has(c.pid)).map((c) => c.pid));
    if (remainingAfterExit.size === 0) break;
  }

  const attributed = [];
  const excluded = [];
  for (const c of candidates) {
    const nameMatch =
      c.displayName &&
      (c.displayName.includes(PRODUCT_NAME) || c.displayName.includes('tauri-bench-compare'));
    const exitedWithApp = !remainingAfterExit.has(c.pid);
    if (nameMatch || exitedWithApp) {
      attributed.push({ ...c, matchedBy: nameMatch && exitedWithApp ? 'lsappinfo+exit' : nameMatch ? 'lsappinfo' : 'pid-delta+exit' });
    } else {
      excluded.push(c);
    }
  }

  const byRole = { WebContent: 0, Networking: 0, GPU: 0, OtherWebKit: 0 };
  for (const h of attributed) {
    byRole[h.role] = (byRole[h.role] ?? 0) + h.rssMb;
  }
  const helpersRssMb = attributed.reduce((acc, h) => acc + h.rssMb, 0);
  const totalWithWebKitRssMb = (direct.directTreeMb ?? 0) + helpersRssMb;

  return {
    mainOnlyRssMb: direct.mainMb,
    directTreeRssMb: direct.directTreeMb,
    webkitHelpersRssMb: helpersRssMb,
    totalWithWebKitRssMb,
    processCount: direct.directCount + attributed.length,
    webkitHelperCount: attributed.length,
    byRole,
    helpers: attributed.map((h) => ({
      pid: h.pid,
      role: h.role,
      rssMb: +h.rssMb.toFixed(2),
      displayName: h.displayName,
      matchedBy: h.matchedBy,
    })),
    excludedCount: excluded.length,
  };
}

// ---------------------------------------------------------------------------
// Spawn helper waiting for a prefixed JSON line on stdout
// ---------------------------------------------------------------------------
function waitForStdoutEvent(proc, prefix, timeoutMs = 20000) {
  return new Promise((resolve, reject) => {
    let buf = '';
    let stderr = '';
    let settled = false;

    const cleanup = () => {
      clearTimeout(timer);
      proc.stdout.off('data', onData);
      proc.stderr.off('data', onStderr);
      proc.off('exit', onExit);
      proc.off('error', onError);
    };

    const fail = (err) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    };

    const timer = setTimeout(() => {
      fail(new Error(`Timed out waiting for ${prefix} (${timeoutMs}ms)\nstderr: ${stderr}`));
    }, timeoutMs);

    const onStderr = (chunk) => {
      stderr += chunk.toString();
    };

    const onError = (err) => fail(err);

    const onExit = (code, signal) => {
      fail(new Error(`Process exited before ${prefix} (code=${code}, signal=${signal})\nstderr: ${stderr}`));
    };

    const onData = (chunk) => {
      buf += chunk.toString();
      const lines = buf.split('\n');
      buf = lines.pop() ?? '';
      for (const line of lines) {
        if (line.startsWith(prefix + ' ')) {
          const jsonText = line.slice(prefix.length + 1).trim();
          try {
            const parsed = JSON.parse(jsonText);
            settled = true;
            cleanup();
            resolve(parsed);
            return;
          } catch (e) {
            fail(new Error(`Failed to parse ${prefix} JSON: ${e.message}\nline=${line}`));
            return;
          }
        }
      }
    };

    proc.stdout.on('data', onData);
    proc.stderr.on('data', onStderr);
    proc.on('exit', onExit);
    proc.on('error', onError);
  });
}

// ---------------------------------------------------------------------------
// 1. Cold Start + Live RSS (1 warm-up + RUNS timed runs)
// ---------------------------------------------------------------------------
async function benchColdStart(exePath) {
  console.log(`[bench-tauri] Measuring Cold Start + Live RSS (1 warm-up + n=${RUNS})...`);
  const wallMs = [];
  const layoutUptimeMs = [];
  const paintUptimeMs = [];
  const perfNowMs = [];
  const mainOnlyRssMb = [];
  const webkitHelpersRssMb = [];
  const totalWithWebKitRssMb = [];
  const webContentRssMb = [];
  const networkingRssMb = [];
  const gpuRssMb = [];
  const processCounts = [];
  const helperCounts = [];
  let domNodes = null;
  let visibilityState = null;
  let paintMethod = null;
  let counterRectWidth = null;
  let sampleHelperBreakdown = null;

  const runOnce = async (record) => {
    const beforeWebKitPids = new Set(listWebKitProcesses().keys());
    const t0 = performance.now();
    const proc = spawn(exePath, [], {
      env: { ...process.env, TAURI_BENCH_MODE: 'cold' },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    try {
      const ready = await waitForStdoutEvent(proc, 'TAURI_BENCH_READY', 20000);
      const elapsed = performance.now() - t0;
      if (domNodes === null) {
        domNodes = ready.domNodes ?? null;
        visibilityState = ready.visibilityState ?? null;
        paintMethod = ready.paintMethod ?? null;
        counterRectWidth = ready.counterRectWidth ?? null;
      }

      const rss = await captureAndVerifySessionRss(proc, beforeWebKitPids, { settleMs: 150 });
      if (record) {
        wallMs.push(elapsed);
        if (typeof ready.layoutUptimeMs === 'number') layoutUptimeMs.push(ready.layoutUptimeMs);
        if (typeof ready.paintUptimeMs === 'number') paintUptimeMs.push(ready.paintUptimeMs);
        if (typeof ready.perfNowMs === 'number') perfNowMs.push(ready.perfNowMs);
        if (rss.mainOnlyRssMb !== null) mainOnlyRssMb.push(rss.mainOnlyRssMb);
        webkitHelpersRssMb.push(rss.webkitHelpersRssMb);
        totalWithWebKitRssMb.push(rss.totalWithWebKitRssMb);
        webContentRssMb.push(rss.byRole.WebContent ?? 0);
        networkingRssMb.push(rss.byRole.Networking ?? 0);
        gpuRssMb.push(rss.byRole.GPU ?? 0);
        processCounts.push(rss.processCount);
        helperCounts.push(rss.webkitHelperCount);
        if (!sampleHelperBreakdown) sampleHelperBreakdown = rss.helpers;
      }
      return { elapsed, ready, rss };
    } catch (err) {
      await killProcess(proc);
      throw err;
    }
  };

  const warm = await runOnce(false);
  console.log(
    `  [warm-up] wall=${warm.elapsed.toFixed(1)}ms (paint=${warm.ready.paintMethod}, vis=${warm.ready.visibilityState}) | ` +
      `main=${warm.rss.mainOnlyRssMb?.toFixed(1)}MB + ` +
      `WebKit(${warm.rss.webkitHelperCount} procs)=${warm.rss.webkitHelpersRssMb.toFixed(1)}MB -> ` +
      `total=${warm.rss.totalWithWebKitRssMb.toFixed(1)}MB`,
  );

  for (let i = 0; i < RUNS; i++) {
    await runOnce(true);
  }

  const avgProcs = processCounts.length
    ? +(processCounts.reduce((a, b) => a + b, 0) / processCounts.length).toFixed(1)
    : null;
  const avgHelpers = helperCounts.length
    ? +(helperCounts.reduce((a, b) => a + b, 0) / helperCounts.length).toFixed(1)
    : null;

  return {
    domNodes,
    visibilityState,
    paintMethod,
    counterRectWidth,
    coldStart: {
      windowedFirstPaintWallMs: summarize(wallMs),
      rustUptimeToLayoutMs: summarize(layoutUptimeMs),
      rustUptimeToFirstPaintMs: summarize(paintUptimeMs),
      webviewPerfNowToLayoutMs: summarize(perfNowMs),
      rawWallMs: wallMs.map((v) => +v.toFixed(3)),
    },
    memory: {
      totalWithWebKitRssMb: summarize(totalWithWebKitRssMb),
      mainProcessOnlyRssMb: summarize(mainOnlyRssMb),
      webkitHelpersRssMb: summarize(webkitHelpersRssMb),
      webkitByRoleRssMb: {
        WebContent: summarize(webContentRssMb),
        Networking: summarize(networkingRssMb),
        GPU: summarize(gpuRssMb),
      },
      avgProcessCount: avgProcs,
      avgWebKitHelperCount: avgHelpers,
      sampleHelperAttribution: sampleHelperBreakdown ?? [],
      rawTotalWithWebKitRssMb: totalWithWebKitRssMb.map((v) => +v.toFixed(2)),
      rawMainOnlyRssMb: mainOnlyRssMb.map((v) => +v.toFixed(2)),
    },
  };
}

// ---------------------------------------------------------------------------
// 2. Interaction Latency + After-Clicks RSS (1 warm-up + RUNS timed clicks)
// ---------------------------------------------------------------------------
async function benchInteraction(exePath) {
  console.log(`[bench-tauri] Measuring Interaction Latency (1 warm-up + n=${RUNS} per series)...`);
  const beforeWebKitPids = new Set(listWebKitProcesses().keys());
  const proc = spawn(exePath, [], {
    env: {
      ...process.env,
      TAURI_BENCH_MODE: 'interact',
      TAURI_BENCH_RUNS: String(RUNS),
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  try {
    const res = await waitForStdoutEvent(proc, 'TAURI_BENCH_INTERACT', 30000);
    const afterClicksRss = await captureAndVerifySessionRss(proc, beforeWebKitPids, { settleMs: 150 });

    return {
      domNodes: res.domNodes,
      visibilityState: res.visibilityState,
      interaction: {
        visibilityState: res.visibilityState,
        inPageClickToRafMs: summarize(res.inPageClickToRafMs ?? []),
        inPageClickToDomLayoutMs: summarize(res.inPageClickToDomLayoutMs ?? []),
        ipcClickToDomLayoutMs: summarize(res.ipcClickToDomLayoutMs ?? []),
        ipcClickToPaintMs: summarize(res.ipcClickToPaintMs ?? []),
        ipcPaintMethod: res.ipcPaintMethod ?? null,
        verifiedCounterAfter: {
          inPageRaf: res.inPageClickToRafLastText || null,
          inPageDomLayout: res.inPageClickToDomLayoutLastText || null,
          ipcDomLayout: res.ipcClickToDomLayoutLastText || null,
          ipcPaint: res.ipcClickToPaintLastText || null,
        },
        raw: {
          inPageClickToRafMs: (res.inPageClickToRafMs ?? []).map((v) => +v.toFixed(3)),
          inPageClickToDomLayoutMs: (res.inPageClickToDomLayoutMs ?? []).map((v) => +v.toFixed(3)),
          ipcClickToDomLayoutMs: (res.ipcClickToDomLayoutMs ?? []).map((v) => +v.toFixed(3)),
          ipcClickToPaintMs: (res.ipcClickToPaintMs ?? []).map((v) => +v.toFixed(3)),
        },
      },
      afterClicksMemory: {
        totalWithWebKitRssMb: +afterClicksRss.totalWithWebKitRssMb.toFixed(2),
        mainProcessOnlyRssMb: afterClicksRss.mainOnlyRssMb !== null ? +afterClicksRss.mainOnlyRssMb.toFixed(2) : null,
        webkitHelpersRssMb: +afterClicksRss.webkitHelpersRssMb.toFixed(2),
        processCount: afterClicksRss.processCount,
        webkitHelperCount: afterClicksRss.webkitHelperCount,
        byRoleRssMb: {
          WebContent: +(afterClicksRss.byRole.WebContent ?? 0).toFixed(2),
          Networking: +(afterClicksRss.byRole.Networking ?? 0).toFixed(2),
          GPU: +(afterClicksRss.byRole.GPU ?? 0).toFixed(2),
        },
        helpers: afterClicksRss.helpers,
      },
    };
  } catch (err) {
    await killProcess(proc);
    throw err;
  }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------
async function main() {
  ensureBuilt();

  const exePath = process.platform === 'darwin' && fs.existsSync(appBinaryPath) ? appBinaryPath : rawBinaryPath;
  const cpuModel = os.cpus()[0]?.model ?? 'unknown';
  const cpuCores = os.cpus().length;
  let osVersion = `${os.platform()} ${os.release()}`;
  if (process.platform === 'darwin') {
    const pv = spawnSync('sw_vers', ['-productVersion'], { encoding: 'utf8' });
    if (pv.status === 0) osVersion = `macOS ${pv.stdout.trim()} (${os.arch()})`;
  }
  const rustc = spawnSync('rustc', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';

  const bundleJsPath = path.join(distDir, 'bundle.js');
  const bundleCssPath = path.join(distDir, 'bundle.css');
  const bundleJsBytes = fs.statSync(bundleJsPath).size;
  const bundleCssBytes = fs.statSync(bundleCssPath).size;
  const bundleJsSha256 = sha256File(bundleJsPath);
  const bundleCssSha256 = sha256File(bundleCssPath);

  const coldRes = await benchColdStart(exePath);
  const interactRes = await benchInteraction(exePath);

  const binaryMb = fileSizeMb(rawBinaryPath);
  const appBundleMb = dirSizeMb(appBundleDir);

  const report = {
    comparator: 'tauri-v2',
    name: 'Tauri v2 (WKWebView release)',
    timestamp: new Date().toISOString(),
    environment: {
      os: osVersion,
      cpu: `${cpuModel} (${cpuCores} cores)`,
      memoryGb: +(os.totalmem() / 1024 ** 3).toFixed(1),
      node: process.version,
      rustc,
      tauriVersion: detectTauriCrateVersion(),
      wryVersion: detectWryCrateVersion(),
      webviewEngine: process.platform === 'darwin' ? 'macOS WKWebView (system WebKit.framework)' : 'system WebView',
      visibilityState: coldRes.visibilityState ?? interactRes.visibilityState ?? null,
      coldStartPaintMethod: coldRes.paintMethod ?? null,
      runs: RUNS,
      warmup: 1,
      viewport: VIEWPORT,
      executableTested: path.relative(repoRoot, exePath),
    },
    domNodes: coldRes.domNodes ?? interactRes.domNodes,
    counterRectWidth: coldRes.counterRectWidth ?? null,
    coldStart: coldRes.coldStart,
    interaction: interactRes.interaction,
    memory: {
      ...coldRes.memory,
      afterClicksTotalWithWebKitRssMb: interactRes.afterClicksMemory.totalWithWebKitRssMb,
      afterClicksMainProcessOnlyRssMb: interactRes.afterClicksMemory.mainProcessOnlyRssMb,
      afterClicksWebKitHelpersRssMb: interactRes.afterClicksMemory.webkitHelpersRssMb,
      afterClicksProcessCount: interactRes.afterClicksMemory.processCount,
      afterClicksByRoleRssMb: interactRes.afterClicksMemory.byRoleRssMb,
    },
    size: {
      binaryMb: binaryMb !== null ? +binaryMb.toFixed(2) : null,
      appBundleMb: appBundleMb !== null ? +appBundleMb.toFixed(2) : null,
      totalRuntimeMb: appBundleMb !== null ? +appBundleMb.toFixed(2) : binaryMb !== null ? +binaryMb.toFixed(2) : null,
      note: 'Excludes shared macOS system WebKit.framework (~100+ MB preinstalled in OS)',
      bundleJsKb: +(bundleJsBytes / 1024).toFixed(1),
      bundleCssKb: +(bundleCssBytes / 1024).toFixed(1),
      bundleJsSha256,
      bundleCssSha256,
    },
    methodology: {
      rssAttribution:
        'Measured live via `ps -eo pid,ppid,rss,command` while window is open post-first-paint; newly spawned `com.apple.WebKit.*` XPC helpers (PPID=1) attributed via pre/post PID delta, `lsappinfo` host-name matching, and verified exit after SIGTERM.',
      coldStart:
        coldRes.paintMethod === 'raf'
          ? 'Subprocess spawn wall time (`performance.now()`) until React 18 renders `#counter-value === "Clicks: 0"`, forced layout completes, and first `requestAnimationFrame` fires + invokes Rust `bench_cold_ready`.'
          : `Subprocess spawn wall time (\`performance.now()\`) until React 18 renders \`#counter-value === "Clicks: 0"\`, forced layout completes, and macOS WKWebView GPU compositor paint finishes via public \`takeSnapshotWithConfiguration\` (used because macOS WindowServer occlusion / locked screen sets \`document.visibilityState === "${coldRes.visibilityState}"\` and suspends \`rAF\`).`,
      interaction:
        `1 warm-up + n=${RUNS} timed clicks per series (verified Clicks: 1..${RUNS + 1}): in-page \`btn.click() -> MutationObserver + getBoundingClientRect()\` (note: WebKit coarsens \`performance.now()\` to 1.0 ms integers), Rust-timed IPC \`window.eval(click) -> DOM+layout -> invoke ack\` (\`std::time::Instant\`), and Rust-timed IPC \`window.eval(click) -> paint\` (${interactRes.interaction.ipcPaintMethod}).` +
        (interactRes.interaction.inPageClickToRafMs.n === 0
          ? ' In-page `click -> rAF` is N/A while `document.visibilityState === "hidden"` (locked screen suspends WKWebView rAF).'
          : ''),
    },
  };

  fs.mkdirSync(path.dirname(OUT_PATH), { recursive: true });
  fs.writeFileSync(OUT_PATH, JSON.stringify(report, null, 2) + '\n');

  console.log('\n[bench-tauri] Summary (release, n=' + RUNS + ', 1 warm-up):');
  console.log(
    `  Binary / .app size : ${report.size.binaryMb} MB raw stripped | ${report.size.appBundleMb} MB .app bundle`,
  );
  console.log(
    `  Cold Start (wall)  : p50=${report.coldStart.windowedFirstPaintWallMs.p50} ms | ` +
      `p95=${report.coldStart.windowedFirstPaintWallMs.p95} ms | min=${report.coldStart.windowedFirstPaintWallMs.min} ms`,
  );
  console.log(
    `  RSS Total (+WebKit): p50=${report.memory.totalWithWebKitRssMb.p50} MB | p95=${report.memory.totalWithWebKitRssMb.p95} MB ` +
      `(~${report.memory.avgProcessCount} procs; after clicks: ${report.memory.afterClicksTotalWithWebKitRssMb} MB)`,
  );
  console.log(
    `    ├─ Main only     : p50=${report.memory.mainProcessOnlyRssMb.p50} MB | p95=${report.memory.mainProcessOnlyRssMb.p95} MB`,
  );
  console.log(
    `    └─ WKWebView XPC : p50=${report.memory.webkitHelpersRssMb.p50} MB ` +
      `(WebContent=${report.memory.webkitByRoleRssMb.WebContent.p50} MB, ` +
      `GPU=${report.memory.webkitByRoleRssMb.GPU.p50} MB, ` +
      `Networking=${report.memory.webkitByRoleRssMb.Networking.p50} MB)`,
  );
  console.log(
    `  Interaction        : DOM+layout p50=${report.interaction.inPageClickToDomLayoutMs.p50} / p95=${report.interaction.inPageClickToDomLayoutMs.p95} ms | ` +
      `IPC->layout p50=${report.interaction.ipcClickToDomLayoutMs.p50} / p95=${report.interaction.ipcClickToDomLayoutMs.p95} ms | ` +
      `IPC->paint (${report.interaction.ipcPaintMethod}) p50=${report.interaction.ipcClickToPaintMs.p50} / p95=${report.interaction.ipcClickToPaintMs.p95} ms` +
      (report.interaction.inPageClickToRafMs.n > 0
        ? ` | in-page rAF p50=${report.interaction.inPageClickToRafMs.p50} ms`
        : ' | in-page rAF=N/A (occluded)'),
  );
  console.log(`  Wrote: ${path.relative(repoRoot, OUT_PATH)}`);
}

main().catch((err) => {
  console.error('[bench-tauri] FAILED:', err);
  process.exit(1);
});
