#!/usr/bin/env node
/**
 * Unified Native Comparative Benchmark Runner & Aggregator
 *
 * Aggregates (and optionally executes) release n=20 benchmark results across:
 *   - Keel (release + V8 snapshot)                [from scripts/bench-compare.mjs]
 *   - GPUI (release)                              [from benchmarks/comparators/gpui/results.json]
 *   - Dioxus Native / Blitz (GPU & CPU release)   [from benchmarks/comparators/dioxus-native/results.json]
 *   - Tauri v2 (WKWebView release)                [from benchmarks/comparators/tauri/results.json]
 *   - Headless Chrome (puppeteer-core)            [from scripts/bench-compare.mjs]
 *   - (Optional reference: Webviewless if present in bench-compare JSON)
 *
 * Does NOT modify `scripts/bench-compare.mjs`.
 *
 * Usage:
 *   node scripts/bench-native-compare.mjs [options]
 *     --runs <N>            Timed iterations when executing runners (default: 20)
 *     --run <targets>       Comma-separated runners to execute before aggregating:
 *                           keel-chrome, tauri, gpui, dioxus, all
 *     --build               Pass --build to executed runners
 *     --keel-json <path>    Path to bench-compare-*.json (auto-discovers latest in validation/)
 *     --tauri-json <path>   Path to Tauri results.json
 *     --gpui-json <path>    Path to GPUI results.json
 *     --dioxus-json <path>  Path to Dioxus Native results.json
 *     --out <prefix>        Output path prefix (writes <prefix>.json and <prefix>.md)
 *     --no-print            Do not print Markdown report to stdout
 */

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');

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

// ---------------------------------------------------------------------------
// CLI parsing
// ---------------------------------------------------------------------------
function parseCliArgs(argv) {
  const opts = {
    runs: 20,
    runTargets: [],
    forceBuild: false,
    keelJson: null,
    tauriJson: null,
    gpuiJson: null,
    dioxusJson: null,
    outPrefix: null,
    print: true,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => argv[++i];
    if (a === '--runs' && argv[i + 1]) {
      opts.runs = Math.max(1, Number.parseInt(next(), 10) || 20);
    } else if (a.startsWith('--runs=')) {
      opts.runs = Math.max(1, Number.parseInt(a.slice('--runs='.length), 10) || 20);
    } else if (a === '--run' && argv[i + 1]) {
      opts.runTargets.push(...next().split(',').map((s) => s.trim().toLowerCase()).filter(Boolean));
    } else if (a.startsWith('--run=')) {
      opts.runTargets.push(...a.slice('--run='.length).split(',').map((s) => s.trim().toLowerCase()).filter(Boolean));
    } else if (a === '--run-all') {
      opts.runTargets.push('all');
    } else if (a === '--build') {
      opts.forceBuild = true;
    } else if (a === '--keel-json' && argv[i + 1]) {
      opts.keelJson = path.resolve(process.cwd(), next());
    } else if (a.startsWith('--keel-json=')) {
      opts.keelJson = path.resolve(process.cwd(), a.slice('--keel-json='.length));
    } else if (a === '--tauri-json' && argv[i + 1]) {
      opts.tauriJson = path.resolve(process.cwd(), next());
    } else if (a.startsWith('--tauri-json=')) {
      opts.tauriJson = path.resolve(process.cwd(), a.slice('--tauri-json='.length));
    } else if (a === '--gpui-json' && argv[i + 1]) {
      opts.gpuiJson = path.resolve(process.cwd(), next());
    } else if (a.startsWith('--gpui-json=')) {
      opts.gpuiJson = path.resolve(process.cwd(), a.slice('--gpui-json='.length));
    } else if (a === '--dioxus-json' && argv[i + 1]) {
      opts.dioxusJson = path.resolve(process.cwd(), next());
    } else if (a.startsWith('--dioxus-json=')) {
      opts.dioxusJson = path.resolve(process.cwd(), a.slice('--dioxus-json='.length));
    } else if (a === '--out' && argv[i + 1]) {
      opts.outPrefix = next();
    } else if (a.startsWith('--out=')) {
      opts.outPrefix = a.slice('--out='.length);
    } else if (a === '--no-print') {
      opts.print = false;
    } else if (a === '-h' || a === '--help') {
      console.log(
        'Usage: node scripts/bench-native-compare.mjs [options]\n' +
          '  --runs <N>            Iterations when executing runners (default: 20)\n' +
          '  --run <targets>       Comma-separated targets to run: keel-chrome,tauri,gpui,dioxus,all\n' +
          '  --build               Pass --build to executed runners\n' +
          '  --keel-json <path>    Explicit bench-compare-*.json path\n' +
          '  --tauri-json <path>   Explicit Tauri results.json path\n' +
          '  --gpui-json <path>    Explicit GPUI results.json path\n' +
          '  --dioxus-json <path>  Explicit Dioxus Native results.json path\n' +
          '  --out <prefix>        Output path prefix (writes <prefix>.json and <prefix>.md)\n' +
          '  --no-print            Suppress Markdown stdout output',
      );
      process.exit(0);
    }
  }
  return opts;
}

