// `keel dev`: bundles vendor once, runs persistent esbuild context with React Fast Refresh
// + render guard, writes atomic manifests, and drives `keel-shell` over stdin without
// triggering Rust recompilation on TSX/CSS edits.
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import * as esbuild from 'esbuild';
import { appConfig, findEntry, parseFlags, repoRoot, resolveAppDir } from './paths.mjs';
import { renderGuardPlugin } from './render-guard.mjs';

const hash = (s) => crypto.createHash('sha1').update(s).digest('hex').slice(0, 16);

function writeAtomic(file, contents) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const tmp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, contents);
  fs.renameSync(tmp, file);
}

function writeAssetFiles(outputFiles, write = writeAtomic) {
  for (const f of outputFiles) {
    if (f.path.endsWith('.js') || f.path.endsWith('.css') || f.path.endsWith('.map')) continue;
    write(f.path, f.contents);
  }
}

export const SHARED_MODULES = [
  'react',
  'react/jsx-runtime',
  'react/jsx-dev-runtime',
  'react-dom',
  'react-dom/client',
];

const DEV_LOADERS = {
  '.css': 'css',
  '.png': 'dataurl',
  '.svg': 'text',
  '.ttf': 'file',
  '.otf': 'file',
  '.woff': 'file',
  '.woff2': 'file',
};

/** Shared vendor modules (react-refresh/runtime, react, react-dom, render guard): built once per session. */
export function vendorBuildOptions(appDir) {
  const candidateNodePaths = [
    ...(appDir ? [path.join(path.resolve(appDir), 'node_modules')] : []),
    path.join(repoRoot, 'packages/cli/node_modules'),
    path.join(repoRoot, 'examples/react-tailwind/node_modules'),
    path.join(repoRoot, 'node_modules'),
  ].filter((p) => fs.existsSync(p));

  return {
    entryPoints: [path.join(repoRoot, 'packages/runtime-js/src/vendor-dev.js')],
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'neutral',
    mainFields: ['browser', 'module', 'main'],
    target: ['es2022'],
    define: { 'process.env.NODE_ENV': '"development"' },
    nodePaths: candidateNodePaths,
    logLevel: 'silent',
    legalComments: 'none',
  };
}

/** Adds React Fast Refresh registrations + render guard to app modules (not dependencies). */
function reactRefreshPlugin(appDir) {
  const resolvedAppDir = path.resolve(appDir);
  const appPrefix = resolvedAppDir.endsWith(path.sep) ? resolvedAppDir : resolvedAppDir + path.sep;
  const cache = new Map();
  let babel;
  let refreshBabel;

  return {
    name: 'keel-react-refresh',
    setup(build) {
      build.onLoad({ filter: /\.[jt]sx?$/ }, async (args) => {
        if (args.path.includes(`${path.sep}node_modules${path.sep}`) || !args.path.startsWith(appPrefix)) {
          return undefined;
        }
        const source = await fs.promises.readFile(args.path, 'utf8');
        const cached = cache.get(args.path);
        if (cached?.source === source) return cached.result;

        babel ??= (await import('@babel/core')).default;
        refreshBabel ??= createRequire(import.meta.url)('react-refresh/babel');

        const ext = path.extname(args.path);
        const parserPlugins = ext === '.ts' ? ['typescript'] : ext === '.tsx' ? ['jsx', 'typescript'] : ['jsx'];

        const out = await babel.transformAsync(source, {
          filename: args.path,
          babelrc: false,
          configFile: false,
          retainLines: true,
          parserOpts: { plugins: parserPlugins },
          plugins: [[refreshBabel, { skipEnvCheck: true }]],
        });

        // Second pass so React Refresh's signature call stays on the outer function
        // while the body (hooks included) runs inside `globalThis.__keel_guard`.
        const guarded = await babel.transformAsync(out.code, {
          filename: args.path,
          babelrc: false,
          configFile: false,
          retainLines: true,
          parserOpts: { plugins: parserPlugins },
          plugins: [renderGuardPlugin(path.basename(args.path))],
        });

        const id = JSON.stringify(path.relative(resolvedAppDir, args.path));
        // Kept on the first line so line numbers in stack traces stay accurate.
        const header =
          `var $RefreshReg$ = (type, id) => globalThis.__keel_refresh.register(type, ${id} + " " + id); ` +
          'var $RefreshSig$ = globalThis.__keel_refresh.createSignatureFunctionForTransform; ';
        const result = { contents: header + guarded.code, loader: ext.slice(1) };
        cache.set(args.path, { source, result });
        return result;
      });
    },
  };
}

/** App bundle options for `keel dev` and `scripts/compat.mjs`. */
export function nativeBuildOptions(appDir, outDir) {
  const resolvedAppDir = path.resolve(appDir);
  return {
    entryPoints: [findEntry(resolvedAppDir)],
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'neutral',
    mainFields: ['browser', 'module', 'main'],
    target: ['es2022'],
    outdir: outDir,
    entryNames: 'bundle',
    jsx: 'automatic',
    loader: DEV_LOADERS,
    assetNames: 'assets/[name]-[hash]',
    external: SHARED_MODULES,
    define: { 'process.env.NODE_ENV': '"development"' },
    plugins: [reactRefreshPlugin(resolvedAppDir)],
    logOverride: { 'css-syntax-error': 'error' },
    logLevel: 'silent',
    legalComments: 'none',
  };
}

