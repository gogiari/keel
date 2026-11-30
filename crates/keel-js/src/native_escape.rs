//! Rust-Native Escape Hatch: Zero-Copy `SharedArrayBuffer` + Dedicated OS Worker Threadpool.
//!
//! Heavy compute and I/O (SHA-256, RFC 1950/1951 Zlib/DEFLATE, file I/O, in-place byte transforms)
//! run on a dedicated Rust OS worker threadpool completely off the V8 isolate thread and outside
//! V8 GC. Buffers cross the JS <-> Rust boundary via `v8::SharedRef<v8::BackingStore>` and
//! `v8::SharedArrayBuffer::new_backing_store_from_boxed_slice` with **zero byte copies** and
//! **zero JSON serialization**.

use crate::{HostSlot, V8Runtime, format_tc_error};
use flate2::write::{ZlibDecoder, ZlibEncoder};
use flate2::{Compression, Crc};
use keel_dom::Dom;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Upper bound for a single `allocShared` request (1 GiB) to guard against accidental OOM.
const MAX_ALLOC_SHARED_BYTES: usize = 1024 * 1024 * 1024;

static NEXT_THREAD_NUMERIC_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static CURRENT_THREAD_NUMERIC_ID: u64 =
        NEXT_THREAD_NUMERIC_ID.fetch_add(1, Ordering::Relaxed);
}

/// Returns a stable, unique non-zero numeric ID for the current OS thread.
#[inline]
pub(crate) fn current_thread_numeric_id() -> u64 {
    CURRENT_THREAD_NUMERIC_ID.with(|id| *id)
}

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate bloat, fast release codegen)
// ============================================================================

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
    0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

#[inline(always)]
fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        let j = i * 4;
        w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;

    let mut chunks = data.chunks_exact(64);
    for chunk in &mut chunks {
        let block: &[u8; 64] = chunk.try_into().expect("64-byte chunk");
        sha256_compress(&mut state, block);
    }

    let rem = chunks.remainder();
    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    if rem.len() >= 56 {
        sha256_compress(&mut state, &tail);
        tail = [0u8; 64];
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &tail);

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Computes the 64-character lowercase hexadecimal FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

// ============================================================================
// Zero-Copy Shared BackingStore Slice (Send to OS Worker Threadpool)
// ============================================================================

/// Zero-copy handle to a bounds-checked sub-slice of a V8 `BackingStore`.
///
/// Holds an atomic C++ `std::shared_ptr<v8::BackingStore>` reference so the underlying
/// memory stays pinned and valid on background OS worker threads without copying a single byte.
pub(crate) struct SharedBackingSlice {
    store: v8::SharedRef<v8::BackingStore>,
    offset: usize,
    len: usize,
}

// SAFETY: `v8::BackingStore` is owned via C++ `std::shared_ptr` (atomic refcount), explicitly
// designed by V8 to share `SharedArrayBuffer` backing storage across threads. `V8Runtime::drop`
// shuts down and joins every worker thread in `NativeWorkerPool` before the V8 `Isolate` and
// its `ArrayBuffer::Allocator` are disposed, preventing any use-after-free on teardown.
unsafe impl Send for SharedBackingSlice {}

impl SharedBackingSlice {
    fn new(
        store: v8::SharedRef<v8::BackingStore>,
        offset: usize,
        len: usize,
    ) -> Result<Self, String> {
        let total = store.byte_length();
        match offset.checked_add(len) {
            Some(end) if end <= total => Ok(Self { store, offset, len }),
            _ => Err(format!(
                "SharedArrayBuffer slice out of bounds: offset={offset}, len={len}, byteLength={total}"
            )),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        let base = self
            .store
            .data()
            .expect("non-empty BackingStore has non-null data pointer")
            .as_ptr() as *const u8;
        // SAFETY: `offset + len <= store.byte_length()` was verified in `Self::new`,
        // and `self.store` pins the allocation for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts(base.add(self.offset), self.len) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        let base = self
            .store
            .data()
            .expect("non-empty BackingStore has non-null data pointer")
            .as_ptr() as *mut u8;
        // SAFETY: `offset + len <= store.byte_length()` was verified in `Self::new`,
        // and `self.store` pins the shared memory allocation for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts_mut(base.add(self.offset), self.len) }
    }
}

/// Transfers ownership of a Rust-allocated `Box<[u8]>` directly into a V8 `SharedArrayBuffer`
/// with **0 byte copies** (V8 frees the `Box<[u8]>` when the `BackingStore` refcount drops to 0).
fn boxed_slice_to_sab<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    data: Box<[u8]>,
) -> v8::Local<'s, v8::SharedArrayBuffer> {
    if data.is_empty() {
        return v8::SharedArrayBuffer::new(scope, 0)
            .expect("failed to allocate empty SharedArrayBuffer");
    }
    let backing_store =
        v8::SharedArrayBuffer::new_backing_store_from_boxed_slice(data).make_shared();
    v8::SharedArrayBuffer::with_backing_store(scope, &backing_store)
}

// ============================================================================
// Worker Pool Jobs, Completions, and Dedicated OS Threadpool
// ============================================================================

#[derive(Debug, Clone, Copy)]
pub(crate) enum InPlaceTransformOp {
    Xor(u8),
    Invert,
    GrayscaleRgba,
    Crc32,
}

impl InPlaceTransformOp {
    fn parse(op: &str, param: f64) -> Result<Self, String> {
        match op {
            "xor" => Ok(Self::Xor((param as i64 & 0xFF) as u8)),
            "invert" => Ok(Self::Invert),
            "grayscale_rgba" => Ok(Self::GrayscaleRgba),
            "crc32" => Ok(Self::Crc32),
            other => Err(format!(
                "Unknown transformInPlace op '{other}' (expected 'xor' | 'invert' | 'grayscale_rgba' | 'crc32')"
            )),
        }
    }
}