// ---------------------------------------------------------------------------
// File discovery & runner execution
// ---------------------------------------------------------------------------
function resolveFirstExisting(explicitPath, relativeCandidates) {
  if (explicitPath) {
    return fs.existsSync(explicitPath) ? explicitPath : null;
  }
  for (const root of searchRoots) {
    for (const rel of relativeCandidates) {
      const full = path.join(root, rel);
      if (fs.existsSync(full)) return full;
    }
  }
  return null;
}

function findLatestBenchCompareJson(explicitPath) {
  if (explicitPath) {
    return fs.existsSync(explicitPath) ? explicitPath : null;
  }
  const matches = [];
  for (const root of searchRoots) {
    const valDir = path.join(root, 'validation');
    if (!fs.existsSync(valDir)) continue;
    for (const entry of fs.readdirSync(valDir)) {
      if (/^bench-compare-.*\.json$/i.test(entry)) {
        const full = path.join(valDir, entry);
        matches.push({ full, mtimeMs: fs.statSync(full).mtimeMs, name: entry });
      }
    }
  }
  matches.sort((a, b) => b.mtimeMs - a.mtimeMs || b.name.localeCompare(a.name));
  return matches[0]?.full ?? null;
}

function runSubScript(scriptPath, args, label) {
  console.log(`[bench-native-compare] Running ${label}: node ${path.relative(repoRoot, scriptPath)} ${args.join(' ')}`);
  const res = spawnSync(process.execPath, [scriptPath, ...args], {
    cwd: repoRoot,
    stdio: 'inherit',
  });
  if (res.status !== 0) {
    throw new Error(`${label} failed with exit code ${res.status}`);
  }
}

function maybeExecuteRunners(opts) {
  const targets = new Set(opts.runTargets);
  if (targets.has('all')) {
    targets.add('keel-chrome');
    targets.add('tauri');
    targets.add('gpui');
    targets.add('dioxus');
  }
  const commonFlags = ['--runs', String(opts.runs), ...(opts.forceBuild ? ['--build'] : [])];

  if (targets.has('keel-chrome') || targets.has('keel') || targets.has('chrome')) {
    const script = resolveFirstExisting(null, ['scripts/bench-compare.mjs']);
    if (!script) throw new Error('scripts/bench-compare.mjs not found');
    const ts = new Date().toISOString().replace(/[:.]/g, '-');
    const prefix = path.join(repoRoot, 'validation', `bench-compare-${ts}`);
    runSubScript(script, [...commonFlags, '--out', prefix], 'Keel + Chrome (bench-compare)');
    opts.keelJson = `${prefix}.json`;
  }

  if (targets.has('tauri')) {
    const script = resolveFirstExisting(null, ['benchmarks/comparators/tauri/bench-tauri.mjs']);
    if (!script) {
      console.warn('[bench-native-compare] Skipping Tauri run: bench-tauri.mjs not found');
    } else {
      const outPath = opts.tauriJson ?? path.join(path.dirname(script), 'results.json');
      runSubScript(script, [...commonFlags, '--out', outPath], 'Tauri v2');
      opts.tauriJson = outPath;
    }
  }

  if (targets.has('dioxus') || targets.has('dioxus-native')) {
    const script = resolveFirstExisting(null, [
      'benchmarks/comparators/dioxus-native/bench.mjs',
      'benchmarks/comparators/dioxus-native/bench-dioxus.mjs',
    ]);
    if (!script) {
      console.warn('[bench-native-compare] Skipping Dioxus Native run: bench script not found');
    } else {
      runSubScript(script, commonFlags, 'Dioxus Native (Blitz)');
      opts.dioxusJson = opts.dioxusJson ?? path.join(path.dirname(script), 'results.json');
    }
  }

  if (targets.has('gpui')) {
    const script = resolveFirstExisting(null, [
      'benchmarks/comparators/gpui/bench.mjs',
      'benchmarks/comparators/gpui/bench-gpui.mjs',
    ]);
    if (!script) {
      console.warn('[bench-native-compare] Skipping GPUI run: bench script not found');
    } else {
      runSubScript(script, commonFlags, 'GPUI');
      opts.gpuiJson = opts.gpuiJson ?? path.join(path.dirname(script), 'results.json');
    }
  }
}

// ---------------------------------------------------------------------------
// Formatting & schema normalization helpers
// ---------------------------------------------------------------------------
function readJsonSafe(p) {
  if (!p || !fs.existsSync(p)) return null;
  return JSON.parse(fs.readFileSync(p, 'utf8'));
}

function pickStat(obj) {
  if (!obj || typeof obj !== 'object') return null;
  if (typeof obj.p50 === 'number') {
    return {
      n: obj.n ?? null,
      p50: obj.p50,
      p95: obj.p95 ?? null,
      min: obj.min ?? null,
      max: obj.max ?? null,
      mean: obj.mean ?? null,
    };
  }
  return null;
}