export async function dev(args) {
  const flags = parseFlags(args, {
    port: process.env.KEEL_DEVTOOLS_PORT ?? '7878',
    build: true,
    release: false,
  });
  const appDir = resolveAppDir(flags._[0], 'examples/react-tailwind');
  const outDir = path.join(appDir, '.keel');
  fs.mkdirSync(outDir, { recursive: true });
  const profile = flags.release ? 'release' : 'debug';

  if (flags.build) {
    console.log(`[keel] building native shell (${profile}) — only needed once, not on UI edits`);
    const cargoArgs = ['build', '-p', 'keel-shell', ...(flags.release ? ['--release'] : [])];
    const r = spawnSync('cargo', cargoArgs, { cwd: repoRoot, stdio: 'inherit' });
    if (r.status !== 0) throw new Error('cargo build failed');
  }

  const vendorResult = await esbuild.build(vendorBuildOptions(appDir));
  const vendor = vendorResult.outputFiles[0];
  const vendorHash = hash(vendor.contents);
  writeAtomic(path.join(outDir, 'vendor.js'), vendor.contents);

  const ctx = await esbuild.context(nativeBuildOptions(appDir, outDir));
  let child = null;
  let buildId = 0;
  let last = { js: 'bundle.js', css: null, jsHash: '', cssHash: '' };
  let building = false;
  let pending = false;

  async function rebuild(reason) {
    if (building) {
      pending = true;
      return;
    }
    building = true;
    const startedAt = Date.now();
    const t0 = performance.now();
    let manifest;
    try {
      const result = await ctx.rebuild();
      const js = result.outputFiles.find((f) => f.path.endsWith('.js'));
      const css = result.outputFiles.find((f) => f.path.endsWith('.css'));
      const jsHash = js ? hash(js.contents) : '';
      const cssHash = css ? hash(css.contents) : '';
      if (js && jsHash !== last.jsHash) writeAtomic(path.join(outDir, 'bundle.js'), js.contents);
      // Assets first so CSS never references a file not yet on disk.
      writeAssetFiles(result.outputFiles.filter((f) => !fs.existsSync(f.path)), writeAtomic);
      if (css && cssHash !== last.cssHash) writeAtomic(path.join(outDir, 'bundle.css'), css.contents);
      const cssName = css ? 'bundle.css' : null;
      last = { js: 'bundle.js', css: cssName, jsHash, cssHash };
      manifest = {
        buildId: String(++buildId),
        reason,
        startedAt,
        writtenAt: 0,
        buildMs: performance.now() - t0,
        vendor: 'vendor.js',
        vendorHash,
        js: 'bundle.js',
        css: cssName,
        jsHash,
        cssHash,
        errors: [],
        warnings: result.warnings.map((w) => ({
          text: w.text,
          file: w.location?.file,
          line: w.location?.line,
        })),
      };
    } catch (e) {
      const errors = (e.errors ?? [{ text: e.message }]).map((m) => ({
        text: m.text,
        file: m.location?.file,
        line: m.location?.line,
        column: m.location?.column,
      }));
      for (const m of errors) {
        console.error(`[keel] build error: ${m.file ?? ''}:${m.line ?? ''} ${m.text}`);
      }
      manifest = {
        buildId: String(++buildId),
        reason,
        startedAt,
        writtenAt: 0,
        buildMs: performance.now() - t0,
        vendor: 'vendor.js',
        vendorHash,
        js: last.js,
        css: last.css,
        jsHash: last.jsHash,
        cssHash: last.cssHash,
        errors,
      };
    }
    manifest.writtenAt = Date.now();
    writeAtomic(path.join(outDir, 'manifest.json'), JSON.stringify(manifest, null, 2));
    if (child?.stdin?.writable) child.stdin.write(`manifest ${manifest.buildId}\n`);
    building = false;
    if (pending) {
      pending = false;
      rebuild('queued');
    }
  }

  await rebuild('initial');

  let timer = null;
  const watcher = fs.watch(path.join(appDir, 'src'), { recursive: true }, (_event, file) => {
    clearTimeout(timer);
    timer = setTimeout(() => rebuild(`change:${file ?? 'unknown'}`), 5);
  });

  const shell = path.join(repoRoot, 'target', profile, process.platform === 'win32' ? 'keel-shell.exe' : 'keel-shell');
  const { window: windowConfig } = appConfig(appDir);
  const shellArgs = [
    '--bundle-dir', outDir,
    '--devtools-port', String(flags.port),
    '--title', String(flags.title ?? windowConfig.title),
    '--width', String(flags.width ?? windowConfig.width),
    '--height', String(flags.height ?? windowConfig.height),
    '--watch-stdin',
  ];
  if (flags.dpr !== undefined && flags.dpr !== false) {
    shellArgs.push('--dpr', String(flags.dpr));
  }
  if (flags.offscreen) {
    if (flags.offscreen === true) throw new Error('--offscreen needs a png path');
    shellArgs.push('--offscreen', path.resolve(String(flags.offscreen)));
  }

  child = spawn(shell, shellArgs, {
    stdio: ['pipe', 'inherit', 'inherit'],
  });

  const stop = () => {
    clearTimeout(timer);
    watcher.close();
    if (child && child.exitCode == null) child.kill('SIGTERM');
  };
  process.on('SIGINT', stop);
  process.on('SIGTERM', stop);

  child.on('exit', async (code) => {
    clearTimeout(timer);
    watcher.close();
    await ctx.dispose();
    process.exit(code ?? 0);
  });
}
