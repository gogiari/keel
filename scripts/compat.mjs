#!/usr/bin/env node
// AI-compatibility harness: renders typical AI-written UI tasks natively (keel-shell)
// and in headless Chrome (React DOM), then compares element boxes and pixels.
//
//   node scripts/compat.mjs [--only <task>] [--release] [--no-build]
//
// Output: validation/compat-<timestamp>/{report.json, summary.md, <task>/{native,web,diff,compare}.png}
// Measures only — it never changes engine code.

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import * as esbuild from 'esbuild';
import puppeteer from 'puppeteer-core';
import pixelmatch from 'pixelmatch';
import { PNG } from 'pngjs';
import { nativeBuildOptions, vendorBuildOptions } from '../packages/cli/src/dev.mjs';
import { request } from '../packages/cli/src/devtools-client.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const appDir = path.join(root, 'examples/compat');
const tasksDir = path.join(appDir, 'src/tasks');
const VIEWPORT = { width: 800, height: 600 };
const DPR = 1;
// An element counts as misplaced when any edge or size differs by more than this
// (typically text-metric drift), and as broken beyond BROKEN_PX or when it is
// missing on one side (typically an unsupported layout feature).
const POSITION_TOLERANCE_PX = 4;
const BROKEN_PX = 16;

function findChrome() {
  if (process.env.CHROME_PATH) return process.env.CHROME_PATH;
  const candidates = [
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Chromium.app/Contents/MacOS/Chromium',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
  ];
  return candidates.find((p) => fs.existsSync(p)) ?? candidates[0];
}

function parseCliArgs(argv) {
  let only = null;
  let release = false;
  let noBuild = false;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--only') {
      only = argv[++i] ?? null;
    } else if (arg.startsWith('--only=')) {
      only = arg.slice('--only='.length);
    } else if (arg === '--release') {
      release = true;
    } else if (arg === '--no-build') {
      noBuild = true;
    }
  }
  return { only, release, noBuild };
}

const { only, release, noBuild } = parseCliArgs(process.argv.slice(2));
const CHROME = findChrome();

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const hash = (s) => crypto.createHash('sha1').update(s).digest('hex').slice(0, 16);

function entrySource(task) {
  return `import { createRoot } from 'react-dom/client';
import Task from './src/tasks/${task}/index.tsx';
let root = document.getElementById('root');
if (!root) {
  root = document.createElement('div');
  root.id = 'root';
  document.body.appendChild(root);
}
createRoot(root).render(<Task />);
`;
}

async function buildNative(task, outDir, vendor) {
  const opts = nativeBuildOptions(appDir, outDir);
  delete opts.entryPoints;
  opts.write = false;
  opts.stdin = {
    contents: entrySource(task),
    resolveDir: appDir,
    loader: 'tsx',
    sourcefile: `${task}.entry.tsx`,
  };
  const startedAt = Date.now();
  const t0 = performance.now();
  const result = await esbuild.build(opts);
  const js = result.outputFiles.find((f) => f.path.endsWith('.js'));
  const css = result.outputFiles.find((f) => f.path.endsWith('.css'));
  if (!js) throw new Error(`esbuild produced no JS output for native task ${task}`);
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, 'vendor.js'), vendor.contents);
  fs.writeFileSync(path.join(outDir, 'bundle.js'), js.contents);
  if (css) fs.writeFileSync(path.join(outDir, 'bundle.css'), css.contents);
  fs.writeFileSync(path.join(outDir, 'manifest.json'), JSON.stringify({
    buildId: '1',
    startedAt,
    writtenAt: Date.now(),
    buildMs: performance.now() - t0,
    vendor: 'vendor.js',
    vendorHash: hash(vendor.contents),
    js: 'bundle.js',
    css: css ? 'bundle.css' : null,
    jsHash: hash(js.contents),
    cssHash: css ? hash(css.contents) : '',
    errors: [],
  }));
}