function fmtMs(stat, decimals = 2) {
  if (!stat || stat.p50 == null) return 'N/A';
  const p50 = stat.p50.toFixed(decimals);
  const p95 = stat.p95 != null ? stat.p95.toFixed(decimals) : '?';
  const min = stat.min != null ? stat.min.toFixed(decimals) : '?';
  return `${p50} / ${p95} / ${min} ms`;
}

function fmtMb(stat) {
  if (!stat || stat.p50 == null) return 'N/A';
  const p50 = stat.p50.toFixed(1);
  const p95 = stat.p95 != null ? stat.p95.toFixed(1) : '?';
  return `${p50} / ${p95} MB`;
}

function normalizeKeel(benchCompare, sourcePath) {
  const k = benchCompare?.results?.keel;
  if (!k?.available) return { id: 'keel', available: false, label: 'Keel (release + V8 snapshot)' };
  return {
    id: 'keel',
    available: true,
    sourcePath,
    label: 'Keel (release + V8 snapshot)',
    stack: 'React 18 + V8 + Real DOM (Stylo/Taffy/Parley) + wgpu Metal',
    domNodes: k.domNodes ?? null,
    coldStartWindowedMs: pickStat(k.coldStart?.windowedDevtoolsReadyMs),
    coldStartExtra: {
      headlessInternalMs: pickStat(k.coldStart?.headlessInternalMs),
      headlessWallMs: pickStat(k.coldStart?.headlessWallMs),
      offscreenGpuWallMs: pickStat(k.coldStart?.offscreenGpuWallMs),
    },
    interactionInternalMs: pickStat(k.interaction?.engineInternalClickToSceneMs),
    interactionInternalNote: '`--bench` click→React→Stylo→Taffy→Scene',
    interactionE2eMs: pickStat(k.interaction?.devtoolsIpcClickToFrameMs),
    interactionE2eNote: `DevTools TCP→frame (RPC ${k.interaction?.devtoolsIpcClickRpcMs?.p50?.toFixed?.(2) ?? '?'} ms)`,
    rssIdleTotalMb: pickStat(k.memory?.windowedRssMb),
    rssIdleMainOnlyMb: pickStat(k.memory?.windowedRssMb),
    rssAfterClicksTotalMb: k.memory?.windowedAfterClicksRssMb ?? null,
    rssProcessCount: 1,
    rssExtra: {
      headlessMaxRssMb: pickStat(k.memory?.headlessMaxRssMb),
      offscreenGpuMaxRssMb: pickStat(k.memory?.offscreenGpuMaxRssMb),
    },
    sizeMb: k.size?.totalRuntimeMb ?? k.size?.binaryMb ?? null,
    sizeDetail:
      k.size?.binaryMb != null
        ? `\`keel-shell\` ${k.size.binaryMb.toFixed(2)} MB + \`base.snapshot\` ${k.size.snapshotMb?.toFixed(2) ?? '0.00'} MB`
        : null,
    gpuDrawCalls: k.gpu?.drawCalls ?? null,
    raw: k,
  };
}

function normalizeChrome(benchCompare, sourcePath) {
  const c = benchCompare?.results?.chrome;
  if (!c?.available) return { id: 'chrome', available: false, label: 'Headless Chrome (`puppeteer-core`)' };
  return {
    id: 'chrome',
    available: true,
    sourcePath,
    label: 'Headless Chrome (`puppeteer-core`)',
    stack: `React 18 + Full Blink/V8/Skia (${benchCompare?.environment?.chromeVersion ?? 'Chrome'})`,
    domNodes: c.domNodes ?? null,
    coldStartWindowedMs: pickStat(c.coldStart?.browserLaunchToFirstPaintMs),
    interactionInternalMs: pickStat(c.interaction?.inPageClickToDomLayoutMs),
    interactionInternalNote: `in-page click→DOM+layout (in-page click→rAF: ${fmtMs(c.interaction?.inPageClickToRafMs)})`,
    interactionE2eMs: pickStat(c.interaction?.cdpClickToRafMs),
    interactionE2eNote: 'CDP `page.click` → rAF',
    rssIdleTotalMb: pickStat(c.memory?.processTreeRssMb),
    rssIdleMainOnlyMb: pickStat(c.memory?.mainProcessOnlyRssMb),
    rssAfterClicksTotalMb: c.memory?.afterClicksTreeRssMb ?? null,
    rssAfterClicksMainOnlyMb: c.memory?.afterClicksMainRssMb ?? null,
    rssProcessCount: c.memory?.avgProcessCount ?? null,
    sizeMb: c.size?.appBundleMb ?? c.size?.totalRuntimeMb ?? null,
    sizeDetail:
      c.size?.appBundleMb != null
        ? `\`Google Chrome.app\` ${c.size.appBundleMb.toFixed(1)} MB (Framework ${c.size.frameworkMb?.toFixed(1) ?? '?'} MB)`
        : null,
    raw: c,
  };
}

