# Keel

**Write standard HTML / CSS / React. Run at bare-metal native speed — with no WebView.**

Keel is a Rust-native web UI runtime that executes standard React (`react-dom`), Tailwind CSS v4, Radix/shadcn UI, HTML5 Canvas 2D, SVG, and Three.js (`WebGPURenderer`) directly on GPU hardware — **without Electron or a system WebView**.

Instead of writing a toy CSS parser or serializing DOM mutations as JSON across a bridge, Keel combines production web engine components (**Mozilla Stylo**, **Taffy**, **Parley**, **V8**, and **wgpu**) with a **zero-copy V8 Fast API + compile-time AOT Fast Path** boundary. Editing TSX or CSS never triggers a Rust recompile.

---

## Visual Fidelity vs. Chrome

Side-by-side compatibility captures (**Left:** Chrome · **Middle:** Keel Native · **Right:** Pixel Diff):

![Pricing Grid — Chrome vs Keel Native vs Diff](docs/images/pricing-grid-compare.png)

![KPI Dashboard — Chrome vs Keel Native vs Diff](docs/images/kpi-dashboard-compare.png)

Across our 16-screen real-world UI compatibility suite (release build vs. Chrome):
- **15 / 16 exact `match`** (0 misplaced elements >4px, <2% pixel diff)
- **1 / 16 `close`** (`article`, 2.1% pixel diff, 0 broken elements)
- **0 mismatch · 0 fail** — **100% match + close** (`kpi-dashboard` 0.1% diff, `gallery` 0.0% diff, `navbar` 0.2% diff, `todo-list` 0.3% diff)

---

## Architecture

```text
Standard React (`react-dom`) + Tailwind CSS v4 + npm ecosystem
  ├─ [Fast Path]  Compile-time AOT static templates + slot patches + precompiled Stylo IDs
  └─ [Full Path]  V8 (`v8` 152) + ABI-verified V8 Snapshot + V8 Fast API (zero-copy DOM calls)
                         │  (no JSON serialization, lazy JS DOM wrappers)
                         ▼
               keel-dom     Arena DOM, Stylo TNode/TElement, Events, Observers, HTML parser
                 ├─ keel-style   Mozilla Stylo 0.24 (parallel CSS cascade, Tailwind v4, calc, pseudo-elements)
                 ├─ keel-layout  Taffy 0.16 + stylo_taffy + Parley 0.13 text layout
                 ├─ keel-render  GPUI-style wgpu 30 instanced SDF/Atlas pipeline + textured quads
                 │               + tiny-skia Canvas 2D + resvg SVG + direct `navigator.gpu` WebGPU bridge
                 └─ keel-shell   winit + Metal/Vulkan/DX12, IME, AccessKit, DevTools (`keel dt`)
```

### Key Highlights
- **Real Web Standards, Not a Subset**: Full CSS cascade via `stylo 0.24`, flexbox/grid/block/float/calc layout via `taffy 0.16`, rich text shaping via `parley 0.13`.
- **Zero-Copy JS ↔ Rust Boundary**: V8 Fast API direct host bindings, lazy DOM wrappers, SHA-256 ABI-guarded V8 snapshots, and a compile-time AOT Fast Path for fine-grained DOM slot updates.
- **Direct WebGPU Bridge (`navigator.gpu` → `wgpu 30`)**: Maps WebGPU directly onto Keel's shared `wgpu::Device`/`Queue` so WGSL shaders and `three.js` `WebGPURenderer` composite zero-copy into the native Metal/Vulkan/DX12 scene.
- **No-Recompile Frontend DX**: Edit TSX/CSS and run without recompiling Rust.

---

## Measured Benchmarks

Measured on **macOS 27.2.1 (arm64, Apple M5, 24 GB RAM)**, release builds, `n=20` timed runs after 1 warm-up on the identical React 18 interactive app (`examples/bench-compare`, `960x680`):

| Metric (`p50 / p95`) | Keel (release + V8 snapshot) | Headless Chrome (`puppeteer-core`) |
| :--- | :--- | :--- |
| **Cold Start — Windowed / First Paint (e2e wall)** | **188.13 / 195.76 ms** | 376.48 / 429.73 ms |
| **Cold Start — Headless (V8 boot + React eval)** | **11.44 / 12.76 ms** | N/A |
| **Interaction — Engine Internal (click → React → Stylo → Taffy → Scene)** | **0.642 / 1.772 ms** | 16.70 / 17.70 ms (`click → rAF`) |
| **Interaction — End-to-End IPC/CDP (click → next frame)** | **4.65 / 7.04 ms** | 31.99 / 45.62 ms |
| **Max RSS — Live Process Tree** | **121.3 / 121.5 MB** (1 process) | 628.9 / 634.0 MB (~7 processes) |
| **Binary / Runtime Size (on disk)** | **58.28 MB** (`keel-shell` + `base.snapshot`) | 2,234.2 MB (`Google Chrome.app`) |
| **GPU Draw Calls** | **2 draw calls** (20 quads, 484 glyphs) | N/A |

---

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| `crates/keel-dom` | Arena DOM, Stylo `TNode`/`TElement` traits, events, observers, HTML `innerHTML` parser |
| `crates/keel-style` | Mozilla Stylo 0.24 parallel CSS cascade and style computation |
| `crates/keel-layout` | Taffy 0.16 + `stylo_taffy` + Parley 0.13 text layout and measurement |
| `crates/keel-js` | `JsRuntime` abstraction, V8 152 host bindings, V8 Snapshot ABI guard, AOT Fast Path, `navigator.gpu` bridge |
| `crates/keel-render` | `wgpu 30` instanced SDF/Atlas GPU renderer, textured quads, Canvas 2D (`tiny-skia`), SVG (`resvg`), WebGPU texture composition |
| `crates/keel-shell` | `winit` native window shell, offscreen PNG renderer, IME, AccessKit, DevTools TCP server |

---

## Quick Start

```bash
pnpm install
pnpm build:js
cargo test --workspace
```

Run an offscreen render of the React + Tailwind example:

```bash
cargo run -p keel-shell -- \
  --bundle examples/react-tailwind/.keel/bundle.js \
  --css examples/react-tailwind/.keel/bundle.css \
  --offscreen /tmp/keel-v0.png
```

---

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Native axes, crate boundaries, thread model, AOT Fast Path design (KR)
- [docs/DECISIONS.md](docs/DECISIONS.md) — Architecture Decision Log D-001–D-016 (KR)
- [docs/ROADMAP.md](docs/ROADMAP.md) — Milestones and benchmark gates (KR)

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