pub(crate) enum NativeJobTask {
    Sha256(SharedBackingSlice),
    Deflate {
        input: SharedBackingSlice,
        level: u32,
    },
    Inflate(SharedBackingSlice),
    ReadFileShared {
        path: String,
    },
    WriteFileShared {
        path: String,
        input: SharedBackingSlice,
    },
    TransformInPlace {
        slice: SharedBackingSlice,
        op: InPlaceTransformOp,
    },
    Fetch(crate::web_apis::FetchJobRequest),
}

struct NativeJob {
    id: u32,
    task: NativeJobTask,
}

pub(crate) enum NativeJobValue {
    String(String),
    SharedBuffer(Box<[u8]>),
    Number(f64),
    FetchResponse(crate::web_apis::FetchJobResponse),
}

struct NativeJobCompletion {
    id: u32,
    result: Result<NativeJobValue, String>,
}

struct WorkQueueState {
    jobs: VecDeque<NativeJob>,
    shutdown: bool,
}

struct PoolSharedState {
    work: Mutex<WorkQueueState>,
    work_cvar: Condvar,
    completions: Mutex<VecDeque<NativeJobCompletion>>,
    completion_cvar: Condvar,
    ready_completions: AtomicUsize,
    pending_jobs: AtomicUsize,
    completed_jobs: AtomicU64,
    total_bytes_processed: AtomicU64,
    zero_copy_transfers: AtomicU64,
    last_worker_thread_id: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct NativePoolStats {
    pub worker_threads: usize,
    pub completed_jobs: u64,
    pub pending_jobs: usize,
    pub total_bytes_processed: u64,
    pub zero_copy_transfers: u64,
    pub last_worker_thread_id: u64,
    pub main_thread_id: u64,
}

/// Dedicated Rust OS worker threadpool owned per `V8Runtime` (`HostSlot`).
///
/// Worker threads are spawned lazily on the first async job so cold boot of isolates
/// that don't invoke `keelNative` pays zero thread-creation cost. Calling `shutdown()`
/// (invoked automatically in `V8Runtime::drop` before the V8 `Isolate` is disposed)
/// cleanly drains/stops and joins all worker threads.
pub(crate) struct NativeWorkerPool {
    worker_count: usize,
    main_thread_id: u64,
    next_job_id: AtomicU32,
    shared: Arc<PoolSharedState>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl NativeWorkerPool {
    pub(crate) fn new() -> Self {
        let worker_count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        Self {
            worker_count,
            main_thread_id: current_thread_numeric_id(),
            next_job_id: AtomicU32::new(1),
            shared: Arc::new(PoolSharedState {
                work: Mutex::new(WorkQueueState {
                    jobs: VecDeque::new(),
                    shutdown: false,
                }),
                work_cvar: Condvar::new(),
                completions: Mutex::new(VecDeque::new()),
                completion_cvar: Condvar::new(),
                ready_completions: AtomicUsize::new(0),
                pending_jobs: AtomicUsize::new(0),
                completed_jobs: AtomicU64::new(0),
                total_bytes_processed: AtomicU64::new(0),
                zero_copy_transfers: AtomicU64::new(0),
                last_worker_thread_id: AtomicU64::new(0),
            }),
            workers: Mutex::new(Vec::new()),
        }
    }

    fn ensure_started(&self) {
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if !workers.is_empty() {
            return;
        }
        // Reset shutdown flag in case a pool was reused (defensive).
        {
            let mut work = self.shared.work.lock().unwrap_or_else(|e| e.into_inner());
            if work.shutdown {
                return;
            }
            let _ = &mut work;
        }
        for idx in 0..self.worker_count {
            let shared = Arc::clone(&self.shared);
            let handle = thread::Builder::new()
                .name(format!("keel-native-{idx}"))
                .spawn(move || worker_loop(shared))
                .expect("spawn keel-native worker thread");
            workers.push(handle);
        }
    }

    pub(crate) fn submit(&self, task: NativeJobTask, counts_zero_copy_input: bool) -> u32 {
        self.ensure_started();
        let id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
        self.shared.pending_jobs.fetch_add(1, Ordering::Release);
        if counts_zero_copy_input {
            self.shared
                .zero_copy_transfers
                .fetch_add(1, Ordering::Relaxed);
        }
        {
            let mut work = self.shared.work.lock().unwrap_or_else(|e| e.into_inner());
            work.jobs.push_back(NativeJob { id, task });
        }
        self.shared.work_cvar.notify_one();
        id
    }

    #[inline]
    fn record_zero_copy_transfer(&self) {
        self.shared
            .zero_copy_transfers
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn record_sync_bytes(&self, bytes: usize) {
        self.shared
            .total_bytes_processed
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        self.shared.pending_jobs.load(Ordering::Acquire) > 0
    }

    #[inline]
    pub(crate) fn has_ready_completions(&self) -> bool {
        self.shared.ready_completions.load(Ordering::Acquire) > 0
    }

    fn drain_completions(&self) -> Vec<NativeJobCompletion> {
        if !self.has_ready_completions() {
            return Vec::new();
        }
        let mut guard = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let drained: Vec<NativeJobCompletion> = guard.drain(..).collect();
        self.shared
            .ready_completions
            .store(guard.len(), Ordering::Release);
        drained
    }

    fn mark_settled(&self, count: usize) {
        self.shared
            .pending_jobs
            .fetch_sub(count, Ordering::AcqRel);
    }

    fn wait_for_completion(&self, timeout: Duration) {
        if self.has_ready_completions() {
            return;
        }
        let guard = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.is_empty() {
            return;
        }
        let _ = self.shared.completion_cvar.wait_timeout(guard, timeout);
    }

    pub(crate) fn stats(&self) -> NativePoolStats {
        NativePoolStats {
            worker_threads: self.worker_count,
            completed_jobs: self.shared.completed_jobs.load(Ordering::Acquire),
            pending_jobs: self.shared.pending_jobs.load(Ordering::Acquire),
            total_bytes_processed: self.shared.total_bytes_processed.load(Ordering::Acquire),
            zero_copy_transfers: self.shared.zero_copy_transfers.load(Ordering::Acquire),
            last_worker_thread_id: self.shared.last_worker_thread_id.load(Ordering::Acquire),
            main_thread_id: self.main_thread_id,
        }
    }

    /// Signals all workers to exit, drops any unstarted queued jobs, and joins every worker thread.
    /// Must run before the owning V8 `Isolate` is disposed so every `SharedRef<BackingStore>`
    /// held by worker threads is released while the isolate's allocator is still alive.
    pub(crate) fn shutdown(&self) {
        {
            let mut work = self.shared.work.lock().unwrap_or_else(|e| e.into_inner());
            work.shutdown = true;
            work.jobs.clear();
        }
        self.shared.work_cvar.notify_all();

        let handles: Vec<JoinHandle<()>> = {
            let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            let _ = handle.join();
        }

        // Release any uncollected completions too.
        let mut comp = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        comp.clear();
        self.shared.ready_completions.store(0, Ordering::Release);
        self.shared.pending_jobs.store(0, Ordering::Release);
    }
}

impl Drop for NativeWorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(shared: Arc<PoolSharedState>) {
    let tid = current_thread_numeric_id();
    loop {
        let job = {
            let mut work = shared.work.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = work.jobs.pop_front() {
                    break job;
                }
                if work.shutdown {
                    return;
                }
                work = shared.work_cvar.wait(work).unwrap_or_else(|e| e.into_inner());
            }
        };

        let (result, bytes_processed) = execute_job(job.task);

        shared.last_worker_thread_id.store(tid, Ordering::Release);
        shared.completed_jobs.fetch_add(1, Ordering::Release);
        if bytes_processed > 0 {
            shared
                .total_bytes_processed
                .fetch_add(bytes_processed, Ordering::Relaxed);
        }

        {
            let mut completions = shared.completions.lock().unwrap_or_else(|e| e.into_inner());
            completions.push_back(NativeJobCompletion {
                id: job.id,
                result,
            });
            shared
                .ready_completions
                .store(completions.len(), Ordering::Release);
        }
        shared.completion_cvar.notify_all();
    }
}

fn execute_job(task: NativeJobTask) -> (Result<NativeJobValue, String>, u64) {
    match task {
        NativeJobTask::Sha256(slice) => {
            let bytes = slice.as_slice();
            let len = bytes.len() as u64;
            let hex = sha256_hex(bytes);
            (Ok(NativeJobValue::String(hex)), len)
        }
        NativeJobTask::Deflate { input, level } => {
            let bytes = input.as_slice();
            let len = bytes.len() as u64;
            let mut encoder =
                ZlibEncoder::new(Vec::with_capacity(bytes.len() / 2), Compression::new(level));
            let res = encoder
                .write_all(bytes)
                .and_then(|_| encoder.finish())
                .map(|v| NativeJobValue::SharedBuffer(v.into_boxed_slice()))
                .map_err(|e| format!("deflate failed: {e}"));
            (res, len)
        }
        NativeJobTask::Inflate(input) => {
            let bytes = input.as_slice();
            let mut decoder = ZlibDecoder::new(Vec::new());
            let res = decoder
                .write_all(bytes)
                .and_then(|_| decoder.finish())
                .map(|v| {
                    let out_len = v.len() as u64;
                    (NativeJobValue::SharedBuffer(v.into_boxed_slice()), out_len)
                })
                .map_err(|e| format!("inflate failed: {e}"));
            match res {
                Ok((val, out_len)) => (Ok(val), (bytes.len() as u64).max(out_len)),
                Err(e) => (Err(e), bytes.len() as u64),
            }
        }
        NativeJobTask::ReadFileShared { path } => match std::fs::read(&path) {
            Ok(bytes) => {
                let len = bytes.len() as u64;
                (Ok(NativeJobValue::SharedBuffer(bytes.into_boxed_slice())), len)
            }
            Err(e) => (Err(format!("readFileShared('{path}') failed: {e}")), 0),
        },
        NativeJobTask::WriteFileShared { path, input } => {
            let bytes = input.as_slice();
            let len = bytes.len() as u64;
            match std::fs::write(&path, bytes) {
                Ok(()) => (Ok(NativeJobValue::Number(len as f64)), len),
                Err(e) => (Err(format!("writeFileShared('{path}') failed: {e}")), 0),
            }
        }
        NativeJobTask::TransformInPlace { mut slice, op } => {
            let bytes = slice.as_mut_slice();
            let len = bytes.len() as u64;
            let result_num = match op {
                InPlaceTransformOp::Xor(mask) => {
                    for b in bytes.iter_mut() {
                        *b ^= mask;
                    }
                    len as f64
                }
                InPlaceTransformOp::Invert => {
                    for b in bytes.iter_mut() {
                        *b = !*b;
                    }
                    len as f64
                }
                InPlaceTransformOp::GrayscaleRgba => {
                    let mut processed = 0usize;
                    for px in bytes.chunks_exact_mut(4) {
                        let r = px[0] as u32;
                        let g = px[1] as u32;
                        let b = px[2] as u32;
                        let luma = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
                        px[0] = luma;
                        px[1] = luma;
                        px[2] = luma;
                        processed += 4;
                    }
                    processed as f64
                }
                InPlaceTransformOp::Crc32 => {
                    let mut crc = Crc::new();
                    crc.update(bytes);
                    crc.sum() as f64
                }
            };
            (Ok(NativeJobValue::Number(result_num)), len)
        }
        NativeJobTask::Fetch(req) => crate::web_apis::execute_fetch_job(req),
    }
}

// ============================================================================
// V8 Value Extraction & Error Helpers
// ============================================================================

fn throw_type_error(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
    let s = v8::String::new(scope, msg).unwrap();
    let err = v8::Exception::type_error(scope, s);
    scope.throw_exception(err);
}

fn throw_range_error(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
    let s = v8::String::new(scope, msg).unwrap();
    let err = v8::Exception::range_error(scope, s);
    scope.throw_exception(err);
}

fn parse_optional_usize(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<v8::Value>,
    label: &str,
) -> Result<Option<usize>, String> {
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let Some(n) = val.number_value(scope) else {
        return Err(format!("{label} must be a non-negative integer"));
    };
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n > (usize::MAX as f64) {
        return Err(format!("{label} out of range: {n}"));
    }
    Ok(Some(n as usize))
}

/// Extracts a zero-copy `SharedBackingSlice` from a `SharedArrayBuffer`, `ArrayBufferView`
/// (`Uint8Array`, `DataView`, etc.), or non-detached `ArrayBuffer`, plus optional `(offset, len)`.
fn extract_backing_slice(
    scope: &mut v8::PinScope<'_, '_>,
    buf_val: v8::Local<v8::Value>,
    offset_val: v8::Local<v8::Value>,
    len_val: v8::Local<v8::Value>,
) -> Result<SharedBackingSlice, String> {
    let (store, base_offset, base_len) =
        if let Ok(sab) = v8::Local::<v8::SharedArrayBuffer>::try_from(buf_val) {
            (sab.get_backing_store(), 0usize, sab.byte_length())
        } else if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(buf_val) {
            let v_off = view.byte_offset();
            let v_len = view.byte_length();
            let k_buffer = v8::String::new(scope, "buffer").unwrap();
            let store = if let Some(inner) = view.get(scope, k_buffer.into()) {
                if let Ok(sab) = v8::Local::<v8::SharedArrayBuffer>::try_from(inner) {
                    sab.get_backing_store()
                } else if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(inner) {
                    if ab.was_detached() {
                        return Err("Underlying ArrayBuffer has been detached".to_string());
                    }
                    ab.get_backing_store()
                } else {
                    view.get_backing_store()
                        .ok_or_else(|| "ArrayBufferView has no backing store".to_string())?
                }
            } else {
                view.get_backing_store()
                    .ok_or_else(|| "ArrayBufferView has no backing store".to_string())?
            };
            (store, v_off, v_len)
        } else if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(buf_val) {
            if ab.was_detached() {
                return Err("ArrayBuffer has been detached".to_string());
            }
            (ab.get_backing_store(), 0usize, ab.byte_length())
        } else {
            return Err(
                "Expected a SharedArrayBuffer, ArrayBuffer, or TypedArray/DataView".to_string(),
            );
        };

    let rel_offset = parse_optional_usize(scope, offset_val, "offset")?.unwrap_or(0);
    if rel_offset > base_len {
        return Err(format!(
            "Slice offset {rel_offset} exceeds buffer byteLength {base_len}"
        ));
    }
    let default_len = base_len - rel_offset;
    let slice_len = parse_optional_usize(scope, len_val, "length")?.unwrap_or(default_len);
    if rel_offset
        .checked_add(slice_len)
        .is_none_or(|end| end > base_len)
    {
        return Err(format!(
            "Slice range [{rel_offset}..+{slice_len}] exceeds buffer byteLength {base_len}"
        ));
    }
    let abs_offset = base_offset
        .checked_add(rel_offset)
        .ok_or_else(|| "Slice offset overflow".to_string())?;

    SharedBackingSlice::new(store, abs_offset, slice_len)
}

// ============================================================================
// Snapshot-Safe Host Binding Installation (`globalThis.__keelEscape`)
// ============================================================================

fn set_escape_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs all snapshot-safe `__keelEscape` bindings onto `globalThis.__keelEscape`.
/// Does NOT touch `HostSlot`, so this runs identically inside `SnapshotCreator` and `V8Runtime::new`.
pub(crate) fn install_escape_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let escape = v8::Object::new(scope);

