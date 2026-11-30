#!/usr/bin/env node
/**
 * Comparative Benchmark Harness: Keel vs Webviewless vs Headless Chrome
 *
 * Measures the EXACT same interactive React 18 UI app (`examples/bench-compare`)
 * under identical release conditions (n=20, 1 warm-up before every timed series):
 *   1. Keel (`target/release/keel-shell` + fresh V8 `base.snapshot`)
 *   2. Webviewless (`~/git/webviewless/target/release/wvl-shell`, frozen reference repo)
 *   3. Headless Chrome (`/Applications/Google Chrome.app` via `puppeteer-core`)
 *   4. Auto-detection of other comparators (Electron, Tauri, GPUI, Chromium, Playwright)
 *
 * Usage:
 *   node scripts/bench-compare.mjs [--runs 20] [--out validation/bench-compare-<ts>] [--build]
 */

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import * as esbuild from 'esbuild';
import puppeteer from 'puppeteer-core';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');
const wvlRoot = path.resolve(process.env.WVL_ROOT ?? path.join(os.homedir(), 'git/webviewless'));
const appDir = path.join(repoRoot, 'examples/bench-compare');
const tmpWorkDir = path.join(os.tmpdir(), 'keel-bench-compare');

const VIEWPORT = { width: 960, height: 680 };

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------
function parseCliArgs(argv) {
  let runs = 20;
  let outPrefix = null;
  let forceBuild = false;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--runs' && argv[i + 1]) {
      runs = Math.max(1, Number.parseInt(argv[++i], 10) || 20);
    } else if (a.startsWith('--runs=')) {
      runs = Math.max(1, Number.parseInt(a.slice('--runs='.length), 10) || 20);
    } else if (a === '--out' && argv[i + 1]) {
      outPrefix = argv[++i];
    } else if (a.startsWith('--out=')) {
      outPrefix = a.slice('--out='.length);
    } else if (a === '--build') {
      forceBuild = true;
    } else if (a === '-h' || a === '--help') {
      console.log(
        'Usage: node scripts/bench-compare.mjs [--runs <N>] [--out <path-prefix>] [--build]\n' +
          '  --runs <N>    Number of timed iterations per metric (default: 20)\n' +
          '  --out <path>  Output prefix (writes <path>.json and <path>.md)\n' +
          '  --build       Force cargo build --release for keel-shell and keel_snapshot',
      );
      process.exit(0);
    }
  }
  return { runs, outPrefix, forceBuild };
}

const { runs: RUNS, outPrefix: CLI_OUT, forceBuild: FORCE_BUILD } = parseCliArgs(process.argv.slice(2));

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sha1Short = (buf) => crypto.createHash('sha1').update(buf).digest('hex').slice(0, 16);

function percentile(sorted, p) {
  if (!sorted.length) return null;
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100));
  return sorted[idx];
}

function summarize(values) {
  const clean = values.filter((v) => typeof v === 'number' && Number.isFinite(v)).sort((a, b) => a - b);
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

function fmtMs(stat) {
  if (!stat || stat.p50 === null) return 'N/A';
  return `${stat.p50.toFixed(2)} / ${stat.p95.toFixed(2)} / ${stat.min.toFixed(2)} ms`;
}

function fmtMb(stat) {
  if (!stat || stat.p50 === null) return 'N/A';
  return `${stat.p50.toFixed(1)} / ${stat.p95.toFixed(1)} MB`;
}

function runOrDie(cmd, args, opts = {}) {
  const res = spawnSync(cmd, args, { cwd: repoRoot, encoding: 'utf8', ...opts });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    const detail = [res.stdout, res.stderr].filter(Boolean).join('\n').trim();
    throw new Error(`Command failed (${res.status}): ${cmd} ${args.join(' ')}\n${detail}`);
  }
  return res;
}

