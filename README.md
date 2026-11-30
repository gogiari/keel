# Keel

**Write standard HTML / CSS / React. Run at bare-metal native speed — with no WebView.**

Keel은 방대한 웹 생태계(React, Tailwind CSS, Radix/shadcn 등)를 그대로 활용하면서도, 시스템 WebView나 Electron에 의존하지 않고 **OS 네이티브 앱과 동등하거나 그 이상의 성능·반응성·통합성**을 목표로 설계한 Rust 기반 네이티브 웹 런타임입니다.

## 핵심 아키텍처

```text
Standard React (`react-dom`) + Tailwind CSS + npm ecosystem
  ├─ [Fast Path]  Compile-time AOT static/fine-grained DOM slot patch (planned)
  └─ [Full Path]  V8 (rusty_v8) + V8 Snapshot + V8 Fast API (zero-copy direct DOM calls)
                         │  (no JSON serialization, Lazy JS DOM wrappers)
                         ▼
               keel-dom (Arena DOM, Stylo TNode/TElement, Events, Observers)
                 ├─ keel-style   Mozilla Stylo 0.24 (parallel CSS cascade, Tailwind v4)
                 ├─ keel-layout  Taffy 0.16 + stylo_taffy + Parley 0.13 text layout
                 ├─ keel-render  GPUI-style wgpu Instanced SDF/Atlas pipeline (+ hybrid vector/canvas)
                 └─ keel-shell   winit + Metal/Vulkan/DX12, independent compositor, IME, AccessKit, DevTools (`keel dt`)
```

## 문서

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — 4대 네이티브 축, 크레이트 경계, 스레드 모델, AOT 고속 경로 설계
- [docs/DECISIONS.md](docs/DECISIONS.md) — 아키텍처 결정 로그 (D-001~)
- [docs/ROADMAP.md](docs/ROADMAP.md) — v0 스파이크부터 v2까지 단계별 수용 기준과 벤치마크 게이트
- [AGENTS.md](AGENTS.md) — 에이전트 개발·검증 규칙

## 빠른 시작 (v0)

```bash
pnpm install
pnpm build:js
cargo test --workspace
```