    set_escape_fn(scope, escape, "allocShared", cb_escape_alloc_shared);
    set_escape_fn(scope, escape, "sha256Sync", cb_escape_sha256_sync);
    set_escape_fn(scope, escape, "sha256", cb_escape_sha256_async);
    set_escape_fn(scope, escape, "deflate", cb_escape_deflate_async);
    set_escape_fn(scope, escape, "inflate", cb_escape_inflate_async);
    set_escape_fn(scope, escape, "readFileShared", cb_escape_read_file_shared);
    set_escape_fn(scope, escape, "writeFileShared", cb_escape_write_file_shared);
    set_escape_fn(scope, escape, "transformInPlace", cb_escape_transform_in_place);
    set_escape_fn(scope, escape, "poolStats", cb_escape_pool_stats);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keelEscape").unwrap();
    global.set(scope, key.into(), escape.into());
}

// ============================================================================
// V8 FunctionCallback Implementations (all registered in snapshot::external_references)
// ============================================================================

pub(crate) fn cb_escape_alloc_shared(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let raw = args.get(0).number_value(scope).unwrap_or(-1.0);
    if !raw.is_finite() || raw < 0.0 || raw.fract() != 0.0 || raw > (MAX_ALLOC_SHARED_BYTES as f64)
    {
        throw_range_error(
            scope,
            &format!("allocShared byteLength out of range (0..={MAX_ALLOC_SHARED_BYTES})"),
        );
        return;
    }
    let byte_len = raw as usize;
    let boxed: Box<[u8]> = vec![0u8; byte_len].into_boxed_slice();
    let sab = boxed_slice_to_sab(scope, boxed);
    if let Some(slot) = scope.get_slot::<HostSlot>() {
        slot.native_pool.record_zero_copy_transfer();
    }
    rv.set(sab.into());
}

pub(crate) fn cb_escape_sha256_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let slice = match extract_backing_slice(scope, args.get(0), args.get(1), args.get(2)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let len = slice.len();
    let hex = sha256_hex(slice.as_slice());
    if let Some(slot) = scope.get_slot::<HostSlot>() {
        slot.native_pool.record_zero_copy_transfer();
        slot.native_pool.record_sync_bytes(len);
    }
    let out = v8::String::new(scope, &hex).unwrap();
    rv.set(out.into());
}

pub(crate) fn cb_escape_sha256_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let slice = match extract_backing_slice(scope, args.get(0), args.get(1), args.get(2)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::Sha256(slice), true);
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_deflate_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let slice = match extract_backing_slice(scope, args.get(0), args.get(1), args.get(2)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let level_val = args.get(3);
    let level = if level_val.is_undefined() || level_val.is_null() {
        6u32
    } else {
        let raw = level_val.int32_value(scope).unwrap_or(6);
        raw.clamp(0, 9) as u32
    };
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(
            NativeJobTask::Deflate {
                input: slice,
                level,
            },
            true,
        );
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_inflate_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let slice = match extract_backing_slice(scope, args.get(0), args.get(1), args.get(2)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::Inflate(slice), true);
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_read_file_shared(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path_val = args.get(0);
    if !path_val.is_string() {
        throw_type_error(scope, "readFileShared expects a string path");
        return;
    }
    let path = path_val.to_rust_string_lossy(scope);
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::ReadFileShared { path }, false);
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_write_file_shared(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let path_val = args.get(0);
    if !path_val.is_string() {
        throw_type_error(scope, "writeFileShared expects a string path as argument 0");
        return;
    }
    let path = path_val.to_rust_string_lossy(scope);
    let slice = match extract_backing_slice(scope, args.get(1), args.get(2), args.get(3)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::WriteFileShared { path, input: slice }, true);
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_transform_in_place(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let slice = match extract_backing_slice(scope, args.get(0), args.get(1), args.get(2)) {
        Ok(s) => s,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let op_str = args.get(3).to_rust_string_lossy(scope);
    let param = args.get(4).number_value(scope).unwrap_or(0.0);
    let op = match InPlaceTransformOp::parse(&op_str, param) {
        Ok(o) => o,
        Err(msg) => {
            throw_type_error(scope, &msg);
            return;
        }
    };
    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::TransformInPlace { slice, op }, true);
    rv.set_uint32(job_id);
}

pub(crate) fn cb_escape_pool_stats(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let stats = scope.get_slot::<HostSlot>().unwrap().native_pool.stats();
    let obj = v8::Object::new(scope);

    let set_num = |scope: &mut v8::PinScope<'_, '_>, name: &str, val: f64| {
        let k = v8::String::new(scope, name).unwrap();
        let v = v8::Number::new(scope, val);
        obj.set(scope, k.into(), v.into());
    };
    set_num(scope, "workerThreads", stats.worker_threads as f64);
    set_num(scope, "completedJobs", stats.completed_jobs as f64);
    set_num(scope, "pendingJobs", stats.pending_jobs as f64);
    set_num(
        scope,
        "totalBytesProcessed",
        stats.total_bytes_processed as f64,
    );
    set_num(scope, "zeroCopyTransfers", stats.zero_copy_transfers as f64);
    set_num(
        scope,
        "lastWorkerThreadId",
        stats.last_worker_thread_id as f64,
    );
    set_num(scope, "mainThreadId", stats.main_thread_id as f64);

    rv.set(obj.into());
}

// ============================================================================
// V8Runtime Async Job Pump & Wait Helpers
// ============================================================================

pub(crate) fn has_pending_native_jobs(rt: &V8Runtime) -> bool {
    rt.isolate
        .get_slot::<HostSlot>()
        .is_some_and(|slot| slot.native_pool.has_pending())
}

pub(crate) fn native_pool_stats(rt: &V8Runtime) -> Option<NativePoolStats> {
    rt.isolate
        .get_slot::<HostSlot>()
        .map(|slot| slot.native_pool.stats())
}

/// Drains all completed Rust worker threadpool jobs and settles their JS Promises on the V8 thread.
///
/// Output buffers (`SharedBuffer(Box<[u8]>)`) are wrapped into `v8::SharedArrayBuffer` via
/// `new_backing_store_from_boxed_slice` with **0 byte copies**.
pub(crate) fn poll_native_jobs(rt: &mut V8Runtime, dom: &mut Dom) -> Result<usize, String> {
    let completions = {
        let Some(slot) = rt.isolate.get_slot::<HostSlot>() else {
            return Ok(0);
        };
        if !slot.native_pool.has_ready_completions() {
            return Ok(0);
        }
        slot.native_pool.drain_completions()
    };
    if completions.is_empty() {
        return Ok(0);
    }

    let settled_count = completions.len();
    let res = rt.with_bound_dom(dom, |scope| {
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__keelEscapeResolve").unwrap();
        let func = global
            .get(scope, key.into())
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
            .ok_or_else(|| "__keelEscapeResolve missing from context/snapshot".to_string())?;

        for comp in completions {
            v8::tc_scope!(let tc, scope);
            let job_id_val: v8::Local<v8::Value> =
                v8::Integer::new_from_unsigned(tc, comp.id).into();
            let (ok_val, payload_val): (v8::Local<v8::Value>, v8::Local<v8::Value>) =
                match comp.result {
                    Ok(NativeJobValue::String(s)) => (
                        v8::Boolean::new(tc, true).into(),
                        v8::String::new(tc, &s).unwrap().into(),
                    ),
                    Ok(NativeJobValue::SharedBuffer(boxed)) => {
                        if let Some(slot) = tc.get_slot::<HostSlot>() {
                            slot.native_pool.record_zero_copy_transfer();
                        }
                        let sab = boxed_slice_to_sab(tc, boxed);
                        (v8::Boolean::new(tc, true).into(), sab.into())
                    }
                    Ok(NativeJobValue::Number(n)) => (
                        v8::Boolean::new(tc, true).into(),
                        v8::Number::new(tc, n).into(),
                    ),
                    Ok(NativeJobValue::FetchResponse(resp)) => {
                        let obj = v8::Object::new(tc);
                        let k_status = v8::String::new(tc, "status").unwrap();
                        let v_status = v8::Integer::new_from_unsigned(tc, resp.status as u32);
                        obj.set(tc, k_status.into(), v_status.into());

                        let k_status_text = v8::String::new(tc, "statusText").unwrap();
                        let v_status_text = v8::String::new(tc, &resp.status_text).unwrap();
                        obj.set(tc, k_status_text.into(), v_status_text.into());

                        let k_url = v8::String::new(tc, "url").unwrap();
                        let v_url = v8::String::new(tc, &resp.url).unwrap();
                        obj.set(tc, k_url.into(), v_url.into());

                        let k_redirected = v8::String::new(tc, "redirected").unwrap();
                        let v_redirected = v8::Boolean::new(tc, resp.redirected);
                        obj.set(tc, k_redirected.into(), v_redirected.into());

                        let hdrs = v8::Array::new(tc, resp.headers.len() as i32);
                        for (i, (hk, hv)) in resp.headers.iter().enumerate() {
                            let pair = v8::Array::new(tc, 2);
                            let vk = v8::String::new(tc, hk).unwrap();
                            let vv = v8::String::new(tc, hv).unwrap();
                            pair.set_index(tc, 0, vk.into());
                            pair.set_index(tc, 1, vv.into());
                            hdrs.set_index(tc, i as u32, pair.into());
                        }
                        let k_headers = v8::String::new(tc, "headers").unwrap();
                        obj.set(tc, k_headers.into(), hdrs.into());

                        if let Some(slot) = tc.get_slot::<HostSlot>() {
                            slot.native_pool.record_zero_copy_transfer();
                        }
                        let sab = boxed_slice_to_sab(tc, resp.body);
                        let k_body = v8::String::new(tc, "body").unwrap();
                        obj.set(tc, k_body.into(), sab.into());

                        (v8::Boolean::new(tc, true).into(), obj.into())
                    }
                    Err(err_msg) => (
                        v8::Boolean::new(tc, false).into(),
                        v8::String::new(tc, &err_msg).unwrap().into(),
                    ),
                };
            let recv = v8::undefined(tc).into();
            if func.call(tc, recv, &[job_id_val, ok_val, payload_val]).is_none() {
                return Err(format_tc_error(tc));
            }
        }
        Ok(settled_count)
    });

    if let Some(slot) = rt.isolate.get_slot::<HostSlot>() {
        slot.native_pool.mark_settled(settled_count);
    }
    res
}

/// Waits up to `timeout` for all pending native worker jobs (including follow-up jobs chained via
/// `.then()` / `async`/`await`) to complete and settle their JS Promises.
pub(crate) fn wait_for_native_jobs(
    rt: &mut V8Runtime,
    dom: &mut Dom,
    timeout: Duration,
) -> Result<usize, String> {
    let deadline = Instant::now() + timeout;
    let mut total_settled = 0usize;

    loop {
        total_settled += poll_native_jobs(rt, dom)?;
        if !has_pending_native_jobs(rt) {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        if let Some(slot) = rt.isolate.get_slot::<HostSlot>() {
            slot.native_pool.wait_for_completion(remaining);
        } else {
            break;
        }
    }

    // Final non-blocking drain in case a completion arrived right at deadline.
    total_settled += poll_native_jobs(rt, dom)?;
    Ok(total_settled)
}

// ============================================================================
// Unit Tests (Fresh Runtime + V8 Startup Snapshot Boot)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsRuntime;
    use keel_dom::Dom;
    use std::time::Duration;

    #[test]
    fn sha256_fips_180_4_vectors_rust() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let one_million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&one_million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn zero_copy_shared_memory_transform_on_background_os_thread() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        rt.eval(
            &mut dom,
            r#"
            const sab = keelNative.allocShared(64 * 1024);
            globalThis.__sab = sab;
            const u8 = new Uint8Array(sab);
            for (let i = 0; i < u8.length; i++) u8[i] = i & 0xFF;

            globalThis.__done = false;
            globalThis.__res = null;
            (async () => {
              const bytesXor = await keelNative.transformInPlace(sab, 'xor', 0x5A);
              // Read back from the EXACT SAME SharedArrayBuffer with zero copies!
              const viewAfterXor = new Uint8Array(sab);
              let xorOk = true;
              for (let i = 0; i < viewAfterXor.length; i++) {
                if (viewAfterXor[i] !== ((i & 0xFF) ^ 0x5A)) { xorOk = false; break; }
              }

              // Sub-slice view test: invert only [16..32)
              const sub = new Uint8Array(sab, 16, 16);
              const beforeSub = Array.from(sub);
              await keelNative.transformInPlace(sub, 'invert');
              const subOk = beforeSub.every((b, idx) => sub[idx] === ((~b) & 0xFF));

              // Grayscale RGBA test on a 16-byte SharedArrayBuffer (4 pixels)
              const rgbaSab = keelNative.allocShared(16);
              const rgba = new Uint8Array(rgbaSab);
              rgba.set([255, 0, 0, 200, 0, 255, 0, 150, 0, 0, 255, 100, 100, 100, 100, 255]);
              await keelNative.transformInPlace(rgbaSab, 'grayscale_rgba');
              const grayOk =
                rgba[0] === rgba[1] && rgba[1] === rgba[2] && rgba[3] === 200 &&
                rgba[4] === rgba[5] && rgba[5] === rgba[6] && rgba[7] === 150 &&
                rgba[8] === rgba[9] && rgba[9] === rgba[10] && rgba[11] === 100 &&
                rgba[12] === 100 && rgba[13] === 100 && rgba[14] === 100 && rgba[15] === 255;

              // CRC32 test on "123456789" -> standard IEEE CRC-32 = 0xCBF43926 (3421780262)
              const crcSab = keelNative.allocShared(9);
              new Uint8Array(crcSab).set([49,50,51,52,53,54,55,56,57]);
              const crcVal = await keelNative.transformInPlace(crcSab, 'crc32');

              const stats = keelNative.poolStats();
              globalThis.__res = {
                isSab: sab instanceof SharedArrayBuffer,
                bytesXor,
                xorOk,
                subOk,
                grayOk,
                crcVal,
                differentThread: stats.lastWorkerThreadId !== 0 && stats.lastWorkerThreadId !== stats.mainThreadId,
                stats,
              };
              globalThis.__done = true;
            })();
            "#,
            "test-zero-copy.js",
        )
        .expect("eval zero-copy script");

        assert!(rt.has_pending_native_jobs());
        let settled = rt
            .wait_for_native_jobs(&mut dom, Duration::from_secs(5))
            .expect("wait native jobs");
        assert!(settled >= 4);
        assert!(!rt.has_pending_native_jobs());

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__res)", "read.js")
            .expect("read result");
        let v: serde_json::Value = serde_json::from_str(&json_str).expect("parse json");
        assert_eq!(v["isSab"], true);
        assert_eq!(v["bytesXor"], 65536);
        assert_eq!(v["xorOk"], true);
        assert_eq!(v["subOk"], true);
        assert_eq!(v["grayOk"], true);
        assert_eq!(v["crcVal"], 0xCBF43926u64);
        assert_eq!(v["differentThread"], true);
        assert!(v["stats"]["workerThreads"].as_u64().unwrap() >= 2);
        assert!(v["stats"]["completedJobs"].as_u64().unwrap() >= 4);
        assert!(v["stats"]["zeroCopyTransfers"].as_u64().unwrap() >= 4);
    }

    #[test]
    fn sha256_js_vectors_and_two_megabyte_buffer() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        let mut expected_2mb = vec![0u8; 2 * 1024 * 1024];
        for (i, b) in expected_2mb.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8;
        }
        let expected_2mb_hex = sha256_hex(&expected_2mb);