async function buildWeb(task, outDir) {
  fs.mkdirSync(outDir, { recursive: true });
  await esbuild.build({
    stdin: {
      contents: entrySource(task),
      resolveDir: appDir,
      loader: 'tsx',
      sourcefile: `${task}.entry.tsx`,
    },
    bundle: true,
    format: 'iife',
    platform: 'browser',
    outdir: outDir,
    entryNames: 'bundle',
    jsx: 'automatic',
    define: { 'process.env.NODE_ENV': '"production"' },
    logLevel: 'silent',
  });
  const hasCss = fs.existsSync(path.join(outDir, 'bundle.css'));
  fs.writeFileSync(
    path.join(outDir, 'index.html'),
    `<!doctype html><html><head><meta charset="utf-8">\n${hasCss ? '<link rel="stylesheet" href="bundle.css">' : ''}</head><body><div id="root"></div><script src="bundle.js"></script></body></html>`,
  );
}

function findRootNode(node) {
  if (!node) return null;
  if (node.attrs?.id === 'root' || node.id === 'root') return node;
  for (const child of node.children ?? []) {
    const found = findRootNode(child);
    if (found) return found;
  }
  return null;
}

function nativeElements(node, out = []) {
  for (const child of node?.children ?? []) {
    if (!child.tag) continue; // text node
    out.push({ tag: String(child.tag).toLowerCase(), rect: child.rect ?? null });
    nativeElements(child, out);
  }
  return out;
}