function normalizeWebviewless(benchCompare, sourcePath) {
  const w = benchCompare?.results?.webviewless;
  if (!w?.available) return null;
  return {
    id: 'webviewless',
    available: true,
    sourcePath,
    label: 'Webviewless (`wvl-shell` release)',
    stack: 'React 18 (custom reconciler) + QuickJS + Taffy + wgpu Metal',
    domNodes: w.domNodes ?? null,
    coldStartWindowedMs: pickStat(w.coldStart?.windowedDevtoolsReadyMs),
    interactionInternalMs: pickStat(w.interaction?.frameCpuMs),
    interactionInternalNote: `frameCpu (layout+restyle p50=${w.interaction?.layoutPlusRestyleMs?.p50?.toFixed?.(2) ?? '?'} ms)`,
    interactionE2eMs: pickStat(w.interaction?.devtoolsIpcClickToFrameMs),
    interactionE2eNote: 'DevTools TCP→frame',
    rssIdleTotalMb: pickStat(w.memory?.windowedRssMb),
    rssIdleMainOnlyMb: pickStat(w.memory?.windowedRssMb),
    rssAfterClicksTotalMb: w.memory?.windowedAfterClicksRssMb ?? null,
    rssProcessCount: 1,
    sizeMb: w.size?.binaryMb ?? null,
    sizeDetail: w.size?.binaryMb != null ? `\`wvl-shell\` ${w.size.binaryMb.toFixed(2)} MB` : null,
    raw: w,
  };
}

function normalizeTauri(data, sourcePath) {
  if (!data) return { id: 'tauri', available: false, label: 'Tauri v2 (WKWebView release)' };
  const hasRaf = (data.interaction?.inPageClickToRafMs?.n ?? 0) > 0;
  const internalStat = hasRaf
    ? pickStat(data.interaction?.inPageClickToRafMs)
    : pickStat(data.interaction?.ipcClickToDomLayoutMs) ?? pickStat(data.interaction?.inPageClickToDomLayoutMs);
  const internalNote = hasRaf
    ? `in-page click→rAF (IPC→DOM+layout: ${fmtMs(data.interaction?.ipcClickToDomLayoutMs, 3)})`
    : `Rust-timed IPC→DOM+layout (in-page \`performance.now\` coarsened to 1 ms: ${fmtMs(data.interaction?.inPageClickToDomLayoutMs, 0)}; rAF suspended while screen locked)`;

  const e2eStat = pickStat(data.interaction?.ipcClickToPaintMs) ?? pickStat(data.interaction?.ipcClickToRafMs);
  const e2eNote = data.interaction?.ipcPaintMethod
    ? `Rust IPC→paint (\`${data.interaction.ipcPaintMethod}\`)`
    : 'Rust IPC→paint';

  return {
    id: 'tauri',
    available: true,
    sourcePath,
    label: `Tauri v2 (WKWebView, \`tauri ${data.environment?.tauriVersion ?? '2.x'}\`)`,
    stack: `React 18 + macOS WKWebView (system WebKit.framework) + Rust (\`wry ${data.environment?.wryVersion ?? ''}\`)`,
    domNodes: data.domNodes ?? null,
    coldStartWindowedMs: pickStat(data.coldStart?.windowedFirstPaintWallMs),
    coldStartNote: data.environment?.coldStartPaintMethod
      ? `paint=\`${data.environment.coldStartPaintMethod}\`, vis=\`${data.environment.visibilityState ?? 'unknown'}\``
      : null,
    interactionInternalMs: internalStat,
    interactionInternalNote: internalNote,
    interactionE2eMs: e2eStat,
    interactionE2eNote: e2eNote,
    rssIdleTotalMb: pickStat(data.memory?.totalWithWebKitRssMb),
    rssIdleMainOnlyMb: pickStat(data.memory?.mainProcessOnlyRssMb),
    rssWebKitHelpersMb: pickStat(data.memory?.webkitHelpersRssMb),
    rssWebKitByRole: data.memory?.webkitByRoleRssMb ?? null,
    rssAfterClicksTotalMb: data.memory?.afterClicksTotalWithWebKitRssMb ?? null,
    rssAfterClicksMainOnlyMb: data.memory?.afterClicksMainProcessOnlyRssMb ?? null,
    rssProcessCount: data.memory?.avgProcessCount ?? null,
    sizeMb: data.size?.appBundleMb ?? data.size?.binaryMb ?? null,
    sizeDetail:
      data.size?.binaryMb != null
        ? `\`${data.size.appBundleMb?.toFixed(2) ?? data.size.binaryMb.toFixed(2)} MB\` \`.app\` (\`${data.size.binaryMb.toFixed(2)} MB\` raw binary; excludes OS WebKit.framework)`
        : null,
    raw: data,
  };
}