        rt.eval(
            &mut dom,
            r#"
            function makeSabFromAscii(str) {
              const sab = keelNative.allocShared(str.length);
              const u8 = new Uint8Array(sab);
              for (let i = 0; i < str.length; i++) u8[i] = str.charCodeAt(i);
              return sab;
            }
            const sEmpty = makeSabFromAscii('');
            const sAbc = makeSabFromAscii('abc');
            const sLong = makeSabFromAscii('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq');
            const bigSab = keelNative.allocShared(2 * 1024 * 1024);
            const bigU8 = new Uint8Array(bigSab);
            for (let i = 0; i < bigU8.length; i++) {
              bigU8[i] = ((i * 31 + 17) & 0xFF);
            }

            globalThis.__sha = null;
            (async () => {
              const [hEmpty, hAbc, hLong, hBig] = await Promise.all([
                keelNative.sha256(sEmpty),
                keelNative.sha256(sAbc),
                keelNative.sha256(sLong),
                keelNative.sha256(bigSab),
              ]);
              const hBigSync = keelNative.sha256Sync(bigSab);
              const hSub = await keelNative.sha256(new Uint8Array(sLong, 0, 3));
              globalThis.__sha = { hEmpty, hAbc, hLong, hBig, hBigSync, hSub };
            })();
            "#,
            "test-sha256.js",
        )
        .expect("eval sha256 test");

        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(10))
            .expect("wait sha256");

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__sha)", "read.js")
            .expect("read sha");
        let v: serde_json::Value = serde_json::from_str(&json_str).expect("parse sha");
        assert_eq!(
            v["hEmpty"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            v["hAbc"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            v["hLong"],
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(v["hBig"], expected_2mb_hex);
        assert_eq!(v["hBigSync"], expected_2mb_hex);
        // Sub-slice [0..3) of sLong is "abc"
        assert_eq!(
            v["hSub"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn deflate_inflate_roundtrip_multi_mb_zero_copy_sab() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        rt.eval(
            &mut dom,
            r#"
            const size = 2 * 1024 * 1024;
            const origSab = keelNative.allocShared(size);
            const orig = new Uint8Array(origSab);
            // Structured semi-compressible data
            for (let i = 0; i < size; i++) {
              orig[i] = ((i & 0x3F) + ((i >> 10) & 0x0F)) & 0xFF;
            }
            const origHash = keelNative.sha256Sync(origSab);

            globalThis.__zlib = null;
            (async () => {
              const compressed = await keelNative.deflate(origSab, 6);
              const inflated = await keelNative.inflate(compressed);
              const inflatedHash = await keelNative.sha256(inflated);
              globalThis.__zlib = {
                compressedIsSab: compressed instanceof SharedArrayBuffer,
                inflatedIsSab: inflated instanceof SharedArrayBuffer,
                origBytes: origSab.byteLength,
                compressedBytes: compressed.byteLength,
                inflatedBytes: inflated.byteLength,
                hashMatch: origHash === inflatedHash,
              };
            })();
            "#,
            "test-zlib.js",
        )
        .expect("eval zlib test");

        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(10))
            .expect("wait zlib");

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__zlib)", "read.js")
            .expect("read zlib");
        let v: serde_json::Value = serde_json::from_str(&json_str).expect("parse zlib");
        assert_eq!(v["compressedIsSab"], true);
        assert_eq!(v["inflatedIsSab"], true);
        assert_eq!(v["origBytes"], 2 * 1024 * 1024);
        assert_eq!(v["inflatedBytes"], 2 * 1024 * 1024);
        assert!(v["compressedBytes"].as_u64().unwrap() < 100_000);
        assert_eq!(v["hashMatch"], true);
    }

    #[test]
    fn write_and_read_file_shared_roundtrip() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        let tmp_path = std::env::temp_dir().join(format!(
            "keel-escape-test-{}-{}.bin",
            std::process::id(),
            current_thread_numeric_id()
        ));
        let path_json = serde_json::to_string(&tmp_path.to_string_lossy().to_string()).unwrap();

        let script = format!(
            r#"
            const targetPath = {path_json};
            const payload = keelNative.allocShared(256 * 1024);
            const u8 = new Uint8Array(payload);
            for (let i = 0; i < u8.length; i++) u8[i] = (i * 13 + 7) & 0xFF;
            const expectedHash = keelNative.sha256Sync(payload);

            globalThis.__io = null;
            (async () => {{
              const written = await keelNative.writeFileShared(targetPath, payload);
              const readBack = await keelNative.readFileShared(targetPath);
              const actualHash = await keelNative.sha256(readBack);
              const stats = keelNative.poolStats();
              globalThis.__io = {{
                written,
                readIsSab: readBack instanceof SharedArrayBuffer,
                readLen: readBack.byteLength,
                hashMatch: expectedHash === actualHash,
                offMainThread: stats.lastWorkerThreadId !== stats.mainThreadId,
              }};
            }})();
            "#
        );

        rt.eval(&mut dom, &script, "test-io.js").expect("eval io");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(5))
            .expect("wait io");
        let _ = std::fs::remove_file(&tmp_path);

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__io)", "read.js")
            .expect("read io");
        let v: serde_json::Value = serde_json::from_str(&json_str).expect("parse io");
        assert_eq!(v["written"], 256 * 1024);
        assert_eq!(v["readIsSab"], true);
        assert_eq!(v["readLen"], 256 * 1024);
        assert_eq!(v["hashMatch"], true);
        assert_eq!(v["offMainThread"], true);
    }

    #[test]
    fn parallel_jobs_do_not_block_synchronous_js() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        rt.eval(
            &mut dom,
            r#"
            const bufs = [];
            for (let k = 0; k < 4; k++) {
              const sab = keelNative.allocShared(1024 * 1024);
              const u8 = new Uint8Array(sab);
              for (let i = 0; i < u8.length; i++) u8[i] = (i + k * 19) & 0xFF;
              bufs.push(sab);
            }

            let settledCount = 0;
            const promises = bufs.map((b) =>
              keelNative.sha256(b).then((h) => {
                settledCount++;
                return h;
              })
            );

            // Synchronous JS must keep executing immediately while workers run in parallel!
            let syncWork = 0;
            for (let i = 0; i < 10000; i++) syncWork += i;
            globalThis.__syncCheck = {
              syncWork,
              settledDuringSyncTurn: settledCount,
              pendingDuringSyncTurn: keelNative.poolStats().pendingJobs,
            };

            globalThis.__parallelResult = null;
            Promise.all(promises).then((hashes) => {
              globalThis.__parallelResult = {
                count: hashes.length,
                allUnique: new Set(hashes).size === 4,
                allValidHex: hashes.every((h) => /^[0-9a-f]{64}$/.test(h)),
                settledCount,
              };
            });
            "#,
            "test-parallel.js",
        )
        .expect("eval parallel");

        let sync_json = rt
            .eval_string(
                &mut dom,
                "JSON.stringify(globalThis.__syncCheck)",
                "read-sync.js",
            )
            .expect("read syncCheck");
        let sync_v: serde_json::Value = serde_json::from_str(&sync_json).unwrap();
        assert_eq!(sync_v["syncWork"], 49995000);
        assert_eq!(sync_v["settledDuringSyncTurn"], 0);
        assert_eq!(sync_v["pendingDuringSyncTurn"], 4);

        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(10))
            .expect("wait parallel");

        let par_json = rt
            .eval_string(
                &mut dom,
                "JSON.stringify(globalThis.__parallelResult)",
                "read-par.js",
            )
            .expect("read parallel");
        let par_v: serde_json::Value = serde_json::from_str(&par_json).unwrap();
        assert_eq!(par_v["count"], 4);
        assert_eq!(par_v["allUnique"], true);
        assert_eq!(par_v["allValidHex"], true);
        assert_eq!(par_v["settledCount"], 4);
    }

    #[test]
    fn snapshot_boot_runs_keel_native_escape_hatch() {
        let snapshot = V8Runtime::create_snapshot("").expect("create base snapshot");
        let mut dom = Dom::new();
        let mut rt = V8Runtime::from_snapshot_owned(snapshot, &mut dom, 800.0, 600.0, 1.0)
            .expect("boot from snapshot");

        rt.eval(
            &mut dom,
            r#"
            const sab = keelNative.allocShared(32768);
            const u8 = new Uint8Array(sab);
            for (let i = 0; i < u8.length; i++) u8[i] = i & 0xFF;

            globalThis.__snapRes = null;
            (async () => {
              const syncHash = keelNative.sha256Sync(sab);
              const asyncHash = await keelNative.sha256(sab);
              const compressed = await keelNative.deflate(sab, 6);
              const restored = await keelNative.inflate(compressed);
              const restoredHash = await keelNative.sha256(restored);
              await keelNative.transformInPlace(sab, 'xor', 0xAA);
              const mutatedOk = u8[0] === 0xAA && u8[1] === (1 ^ 0xAA);
              const stats = keelNative.poolStats();
              globalThis.__snapRes = {
                hashesMatch: syncHash === asyncHash && asyncHash === restoredHash,
                mutatedOk,
                offMainThread: stats.lastWorkerThreadId !== 0 && stats.lastWorkerThreadId !== stats.mainThreadId,
                completedJobs: stats.completedJobs,
              };
            })();
            "#,
            "test-snapshot-escape.js",
        )
        .expect("eval snapshot escape");

        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(10))
            .expect("wait snapshot escape");

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__snapRes)", "read.js")
            .expect("read snapRes");
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["hashesMatch"], true);
        assert_eq!(v["mutatedOk"], true);
        assert_eq!(v["offMainThread"], true);
        assert!(v["completedJobs"].as_u64().unwrap() >= 4);
    }

    #[test]
    fn error_rejections_and_tick_pumping() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");

        rt.eval(
            &mut dom,
            r#"
            globalThis.__errs = { missingFile: false, badOp: false, badZlib: false, tickedHash: null };
            keelNative.readFileShared('/nonexistent/keel-escape-missing-file-12345.bin')
              .catch((e) => { globalThis.__errs.missingFile = String(e.message).includes('readFileShared'); });
            const sab = keelNative.allocShared(16);
            keelNative.transformInPlace(sab, 'not_a_real_op')
              .catch((e) => { globalThis.__errs.badOp = String(e.message).includes('Unknown transformInPlace'); });
            new Uint8Array(sab).set([1, 2, 3, 4, 5, 6, 7, 8]);
            keelNative.inflate(sab)
              .catch((e) => { globalThis.__errs.badZlib = String(e.message).includes('inflate failed'); });
            keelNative.sha256(sab)
              .then((h) => { globalThis.__errs.tickedHash = h; });
            "#,
            "test-errors.js",
        )
        .expect("eval errors");

        // Pump via `rt.tick(&mut dom)` (the same path keel-shell uses) until settled.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rt.has_pending_native_jobs() && Instant::now() < deadline {
            rt.tick(&mut dom).expect("tick");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!rt.has_pending_native_jobs());

        let json_str = rt
            .eval_string(&mut dom, "JSON.stringify(globalThis.__errs)", "read.js")
            .expect("read errs");
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["missingFile"], true);
        assert_eq!(v["badOp"], true);
        assert_eq!(v["badZlib"], true);
        assert_eq!(v["tickedHash"].as_str().unwrap().len(), 64);
    }
}