async function renderNative(task, bundleDir, port, binary) {
  const offscreenTmp = path.join(bundleDir, 'offscreen.png');
  const proc = spawn(
    binary,
    [
      '--bundle-dir', bundleDir,
      '--offscreen', offscreenTmp,
      '--devtools-port', String(port),
      '--width', String(VIEWPORT.width),
      '--height', String(VIEWPORT.height),
      '--dpr', String(DPR),
      '--title', `compat:${task}`,
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );
  let log = '';
  let exited = false;
  let exitCode = null;
  proc.stdout.on('data', (d) => { log += d; });
  proc.stderr.on('data', (d) => { log += d; });
  proc.on('exit', (code) => {
    exited = true;
    exitCode = code;
  });

  try {
    const dt = (cmd, a = {}) => request(port, { cmd, ...a });
    const t0 = Date.now();
    let record;
    for (;;) {
      try {
        const res = await dt('hmr');
        const recs = res.records ?? [];
        if (recs.length) {
          record = recs[0];
          break;
        }
      } catch {
        /* not listening yet */
      }
      if (exited) {
        throw new Error(`keel-shell exited early (code ${exitCode}) before loading task ${task}\n${log}`);
      }
      if (Date.now() - t0 > 15000) {
        throw new Error(`keel-shell did not load the app within 15s\n${log}`);
      }
      await sleep(50);
    }

    const stats = await dt('stats');
    const scale = stats?.viewport?.scale ?? DPR;
    if (record.status !== 'applied') {
      return { ok: false, error: record.error ?? record.status, log, scale, stats };
    }

    const treeResp = await dt('tree', { root: 'root' });
    const rootNode = findRootNode(treeResp.tree) ?? treeResp.tree;
    const diagnostics = await dt('diagnostics');
    const shot = path.join(path.dirname(bundleDir), 'native.png');
    await dt('screenshot', { path: shot });
    return {
      ok: true,
      elements: nativeElements(rootNode),
      diagnostics,
      stats,
      screenshot: shot,
      scale,
      log,
    };
  } finally {
    if (!exited) proc.kill('SIGTERM');
  }
}

async function renderWeb(browser, webDir, scale) {
  const page = await browser.newPage();
  await page.setViewport({ ...VIEWPORT, deviceScaleFactor: scale });
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(`file://${path.join(webDir, 'index.html')}`, { waitUntil: 'load' });
  await page.evaluate(() => document.fonts.ready);
  // Compare final states: let CSS animations/transitions finish first.
  await page.evaluate(() => Promise.all(document.getAnimations().map((a) => a.finished.catch(() => {}))));
  const elements = await page.evaluate(() => {
    const out = [];
    const walk = (el) => {
      for (const c of el.children) {
        const r = c.getBoundingClientRect();
        const visible = getComputedStyle(c).display !== 'none';
        out.push({
          tag: c.tagName.toLowerCase(),
          rect: visible ? { x: r.x, y: r.y, w: r.width, h: r.height } : null,
        });
        walk(c);
      }
    };
    const rootEl = document.getElementById('root');
    if (rootEl) walk(rootEl);
    return out;
  });
  const shot = path.join(path.dirname(webDir), 'web.png');
  await page.screenshot({ path: shot });
  await page.close();
  return { elements, screenshot: shot, errors };
}

function compareBoxes(native, web) {
  const n = Math.min(native.length, web.length);
  const structureMatches = native.length === web.length && native.every((e, i) => e.tag === web[i].tag);
  const errors = [];
  for (let i = 0; i < n; i++) {
    const a = native[i].rect;
    const b = web[i].rect;
    const bInvisible = !b || (b.w === 0 && b.h === 0);
    const aInvisible = !a || (a.w === 0 && a.h === 0);
    if (aInvisible && bInvisible) continue;
    const err = aInvisible || bInvisible
      ? Infinity
      : Math.max(Math.abs(a.x - b.x), Math.abs(a.y - b.y), Math.abs(a.w - b.w), Math.abs(a.h - b.h));
    errors.push({ index: i, tag: web[i].tag, err, native: a, web: b });
  }
  const misplaced = errors.filter((e) => e.err > POSITION_TOLERANCE_PX);
  const broken = errors.filter((e) => e.err > BROKEN_PX);
  const finite = errors.map((e) => e.err).filter(Number.isFinite).sort((x, y) => x - y);
  return {
    structureMatches,
    nativeCount: native.length,
    webCount: web.length,
    compared: errors.length,
    misplaced: misplaced.length,
    misplacedRatio: errors.length ? misplaced.length / errors.length : 0,
    broken: broken.length,
    medianErr: finite.length ? finite[Math.floor(finite.length / 2)] : 0,
    maxErr: errors.length ? Math.max(...errors.map((e) => e.err)) : 0,
    worst: [...errors].sort((x, y) => y.err - x.err).slice(0, 3).map((e) => ({
      tag: e.tag,
      err: Number.isFinite(e.err) ? +e.err.toFixed(1) : 'missing',
      native: e.native,
      web: e.web,
    })),
  };
}

function comparePixels(nativePng, webPng, diffPath) {
  const a = PNG.sync.read(fs.readFileSync(nativePng));
  const b = PNG.sync.read(fs.readFileSync(webPng));
  const width = Math.min(a.width, b.width);
  const height = Math.min(a.height, b.height);
  const crop = (img) => {
    if (img.width === width && img.height === height) return img.data;
    const out = Buffer.alloc(width * height * 4);
    for (let y = 0; y < height; y++) {
      img.data.copy(out, y * width * 4, y * img.width * 4, y * img.width * 4 + width * 4);
    }
    return out;
  };
  const diff = new PNG({ width, height });
  const changed = pixelmatch(crop(a), crop(b), diff.data, width, height, { threshold: 0.1, includeAA: false });
  fs.writeFileSync(diffPath, PNG.sync.write(diff));
  // native | web | diff, for reviewing a task at a glance.
  const gap = 8;
  const sheet = new PNG({ width: width * 3 + gap * 2, height });
  sheet.data.fill(255);
  [crop(a), crop(b), diff.data].forEach((src, i) => {
    for (let y = 0; y < height; y++) {
      src.copy(sheet.data, (y * sheet.width + i * (width + gap)) * 4, y * width * 4, (y + 1) * width * 4);
    }
  });
  fs.writeFileSync(path.join(path.dirname(diffPath), 'compare.png'), PNG.sync.write(sheet));
  return { ratio: changed / (width * height), sizeMismatch: a.width !== b.width || a.height !== b.height };
}

function diagMessage(entry) {
  return typeof entry === 'string' ? entry : (entry?.message ?? JSON.stringify(entry));
}

/** Maps Keel diagnostics and known native element gaps to stable feature keys. */
function featureKeys(diag, elements) {
  const keys = new Set();
  for (const err of diag?.jsErrors ?? []) {
    keys.add(`js: ${diagMessage(err).slice(0, 80)}`);
  }
  for (const err of [...(diag?.css ?? []), ...(diag?.cssErrors ?? []), ...(diag?.hmrErrors ?? [])]) {
    keys.add(`css/hmr: ${diagMessage(err).slice(0, 80)}`);
  }
  const nativeElementGaps = {
    select: 'element: <select>',
    img: 'element: <img>',
    table: 'layout: table',
    svg: 'element: <svg>',
    canvas: 'element: <canvas>',
  };
  for (const e of elements ?? []) {
    if (nativeElementGaps[e.tag]) keys.add(nativeElementGaps[e.tag]);
  }
  return [...keys];
}

function summarizeStats(stats) {
  if (!stats) return null;
  return {
    nodes: stats.nodes ?? null,
    rssKb: stats.rssKb ?? null,
    jsHeapBytes: stats.jsHeapBytes ?? null,
    lastLayoutMs: stats.lastLayoutMs ?? null,
    lastRestyleMs: stats.lastRestyleMs ?? null,
  };
}

function verdict(r) {
  if (!r.native.ok) return 'fail';
  if (r.boxes.misplaced === 0 && r.pixels.ratio < 0.02) return 'match';
  if (r.boxes.broken === 0 && r.pixels.ratio < 0.1) return 'close';
  return 'mismatch';
}

async function main() {
  const profile = release ? 'release' : 'debug';
  const binary = path.join(root, 'target', profile, 'keel-shell');
  if (!noBuild) {
    const build = spawnSync(
      'cargo',
      ['build', '-p', 'keel-shell', ...(release ? ['--release'] : [])],
      { cwd: root, stdio: 'inherit' },
    );
    if (build.status !== 0) throw new Error('cargo build -p keel-shell failed');
  } else if (!fs.existsSync(binary)) {
    throw new Error(`--no-build was set, but ${binary} does not exist`);
  }

  const tasks = fs.readdirSync(tasksDir)
    .filter((t) => fs.existsSync(path.join(tasksDir, t, 'index.tsx')) && (!only || t === only))
    .sort();
  if (tasks.length === 0) {
    throw new Error(only ? `unknown compat task: ${only}` : `no compat tasks found in ${tasksDir}`);
  }

  if (!fs.existsSync(CHROME)) {
    throw new Error(`Chrome executable not found at ${CHROME}. Set CHROME_PATH to override.`);
  }

  const runDir = path.join(root, 'validation', `compat-${new Date().toISOString().replace(/[:.]/g, '-')}`);
  fs.mkdirSync(runDir, { recursive: true });

  const vendorOpts = { ...vendorBuildOptions(), write: false };
  const vendor = (await esbuild.build(vendorOpts)).outputFiles[0];
  const browser = await puppeteer.launch({
    executablePath: CHROME,
    headless: true,
    args: ['--hide-scrollbars', '--force-color-profile=srgb', '--disable-gpu-rasterization'],
  });

  const results = [];
  try {
    for (const [i, task] of tasks.entries()) {
      const taskDir = path.join(runDir, task);
      const nativeDir = path.join(taskDir, 'native-bundle');
      const webDir = path.join(taskDir, 'web-bundle');
      await buildNative(task, nativeDir, vendor);
      await buildWeb(task, webDir);
      const native = await renderNative(task, nativeDir, 7950 + i, binary);
      const web = await renderWeb(browser, webDir, native.scale ?? DPR);
      const r = {
        task,
        native: { ok: native.ok, error: native.error ?? null },
        stats: summarizeStats(native.stats),
        webErrors: web.errors,
      };
      if (native.ok) {
        r.boxes = compareBoxes(native.elements, web.elements);
        r.pixels = comparePixels(native.screenshot, web.screenshot, path.join(taskDir, 'diff.png'));
        r.features = featureKeys(native.diagnostics, native.elements);
        r.jsErrors = (native.diagnostics?.jsErrors ?? []).map(diagMessage);
      } else {
        r.features = [];
        r.jsErrors = [];
      }
      r.verdict = verdict(r);
      results.push(r);
      const px = r.pixels ? `${(r.pixels.ratio * 100).toFixed(1)}% px` : '';
      const bx = r.boxes
        ? `${r.boxes.misplaced}/${r.boxes.compared} misplaced, ${r.boxes.broken} broken, median ${r.boxes.medianErr.toFixed(1)}px`
        : r.native.error;
      console.log(`${r.verdict.padEnd(8)} ${task.padEnd(16)} ${bx} ${px}`);
    }
  } finally {
    await browser.close();
  }

  // Aggregate unsupported features/diagnostics by how many tasks they affect.
  const featureTasks = new Map();
  for (const r of results) {
    for (const f of r.features) {
      featureTasks.set(f, [...(featureTasks.get(f) ?? []), r.task]);
    }
  }
  const topFeatures = [...featureTasks.entries()]
    .sort((a, b) => b[1].length - a[1].length)
    .map(([feature, ts]) => ({ feature, tasks: ts.length, which: ts }));

  const counts = { match: 0, close: 0, mismatch: 0, fail: 0 };
  for (const r of results) counts[r.verdict]++;

  const report = {
    date: new Date().toISOString(),
    profile,
    viewport: { ...VIEWPORT, dpr: DPR },
    criteria: {
      misplaced: `an element whose x, y, width or height differs by more than ${POSITION_TOLERANCE_PX}px`,
      broken: `differs by more than ${BROKEN_PX}px, or is missing on one side`,
      match: 'no misplaced elements and < 2% of pixels differ',
      close: 'no broken elements and < 10% of pixels differ (small drift, usually text metrics)',
    },
    counts,
    matchRate: results.length ? counts.match / results.length : 0,
    usableRate: results.length ? (counts.match + counts.close) / results.length : 0,
    topFeatures,
    results,
  };
  fs.writeFileSync(path.join(runDir, 'report.json'), JSON.stringify(report, null, 2));

  const esc = (s) => String(s).replace(/\|/g, '\\|');
  const md = [
    `# Keel compatibility run ${report.date} (${profile})`,
    '',
    `${results.length} tasks · match ${counts.match} · close ${counts.close} · mismatch ${counts.mismatch} · fail ${counts.fail} — match rate ${(report.matchRate * 100).toFixed(0)}%, match+close ${(report.usableRate * 100).toFixed(0)}%.`,
    '',
    `Criteria: misplaced = ${report.criteria.misplaced}; broken = ${report.criteria.broken}. match = ${report.criteria.match}. close = ${report.criteria.close}.`,
    '',
    '| Task | Verdict | Misplaced (>4px) | Broken (>16px/missing) | Median box error | Pixels differing | Native gaps / diagnostics |',
    '| --- | --- | --- | --- | --- | --- | --- |',
    ...results.map((r) => `| ${r.task} | ${r.verdict} | ${r.boxes ? `${r.boxes.misplaced}/${r.boxes.compared}` : '–'} | ${r.boxes ? r.boxes.broken : '–'} | ${r.boxes ? `${r.boxes.medianErr.toFixed(1)}px` : '–'} | ${r.pixels ? `${(r.pixels.ratio * 100).toFixed(1)}%` : '–'} | ${esc(r.native.ok ? r.features.join(', ') || '–' : `boot failed: ${r.native.error}`)} |`),
    '',
    '## Diagnostics & native gaps by tasks affected',
    '',
    '| Feature | Tasks | Which |',
    '| --- | --- | --- |',
    ...topFeatures.map((f) => `| ${esc(f.feature)} | ${f.tasks} | ${f.which.join(', ')} |`),
  ].join('\n');
  fs.writeFileSync(path.join(runDir, 'summary.md'), `${md}\n`);
  console.log(`\n${md}\n\nreport: ${path.relative(root, runDir)}`);
}

main().catch((e) => {
  console.error(e.stack ?? e);
  process.exit(1);
});