function whichBin(name) {
  const r = spawnSync('which', [name], { encoding: 'utf8' });
  if (r.status === 0 && r.stdout.trim()) return r.stdout.trim();
  return null;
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

function dtRequest(port, payload, timeoutMs = 15000) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ host: '127.0.0.1', port }, () => {
      socket.write(JSON.stringify(payload) + '\n');
    });
    let buf = '';
    const timer = setTimeout(() => {
      socket.destroy();
      reject(new Error(`devtools timeout (${payload.cmd} on port ${port})`));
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

/**
 * Measures RSS of a process AND its entire descendant process tree via `ps -eo pid,ppid,rss`.
 * Returns { mainMb, treeMb, processCount, pids }.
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

function parseMaxRssMb(stderr) {
  // macOS `/usr/bin/time -l`: "<bytes>  maximum resident set size"
  const mac = stderr.match(/(\d+)\s+maximum resident set size/i);
  if (mac) return Number(mac[1]) / (1024 * 1024);
  // Linux `/usr/bin/time -v`: "Maximum resident set size (kbytes): <kb>"
  const lin = stderr.match(/Maximum resident set size \(kbytes\):\s*(\d+)/i);
  if (lin) return Number(lin[1]) / 1024;
  return NaN;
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

// ---------------------------------------------------------------------------
// Environment & comparator detection
// ---------------------------------------------------------------------------
function detectEnvironment() {
  const cpuModel = os.cpus()[0]?.model ?? 'unknown';
  const cpuCores = os.cpus().length;
  const memGb = +(os.totalmem() / (1024 ** 3)).toFixed(1);
  let osVersion = `${os.platform()} ${os.release()}`;
  if (process.platform === 'darwin') {
    const pv = spawnSync('sw_vers', ['-productVersion'], { encoding: 'utf8' });
    if (pv.status === 0) osVersion = `macOS ${pv.stdout.trim()} (${os.arch()})`;
  }
  const rustc = spawnSync('rustc', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';
  const chromePath =
    process.env.CHROME_PATH ??
    [
      '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
      '/usr/bin/google-chrome',
    ].find((p) => fs.existsSync(p)) ??
    null;
  let chromeVersion = null;
  if (chromePath && fs.existsSync(chromePath)) {
    const cv = spawnSync(chromePath, ['--version'], { encoding: 'utf8' });
    if (cv.status === 0) chromeVersion = cv.stdout.trim();
  }

  const keelShell = path.join(repoRoot, 'target/release/keel-shell');
  const keelSnapshot = path.join(repoRoot, 'target/release/keel_snapshot');
  const wvlShell = path.join(wvlRoot, 'target/release/wvl-shell');

  const checkTool = (name, checks) => {
    for (const c of checks) {
      if (c.kind === 'which') {
        const found = whichBin(c.val);
        if (found) return { name, installed: true, path: found, status: '설치됨' };
      } else if (c.kind === 'path' && fs.existsSync(c.val)) {
        return { name, installed: true, path: c.val, status: '설치됨' };
      }
    }
    return {
      name,
      installed: false,
      path: null,
      status: '미설치',
      checked: checks.map((c) => (c.kind === 'which' ? `PATH:${c.val}` : c.val)),
    };
  };

  const comparators = {
    keel: {
      name: 'Keel (release + V8 snapshot)',
      installed: fs.existsSync(keelShell) && fs.existsSync(keelSnapshot),
      shellPath: keelShell,
      snapshotBinPath: keelSnapshot,
      status: fs.existsSync(keelShell) ? '측정 대상' : '빌드 필요',
    },
    webviewless: {
      name: 'Webviewless (release wvl-shell)',
      installed: fs.existsSync(wvlShell),
      shellPath: wvlShell,
      repoPath: wvlRoot,
      status: fs.existsSync(wvlShell) ? '측정 대상' : '미설치',
    },
    chrome: {
      name: 'Headless Chrome (puppeteer-core)',
      installed: Boolean(chromePath && fs.existsSync(chromePath)),
      executablePath: chromePath,
      appBundlePath: '/Applications/Google Chrome.app',
      frameworkPath: '/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework',
      version: chromeVersion,
      status: chromePath && fs.existsSync(chromePath) ? '측정 대상' : '미설치',
    },
    others: [
      checkTool('Electron', [
        { kind: 'which', val: 'electron' },
        { kind: 'path', val: path.join(repoRoot, 'node_modules/.bin/electron') },
        { kind: 'path', val: '/Applications/Electron.app' },
      ]),
      checkTool('Tauri', [
        { kind: 'which', val: 'tauri' },
        { kind: 'which', val: 'cargo-tauri' },
      ]),
      checkTool('GPUI', [
        { kind: 'which', val: 'gpui' },
        { kind: 'path', val: path.join(os.homedir(), 'git/zed/target/release/zed') },
      ]),
      checkTool('Chromium', [
        { kind: 'which', val: 'chromium' },
        { kind: 'path', val: '/Applications/Chromium.app' },
      ]),
      checkTool('Playwright', [
        { kind: 'which', val: 'playwright' },
        { kind: 'path', val: path.join(repoRoot, 'node_modules/.bin/playwright') },
      ]),
    ],
  };

  return {
    timestamp: new Date().toISOString(),
    os: osVersion,
    cpu: `${cpuModel} (${cpuCores} cores)`,
    memoryGb: memGb,
    node: process.version,
    rustc,
    chromeVersion,
    runs: RUNS,
    warmup: 1,
    viewport: VIEWPORT,
    comparators,
  };
}

// ---------------------------------------------------------------------------
// Build identical benchmark bundles for all 3 targets (into /tmp/keel-bench-compare)
// ---------------------------------------------------------------------------
async function buildBundles(env) {
  fs.rmSync(tmpWorkDir, { recursive: true, force: true });
  const keelOutDir = path.join(tmpWorkDir, 'keel');
  const wvlOutDir = path.join(tmpWorkDir, 'wvl');
  const webOutDir = path.join(tmpWorkDir, 'web');
  fs.mkdirSync(keelOutDir, { recursive: true });
  fs.mkdirSync(wvlOutDir, { recursive: true });
  fs.mkdirSync(webOutDir, { recursive: true });

  const entryFile = path.join(appDir, 'src/main.tsx');
  const keelNodePaths = [
    path.join(repoRoot, 'examples/react-tailwind/node_modules'),
    path.join(repoRoot, 'node_modules'),
  ].filter((p) => fs.existsSync(p));

  // 1. Build standard React 18 production bundle (shared identically by Keel AND Headless Chrome)
  const stdRes = await esbuild.build({
    entryPoints: [entryFile],
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'browser',
    target: ['es2022'],
    outdir: keelOutDir,
    entryNames: 'bundle',
    jsx: 'automatic',
    minify: true,
    define: { 'process.env.NODE_ENV': '"production"' },
    loader: { '.css': 'css' },
    nodePaths: keelNodePaths,
    legalComments: 'none',
    logLevel: 'warning',
  });
  const stdJs = stdRes.outputFiles.find((f) => f.path.endsWith('.js'));
  const stdCss = stdRes.outputFiles.find((f) => f.path.endsWith('.css'));
  if (!stdJs || !stdCss) throw new Error('Standard React 18 build did not emit bundle.js and bundle.css');

  const keelJsPath = path.join(keelOutDir, 'bundle.js');
  const keelCssPath = path.join(keelOutDir, 'bundle.css');
  fs.writeFileSync(keelJsPath, stdJs.contents);
  fs.writeFileSync(keelCssPath, stdCss.contents);

  // Copy exact same bundle.js & bundle.css for Headless Chrome
  fs.writeFileSync(path.join(webOutDir, 'bundle.js'), stdJs.contents);
  fs.writeFileSync(path.join(webOutDir, 'bundle.css'), stdCss.contents);
  fs.writeFileSync(
    path.join(webOutDir, 'index.html'),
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

  // 2. Ensure Keel release binaries & generate fresh base.snapshot
  const keelShell = env.comparators.keel.shellPath;
  const keelSnapBin = env.comparators.keel.snapshotBinPath;
  if (FORCE_BUILD || !fs.existsSync(keelShell) || !fs.existsSync(keelSnapBin)) {
    console.log('[bench-compare] Building Keel release binaries (keel-shell + keel_snapshot)...');
    runOrDie(
      'cargo',
      ['build', '--release', '-p', 'keel-shell', '-p', 'keel-js', '--bin', 'keel-shell', '--bin', 'keel_snapshot'],
      { stdio: 'inherit' },
    );
  }
  const snapshotPath = path.join(keelOutDir, 'base.snapshot');
  console.log('[bench-compare] Generating fresh Keel V8 base.snapshot...');
  runOrDie(keelSnapBin, ['--out', snapshotPath]);

  // 3. Build Webviewless production native bundle (strictly read-only on ~/git/webviewless!)
  let wvlBundleInfo = null;
  if (env.comparators.webviewless.installed) {
    const wvlNativeEntry = path.join(wvlRoot, 'packages/react/src/native.js');
    const wvlNodePaths = [
      path.join(wvlRoot, 'packages/react/node_modules'),
      path.join(wvlRoot, 'node_modules'),
    ].filter((p) => fs.existsSync(p));
    const wvlRes = await esbuild.build({
      entryPoints: [entryFile],
      bundle: true,
      write: false,
      format: 'iife',
      platform: 'neutral',
      mainFields: ['browser', 'module', 'main'],
      target: 'es2020',
      outdir: wvlOutDir,
      entryNames: 'bundle',
      jsx: 'automatic',
      minify: true,
      loader: { '.css': 'css' },
      define: {
        'process.env.NODE_ENV': '"production"',
        'document.getElementById': '__wvl_getElementById',
      },
      alias: {
        'react-dom/client': wvlNativeEntry,
        '@wvl/react': wvlNativeEntry,
      },
      nodePaths: wvlNodePaths,
      legalComments: 'none',
      logLevel: 'warning',
    });
    const wvlJs = wvlRes.outputFiles.find((f) => f.path.endsWith('.js'));
    const wvlCss = wvlRes.outputFiles.find((f) => f.path.endsWith('.css'));
    if (!wvlJs || !wvlCss) throw new Error('Webviewless build did not emit bundle.js and bundle.css');
    fs.writeFileSync(path.join(wvlOutDir, 'bundle.js'), wvlJs.contents);
    fs.writeFileSync(path.join(wvlOutDir, 'bundle.css'), wvlCss.contents);
    fs.writeFileSync(
      path.join(wvlOutDir, 'manifest.json'),
      JSON.stringify(
        {
          buildId: 'bench-compare-1',
          js: 'bundle.js',
          css: 'bundle.css',
          jsHash: sha1Short(wvlJs.contents),
          cssHash: sha1Short(wvlCss.contents),
          errors: [],
          app: {
            title: 'Comparative UI Benchmark',
            width: VIEWPORT.width,
            height: VIEWPORT.height,
          },
        },
        null,
        2,
      ),
    );
    wvlBundleInfo = {
      dir: wvlOutDir,
      jsBytes: wvlJs.contents.length,
      cssBytes: wvlCss.contents.length,
    };
  }

  return {
    keel: {
      dir: keelOutDir,
      jsPath: keelJsPath,
      cssPath: keelCssPath,
      snapshotPath,
      jsBytes: stdJs.contents.length,
      cssBytes: stdCss.contents.length,
    },
    wvl: wvlBundleInfo,
    web: {
      dir: webOutDir,
      jsBytes: stdJs.contents.length,
      cssBytes: stdCss.contents.length,
    },
  };
}

// ---------------------------------------------------------------------------
// 1. Benchmark Keel (release + V8 snapshot)
// ---------------------------------------------------------------------------
function parseKeelMetric(stdout, label) {
  const re = new RegExp(`${label}\\s*:\\s*([0-9.]+)\\s*ms`);
  const m = stdout.match(re);
  return m ? Number(m[1]) : NaN;
}

async function benchKeel(env, bundles) {
  console.log(`\n[bench-compare] [1/3] Benchmarking Keel (release + V8 snapshot, n=${RUNS})...`);
  const shellBin = env.comparators.keel.shellPath;
  const { jsPath, cssPath, snapshotPath } = bundles.keel;
  const isMac = process.platform === 'darwin';
  const timeFlag = isMac ? '-l' : '-v';

  // --- A. Headless Cold Start (no GPU, n=RUNS, 1 warm-up) ---
  const headlessArgs = [
    '--bundle', jsPath,
    '--css', cssPath,
    '--snapshot', snapshotPath,
    '--headless',
    '--width', String(VIEWPORT.width),
    '--height', String(VIEWPORT.height),
  ];
  const warmHeadless = runOrDie(shellBin, headlessArgs);
  if (!warmHeadless.stdout.includes('#counter-value: "Clicks: 0"')) {
    throw new Error(`Keel headless warm-up did not render #counter-value = "Clicks: 0":\n${warmHeadless.stdout}`);
  }
  const domNodesMatch = warmHeadless.stdout.match(/DOM nodes\s*:\s*(\d+)/);
  const domNodes = domNodesMatch ? Number(domNodesMatch[1]) : null;

  const headlessInternal = [];
  const headlessWall = [];
  const headlessV8 = [];
  const headlessReact = [];
  const headlessRss = [];

  for (let i = 0; i < RUNS; i++) {
    const t0 = performance.now();
    const res = runOrDie('/usr/bin/time', [timeFlag, shellBin, ...headlessArgs]);
    const elapsed = performance.now() - t0;
    headlessWall.push(elapsed);
    headlessInternal.push(parseKeelMetric(res.stdout, 'Total \\(no GPU\\)'));
    headlessV8.push(parseKeelMetric(res.stdout, 'V8 boot\\+DOM'));
    headlessReact.push(parseKeelMetric(res.stdout, 'React eval'));
    headlessRss.push(parseMaxRssMb(res.stderr));
  }

  // --- B. Offscreen GPU Cold Start + PNG + Draw Calls (n=RUNS, 1 warm-up) ---
  const offscreenPng = path.join(tmpWorkDir, 'keel-offscreen.png');
  const offscreenArgs = [
    '--bundle', jsPath,
    '--css', cssPath,
    '--snapshot', snapshotPath,
    '--offscreen', offscreenPng,
    '--width', String(VIEWPORT.width),
    '--height', String(VIEWPORT.height),
  ];
  const warmGpu = runOrDie(shellBin, offscreenArgs);
  const gpuMatch = warmGpu.stdout.match(/GPU instances\s*:\s*(\d+)\s*quads,\s*(\d+)\s*glyphs\s*\((\d+)\s*draw calls\)/);
  const gpuInstances = gpuMatch
    ? { quads: Number(gpuMatch[1]), glyphs: Number(gpuMatch[2]), drawCalls: Number(gpuMatch[3]) }
    : null;

  const gpuWall = [];
  const gpuInternalTotal = [];
  const gpuInitMs = [];
  const gpuSceneMs = [];
  const gpuRenderMs = [];
  const gpuRss = [];

  for (let i = 0; i < RUNS; i++) {
    const t0 = performance.now();
    const res = runOrDie('/usr/bin/time', [timeFlag, shellBin, ...offscreenArgs]);
    const elapsed = performance.now() - t0;
    gpuWall.push(elapsed);
    const noGpu = parseKeelMetric(res.stdout, 'Total \\(no GPU\\)');
    const gInit = parseKeelMetric(res.stdout, 'GPU init');
    const gScene = parseKeelMetric(res.stdout, 'Scene build');
    const gPng = parseKeelMetric(res.stdout, 'Offscreen PNG');
    gpuInitMs.push(gInit);
    gpuSceneMs.push(gScene);
    gpuRenderMs.push(gPng);
    gpuInternalTotal.push(noGpu + gInit + gScene + gPng);
    gpuRss.push(parseMaxRssMb(res.stderr));
  }

  // --- C. Windowed + DevTools Cold Start (apples-to-apples with windowed wvl-shell, n=RUNS, 1 warm-up) ---
  const windowedColdStart = [];
  const windowedRss = [];
  const runKeelWindowedOnce = async (record) => {
    const port = await getFreePort();
    const t0 = performance.now();
    const proc = spawn(
      shellBin,
      [
        '--bundle', jsPath,
        '--css', cssPath,
        '--snapshot', snapshotPath,
        '--devtools-port', String(port),
        '--width', String(VIEWPORT.width),
        '--height', String(VIEWPORT.height),
        '--title', 'Keel Bench Compare',
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    );
    let stderr = '';
    proc.stderr.on('data', (d) => { stderr += d; });
    try {
      const ready = await waitFor(
        async () => {
          const stats = await dtRequest(port, { cmd: 'stats' }, 2000);
          if (!stats.ok || (stats.frames ?? 0) < 1) return null;
          const found = await dtRequest(port, { cmd: 'find', text: 'Clicks: 0' }, 2000);
          if (!found.ok || !found.matches?.length) return null;
          return stats;
        },
        15000,
        5,
        'Keel windowed first frame',
      );
      const elapsed = performance.now() - t0;
      const treeRss = measureProcessTreeRss(proc.pid);
      if (record) {
        windowedColdStart.push(elapsed);
        windowedRss.push(treeRss.treeMb ?? (ready.rssKb ? ready.rssKb / 1024 : NaN));
      }
      return { elapsed, stats: ready, treeRss };
    } catch (e) {
      throw new Error(`Keel windowed boot failed: ${e.message}\n${stderr}`);
    } finally {
      await killProcess(proc);
    }
  };
  await runKeelWindowedOnce(false); // 1 warm-up
  for (let i = 0; i < RUNS; i++) {
    await runKeelWindowedOnce(true);
  }

  // --- D. Engine-Internal Click Roundtrip (`--click-id btn-increment --bench`, 1 warm-up click + 20 timed clicks) ---
  // Note: keel-shell `--bench` always executes 20 internal clicks; we run it across runs/20 batches if RUNS != 20,
  // or directly when RUNS == 20 (recording the exact p50/p95/min from keel-shell --bench after 1 warm-up click).
  const benchArgs = [
    '--bundle', jsPath,
    '--css', cssPath,
    '--snapshot', snapshotPath,
    '--click-id', 'btn-increment', // 1 warm-up click before `--bench`
    '--bench',
    '--width', String(VIEWPORT.width),
    '--height', String(VIEWPORT.height),
  ];
  const benchRes = runOrDie(shellBin, benchArgs);
  const benchLine = benchRes.stdout.match(
    /p50:\s*([0-9.]+)\s*ms\s*\|\s*p95:\s*([0-9.]+)\s*ms\s*\|\s*min:\s*([0-9.]+)\s*ms/,
  );
  const benchCounterAfter = benchRes.stdout.match(/#counter-value after bench:\s*"([^"]+)"/);
  if (!benchLine || benchCounterAfter?.[1] !== 'Clicks: 21') {
    throw new Error(`Keel --bench verification failed (expected "Clicks: 21"):\n${benchRes.stdout}`);
  }
  const internalClick = {
    n: 20,
    p50: Number(benchLine[1]),
    p95: Number(benchLine[2]),
    min: Number(benchLine[3]),
    verifiedCounterAfter: benchCounterAfter[1],
  };

  // --- E. DevTools IPC Click Roundtrip (live windowed process, 1 warm-up + RUNS timed clicks) ---
  const ipcPort = await getFreePort();
  const ipcProc = spawn(
    shellBin,
    [
      '--bundle', jsPath,
      '--css', cssPath,
      '--snapshot', snapshotPath,
      '--devtools-port', String(ipcPort),
      '--width', String(VIEWPORT.width),
      '--height', String(VIEWPORT.height),
      '--title', 'Keel Bench Interaction',
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );
  let ipcClickStats = null;
  let ipcRpcStats = null;
  let ipcFrameCpu = null;
  let ipcAfterRssMb = null;
  try {
    await waitFor(
      async () => {
        const s = await dtRequest(ipcPort, { cmd: 'stats' }, 2000);
        if (!s.ok || (s.frames ?? 0) < 1) return null;
        const f = await dtRequest(ipcPort, { cmd: 'find', text: 'Clicks: 0' }, 2000);
        return f.ok && f.matches?.length ? s : null;
      },
      15000,
      5,
      'Keel interaction session ready',
    );
    const btnFind = await dtRequest(ipcPort, { cmd: 'find', text: 'Increment' });
    const btnRect = btnFind.matches?.[0]?.rect;
    if (!btnRect) throw new Error('Keel DevTools could not locate Increment button');
    const clickX = btnRect.x + btnRect.w * 0.5;
    const clickY = btnRect.y + btnRect.h * 0.5;

    // 1 warm-up click
    await dtRequest(ipcPort, { cmd: 'click', x: clickX, y: clickY });
    await waitFor(async () => {
      const f = await dtRequest(ipcPort, { cmd: 'find', text: 'Clicks: 1' });
      return f.ok && f.matches?.length > 0;
    }, 5000, 2, 'Keel warm-up click');

    const ipcRpcOnlyMs = [];
    const ipcRoundtripMs = [];
    for (let i = 0; i < RUNS; i++) {
      const expected = `Clicks: ${i + 2}`;
      const framesBefore = (await dtRequest(ipcPort, { cmd: 'stats' })).frames ?? 0;
      const t0 = performance.now();
      const clickRes = await dtRequest(ipcPort, { cmd: 'click', x: clickX, y: clickY });
      const rpcElapsed = performance.now() - t0;
      if (!clickRes.ok) throw new Error(`Keel DevTools click failed: ${JSON.stringify(clickRes)}`);
      ipcRpcOnlyMs.push(rpcElapsed);
      await waitFor(async () => {
        const s = await dtRequest(ipcPort, { cmd: 'stats' });
        return (s.frames ?? 0) > framesBefore;
      }, 5000, 1, `Keel frame after click ${i + 1}`);
      ipcRoundtripMs.push(performance.now() - t0);

      const check = await dtRequest(ipcPort, { cmd: 'find', text: expected });
      if (!check.matches?.length) {
        throw new Error(`Keel counter did not reach "${expected}" after click`);
      }
    }
    const finalStats = await dtRequest(ipcPort, { cmd: 'stats' });
    const finalTreeRss = measureProcessTreeRss(ipcProc.pid);
    ipcClickStats = summarize(ipcRoundtripMs);
    ipcRpcStats = summarize(ipcRpcOnlyMs);
    ipcFrameCpu = finalStats.frameCpuMs ?? null;
    ipcAfterRssMb = finalTreeRss.treeMb ?? (finalStats.rssKb ? finalStats.rssKb / 1024 : null);
  } finally {
    await killProcess(ipcProc);
  }

  const binaryMb = fileSizeMb(shellBin);
  const snapshotMb = fileSizeMb(snapshotPath);

  console.log(
    `  -> Keel headless cold: p50=${summarize(headlessInternal).p50}ms (wall ${summarize(headlessWall).p50}ms) | ` +
      `offscreen GPU wall: p50=${summarize(gpuWall).p50}ms | windowed: p50=${summarize(windowedColdStart).p50}ms | ` +
      `click internal: p50=${internalClick.p50}ms | draw calls: ${gpuInstances?.drawCalls ?? 'N/A'}`,
  );

  return {
    available: true,
    domNodes,
    coldStart: {
      headlessInternalMs: summarize(headlessInternal),
      headlessWallMs: summarize(headlessWall),
      headlessV8BootMs: summarize(headlessV8),
      headlessReactEvalMs: summarize(headlessReact),
      offscreenGpuWallMs: summarize(gpuWall),
      offscreenGpuInternalMs: summarize(gpuInternalTotal),
      offscreenGpuInitMs: summarize(gpuInitMs),
      offscreenSceneMs: summarize(gpuSceneMs),
      offscreenRenderMs: summarize(gpuRenderMs),
      windowedDevtoolsReadyMs: summarize(windowedColdStart),
    },
    interaction: {
      engineInternalClickToSceneMs: internalClick,
      devtoolsIpcClickRpcMs: ipcRpcStats,
      devtoolsIpcClickToFrameMs: ipcClickStats,
      windowedFrameCpuMs: ipcFrameCpu,
    },
    memory: {
      headlessMaxRssMb: summarize(headlessRss),
      offscreenGpuMaxRssMb: summarize(gpuRss),
      windowedRssMb: summarize(windowedRss),
      windowedAfterClicksRssMb: ipcAfterRssMb !== null ? +ipcAfterRssMb.toFixed(2) : null,
    },
    size: {
      binaryMb: +binaryMb.toFixed(2),
      snapshotMb: +snapshotMb.toFixed(2),
      totalRuntimeMb: +(binaryMb + snapshotMb).toFixed(2),
      bundleJsKb: +(bundles.keel.jsBytes / 1024).toFixed(1),
      bundleCssKb: +(bundles.keel.cssBytes / 1024).toFixed(1),
    },
    gpu: {
      drawCalls: gpuInstances?.drawCalls ?? null,
      quads: gpuInstances?.quads ?? null,
      glyphs: gpuInstances?.glyphs ?? null,
    },
  };
}

// ---------------------------------------------------------------------------
// 2. Benchmark Webviewless (~/git/webviewless/target/release/wvl-shell)
// ---------------------------------------------------------------------------
async function benchWebviewless(env, bundles) {
  if (!env.comparators.webviewless.installed || !bundles.wvl) {
    console.log('\n[bench-compare] [2/3] Webviewless: 미설치 (skipping)');
    return { available: false, status: '미설치' };
  }
  console.log(`\n[bench-compare] [2/3] Benchmarking Webviewless (release wvl-shell, n=${RUNS})...`);
  const wvlBin = env.comparators.webviewless.shellPath;
  const wvlDir = bundles.wvl.dir;

  // --- A. Cold Start (windowed + Metal GPU + DevTools ready, n=RUNS, 1 warm-up) ---
  const coldStartWall = [];
  const coldStartUptime = [];
  const coldStartRss = [];
  let wvlNodes = null;
  let wvlGpuAdapter = null;
  let wvlLastFrame = null;

  const runWvlColdOnce = async (record) => {
    const port = await getFreePort();
    const t0 = performance.now();
    const proc = spawn(
      wvlBin,
      [
        '--bundle-dir', wvlDir,
        '--devtools-port', String(port),
        '--width', String(VIEWPORT.width),
        '--height', String(VIEWPORT.height),
        '--title', 'WVL Bench Compare',
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    );
    let log = '';
    proc.stdout.on('data', (d) => { log += d; });
    proc.stderr.on('data', (d) => { log += d; });
    try {
      const stats = await waitFor(
        async () => {
          const s = await dtRequest(port, { cmd: 'stats' }, 2000);
          if (!s.ok || (s.frames ?? 0) < 1) return null;
          const found = await dtRequest(port, { cmd: 'find', text: 'Clicks: 0' }, 2000);
          if (!found.ok || !found.matches?.length) return null;
          return s;
        },
        15000,
        5,
        'Webviewless first frame',
      );
      const elapsed = performance.now() - t0;
      const treeRss = measureProcessTreeRss(proc.pid);
      if (wvlNodes === null) {
        wvlNodes = stats.nodes ?? null;
        wvlGpuAdapter = stats.gpu ?? null;
        wvlLastFrame = stats.lastFrame ?? null;
        // Verify zero JS/CSS errors on warm-up
        const diag = await dtRequest(port, { cmd: 'diagnostics' });
        if (diag.jsErrors?.length) {
          throw new Error(`Webviewless JS errors on boot: ${JSON.stringify(diag.jsErrors)}`);
        }
        if (diag.css?.length) {
          console.warn(`  [warn] Webviewless CSS diagnostics: ${JSON.stringify(diag.css)}`);
        }
      }
      if (record) {
        coldStartWall.push(elapsed);
        if (typeof stats.uptimeMs === 'number') coldStartUptime.push(stats.uptimeMs);
        coldStartRss.push(treeRss.treeMb ?? (stats.rssKb ? stats.rssKb / 1024 : NaN));
      }
    } catch (e) {
      throw new Error(`Webviewless cold boot failed: ${e.message}\n${log}`);
    } finally {
      await killProcess(proc);
    }
  };

  await runWvlColdOnce(false); // 1 warm-up
  for (let i = 0; i < RUNS; i++) {
    await runWvlColdOnce(true);
  }

  // --- B. Interaction Roundtrip (1 warm-up + RUNS timed clicks) ---
  const port = await getFreePort();
  const proc = spawn(
    wvlBin,
    [
      '--bundle-dir', wvlDir,
      '--devtools-port', String(port),
      '--width', String(VIEWPORT.width),
      '--height', String(VIEWPORT.height),
      '--title', 'WVL Bench Interaction',
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );
  let clickIpcOnlyMs = [];
  let clickToFrameMs = [];
  let layoutPlusRestyleMs = [];
  let frameCpuMs = null;
  let afterClicksRssMb = null;
  let lastFrameAfter = null;

  try {
    await waitFor(
      async () => {
        const s = await dtRequest(port, { cmd: 'stats' }, 2000);
        if (!s.ok || (s.frames ?? 0) < 1) return null;
        const found = await dtRequest(port, { cmd: 'find', text: 'Clicks: 0' }, 2000);
        return found.ok && found.matches?.length ? s : null;
      },
      15000,
      5,
      'Webviewless interaction ready',
    );
    const btnFind = await dtRequest(port, { cmd: 'find', text: 'Increment' });
    const btnRect = btnFind.matches?.[0]?.rect;
    if (!btnRect) throw new Error('Webviewless DevTools could not find Increment button');
    const clickX = btnRect.x + btnRect.w * 0.5;
    const clickY = btnRect.y + btnRect.h * 0.5;

    // 1 warm-up click
    const warmRes = await dtRequest(port, { cmd: 'click', x: clickX, y: clickY });
    if (!warmRes.ok) throw new Error(`Webviewless warm-up click failed: ${JSON.stringify(warmRes)}`);
    await waitFor(async () => {
      const f = await dtRequest(port, { cmd: 'find', text: 'Clicks: 1' });
      return f.ok && f.matches?.length > 0;
    }, 5000, 2, 'Webviewless warm-up click commit');

    for (let i = 0; i < RUNS; i++) {
      const expected = `Clicks: ${i + 2}`;
      const before = await dtRequest(port, { cmd: 'stats' });
      const framesBefore = before.frames ?? 0;

      const t0 = performance.now();
      const clickRes = await dtRequest(port, { cmd: 'click', x: clickX, y: clickY });
      const ipcElapsed = performance.now() - t0;
      if (!clickRes.ok) throw new Error(`Webviewless click ${i + 1} failed: ${JSON.stringify(clickRes)}`);
      clickIpcOnlyMs.push(ipcElapsed);

      const afterStats = await waitFor(
        async () => {
          const s = await dtRequest(port, { cmd: 'stats' });
          return (s.frames ?? 0) > framesBefore ? s : null;
        },
        5000,
        1,
        `Webviewless frame after click ${i + 1}`,
      );
      clickToFrameMs.push(performance.now() - t0);
      if (typeof afterStats.lastLayoutMs === 'number' && typeof afterStats.lastRestyleMs === 'number') {
        layoutPlusRestyleMs.push(afterStats.lastLayoutMs + afterStats.lastRestyleMs);
      }

      const verify = await dtRequest(port, { cmd: 'find', text: expected });
      if (!verify.matches?.length) {
        throw new Error(`Webviewless counter did not reach "${expected}"`);
      }
    }

    const finalStats = await dtRequest(port, { cmd: 'stats' });
    const finalRss = measureProcessTreeRss(proc.pid);
    frameCpuMs = finalStats.frameCpuMs ?? null;
    lastFrameAfter = finalStats.lastFrame ?? wvlLastFrame;
    afterClicksRssMb = finalRss.treeMb ?? (finalStats.rssKb ? finalStats.rssKb / 1024 : null);
  } finally {
    await killProcess(proc);
  }

  const binaryMb = fileSizeMb(wvlBin);
  console.log(
    `  -> Webviewless cold: p50=${summarize(coldStartWall).p50}ms | ` +
      `click->frame IPC: p50=${summarize(clickToFrameMs).p50}ms (frameCpu p50=${frameCpuMs?.p50?.toFixed?.(2) ?? 'N/A'}ms) | ` +
      `RSS: p50=${summarize(coldStartRss).p50}MB`,
  );

  return {
    available: true,
    domNodes: wvlNodes,
    gpuAdapter: wvlGpuAdapter,
    coldStart: {
      windowedDevtoolsReadyMs: summarize(coldStartWall),
      uptimeAtFirstFrameMs: summarize(coldStartUptime),
    },
    interaction: {
      devtoolsIpcClickRpcMs: summarize(clickIpcOnlyMs),
      devtoolsIpcClickToFrameMs: summarize(clickToFrameMs),
      frameCpuMs,
      layoutPlusRestyleMs: summarize(layoutPlusRestyleMs),
    },
    memory: {
      windowedRssMb: summarize(coldStartRss),
      windowedAfterClicksRssMb: afterClicksRssMb !== null ? +afterClicksRssMb.toFixed(2) : null,
    },
    size: {
      binaryMb: +binaryMb.toFixed(2),
      totalRuntimeMb: +binaryMb.toFixed(2),
      bundleJsKb: +(bundles.wvl.jsBytes / 1024).toFixed(1),
      bundleCssKb: +(bundles.wvl.cssBytes / 1024).toFixed(1),
    },
    gpu: {
      drawCalls: null,
      reason: 'wvl-shell FrameStats does not expose GPU draw call count (only rects/texts/layers/gradients)',
      lastFrame: lastFrameAfter,
    },
  };
}

// ---------------------------------------------------------------------------
// 3. Benchmark Headless Chrome (puppeteer-core)
// ---------------------------------------------------------------------------
function startStaticServer(dir) {
  const mime = { '.html': 'text/html; charset=utf-8', '.js': 'application/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8' };
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanPath = (req.url || '/').split('?')[0];
      const rel = cleanPath === '/' ? 'index.html' : cleanPath.replace(/^\/+/, '');
      const full = path.join(dir, rel);
      if (!fs.existsSync(full) || !fs.statSync(full).isFile()) {
        res.writeHead(404);
        res.end('not found');
        return;
      }
      const ext = path.extname(full);
      res.writeHead(200, { 'Content-Type': mime[ext] ?? 'application/octet-stream', 'Cache-Control': 'no-store' });
      fs.createReadStream(full).pipe(res);
    });
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolve({ server, url: `http://127.0.0.1:${port}/` });
    });
  });
}

async function benchChrome(env, bundles) {
  if (!env.comparators.chrome.installed) {
    console.log('\n[bench-compare] [3/3] Headless Chrome: 미설치 (skipping)');
    return { available: false, status: '미설치' };
  }
  console.log(`\n[bench-compare] [3/3] Benchmarking Headless Chrome (puppeteer-core, n=${RUNS})...`);
  const chromeExe = env.comparators.chrome.executablePath;
  const { server, url } = await startStaticServer(bundles.web.dir);

  const launchOpts = {
    executablePath: chromeExe,
    headless: true,
    args: ['--no-sandbox', '--disable-dev-shm-usage', `--window-size=${VIEWPORT.width},${VIEWPORT.height}`],
  };

  try {
    // --- A. Cold Start + Process-Tree RSS (n=RUNS, 1 warm-up) ---
    const coldStartMs = [];
    const treeRssSamples = [];
    const mainRssSamples = [];
    const procCounts = [];

    const runChromeColdOnce = async (record) => {
      const t0 = performance.now();
      const browser = await puppeteer.launch(launchOpts);
      try {
        const page = await browser.newPage();
        await page.setViewport({ width: VIEWPORT.width, height: VIEWPORT.height, deviceScaleFactor: 2 });
        await page.goto(url, { waitUntil: 'load' });
        await page.waitForFunction(
          () => document.getElementById('counter-value')?.textContent?.trim() === 'Clicks: 0',
          { timeout: 10000 },
        );
        // Wait for first paint commit (rAF)
        await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => r())));
        const elapsed = performance.now() - t0;

        const pid = browser.process()?.pid;
        const rss = pid ? measureProcessTreeRss(pid) : { mainMb: null, treeMb: null, processCount: 0 };

        if (record) {
          coldStartMs.push(elapsed);
          if (rss.treeMb !== null) treeRssSamples.push(rss.treeMb);
          if (rss.mainMb !== null) mainRssSamples.push(rss.mainMb);
          if (rss.processCount > 0) procCounts.push(rss.processCount);
        }
      } finally {
        await browser.close();
      }
    };

    await runChromeColdOnce(false); // 1 warm-up
    for (let i = 0; i < RUNS; i++) {
      await runChromeColdOnce(true);
    }

    // --- B. Interaction Roundtrip (in-page click->rAF, in-page click->DOM+layout, and CDP page.click) ---
    const browser = await puppeteer.launch(launchOpts);
    let inPageClickToRafMs = null;
    let inPageClickToLayoutMs = null;
    let cdpClickMs = null;
    let afterClicksRss = null;
    let domNodes = null;

    try {
      const page = await browser.newPage();
      await page.setViewport({ width: VIEWPORT.width, height: VIEWPORT.height, deviceScaleFactor: 2 });
      await page.goto(url, { waitUntil: 'load' });
      await page.waitForFunction(
        () => document.getElementById('counter-value')?.textContent?.trim() === 'Clicks: 0',
      );
      domNodes = await page.evaluate(() => document.querySelectorAll('*').length);

      // 1) In-page click -> requestAnimationFrame paint (1 warm-up + RUNS)
      const inPageRaf = await page.evaluate(async (n) => {
        const btn = document.getElementById('btn-increment');
        const counter = document.getElementById('counter-value');
        const clickAndRaf = () =>
          new Promise((resolve) => {
            const t0 = performance.now();
            btn.click();
            requestAnimationFrame(() => {
              resolve({ ms: performance.now() - t0, text: counter.textContent.trim() });
            });
          });
        const warm = await clickAndRaf();
        if (warm.text !== 'Clicks: 1') throw new Error(`Chrome warm-up click failed: ${warm.text}`);
        const samples = [];
        for (let i = 0; i < n; i++) {
          const r = await clickAndRaf();
          if (r.text !== `Clicks: ${i + 2}`) {
            throw new Error(`Chrome rAF click mismatch: expected Clicks: ${i + 2}, got ${r.text}`);
          }
          samples.push(r.ms);
        }
        return samples;
      }, RUNS);
      inPageClickToRafMs = summarize(inPageRaf);

      // Reload fresh page for in-page click -> React DOM commit + forced layout (without 60Hz rAF vsync wait)
      await page.reload({ waitUntil: 'load' });
      await page.waitForFunction(
        () => document.getElementById('counter-value')?.textContent?.trim() === 'Clicks: 0',
      );
      const inPageLayout = await page.evaluate(async (n) => {
        const btn = document.getElementById('btn-increment');
        const counter = document.getElementById('counter-value');
        const clickAndLayout = () =>
          new Promise((resolve) => {
            const t0 = performance.now();
            const obs = new MutationObserver(() => {
              obs.disconnect();
              // Force synchronous Blink style + layout flush right after React commits
              void counter.getBoundingClientRect().width;
              resolve({ ms: performance.now() - t0, text: counter.textContent.trim() });
            });
            obs.observe(counter, { childList: true, characterData: true, subtree: true });
            btn.click();
          });
        const warm = await clickAndLayout();
        if (warm.text !== 'Clicks: 1') throw new Error(`Chrome layout warm-up failed: ${warm.text}`);
        const samples = [];
        for (let i = 0; i < n; i++) {
          const r = await clickAndLayout();
          if (r.text !== `Clicks: ${i + 2}`) {
            throw new Error(`Chrome layout click mismatch: ${r.text}`);
          }
          samples.push(r.ms);
        }
        return samples;
      }, RUNS);
      inPageClickToLayoutMs = summarize(inPageLayout);

      // Reload fresh page for end-to-end CDP `page.click` + rAF paint
      await page.reload({ waitUntil: 'load' });
      await page.waitForFunction(
        () => document.getElementById('counter-value')?.textContent?.trim() === 'Clicks: 0',
      );
      // 1 warm-up CDP click
      await page.click('#btn-increment');
      await page.waitForFunction(
        () => document.getElementById('counter-value')?.textContent?.trim() === 'Clicks: 1',
      );
      const cdpSamples = [];
      for (let i = 0; i < RUNS; i++) {
        const expected = `Clicks: ${i + 2}`;
        const t0 = performance.now();
        await page.click('#btn-increment');
        await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => r())));
        cdpSamples.push(performance.now() - t0);
        const text = await page.$eval('#counter-value', (el) => el.textContent.trim());
        if (text !== expected) throw new Error(`Chrome CDP click mismatch: expected ${expected}, got ${text}`);
      }
      cdpClickMs = summarize(cdpSamples);

      const pid = browser.process()?.pid;
      afterClicksRss = pid ? measureProcessTreeRss(pid) : null;
    } finally {
      await browser.close();
    }

    const appBundleMb = dirSizeMb(env.comparators.chrome.appBundlePath);
    const frameworkMb = dirSizeMb(env.comparators.chrome.frameworkPath);
    const avgProcs = procCounts.length
      ? +(procCounts.reduce((a, b) => a + b, 0) / procCounts.length).toFixed(1)
      : null;

    console.log(
      `  -> Chrome cold: p50=${summarize(coldStartMs).p50}ms | ` +
        `click->rAF: p50=${inPageClickToRafMs.p50}ms (DOM+layout ${inPageClickToLayoutMs.p50}ms, CDP ${cdpClickMs.p50}ms) | ` +
        `tree RSS: p50=${summarize(treeRssSamples).p50}MB (main ${summarize(mainRssSamples).p50}MB, ~${avgProcs} procs)`,
    );

    return {
      available: true,
      domNodes,
      coldStart: {
        browserLaunchToFirstPaintMs: summarize(coldStartMs),
      },
      interaction: {
        inPageClickToRafMs: inPageClickToRafMs,
        inPageClickToDomLayoutMs: inPageClickToLayoutMs,
        cdpClickToRafMs: cdpClickMs,
      },
      memory: {
        processTreeRssMb: summarize(treeRssSamples),
        mainProcessOnlyRssMb: summarize(mainRssSamples),
        avgProcessCount: avgProcs,
        afterClicksTreeRssMb: afterClicksRss?.treeMb ? +afterClicksRss.treeMb.toFixed(2) : null,
        afterClicksMainRssMb: afterClicksRss?.mainMb ? +afterClicksRss.mainMb.toFixed(2) : null,
        afterClicksProcessCount: afterClicksRss?.processCount ?? null,
      },
      size: {
        appBundleMb: appBundleMb !== null ? +appBundleMb.toFixed(1) : null,
        frameworkMb: frameworkMb !== null ? +frameworkMb.toFixed(1) : null,
        totalRuntimeMb: appBundleMb !== null ? +appBundleMb.toFixed(1) : null,
        bundleJsKb: +(bundles.web.jsBytes / 1024).toFixed(1),
        bundleCssKb: +(bundles.web.cssBytes / 1024).toFixed(1),
      },
      gpu: {
        drawCalls: null,
        reason: 'Chrome/Skia internal GPU draw call count is not exposed via CDP or DOM APIs',
      },
    };
  } finally {
    await new Promise((r) => server.close(() => r()));
  }
}

// ---------------------------------------------------------------------------
// Report generation (Markdown + JSON)
// ---------------------------------------------------------------------------
function renderMarkdown(report) {
  const { environment: env, results } = report;
  const k = results.keel;
  const w = results.webviewless;
  const c = results.chrome;

  const lines = [];
  lines.push(`# Comparative Benchmark Report — Keel vs Webviewless vs Headless Chrome`);
  lines.push('');
  lines.push(`- **Timestamp**: ${env.timestamp}`);
  lines.push(`- **OS / CPU / RAM**: ${env.os} · ${env.cpu} · ${env.memoryGb} GB`);
  lines.push(`- **Toolchains**: Node ${env.node} · ${env.rustc} · ${env.chromeVersion ?? 'Chrome N/A'}`);
  lines.push(`- **Methodology**: \`n=${env.runs}\` timed runs after \`${env.warmup}\` warm-up run; release builds; identical React 18 interactive app (\`examples/bench-compare\`, viewport \`${env.viewport.width}x${env.viewport.height}\`).`);
  lines.push('');
  lines.push('## 1. Headline Summary Table (`p50 / p95 / min`, release, `n=' + env.runs + '`)');
  lines.push('');
  lines.push('| Metric | Keel (release + V8 snapshot) | Webviewless (`wvl-shell` release) | Headless Chrome (`puppeteer-core`) |');
  lines.push('| :--- | :--- | :--- | :--- |');

  // Cold start rows (explicitly separated by execution mode so no differences are hidden)
  lines.push(
    `| **Cold Start — Headless (no GPU, internal)** | ${fmtMs(k.coldStart.headlessInternalMs)} | N/A (release는 windowed 전용) | N/A (브라우저 풀 프로세스) |`,
  );
  lines.push(
    `| **Cold Start — Headless (no GPU, subprocess wall)** | ${fmtMs(k.coldStart.headlessWallMs)} | N/A | N/A |`,
  );
  lines.push(
    `| **Cold Start — Offscreen GPU (Metal + PNG wall)** | ${fmtMs(k.coldStart.offscreenGpuWallMs)} | N/A (\`--offscreen\`은 debug 전용) | N/A |`,
  );
  lines.push(
    `| **Cold Start — Windowed / First Paint (e2e wall)** | ${fmtMs(k.coldStart.windowedDevtoolsReadyMs)} | ${w.available ? fmtMs(w.coldStart.windowedDevtoolsReadyMs) : '미설치'} | ${c.available ? fmtMs(c.coldStart.browserLaunchToFirstPaintMs) : '미설치'} |`,
  );

  // Interaction roundtrip rows (engine-internal vs IPC/CDP clearly separated)
  lines.push(
    `| **Interaction — Engine Internal (click → layout/scene or rAF)** | ${k.interaction.engineInternalClickToSceneMs.p50.toFixed(3)} / ${k.interaction.engineInternalClickToSceneMs.p95.toFixed(3)} / ${k.interaction.engineInternalClickToSceneMs.min.toFixed(3)} ms (\`--bench\` click→React→Stylo→Taffy→Scene) | ${w.available && w.interaction.frameCpuMs?.p50 != null ? `frameCpu p50=${w.interaction.frameCpuMs.p50.toFixed(2)} / p95=${w.interaction.frameCpuMs.p95.toFixed(2)} ms (layout+restyle p50=${w.interaction.layoutPlusRestyleMs.p50?.toFixed(2) ?? 'N/A'} ms)` : '미설치'} | ${c.available ? `${fmtMs(c.interaction.inPageClickToRafMs)} (click→rAF); DOM+layout: ${fmtMs(c.interaction.inPageClickToDomLayoutMs)}` : '미설치'} |`,
  );
  lines.push(
    `| **Interaction — End-to-End IPC/CDP (click → next frame)** | ${fmtMs(k.interaction.devtoolsIpcClickToFrameMs)} (DevTools TCP; RPC only ${k.interaction.devtoolsIpcClickRpcMs.p50.toFixed(2)} ms) | ${w.available ? `${fmtMs(w.interaction.devtoolsIpcClickToFrameMs)} (DevTools TCP; RPC only ${w.interaction.devtoolsIpcClickRpcMs.p50.toFixed(2)} ms)` : '미설치'} | ${c.available ? `${fmtMs(c.interaction.cdpClickToRafMs)} (CDP \`page.click\` → rAF)` : '미설치'} |`,
  );

  // Memory (Max RSS)
  lines.push(
    `| **Max RSS — Headless / Offscreen GPU (\`p50 / p95\`)** | Headless: ${fmtMb(k.memory.headlessMaxRssMb)}<br>Offscreen GPU: ${fmtMb(k.memory.offscreenGpuMaxRssMb)} | N/A | N/A |`,
  );
  lines.push(
    `| **Max RSS — Live Process Tree (\`p50 / p95\`)** | Windowed: ${fmtMb(k.memory.windowedRssMb)} (after clicks: ${k.memory.windowedAfterClicksRssMb?.toFixed(1) ?? 'N/A'} MB, 1 proc) | ${w.available ? `Windowed: ${fmtMb(w.memory.windowedRssMb)} (after clicks: ${w.memory.windowedAfterClicksRssMb?.toFixed(1) ?? 'N/A'} MB, 1 proc)` : '미설치'} | ${c.available ? `**Tree total**: ${fmtMb(c.memory.processTreeRssMb)} (~${c.memory.avgProcessCount} procs; after clicks: ${c.memory.afterClicksTreeRssMb?.toFixed(1) ?? 'N/A'} MB)<br>Main-only: ${fmtMb(c.memory.mainProcessOnlyRssMb)}` : '미설치'} |`,
  );

  // Binary / Runtime Size
  lines.push(
    `| **Binary / Runtime Size (on disk)** | **${k.size.totalRuntimeMb.toFixed(2)} MB** (\`keel-shell\` ${k.size.binaryMb.toFixed(2)} MB + \`base.snapshot\` ${k.size.snapshotMb.toFixed(2)} MB) | ${w.available ? `**${w.size.binaryMb.toFixed(2)} MB** (\`wvl-shell\`)` : '미설치'} | ${c.available ? `**${c.size.appBundleMb.toFixed(1)} MB** (\`Google Chrome.app\`; Framework ${c.size.frameworkMb.toFixed(1)} MB)` : '미설치'} |`,
  );

  // GPU Draw Calls
  const wvlGpuStr = w.available
    ? `미계측/N/A (FrameStats 미노출; rects=${w.gpu.lastFrame?.rects ?? '?'}, texts=${w.gpu.lastFrame?.texts ?? '?'}, layers=${w.gpu.lastFrame?.layers ?? '?'})`
    : '미설치';
  lines.push(
    `| **GPU Draw Calls** | **${k.gpu.drawCalls} draw calls** (${k.gpu.quads} quads, ${k.gpu.glyphs} glyphs) | ${wvlGpuStr} | 미계측/N/A (Chrome/Skia 내부 draw call 미노출) |`,
  );

  lines.push('');
  lines.push('## 2. Detailed Breakdown & Transparency Notes');
  lines.push('');
  lines.push('### Keel Breakdown');
  lines.push(`- **DOM nodes**: ${k.domNodes} | **Bundle**: JS ${k.size.bundleJsKb} KB, CSS ${k.size.bundleCssKb} KB (identical React 18 production bundle as Chrome)`);
  lines.push(`- **Headless Cold Start internals**: V8 boot+DOM p50=${k.coldStart.headlessV8BootMs.p50.toFixed(2)} ms · React eval p50=${k.coldStart.headlessReactEvalMs.p50.toFixed(2)} ms · Total (no GPU) p50=${k.coldStart.headlessInternalMs.p50.toFixed(2)} ms`);
  lines.push(`- **Offscreen GPU breakdown**: GPU init p50=${k.coldStart.offscreenGpuInitMs.p50.toFixed(2)} ms · Scene build p50=${k.coldStart.offscreenSceneMs.p50.toFixed(2)} ms · Offscreen PNG p50=${k.coldStart.offscreenRenderMs.p50.toFixed(2)} ms`);
  lines.push(`- **Click verification**: \`--bench\` verified \`#counter-value\` -> \`"${k.interaction.engineInternalClickToSceneMs.verifiedCounterAfter}"\` (1 warm-up + 20 timed clicks); DevTools IPC verified every click up to \`Clicks: ${env.runs + 1}\`.`);
  lines.push('');

  if (w.available) {
    lines.push('### Webviewless (`~/git/webviewless`) Breakdown');
    lines.push(`- **DOM/UI nodes**: ${w.domNodes} | **GPU**: ${w.gpuAdapter ?? 'N/A'} | **Bundle**: JS ${w.size.bundleJsKb} KB, CSS ${w.size.bundleCssKb} KB (built via \`@wvl/react\` reconciler into \`/tmp/keel-bench-compare/wvl\`, reference repo untouched)`);
    lines.push(`- **Cold Start**: Windowed launch + Metal surface + QuickJS + first presented frame (\`frames >= 1\`, \`Clicks: 0\`), uptime p50=${w.coldStart.uptimeAtFirstFrameMs.p50?.toFixed(2) ?? 'N/A'} ms.`);
    lines.push(`- **Interaction**: Coordinate click via DevTools TCP; raw RPC p50=${w.interaction.devtoolsIpcClickRpcMs.p50.toFixed(2)} ms, click → next frame presented p50=${w.interaction.devtoolsIpcClickToFrameMs.p50.toFixed(2)} ms, engine \`frameCpuMs\` p50=${w.interaction.frameCpuMs?.p50?.toFixed(2) ?? 'N/A'} ms.`);
    lines.push('');
  }

  if (c.available) {
    lines.push('### Headless Chrome Breakdown');
    lines.push(`- **DOM elements**: ${c.domNodes} | **Bundle**: JS ${c.size.bundleJsKb} KB, CSS ${c.size.bundleCssKb} KB (byte-identical to Keel)`);
    lines.push(`- **Process-tree RSS**: Summed across main browser + GPU + renderer + utility child processes via \`ps -eo pid,ppid,rss\` (avg ${c.memory.avgProcessCount} processes). Main process alone is ${c.memory.mainProcessOnlyRssMb.p50.toFixed(1)} MB p50, which omits GPU/renderer memory — total tree RSS (${c.memory.processTreeRssMb.p50.toFixed(1)} MB p50) is the true footprint.`);
    lines.push(`- **Interaction**: In-page \`click -> rAF\` (${c.interaction.inPageClickToRafMs.p50.toFixed(2)} ms p50) includes Chrome's 60Hz vsync frame scheduling; in-page \`click -> React commit + forced layout\` is ${c.interaction.inPageClickToDomLayoutMs.p50.toFixed(2)} ms p50 (note: Chrome coarsens \`performance.now()\` to 0.1 ms for Spectre mitigation); full CDP \`page.click -> rAF\` is ${c.interaction.cdpClickToRafMs.p50.toFixed(2)} ms p50.`);
    lines.push('');
  }

  lines.push('## 3. Auto-Detected Comparator Availability');
  lines.push('');
  lines.push('| Comparator | Status | Path / Checked Locations |');
  lines.push('| :--- | :--- | :--- |');
  lines.push(`| Keel | ${env.comparators.keel.status} | \`${env.comparators.keel.shellPath}\` |`);
  lines.push(`| Webviewless | ${env.comparators.webviewless.status} | \`${env.comparators.webviewless.shellPath}\` |`);
  lines.push(`| Headless Chrome | ${env.comparators.chrome.status} | \`${env.comparators.chrome.executablePath ?? 'N/A'}\` |`);
  for (const other of env.comparators.others) {
    const loc = other.installed ? `\`${other.path}\`` : `checked: ${(other.checked ?? []).map((x) => `\`${x}\``).join(', ')}`;
    lines.push(`| ${other.name} | **${other.status}** | ${loc} |`);
  }
  lines.push('');

  return lines.join('\n');
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------
async function main() {
  const env = detectEnvironment();
  console.log(`[bench-compare] OS: ${env.os} | CPU: ${env.cpu} | runs=${RUNS} (1 warm-up)`);
  console.log('[bench-compare] Building identical React 18 benchmark bundles into /tmp/keel-bench-compare...');
  const bundles = await buildBundles(env);

  const keel = await benchKeel(env, bundles);
  const webviewless = await benchWebviewless(env, bundles);
  const chrome = await benchChrome(env, bundles);

  const report = {
    environment: env,
    bundles: {
      appDir: path.relative(repoRoot, appDir),
      keelJsBytes: bundles.keel.jsBytes,
      keelCssBytes: bundles.keel.cssBytes,
      wvlJsBytes: bundles.wvl?.jsBytes ?? null,
      wvlCssBytes: bundles.wvl?.cssBytes ?? null,
      webJsBytes: bundles.web.jsBytes,
      webCssBytes: bundles.web.cssBytes,
    },
    results: { keel, webviewless, chrome },
  };

  const md = renderMarkdown(report);
  const ts = new Date().toISOString().replace(/[:.]/g, '-');
  const defaultPrefix = path.join(repoRoot, 'validation', `bench-compare-${ts}`);
  const prefix = CLI_OUT
    ? path.resolve(repoRoot, CLI_OUT.replace(/\.(json|md)$/i, ''))
    : defaultPrefix;

  fs.mkdirSync(path.dirname(prefix), { recursive: true });
  const jsonPath = `${prefix}.json`;
  const mdPath = `${prefix}.md`;
  fs.writeFileSync(jsonPath, JSON.stringify(report, null, 2) + '\n');
  fs.writeFileSync(mdPath, md + '\n');

  console.log('\n' + md);
  console.log(`[bench-compare] Wrote JSON report: ${path.relative(repoRoot, jsonPath)}`);
  console.log(`[bench-compare] Wrote Markdown report: ${path.relative(repoRoot, mdPath)}`);
}

main().catch((err) => {
  console.error('[bench-compare] FAILED:', err);
  process.exit(1);
});
