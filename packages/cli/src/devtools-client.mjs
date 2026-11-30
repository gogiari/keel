// `keel dt`: NDJSON TCP client for talking to a running `keel-shell` devtools port.
import net from 'node:net';
import { parseFlags } from './paths.mjs';

export function request(port, payload, timeoutMs = 30000) {
  return new Promise((resolve, reject) => {
    let settled = false;
    let buf = '';
    const socket = net.connect({ host: '127.0.0.1', port: Number(port) }, () => {
      socket.write(JSON.stringify(payload) + '\n');
    });

    const finish = (err, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (err) {
        socket.destroy();
        reject(err);
      } else {
        socket.end();
        resolve(value);
      }
    };

    const timer = setTimeout(() => finish(new Error('devtools timeout')), timeoutMs);

    socket.on('data', (chunk) => {
      buf += chunk.toString('utf8');
      const nl = buf.indexOf('\n');
      if (nl >= 0) {
        try {
          finish(null, JSON.parse(buf.slice(0, nl)));
        } catch (err) {
          finish(err);
        }
      }
    });

    socket.on('error', (err) => finish(err));
    socket.on('close', () => {
      if (!settled) {
        const trimmed = buf.trim();
        if (trimmed) {
          try {
            finish(null, JSON.parse(trimmed));
            return;
          } catch (err) {
            finish(err);
            return;
          }
        }
        finish(new Error('devtools connection closed before response'));
      }
    });
  });
}

export async function devtoolsCommand(args) {
  const flags = parseFlags(args, { port: process.env.KEEL_DEVTOOLS_PORT ?? '7878' });
  const [cmd, ...pairs] = flags._;
  if (!cmd) throw new Error('missing devtools command');
  const payload = { cmd };
  for (const pair of pairs) {
    const eq = pair.indexOf('=');
    if (eq === -1) {
      payload[pair] = true;
      continue;
    }
    const key = pair.slice(0, eq);
    const raw = pair.slice(eq + 1);
    payload[key] = /^-?\d+(\.\d+)?$/.test(raw) ? Number(raw) : raw;
  }
  const res = await request(Number(flags.port), payload);
  console.log(JSON.stringify(res, null, 2));
  if (res.ok === false) process.exitCode = 1;
  return res;
}
