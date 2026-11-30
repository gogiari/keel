#!/usr/bin/env node
// End-to-end HMR validation for Keel:
//   1. Boot `keel dev` -> mutate React state via DevTools click
//   2. CSS-only hot-swap -> style updates, React state preserved, zero JS reload
//   3. TSX Fast Refresh edit -> UI updates, React state preserved
//   4. Broken JS syntax error -> rejected at build time, state preserved, recovers on fix
//   5. Runtime render throw -> caught by render guard & rolled back, state preserved, recovers on fix
//   6. Same shell PID throughout & shell binary untouched (zero Rust recompilation)
//
// Usage:
//   node scripts/validate-hmr.mjs [examples/react-tailwind] [--no-build] [--release] [--port N] [--offscreen]

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { request } from '../packages/cli/src/devtools-client.mjs';
import { parseFlags } from '../packages/cli/src/paths.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const flags = parseFlags(process.argv.slice(2), {
  build: true,
  release: false,
  offscreen: false,
  port: String(7900 + Math.floor(Math.random() * 80)),
});

const appDir = path.resolve(root, flags._[0] ?? 'examples/react-tailwind');
const cssFile = path.join(appDir, 'src/app.css');
const tsxFile = path.join(appDir, 'src/App.tsx');
const port = Number(flags.port);
const profile = flags.release ? 'release' : 'debug';

const originals = new Map([
  [cssFile, fs.readFileSync(cssFile, 'utf8')],
  [tsxFile, fs.readFileSync(tsxFile, 'utf8')],
]);

const checks = [];
const latencies = { css: [], tsx: [] };
let devChild = null;
let shellPid = null;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const dt = (cmd, extra = {}) => request(port, { cmd, ...extra }, 10000);

function restoreSources() {
  for (const [file, content] of originals) {
    try {
      fs.writeFileSync(file, content);
    } catch {
      // best effort cleanup
    }
  }
}

