# Tauri v2 Comparative UI Benchmark (`examples/bench-compare`)

Standalone release **Tauri v2** desktop app (`960x680`) wrapping the **byte-identical** React 18 production bundle (`bundle.js` 141.5 KB + `bundle.css` 2.9 KB) built from `examples/bench-compare`.

`src-tauri/Cargo.toml` defines its own empty `[workspace]` table so it is completely isolated from Keel's root workspace and `Cargo.lock`.

## Prerequisites

- Rust toolchain (`rustc` / `cargo`)
- Node.js + repo `esbuild` & React 18 dependencies (`pnpm install` at repo root)
- macOS with system `WebKit.framework` (`WKWebView`)

## Build & Run

```bash
# 1. Build byte-identical React 18 production bundle into dist/
node benchmarks/comparators/tauri/build-frontend.mjs

# 2. Build stripped release binary (lto = "thin", strip = true — matches Keel)
cargo build --release --manifest-path benchmarks/comparators/tauri/src-tauri/Cargo.toml

# 3. Run the n=20 (1 warm-up) benchmark and write results.json
node benchmarks/comparators/tauri/bench-tauri.mjs --runs 20 --out benchmarks/comparators/tauri/results.json
```

To launch interactively as a normal desktop window (no benchmark instrumentation):

```bash
benchmarks/comparators/tauri/src-tauri/target/release/tauri-bench-compare
```

## Methodology & Honesty Notes

1. **Identical Frontend Bundle**: `build-frontend.mjs` uses the exact same `esbuild` configuration as `scripts/bench-compare.mjs` (SHA-256 verified against Keel and Headless Chrome).
2. **Honest WKWebView Process-Tree RSS**: On macOS, `WKWebView` runs its rendering, GPU compositing, and networking in separate XPC helper processes parented by `launchd` (`PPID = 1`). Naive `ps` parent-child walks miss them and underreport Tauri memory by ~74–98 MB. `bench-tauri.mjs` measures BOTH:
   - **Tauri main process only** (`ps`)
   - **Attributed `com.apple.WebKit.{WebContent,GPU,Networking}` XPC helpers**, verified via pre/post PID delta, `lsappinfo` display-name matching (`Tauri Bench Compare Web Content` / `Graphics and Media` / `Networking`), and confirmed exit on `SIGTERM`.
3. **Occlusion / Locked-Screen Paint Handling**: When macOS WindowServer reports `document.visibilityState === "visible"`, Cold Start and Interaction use `requestAnimationFrame`. When the macOS screen is locked/occluded (`document.visibilityState === "hidden"`), WebKit suspends `rAF`; the harness explicitly records `visibilityState` and triggers a real WKWebView GPU compositor paint via Apple's public `-[WKWebView takeSnapshotWithConfiguration:completionHandler:]` API while also timing DOM+layout (`MutationObserver` + `getBoundingClientRect()`) via Rust's monotonic `std::time::Instant` (avoiding WebKit's `1.0 ms` `performance.now()` coarsening).
4. **Disk Size**: Reports both the stripped Mach-O binary and the assembled `.app` bundle size; explicitly notes that Tauri relies on macOS's preinstalled system `WebKit.framework`.
