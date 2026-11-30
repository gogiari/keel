import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');

export function resolveAppDir(arg, fallback = 'examples/react-tailwind') {
  const target = arg ?? fallback;
  const fromCwd = path.resolve(process.cwd(), target);
  if (fs.existsSync(fromCwd)) return fromCwd;
  return path.resolve(repoRoot, target);
}

export function findEntry(appDir) {
  for (const name of ['main.tsx', 'main.jsx', 'main.ts', 'main.js']) {
    const p = path.join(appDir, 'src', name);
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`no src/main.(tsx|jsx|ts|js) in ${appDir}`);
}

export function appConfig(appDir) {
  const pkgPath = path.join(appDir, 'package.json');
  const pkg = fs.existsSync(pkgPath) ? JSON.parse(fs.readFileSync(pkgPath, 'utf8')) : {};
  const keel = pkg.keel ?? {};
  const base = (pkg.name ?? path.basename(appDir)).replace(/^@[^/]+\//, '');
  const productName = keel.productName ?? base.replace(/(^|[-_])(\w)/g, (_, s, c) => (s ? ' ' : '') + c.toUpperCase());
  return {
    productName,
    version: pkg.version ?? '0.1.0',
    window: {
      title: keel.title ?? productName,
      width: keel.width ?? 1120,
      height: keel.height ?? 740,
    },
  };
}

export function parseFlags(args, defaults = {}) {
  const flags = { ...defaults, _: [] };
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a.startsWith('--no-')) {
      flags[a.slice(5)] = false;
    } else if (a.startsWith('--')) {
      const eq = a.indexOf('=');
      if (eq > 2) {
        flags[a.slice(2, eq)] = a.slice(eq + 1);
      } else {
        const next = args[i + 1];
        if (next === undefined || next.startsWith('--')) {
          flags[a.slice(2)] = true;
        } else {
          flags[a.slice(2)] = next;
          i++;
        }
      }
    } else {
      flags._.push(a);
    }
  }
  return flags;
}