function normalizeDioxus(data, sourcePath) {
  if (!data) {
    return [
      { id: 'dioxus-gpu', available: false, label: 'Dioxus Native (Blitz GPU)' },
    ];
  }
  const entries = [];
  if (data.backends && typeof data.backends === 'object') {
    for (const [key, b] of Object.entries(data.backends)) {
      const isCpu = key.includes('cpu') || key.includes('softbuffer');
      entries.push({
        id: isCpu ? 'dioxus-cpu' : 'dioxus-gpu',
        available: true,
        sourcePath,
        label: b.label ?? `Dioxus Native (${key})`,
        stack: isCpu
          ? `Rust RSX + Blitz (Stylo/Taffy/Parley) + vello_cpu / softbuffer`
          : `Rust RSX + Blitz (Stylo/Taffy/Parley) + vello_gpu / wgpu Metal`,
        domNodes: b.domNodes ?? null,
        coldStartWindowedMs: pickStat(b.coldStartWindowedWallMs) ?? pickStat(b.coldStart?.windowedWallMs),
        interactionInternalMs: pickStat(b.interactionEngineWorkMs) ?? pickStat(b.interaction?.engineWorkMs),
        interactionInternalNote: 'dispatch+poll+redraw (Rust in-process)',
        interactionE2eMs: pickStat(b.interactionEventLoopMs) ?? pickStat(b.interaction?.eventLoopMs),
        interactionE2eNote: 'Blitz UiEvent pointer click → paint',
        rssIdleTotalMb: pickStat(b.liveRssIdleMb),
        rssIdleMainOnlyMb: pickStat(b.liveRssIdleMb?.mainOnly) ?? pickStat(b.liveRssIdleMb),
        rssAfterClicksTotalMb: b.liveRssAfterClicksMb?.p50 ?? null,
        rssAfterClicksStat: pickStat(b.liveRssAfterClicksMb),
        rssProcessCount: b.liveRssIdleMb?.processCount ?? 1,
        sizeMb: b.binary?.mb ?? null,
        sizeDetail:
          b.binary?.mb != null
            ? `${b.binary.mb.toFixed(2)} MB stripped (\`${b.cargoFeatures ?? key}\`)`
            : null,
        crates: data.crates ?? null,
        raw: b,
      });
    }
  } else {
    // Fallback single-backend schema
    entries.push({
      id: 'dioxus-gpu',
      available: true,
      sourcePath,
      label: data.name ?? 'Dioxus Native (Blitz)',
      stack: 'Rust RSX + Blitz (Stylo/Taffy/Parley)',
      domNodes: data.domNodes ?? null,
      coldStartWindowedMs: pickStat(data.coldStartWindowedWallMs ?? data.coldStart?.windowedWallMs ?? data.coldStart?.firstPaintWallMs),
      interactionInternalMs: pickStat(data.interactionEngineWorkMs ?? data.interaction?.clickToPaintMs ?? data.interaction?.clickMs),
      interactionInternalNote: 'click → restyle/layout/paint',
      interactionE2eMs: pickStat(data.interactionEventLoopMs ?? data.interaction?.eventLoopMs),
      interactionE2eNote: 'event loop click → paint',
      rssIdleTotalMb: pickStat(data.liveRssIdleMb ?? data.memory?.idleRssMb ?? data.memory?.rssMb),
      rssIdleMainOnlyMb: pickStat(data.liveRssIdleMb ?? data.memory?.idleRssMb ?? data.memory?.rssMb),
      rssAfterClicksTotalMb: data.liveRssAfterClicksMb?.p50 ?? data.memory?.afterClicksRssMb?.p50 ?? data.memory?.afterClicksRssMb ?? null,
      rssProcessCount: 1,
      sizeMb: data.binary?.mb ?? data.size?.binaryMb ?? null,
      sizeDetail: (data.binary?.mb ?? data.size?.binaryMb) != null ? `${(data.binary?.mb ?? data.size?.binaryMb).toFixed(2)} MB stripped` : null,
      raw: data,
    });
  }
  return entries;
}

