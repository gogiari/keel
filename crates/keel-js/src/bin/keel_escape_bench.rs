use keel_dom::Dom;
use keel_js::{JsRuntime, V8Runtime};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Stats {
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    throughput_mb_s: f64,
}

fn summarize(samples_ms: &[f64], bytes_per_run: usize) -> Stats {
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let p50_ms = sorted[(n * 50 / 100).min(n - 1)];
    let p95_ms = sorted[(n * 95 / 100).min(n - 1)];
    let min_ms = sorted[0];
    let mb = bytes_per_run as f64 / (1024.0 * 1024.0);
    let throughput_mb_s = if p50_ms > 0.0 {
        mb / (p50_ms / 1000.0)
    } else {
        0.0
    };
    Stats {
        p50_ms,
        p95_ms,
        min_ms,
        throughput_mb_s,
    }
}

const PURE_JS_HELPERS: &str = r#"
// Standard FIPS 180-4 SHA-256 in pure JavaScript (V8 TurboFan)
const __SHA256_K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);
const __SHA256_W = new Uint32Array(64);

function jsSha256(bytes) {
  let h0 = 0x6a09e667, h1 = 0xbb67ae85, h2 = 0x3c6ef372, h3 = 0xa54ff53a;
  let h4 = 0x510e527f, h5 = 0x9b05688c, h6 = 0x1f83d9ab, h7 = 0x5be0cd19;
  const K = __SHA256_K;
  const W = __SHA256_W;
  const len = bytes.length;
  const fullEnd = len - (len & 63);

  function compressBlock(buf, off) {
    for (let i = 0; i < 16; i++) {
      const j = off + (i << 2);
      W[i] = ((buf[j] << 24) | (buf[j + 1] << 16) | (buf[j + 2] << 8) | buf[j + 3]) >>> 0;
    }
    for (let i = 16; i < 64; i++) {
      const w15 = W[i - 15];
      const s0 = ((w15 >>> 7) | (w15 << 25)) ^ ((w15 >>> 18) | (w15 << 14)) ^ (w15 >>> 3);
      const w2 = W[i - 2];
      const s1 = ((w2 >>> 17) | (w2 << 15)) ^ ((w2 >>> 19) | (w2 << 13)) ^ (w2 >>> 10);
      W[i] = (W[i - 16] + s0 + W[i - 7] + s1) >>> 0;
    }
    let a = h0, b = h1, c = h2, d = h3, e = h4, f = h5, g = h6, h = h7;
    for (let i = 0; i < 64; i++) {
      const s1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const ch = (e & f) ^ ((~e) & g);
      const t1 = (h + s1 + ch + K[i] + W[i]) >>> 0;
      const s0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (s0 + maj) >>> 0;
      h = g; g = f; f = e; e = (d + t1) >>> 0;
      d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    h0 = (h0 + a) >>> 0; h1 = (h1 + b) >>> 0; h2 = (h2 + c) >>> 0; h3 = (h3 + d) >>> 0;
    h4 = (h4 + e) >>> 0; h5 = (h5 + f) >>> 0; h6 = (h6 + g) >>> 0; h7 = (h7 + h) >>> 0;
  }

  for (let off = 0; off < fullEnd; off += 64) {
    compressBlock(bytes, off);
  }
  const rem = len - fullEnd;
  const tail = new Uint8Array(64);
  for (let i = 0; i < rem; i++) tail[i] = bytes[fullEnd + i];
  tail[rem] = 0x80;
  if (rem >= 56) {
    compressBlock(tail, 0);
    tail.fill(0);
  }
  const bitLenHi = Math.floor((len * 8) / 0x100000000);
  const bitLenLo = (len * 8) >>> 0;
  tail[56] = (bitLenHi >>> 24) & 0xff;
  tail[57] = (bitLenHi >>> 16) & 0xff;
  tail[58] = (bitLenHi >>> 8) & 0xff;
  tail[59] = bitLenHi & 0xff;
  tail[60] = (bitLenLo >>> 24) & 0xff;
  tail[61] = (bitLenLo >>> 16) & 0xff;
  tail[62] = (bitLenLo >>> 8) & 0xff;
  tail[63] = bitLenLo & 0xff;
  compressBlock(tail, 0);

  const words = [h0, h1, h2, h3, h4, h5, h6, h7];
  let hex = '';
  for (let i = 0; i < 8; i++) hex += words[i].toString(16).padStart(8, '0');
  return hex;
}

function jsTransformXorAndGrayscale(bytes, mask) {
  const len = bytes.length;
  for (let i = 0; i < len; i++) {
    bytes[i] ^= mask;
  }
  const pxEnd = len & ~3;
  for (let i = 0; i < pxEnd; i += 4) {
    const luma = (77 * bytes[i] + 150 * bytes[i + 1] + 29 * bytes[i + 2]) >>> 8;
    bytes[i] = luma;
    bytes[i + 1] = luma;
    bytes[i + 2] = luma;
  }
}

globalThis.jsSha256 = jsSha256;
globalThis.jsTransformXorAndGrayscale = jsTransformXorAndGrayscale;
"#;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut runs: usize = 20;
    let mut size_mb: usize = 4;
    let mut json_out = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => {
                if let Some(v) = args.next() {
                    runs = v.parse().unwrap_or(20).max(1);
                }
            }
            "--size-mb" => {
                if let Some(v) = args.next() {
                    size_mb = v.parse().unwrap_or(4).max(1);
                }
            }
            "--json" => json_out = true,
            "--help" | "-h" => {
                eprintln!("Usage: keel_escape_bench [--runs 20] [--size-mb 4] [--json]");
                return;
            }
            other => {
                eprintln!("Unknown arg: {other}");
                std::process::exit(2);
            }
        }
    }

    let payload_bytes = size_mb * 1024 * 1024;
    let batch_count = 4usize;
    let warmup = 2usize;

    let mut dom = Dom::new();
    let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");
    rt.eval(&mut dom, PURE_JS_HELPERS, "bench-helpers.js")
        .expect("install pure-JS helpers");

    // ------------------------------------------------------------------------
    // Measure V8 Heap & External GC Memory Growth: Pure JS vs Rust SharedArrayBuffer
    // ------------------------------------------------------------------------
    rt.collect_garbage(&mut dom);
    let (heap_before_sab, ext_before_sab) = rt.memory_stats_bytes();
    rt.eval(
        &mut dom,
        &format!(
            r#"
            globalThis.__sabBatch = [];
            for (let k = 0; k < {batch_count}; k++) {{
              const sab = keelNative.allocShared({payload_bytes});
              const u8 = new Uint8Array(sab);
              for (let i = 0; i < u8.length; i++) u8[i] = ((i * 31 + k * 17) & 0xFF);
              globalThis.__sabBatch.push(sab);
            }}
            globalThis.__sabMain = globalThis.__sabBatch[0];
            "#
        ),
        "alloc-sab.js",
    )
    .expect("alloc sab");
    let (heap_after_sab, ext_after_sab) = rt.memory_stats_bytes();
    let sab_heap_delta_kb = heap_after_sab.saturating_sub(heap_before_sab) as f64 / 1024.0;
    let sab_ext_delta_kb = ext_after_sab.saturating_sub(ext_before_sab) as f64 / 1024.0;

    rt.collect_garbage(&mut dom);
    let (heap_before_js, ext_before_js) = rt.memory_stats_bytes();
    rt.eval(
        &mut dom,
        &format!(
            r#"
            globalThis.__jsBatch = [];
            for (let k = 0; k < {batch_count}; k++) {{
              const buf = new Uint8Array({payload_bytes});
              for (let i = 0; i < buf.length; i++) buf[i] = ((i * 31 + k * 17) & 0xFF);
              globalThis.__jsBatch.push(buf);
            }}
            globalThis.__jsMain = globalThis.__jsBatch[0];
            "#
        ),
        "alloc-js.js",
    )
    .expect("alloc js");
    let (heap_after_js, ext_after_js) = rt.memory_stats_bytes();
    let js_heap_delta_kb = heap_after_js.saturating_sub(heap_before_js) as f64 / 1024.0;
    let js_ext_delta_kb = ext_after_js.saturating_sub(ext_before_js) as f64 / 1024.0;

    // ------------------------------------------------------------------------
    // 1. SHA-256 single payload: Pure JS vs Rust Escape Hatch (async & sync)
    // ------------------------------------------------------------------------
    let mut js_sha_ms = Vec::with_capacity(runs);
    let mut js_digest = String::new();
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        let digest = rt
            .eval_string(&mut dom, "jsSha256(globalThis.__jsMain)", "bench-js-sha.js")
            .expect("jsSha256");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            js_sha_ms.push(ms);
            js_digest = digest;
        }
    }

    let mut native_sha_async_ms = Vec::with_capacity(runs);
    let mut native_digest = String::new();
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            "globalThis.__h = null; keelNative.sha256(globalThis.__sabMain).then((h) => { globalThis.__h = h; });",
            "bench-native-sha.js",
        )
        .expect("native sha256");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(30))
            .expect("wait sha256");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            native_sha_async_ms.push(ms);
            native_digest = rt
                .eval_string(&mut dom, "globalThis.__h", "read-h.js")
                .expect("read __h");
        }
    }

    let mut native_sha_sync_ms = Vec::with_capacity(runs);
    let mut native_sync_digest = String::new();
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        let digest = rt
            .eval_string(
                &mut dom,
                "keelNative.sha256Sync(globalThis.__sabMain)",
                "bench-native-sha-sync.js",
            )
            .expect("sha256Sync");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            native_sha_sync_ms.push(ms);
            native_sync_digest = digest;
        }
    }

    assert_eq!(
        js_digest, native_digest,
        "SHA-256 mismatch between pure JS and native async"
    );
    assert_eq!(
        js_digest, native_sync_digest,
        "SHA-256 mismatch between pure JS and native sync"
    );

    // ------------------------------------------------------------------------
    // 2. Buffer Transform (xor + grayscale_rgba) on 4 MB payload
    // ------------------------------------------------------------------------
    rt.eval(
        &mut dom,
        &format!(
            r#"
            globalThis.__jsTx = new Uint8Array({payload_bytes});
            globalThis.__sabTx = keelNative.allocShared({payload_bytes});
            globalThis.__sabTxView = new Uint8Array(globalThis.__sabTx);
            for (let i = 0; i < {payload_bytes}; i++) {{
              const v = (i * 13 + 5) & 0xFF;
              globalThis.__jsTx[i] = v;
              globalThis.__sabTxView[i] = v;
            }}
            "#
        ),
        "init-tx.js",
    )
    .expect("init tx");

    let mut js_tx_ms = Vec::with_capacity(runs);
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            "jsTransformXorAndGrayscale(globalThis.__jsTx, 0x5A);",
            "bench-js-tx.js",
        )
        .expect("js tx");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            js_tx_ms.push(ms);
        }
    }

    let mut native_tx_ms = Vec::with_capacity(runs);
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            r#"
            (async () => {
              await keelNative.transformInPlace(globalThis.__sabTx, 'xor', 0x5A);
              await keelNative.transformInPlace(globalThis.__sabTx, 'grayscale_rgba');
            })();
            "#,
            "bench-native-tx.js",
        )
        .expect("native tx");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(30))
            .expect("wait tx");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            native_tx_ms.push(ms);
        }
    }

    let tx_match = rt
        .eval_string(
            &mut dom,
            "keelNative.sha256Sync(globalThis.__jsTx) === keelNative.sha256Sync(globalThis.__sabTx)",
            "verify-tx.js",
        )
        .expect("verify tx");
    assert_eq!(tx_match, "true", "Buffer transform outputs diverged");

    // ------------------------------------------------------------------------
    // 3. Parallel 4 x 4 MB = 16 MB SHA-256: Sequential JS vs Rust Threadpool
    // ------------------------------------------------------------------------
    let batch_bytes = payload_bytes * batch_count;
    let mut js_batch_ms = Vec::with_capacity(runs);
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            "globalThis.__jsBatchHashes = globalThis.__jsBatch.map((b) => jsSha256(b));",
            "bench-js-batch.js",
        )
        .expect("js batch");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            js_batch_ms.push(ms);
        }
    }

    let mut native_batch_ms = Vec::with_capacity(runs);
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            "Promise.all(globalThis.__sabBatch.map((b) => keelNative.sha256(b))).then((hs) => { globalThis.__sabBatchHashes = hs; });",
            "bench-native-batch.js",
        )
        .expect("native batch");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(30))
            .expect("wait batch");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            native_batch_ms.push(ms);
        }
    }

    let batch_match = rt
        .eval_string(
            &mut dom,
            "JSON.stringify(globalThis.__jsBatchHashes) === JSON.stringify(globalThis.__sabBatchHashes)",
            "verify-batch.js",
        )
        .expect("verify batch");
    assert_eq!(batch_match, "true", "Batch SHA-256 digests diverged");

    // ------------------------------------------------------------------------
    // 4. Zlib DEFLATE + INFLATE Round-Trip on 4 MB structured payload
    // ------------------------------------------------------------------------
    rt.eval(
        &mut dom,
        &format!(
            r#"
            globalThis.__zlibSrc = keelNative.allocShared({payload_bytes});
            const zu8 = new Uint8Array(globalThis.__zlibSrc);
            for (let i = 0; i < zu8.length; i++) zu8[i] = ((i & 0x3F) + ((i >> 10) & 0x1F)) & 0xFF;
            "#
        ),
        "init-zlib.js",
    )
    .expect("init zlib");

    let mut zlib_ms = Vec::with_capacity(runs);
    let mut compressed_bytes = 0usize;
    for i in 0..(warmup + runs) {
        let t0 = Instant::now();
        rt.eval(
            &mut dom,
            r#"
            (async () => {
              const comp = await keelNative.deflate(globalThis.__zlibSrc, 6);
              const out = await keelNative.inflate(comp);
              globalThis.__zlibOutLen = out.byteLength;
              globalThis.__zlibCompLen = comp.byteLength;
            })();
            "#,
            "bench-zlib.js",
        )
        .expect("zlib");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(30))
            .expect("wait zlib");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            zlib_ms.push(ms);
            compressed_bytes = rt
                .eval_string(&mut dom, "globalThis.__zlibCompLen", "read-comp.js")
                .unwrap()
                .parse()
                .unwrap_or(0);
        }
    }

    let s_js_sha = summarize(&js_sha_ms, payload_bytes);
    let s_nat_sha_async = summarize(&native_sha_async_ms, payload_bytes);
    let s_nat_sha_sync = summarize(&native_sha_sync_ms, payload_bytes);
    let s_js_tx = summarize(&js_tx_ms, payload_bytes);
    let s_nat_tx = summarize(&native_tx_ms, payload_bytes);
    let s_js_batch = summarize(&js_batch_ms, batch_bytes);
    let s_nat_batch = summarize(&native_batch_ms, batch_bytes);
    let s_zlib = summarize(&zlib_ms, payload_bytes);
    let stats = rt.native_pool_stats().expect("pool stats");

    let profile_label = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    if json_out {
        let report = serde_json::json!({
            "profile": profile_label,
            "runs": runs,
            "payloadBytes": payload_bytes,
            "batchBytes": batch_bytes,
            "sha256Digest": js_digest,
            "heapGrowthKb": {
                "pureJsV8Heap": js_heap_delta_kb,
                "pureJsV8ExternalMemory": js_ext_delta_kb,
                "escapeHatchSabV8Heap": sab_heap_delta_kb,
                "escapeHatchSabV8ExternalMemory": sab_ext_delta_kb,
            },
            "sha256Single": {
                "pureJs": { "p50Ms": s_js_sha.p50_ms, "p95Ms": s_js_sha.p95_ms, "minMs": s_js_sha.min_ms, "mbPerSec": s_js_sha.throughput_mb_s },
                "rustAsync": { "p50Ms": s_nat_sha_async.p50_ms, "p95Ms": s_nat_sha_async.p95_ms, "minMs": s_nat_sha_async.min_ms, "mbPerSec": s_nat_sha_async.throughput_mb_s },
                "rustSync": { "p50Ms": s_nat_sha_sync.p50_ms, "p95Ms": s_nat_sha_sync.p95_ms, "minMs": s_nat_sha_sync.min_ms, "mbPerSec": s_nat_sha_sync.throughput_mb_s },
                "asyncSpeedup": s_js_sha.p50_ms / s_nat_sha_async.p50_ms,
                "syncSpeedup": s_js_sha.p50_ms / s_nat_sha_sync.p50_ms,
            },
            "transformInPlace": {
                "pureJs": { "p50Ms": s_js_tx.p50_ms, "p95Ms": s_js_tx.p95_ms, "minMs": s_js_tx.min_ms, "mbPerSec": s_js_tx.throughput_mb_s },
                "rustAsync": { "p50Ms": s_nat_tx.p50_ms, "p95Ms": s_nat_tx.p95_ms, "minMs": s_nat_tx.min_ms, "mbPerSec": s_nat_tx.throughput_mb_s },
                "speedup": s_js_tx.p50_ms / s_nat_tx.p50_ms,
            },
            "sha256Parallel4x": {
                "pureJs": { "p50Ms": s_js_batch.p50_ms, "p95Ms": s_js_batch.p95_ms, "minMs": s_js_batch.min_ms, "mbPerSec": s_js_batch.throughput_mb_s },
                "rustThreadpool": { "p50Ms": s_nat_batch.p50_ms, "p95Ms": s_nat_batch.p95_ms, "minMs": s_nat_batch.min_ms, "mbPerSec": s_nat_batch.throughput_mb_s },
                "speedup": s_js_batch.p50_ms / s_nat_batch.p50_ms,
            },
            "zlibRoundtrip": {
                "p50Ms": s_zlib.p50_ms,
                "p95Ms": s_zlib.p95_ms,
                "minMs": s_zlib.min_ms,
                "mbPerSec": s_zlib.throughput_mb_s,
                "compressedBytes": compressed_bytes,
            },
            "poolStats": {
                "workerThreads": stats.worker_threads,
                "completedJobs": stats.completed_jobs,
                "pendingJobs": stats.pending_jobs,
                "totalBytesProcessed": stats.total_bytes_processed,
                "zeroCopyTransfers": stats.zero_copy_transfers,
                "lastWorkerThreadId": stats.last_worker_thread_id,
                "mainThreadId": stats.main_thread_id,
                "offMainThread": stats.last_worker_thread_id != 0 && stats.last_worker_thread_id != stats.main_thread_id,
            }
        });
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return;
    }

    println!(
        "=== Keel Rust-Native Escape Hatch Benchmark ({profile_label}, n={runs}, payload={size_mb} MB) ==="
    );
    println!(
        "\n[1] SHA-256 ({size_mb} MB single buffer, digest verified: {}...)",
        &js_digest[..16]
    );
    println!(
        "  Pure JS in V8            : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)",
        s_js_sha.p50_ms, s_js_sha.p95_ms, s_js_sha.throughput_mb_s
    );
    println!(
        "  Rust Escape Hatch (async): p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)  -> {:.2}x faster",
        s_nat_sha_async.p50_ms,
        s_nat_sha_async.p95_ms,
        s_nat_sha_async.throughput_mb_s,
        s_js_sha.p50_ms / s_nat_sha_async.p50_ms
    );
    println!(
        "  Rust Escape Hatch (sync) : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)  -> {:.2}x faster",
        s_nat_sha_sync.p50_ms,
        s_nat_sha_sync.p95_ms,
        s_nat_sha_sync.throughput_mb_s,
        s_js_sha.p50_ms / s_nat_sha_sync.p50_ms
    );

    println!("\n[2] In-Place Buffer Transform: XOR + RGBA Grayscale ({size_mb} MB)");
    println!(
        "  Pure JS in V8            : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)",
        s_js_tx.p50_ms, s_js_tx.p95_ms, s_js_tx.throughput_mb_s
    );
    println!(
        "  Rust Escape Hatch (SAB)  : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)  -> {:.2}x faster",
        s_nat_tx.p50_ms,
        s_nat_tx.p95_ms,
        s_nat_tx.throughput_mb_s,
        s_js_tx.p50_ms / s_nat_tx.p50_ms
    );

    println!(
        "\n[3] Parallel Batch: {batch_count} x {size_mb} MB = {} MB SHA-256",
        batch_count * size_mb
    );
    println!(
        "  Pure JS (main thread)    : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)",
        s_js_batch.p50_ms, s_js_batch.p95_ms, s_js_batch.throughput_mb_s
    );
    println!(
        "  Rust Threadpool (async)  : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)  -> {:.2}x faster",
        s_nat_batch.p50_ms,
        s_nat_batch.p95_ms,
        s_nat_batch.throughput_mb_s,
        s_js_batch.p50_ms / s_nat_batch.p50_ms
    );

    println!(
        "\n[4] Zlib DEFLATE + INFLATE Round-Trip ({size_mb} MB -> {:.1} KB compressed)",
        compressed_bytes as f64 / 1024.0
    );
    println!(
        "  Rust Escape Hatch (SAB)  : p50={:7.2} ms  p95={:7.2} ms  ({:7.1} MB/s)",
        s_zlib.p50_ms, s_zlib.p95_ms, s_zlib.throughput_mb_s
    );

    println!("\n[5] V8 GC Heap & External Memory Growth ({} MB total buffer allocation)", batch_count * size_mb);
    println!(
        "  Pure JS Uint8Array batch : +{js_heap_delta_kb:.1} KB V8 heap, +{js_ext_delta_kb:.1} KB V8 GC external memory"
    );
    println!(
        "  Rust allocShared SAB     : +{sab_heap_delta_kb:.1} KB V8 heap, +{sab_ext_delta_kb:.1} KB V8 GC external memory (backing storage lives outside V8 GC)"
    );

    println!("\n[Pool Telemetry]");
    println!(
        "  workerThreads={}  completedJobs={}  zeroCopyTransfers={}  totalBytesProcessed={:.1} MB",
        stats.worker_threads,
        stats.completed_jobs,
        stats.zero_copy_transfers,
        stats.total_bytes_processed as f64 / (1024.0 * 1024.0)
    );
    println!(
        "  mainThreadId={}  lastWorkerThreadId={}  (offMainThread={})",
        stats.main_thread_id,
        stats.last_worker_thread_id,
        stats.last_worker_thread_id != 0 && stats.last_worker_thread_id != stats.main_thread_id
    );
}