function check(name, ok, detail = '') {
  checks.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? ` — ${detail}` : ''}`);
}

async function waitFor(fn, timeoutMs = 15000, label = 'condition') {
  const t0 = Date.now();
  let lastErr = '';
  for (;;) {
    try {
      const value = await fn();
      if (value) return value;
    } catch (err) {
      lastErr = err.message;
    }
    if (Date.now() - t0 > timeoutMs) {
      throw new Error(`timed out waiting for ${label}${lastErr ? ` (${lastErr})` : ''}`);
    }
    await sleep(20);
  }
}

function textOf(node) {
  if (!node) return '';
  if (typeof node.text === 'string') return node.text;
  return (node.children ?? []).map(textOf).join('');
}

async function hmrRecords() {
  const res = await dt('hmr');
  return res.records ?? [];
}

async function bodyText() {
  const res = await dt('tree');
  return textOf(res.tree);
}

async function counterText() {
  const res = await dt('find', { text: 'Clicks:' });
  return res.matches?.[0]?.text ?? '';
}

function hexToRgb(hex) {
  const clean = hex.replace('#', '');
  const r = parseInt(clean.slice(0, 2), 16);
  const g = parseInt(clean.slice(2, 4), 16);
  const b = parseInt(clean.slice(4, 6), 16);
  return { r, g, b };
}

function colorMatches(actual, expectedHex) {
  if (!actual || typeof actual !== 'string') return false;
  const norm = actual.trim().toLowerCase();
  if (norm === expectedHex.toLowerCase()) return true;
  const { r, g, b } = hexToRgb(expectedHex);
  const m = norm.match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/);
  if (!m) return false;
  return Number(m[1]) === r && Number(m[2]) === g && Number(m[3]) === b;
}

function pct(values, p) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  return Number(sorted[Math.round((sorted.length - 1) * p)].toFixed(1));
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

async function applyEdit(file, contents) {
  const before = (await hmrRecords()).length;
  const savedAt = Date.now();
  fs.writeFileSync(file, contents);
  const record = await waitFor(
    async () => {
      const records = await hmrRecords();
      if (records.length <= before) return null;
      const latest = records[records.length - 1];
      if (!latest || latest.kind === 'noop') return null;
      return latest;
    },
    15000,
    `HMR record for ${path.basename(file)}`,
  );
  await sleep(30);
  const refreshed = (await hmrRecords()).find((r) => r.buildId === record.buildId) ?? record;
  return { record: refreshed, savedAt };
}

async function main() {
  if (flags.build) {
    console.log(`[validate-hmr] building keel-shell (${profile})`);
    const build = spawnSync('cargo', ['build', '-p', 'keel-shell', ...(flags.release ? ['--release'] : [])], {
      cwd: root,
      stdio: 'inherit',
    });
    if (build.status !== 0) throw new Error('cargo build failed');
  }

  const binary = path.join(root, 'target', profile, process.platform === 'win32' ? 'keel-shell.exe' : 'keel-shell');
  if (!fs.existsSync(binary)) {
    throw new Error(`keel-shell binary not found at ${binary}`);
  }
  const binaryBefore = { sha256: sha256(binary), mtimeMs: fs.statSync(binary).mtimeMs };

  const devArgs = ['packages/cli/bin/keel.mjs', 'dev', appDir, '--no-build', '--port', String(port)];
  if (flags.release) devArgs.push('--release');
  if (flags.offscreen) {
    const png = typeof flags.offscreen === 'string'
      ? flags.offscreen
      : path.join(os.tmpdir(), `keel-validate-hmr-${process.pid}.png`);
    devArgs.push('--offscreen', png);
  }

  let log = '';
  devChild = spawn(process.execPath, devArgs, { cwd: root, stdio: ['ignore', 'pipe', 'pipe'] });
  devChild.stdout.on('data', (d) => { log = (log + d).slice(-8000); });
  devChild.stderr.on('data', (d) => { log = (log + d).slice(-8000); });

  const launchedAt = Date.now();
  await waitFor(
    async () => {
      const records = await hmrRecords();
      return records.some((r) => r.kind === 'initial' && r.status === 'applied');
    },
    20000,
    'initial HMR apply',
  );
  await waitFor(async () => (await counterText()) === 'Clicks: 0', 10000, 'initial Clicks: 0');
  const bootMs = Date.now() - launchedAt;
  const stats0 = await dt('stats');
  shellPid = stats0.pid;
  check('initial boot renders app via keel dev', true, `${bootMs}ms, pid ${shellPid}`);

  // Mutate React state (counter + active tab).
  await dt('click', { text: 'Increment' });
  await dt('click', { text: 'Increment' });
  await dt('click', { text: 'ENGINE' });
  const afterClicks = await bodyText();
  check(
    'DevTools click mutates React state',
    (await counterText()) === 'Clicks: 2' && afterClicks.includes('Active tab: engine'),
    `${await counterText()}`,
  );

  // 1. CSS-only hot-swap (React state preserved).
  const incrementBtn = (await dt('find', { text: 'Increment' })).matches?.[0];
  if (!incrementBtn) throw new Error('could not locate Increment button');

  const colors = ['#db2777', '#059669', '#3b82f6'];
  let cssOk = true;
  let cssDetail = '';
  for (const color of colors) {
    const nextCss = originals.get(cssFile).replace(/--accent:\s*#[0-9a-fA-F]+;/, `--accent: ${color};`);
    const { record, savedAt } = await applyEdit(cssFile, nextCss);
    const style = (await dt('style', { id: incrementBtn.id })).style ?? {};
    const count = await counterText();
    const text = await bodyText();
    const colorOk = colorMatches(style.backgroundColor, color);
    const ok =
      record.status === 'applied' &&
      record.kind === 'css' &&
      colorOk &&
      count === 'Clicks: 2' &&
      text.includes('Active tab: engine');
    if (!ok) {
      cssDetail = `status=${record.status} kind=${record.kind} bg=${style.backgroundColor} expected=${color} count=${count}`;
    }
    cssOk &&= ok;
    if (record.appliedAt) latencies.css.push(record.appliedAt - savedAt);
  }
  check(
    'CSS-only hot-swap updates styles and preserves React state',
    cssOk,
    cssDetail || `p50=${pct(latencies.css, 0.5)}ms`,
  );

  // 2. JS Fast Refresh edit (React state preserved).
  const tsxLabels = ['Plus One', 'Add One', 'Increment'];
  let tsxOk = true;
  let tsxDetail = '';
  const strategies = new Set();
  for (const label of tsxLabels) {
    const nextTsx = originals
      .get(tsxFile)
      .replace('Keel Native Web Engine (v0)', `Keel Fast Refresh (${label})`)
      .replace(/\n(\s+)Increment\n/, `\n$1${label}\n`);
    const { record, savedAt } = await applyEdit(tsxFile, nextTsx);
    const foundLabel = ((await dt('find', { text: label })).matches?.length ?? 0) > 0;
    const count = await counterText();
    const text = await bodyText();
    strategies.add(record.jsStrategy ?? 'unknown');
    const ok =
      record.status === 'applied' &&
      !record.stateReset &&
      foundLabel &&
      count === 'Clicks: 2' &&
      text.includes('Active tab: engine');
    if (!ok) {
      tsxDetail = `status=${record.status} strategy=${record.jsStrategy} stateReset=${record.stateReset} count=${count}`;
    }
    tsxOk &&= ok;
    if (record.appliedAt) latencies.tsx.push(record.appliedAt - savedAt);
  }
  check(
    'TSX Fast Refresh updates UI and preserves hook state',
    tsxOk,
    tsxDetail || `strategy=${[...strategies].join(',')} p50=${pct(latencies.tsx, 0.5)}ms`,
  );

  // 3. Broken JS syntax error -> rejected at build time, state preserved, recovers on fix.
  const brokenSyntax = originals
    .get(tsxFile)
    .replace('const [count, setCount] = useState(0);', 'const broken = ;\n  const [count, setCount] = useState(0);');
  const syntaxEdit = await applyEdit(tsxFile, brokenSyntax);
  const duringSyntax = await bodyText();
  check(
    'JS syntax error is rejected while preserving previous UI and state',
    syntaxEdit.record.status === 'rejected' &&
      (await counterText()) === 'Clicks: 2' &&
      duringSyntax.includes('Active tab: engine'),
    `${syntaxEdit.record.kind ?? syntaxEdit.record.status}`,
  );

  const recoveredSyntax = originals
    .get(tsxFile)
    .replace('Keel Native Web Engine (v0)', 'Keel Recovered Syntax');
  const syntaxFix = await applyEdit(tsxFile, recoveredSyntax);
  const afterSyntaxFix = await bodyText();
  check(
    'fixing syntax error recovers via Fast Refresh with state intact',
    syntaxFix.record.status === 'applied' &&
      !syntaxFix.record.stateReset &&
      afterSyntaxFix.includes('Keel Recovered Syntax') &&
      (await counterText()) === 'Clicks: 2' &&
      afterSyntaxFix.includes('Active tab: engine'),
    `${syntaxFix.record.jsStrategy ?? syntaxFix.record.status}`,
  );

  // 4. Runtime render throw -> caught by __keel_guard & rolled back, state preserved, recovers on fix.
  const brokenRender = originals
    .get(tsxFile)
    .replace('  return (', "  if (count >= 0) throw new Error('render exploded');\n  return (");
  const renderEdit = await applyEdit(tsxFile, brokenRender);
  const duringRenderErr = await bodyText();
  check(
    'render error rolls back without losing UI or React state',
    renderEdit.record.status === 'rejected' &&
      !renderEdit.record.stateReset &&
      String(renderEdit.record.error ?? '').includes('render exploded') &&
      (await counterText()) === 'Clicks: 2' &&
      duringRenderErr.includes('Active tab: engine'),
    `${renderEdit.record.jsStrategy ?? renderEdit.record.status}: ${String(renderEdit.record.error ?? '').split('\n')[0]}`,
  );

  const renderFix = await applyEdit(tsxFile, originals.get(tsxFile));
  const afterRenderFix = await bodyText();
  check(
    'fixing render error recovers via Fast Refresh with state intact',
    renderFix.record.status === 'applied' &&
      !renderFix.record.stateReset &&
      afterRenderFix.includes('Keel Native Web Engine (v0)') &&
      (await counterText()) === 'Clicks: 2' &&
      afterRenderFix.includes('Active tab: engine'),
    `${renderFix.record.jsStrategy ?? renderFix.record.status}`,
  );

  // Interactivity after recovery.
  await dt('click', { text: 'Increment' });
  check('app remains interactive after rollback and recovery', (await counterText()) === 'Clicks: 3', await counterText());

  // 5. Process & zero-recompile invariants.
  const statsEnd = await dt('stats');
  check('same shell process throughout entire HMR session', statsEnd.pid === shellPid, `pid ${statsEnd.pid}`);
  const binaryAfter = { sha256: sha256(binary), mtimeMs: fs.statSync(binary).mtimeMs };
  check(
    'keel-shell binary untouched (zero Rust recompilation)',
    binaryAfter.sha256 === binaryBefore.sha256 && binaryAfter.mtimeMs === binaryBefore.mtimeMs,
  );

  const passed = checks.filter((c) => c.ok).length;
  console.log(`\n[validate-hmr] ${passed}/${checks.length} checks passed`);
  if (passed !== checks.length && log) {
    console.error('\n--- keel dev log (tail) ---\n' + log.slice(-2000));
  }
  return passed === checks.length;
}

const cleanup = () => {
  restoreSources();
  if (shellPid) {
    try { process.kill(shellPid, 'SIGTERM'); } catch { /* already gone */ }
  }
  if (devChild && devChild.exitCode == null) {
    devChild.kill('SIGTERM');
  }
};

process.on('SIGINT', () => { cleanup(); process.exit(130); });
process.on('SIGTERM', () => { cleanup(); process.exit(143); });

let ok = false;
try {
  ok = await main();
} catch (err) {
  console.error(`[validate-hmr] ${err.stack ?? err.message}`);
} finally {
  cleanup();
}
process.exit(ok ? 0 : 1);