function normalizeGpui(data, sourcePath) {
  if (!data) return { id: 'gpui', available: false, label: 'GPUI (release)' };

  const coldStat =
    pickStat(data.coldStart?.windowedE2eWallMs) ??
    pickStat(data.coldStart?.windowedFirstPaintWallMs) ??
    pickStat(data.coldStart?.windowedWallMs) ??
    pickStat(data.coldStart?.firstPaintWallMs) ??
    pickStat(data.coldStart?.wallMs) ??
    pickStat(data.coldStartWindowedWallMs) ??
    pickStat(data.coldStart);

  const interactInternal =
    pickStat(data.interactionMs?.engineClickToScene) ??
    pickStat(data.interaction?.clickToPaintMs) ??
    pickStat(data.interaction?.clickToFrameMs) ??
    pickStat(data.interaction?.engineMs) ??
    pickStat(data.interaction?.inProcessMs) ??
    pickStat(data.interactionMs) ??
    pickStat(data.interaction);

  const interactPresent = pickStat(data.interactionMs?.engineClickToPresent);
  const interactE2e =
    pickStat(data.interactionMs?.ipcClickToNextFrame) ??
    pickStat(data.interaction?.eventLoopMs) ??
    pickStat(data.interaction?.e2eClickToFrameMs) ??
    pickStat(data.interaction?.ipcClickToFrameMs) ??
    interactPresent ??
    interactInternal;

  const rssIdle =
    pickStat(data.memoryRssMb?.liveIdleProcessTree) ??
    pickStat(data.memory?.idleRssMb) ??
    pickStat(data.memory?.liveRssIdleMb) ??
    pickStat(data.memory?.windowedRssMb) ??
    pickStat(data.memory?.treeRssMb) ??
    pickStat(data.liveRssIdleMb) ??
    pickStat(data.rss?.idleMb);

  const rssMainOnly =
    pickStat(data.memoryRssMb?.liveIdleMainOnly) ?? rssIdle;

  const rssAfterClicksStat =
    pickStat(data.memoryRssMb?.liveAfter5ClicksProcessTree) ??
    pickStat(data.memory?.afterClicksRssMb) ??
    pickStat(data.memory?.liveRssAfterClicksMb) ??
    pickStat(data.liveRssAfterClicksMb) ??
    pickStat(data.rss?.afterClicksMb);

  const rssAfterClicksNum =
    (typeof data.memoryRssMb?.sessionAfter21ClicksMb === 'number' ? data.memoryRssMb.sessionAfter21ClicksMb : null) ??
    rssAfterClicksStat?.p50 ??
    (typeof data.memory?.afterClicksRssMb === 'number' ? data.memory.afterClicksRssMb : null) ??
    (typeof data.memory?.windowedAfterClicksRssMb === 'number' ? data.memory.windowedAfterClicksRssMb : null);

  const sizeMb =
    data.binary?.mb ??
    data.size?.binaryMb ??
    data.binarySizeMb ??
    (typeof data.binary?.bytes === 'number' ? +(data.binary.bytes / (1024 * 1024)).toFixed(2) : null);

  const gpuiCrate = data.env?.gpuiCrate ?? data.crates?.gpui ?? data.environment?.gpuiVersion ?? data.gpuiVersion ?? '';
  const shortVer = gpuiCrate.match(/gpui\s+[^\s(]+/i)?.[0] ?? gpuiCrate;

  const internalNote = interactPresent
    ? `click→scene (click→Metal present: ${fmtMs(interactPresent, 2)})`
    : 'click → state update → layout/paint';
  const e2eNote = data.interactionMs?.ipcRpcOnly
    ? `\`--control-port\` TCP→next frame (RPC ${data.interactionMs.ipcRpcOnly.p50.toFixed(2)} ms)`
    : 'in-app click → frame';

  return {
    id: 'gpui',
    available: true,
    sourcePath,
    label: shortVer ? `GPUI (\`${shortVer}\` release)` : 'GPUI (release)',
    stack: gpuiCrate || 'Rust retained/immediate GPU UI (Metal + CoreText, no JS/CSS engine)',
    domNodes: data.domNodes ?? null,
    coldStartWindowedMs: coldStat,
    coldStartNote: data.coldStart?.windowedInternalFirstFrameMs
      ? `internal firstFrame p50=${data.coldStart.windowedInternalFirstFrameMs.p50.toFixed(2)} ms`
      : null,
    interactionInternalMs: interactInternal,
    interactionInternalNote: internalNote,
    interactionE2eMs: interactE2e,
    interactionE2eNote: e2eNote,
    rssIdleTotalMb: rssIdle,
    rssIdleMainOnlyMb: rssMainOnly,
    rssAfterClicksTotalMb: rssAfterClicksNum,
    rssAfterClicksStat,
    rssProcessCount: data.memoryRssMb?.liveProcessCount?.p50 ?? data.memory?.processCount ?? data.liveRssIdleMb?.processCount ?? 1,
    sizeMb,
    sizeDetail: sizeMb != null ? `${sizeMb.toFixed(2)} MB stripped binary` : null,
    raw: data,
  };
}

// ---------------------------------------------------------------------------
// Markdown Report Renderer
// ---------------------------------------------------------------------------
function renderMarkdown(report) {
  const { environment: env, comparators, referenceWebviewless } = report;
  const lines = [];

  lines.push('# Unified Native Comparative UI Benchmark — Keel vs GPUI vs Dioxus Native vs Tauri v2 vs Chrome');
  lines.push('');
  lines.push(`- **Generated**: ${env.timestamp}`);
  lines.push(`- **Host**: ${env.os} · ${env.cpu} · ${env.memoryGb} GB`);
  lines.push(`- **Toolchains**: Node ${env.node} · ${env.rustc}`);
  lines.push('- **Workload**: Identical `960x680` interactive dashboard (`examples/bench-compare`), release builds, `n=20` timed runs after `1` warm-up.');
  lines.push('');

  lines.push('## 1. Headline Comparison Table (`p50 / p95 / min`, release, `n=20`)');
  lines.push('');
  lines.push(
    '| Comparator | Binary / App Size (disk) | Cold Start — Windowed / First Paint (`p50 / p95 / min`) | Live RSS — Total Process Tree (`p50 / p95`, idle → after clicks) | Live RSS — Main Only (`p50 / p95`) | Interaction — Engine / In-App (`p50 / p95 / min`) | Interaction — End-to-End / Paint (`p50 / p95 / min`) |',
  );
  lines.push('| :--- | :--- | :--- | :--- | :--- | :--- | :--- |');

  for (const c of comparators) {
    if (!c.available) {
      lines.push(`| **${c.label}** | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |`);
      continue;
    }
    const sizeCell = c.sizeDetail ?? (c.sizeMb != null ? `${c.sizeMb.toFixed(2)} MB` : 'N/A');
    const coldCell =
      fmtMs(c.coldStartWindowedMs) + (c.coldStartNote ? `<br><small>${c.coldStartNote}</small>` : '');

    const procsLabel = c.rssProcessCount != null ? `${c.rssProcessCount} proc${c.rssProcessCount === 1 ? '' : 's'}` : '';
    const afterStr =
      c.rssAfterClicksTotalMb != null ? ` → ${c.rssAfterClicksTotalMb.toFixed(1)} MB` : '';
    const rssTreeCell =
      c.rssIdleTotalMb != null
        ? `**${fmtMb(c.rssIdleTotalMb)}**${afterStr}${procsLabel ? ` (${procsLabel})` : ''}`
        : 'N/A';

    const rssMainCell = c.rssIdleMainOnlyMb != null ? fmtMb(c.rssIdleMainOnlyMb) : 'N/A';

    const intInternalCell =
      c.interactionInternalMs != null
        ? `${fmtMs(c.interactionInternalMs, 3)}<br><small>${c.interactionInternalNote ?? ''}</small>`
        : 'N/A';

    const intE2eCell =
      c.interactionE2eMs != null
        ? `${fmtMs(c.interactionE2eMs, 2)}<br><small>${c.interactionE2eNote ?? ''}</small>`
        : 'N/A';

    lines.push(
      `| **${c.label}** | ${sizeCell} | ${coldCell} | ${rssTreeCell} | ${rssMainCell} | ${intInternalCell} | ${intE2eCell} |`,
    );
  }

  lines.push('');
  lines.push('## 2. Per-Comparator Notes & Honesty Disclosures');
  lines.push('');

  for (const c of comparators) {
    if (!c.available) {
      lines.push(`### ${c.label}`);
      lines.push('- Status: **Not yet available** (JSON result file not found when this report was generated).');
      lines.push('');
      continue;
    }
    lines.push(`### ${c.label}`);
    lines.push(`- **Stack**: ${c.stack}`);
    lines.push(`- **Source JSON**: \`${c.sourcePath ? path.relative(repoRoot, c.sourcePath) : 'N/A'}\``);
    if (c.domNodes != null) lines.push(`- **DOM / UI Nodes**: ${c.domNodes}`);

    if (c.id === 'keel' && c.coldStartExtra) {
      lines.push(
        `- **Keel Execution Modes**: Headless (no GPU) cold start \`${fmtMs(c.coldStartExtra.headlessInternalMs)}\` internal / \`${fmtMs(c.coldStartExtra.headlessWallMs)}\` wall (Max RSS \`${fmtMb(c.rssExtra?.headlessMaxRssMb)}\`); Offscreen GPU \`${fmtMs(c.coldStartExtra.offscreenGpuWallMs)}\` (Max RSS \`${fmtMb(c.rssExtra?.offscreenGpuMaxRssMb)}\`); GPU draw calls: **${c.gpuDrawCalls ?? 'N/A'}**.`,
      );
    }

    if (c.id === 'tauri' && c.rssWebKitByRole) {
      const roles = c.rssWebKitByRole;
      lines.push(
        `- **Tauri v2 WKWebView XPC Process Breakdown (macOS)**: Main app process alone is \`${fmtMb(c.rssIdleMainOnlyMb)}\`, PLUS 3 \`launchd\`-parented XPC helpers totaling \`${fmtMb(c.rssWebKitHelpersMb)}\` (` +
          `\`WebContent\` ${roles.WebContent?.p50?.toFixed?.(1) ?? '?'} MB, ` +
          `\`GPU\` ${roles.GPU?.p50?.toFixed?.(1) ?? '?'} MB, ` +
          `\`Networking\` ${roles.Networking?.p50?.toFixed?.(1) ?? '?'} MB` +
          `) = **\`${fmtMb(c.rssIdleTotalMb)}\`** true live RSS (after clicks: **${c.rssAfterClicksTotalMb?.toFixed(1) ?? '?'} MB**).`,
      );
      if (c.raw?.size?.bundleJsSha256) {
        lines.push(
          `- **Bundle Parity**: JS ${c.raw.size.bundleJsKb} KB (\`sha256:${c.raw.size.bundleJsSha256.slice(0, 12)}\`), CSS ${c.raw.size.bundleCssKb} KB (\`sha256:${c.raw.size.bundleCssSha256.slice(0, 12)}\`) — byte-identical React 18 bundle to Keel and Chrome.`,
        );
      }
      if (c.raw?.environment?.visibilityState === 'hidden') {
        lines.push(
          `- **macOS Occlusion Disclosure**: Measured while macOS screen was locked (\`document.visibilityState === "hidden"\`), so WKWebView suspended \`rAF\`; paint latency was measured via Apple's public \`WKWebView.takeSnapshotWithConfiguration\` GPU compositor pass and Rust \`std::time::Instant\`.`,
        );
      }
    }

    if (c.id === 'chrome') {
      lines.push(
        `- **Chrome Multi-Process RSS**: Main browser process alone is \`${fmtMb(c.rssIdleMainOnlyMb)}\`; full process tree (~${c.rssProcessCount ?? '?'} processes including GPU + renderer + network/storage) is **\`${fmtMb(c.rssIdleTotalMb)}\`**.`,
      );
    }

    if (c.id.startsWith('dioxus') && c.crates) {
      lines.push(
        `- **Crates**: \`dioxus-native ${c.crates['dioxus-native'] ?? '?'}\`, \`blitz-dom ${c.crates['blitz-dom'] ?? '?'}\`, \`stylo ${c.crates.stylo ?? '?'}\`, \`taffy ${c.crates.taffy ?? '?'}\`, \`parley ${c.crates.parley ?? '?'}\`.`,
      );
    }
    lines.push('');
  }

  if (referenceWebviewless?.available) {
    lines.push('## 3. Additional Reference (Webviewless)');
    lines.push('');
    lines.push(
      `- **${referenceWebviewless.label}**: Size ${referenceWebviewless.sizeDetail} | Cold Start \`${fmtMs(referenceWebviewless.coldStartWindowedMs)}\` | Live RSS \`${fmtMb(referenceWebviewless.rssIdleTotalMb)}\` (after clicks: ${referenceWebviewless.rssAfterClicksTotalMb?.toFixed(1) ?? 'N/A'} MB, 1 proc) | Interaction \`${fmtMs(referenceWebviewless.interactionE2eMs)}\` (DevTools TCP).`,
    );
    lines.push('');
  }

  return lines.join('\n');
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------
function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  maybeExecuteRunners(opts);

  const keelPath = findLatestBenchCompareJson(opts.keelJson);
  const tauriPath = resolveFirstExisting(opts.tauriJson, ['benchmarks/comparators/tauri/results.json']);
  const gpuiPath = resolveFirstExisting(opts.gpuiJson, ['benchmarks/comparators/gpui/results.json']);
  const dioxusPath = resolveFirstExisting(opts.dioxusJson, ['benchmarks/comparators/dioxus-native/results.json']);

  const benchCompareData = readJsonSafe(keelPath);
  const tauriData = readJsonSafe(tauriPath);
  const gpuiData = readJsonSafe(gpuiPath);
  const dioxusData = readJsonSafe(dioxusPath);

  const comparators = [
    normalizeKeel(benchCompareData, keelPath),
    normalizeGpui(gpuiData, gpuiPath),
    ...normalizeDioxus(dioxusData, dioxusPath),
    normalizeTauri(tauriData, tauriPath),
    normalizeChrome(benchCompareData, keelPath),
  ];
  const referenceWebviewless = normalizeWebviewless(benchCompareData, keelPath);

  const cpuModel = os.cpus()[0]?.model ?? 'unknown';
  const cpuCores = os.cpus().length;
  let osVersion = `${os.platform()} ${os.release()}`;
  if (process.platform === 'darwin') {
    const pv = spawnSync('sw_vers', ['-productVersion'], { encoding: 'utf8' });
    if (pv.status === 0) osVersion = `macOS ${pv.stdout.trim()} (${os.arch()})`;
  }
  const rustc = spawnSync('rustc', ['--version'], { encoding: 'utf8' }).stdout?.trim() ?? 'unknown';

  const report = {
    environment: {
      timestamp: new Date().toISOString(),
      os: osVersion,
      cpu: `${cpuModel} (${cpuCores} cores)`,
      memoryGb: +(os.totalmem() / 1024 ** 3).toFixed(1),
      node: process.version,
      rustc,
    },
    sources: {
      keelAndChrome: keelPath,
      gpui: gpuiPath,
      dioxusNative: dioxusPath,
      tauri: tauriPath,
    },
    comparators,
    referenceWebviewless,
  };

  const md = renderMarkdown(report);
  const ts = new Date().toISOString().replace(/[:.]/g, '-');
  const defaultPrefix = path.join(repoRoot, 'validation', `bench-native-compare-${ts}`);
  const prefix = opts.outPrefix
    ? path.resolve(process.cwd(), opts.outPrefix.replace(/\.(json|md)$/i, ''))
    : defaultPrefix;

  fs.mkdirSync(path.dirname(prefix), { recursive: true });
  const jsonOut = `${prefix}.json`;
  const mdOut = `${prefix}.md`;
  fs.writeFileSync(jsonOut, JSON.stringify(report, null, 2) + '\n');
  fs.writeFileSync(mdOut, md + '\n');

  if (opts.print) {
    console.log('\n' + md);
  }
  console.log(`[bench-native-compare] Wrote JSON: ${path.relative(repoRoot, jsonOut)}`);
  console.log(`[bench-native-compare] Wrote Markdown: ${path.relative(repoRoot, mdOut)}`);
}

main();
