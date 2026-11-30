# Roadmap

## v0 — Core Vertical Slice Spike (완료 · 2026-11-30)
목표: **표준 `react-dom` + Tailwind 스타일 CSS가 WebView 없이 `V8 + Arena DOM + Stylo + Taffy/Parley + wgpu` 위에서 렌더링되고 클릭 이벤트로 React 상태가 갱신됨을 증명 + 기준선 수치 확보.**

- [x] `keel-dom`: Slab 기반 Arena DOM + `stylo 0.24` `TNode`/`TElement`/`TDocument` 구현(포인터 크기 8B 핸들) + 속성/클래스/텍스트/자식 변경 + 이벤트 버블링
- [x] `keel-style`: `stylo 0.24` UA/Author 스타일시트 파싱 + 병렬 캐스케이드 + `stylo_taffy` 변환 (`@layer` · `var()` · `:has()` 검증)
- [x] `keel-layout`: `taffy 0.16` 인플레이스 레이아웃 + `parley 0.13` 텍스트 측정/셰이핑 + `getBoundingClientRect` + hit-test
- [x] `keel-js`: `JsRuntime` 트레이트 + `v8 152` 초기화, Startup Snapshot API, 직접 네이티브 DOM 바인딩(제로 JSON) + W3C DOM/Window 프렐류드(`packages/runtime-js`)
- [x] `keel-render` + `keel-shell`: GPUI식 `wgpu 30` Instanced SDF 박스·테두리 + `swash` 글리프 아틀라스(2 드로우콜) + `winit` 창 및 `--offscreen` PNG 캡처
- [x] `examples/react-tailwind`: 표준 `react-dom/client` (`createRoot`) + Tailwind CSS `@layer` 앱 실행 및 클릭 상태 갱신 검증(`Clicks: 0 -> 2 -> 22`, 탭 전환, 동적 행 추가)
- [x] 기준선 실측 (macOS arm64, `release`, `target/release/keel-shell`, `n=20`):
  - 바이너리 크기: 56 MiB (`otool -L` 기준 WebKit/WebCore/JSC 링크 0건)
  - Max RSS (`/usr/bin/time -l`, 오프스크린 2240×1480 PNG 포함): 84.7 MiB (`88,768,512 B`)
  - 부팅 단계: CSS 파싱 0.68ms · V8+DOM 부팅 6.47ms · React 평가 9.30ms · Stylo 0.80ms · 첫 Taffy+Parley(시스템 폰트 스캔 포함) 70.47ms · GPU 초기화 142.10ms
  - 인터랙션 라운드트립 (`Click → V8 → React 18 → Stylo → Taffy+Parley → Scene`, n=20): **p50 0.678ms / p95 0.919ms / min 0.601ms** (2 GPU draw calls: 20 quads + 470 glyphs)
  - 미측정 항목: 실제 창 화면 `queue.present()` 표시 지연(오프스크린 경로만 측정), V8 Snapshot 부팅 전후 비교 벤치마크, 경쟁 엔진(Electron/Tauri/GPUI) 동일 앱 대조 측정

## v1 — Real-World Ecosystem & Native Parity (핵심 트랙 완료 · 2026-11-30)
목표: **Radix UI / shadcn (Dialog, Popover, Tabs, Select) 무수정 실행 + 네이티브 OS 통합 + `webviewless` 대비/네이티브 대비 벤치마크.**

- [x] DOM API 확장 및 Radix UI/shadcn 무수정 실행 (`examples/radix-shadcn`): `ResizeObserver`, `MutationObserver`, `IntersectionObserver`, `getComputedStyle`(Stylo 실측), Portal/오버레이 스태킹, Focus/Tab 순서, 키보드·포인터 이벤트, Form/Input/한글·CJK IME (`@radix-ui/react-dialog`, `react-popover`, `react-tabs`, `react-select` + `@floating-ui/dom` 무수정 실행 검증)
- [x] V8 Startup Snapshot + V8 Fast API 최적화 + Lazy V8 DOM Wrapper + 코어 폰트 지연 로딩: `dom-prelude.js` 2단계 스냅샷 부팅(`664.6 KB`), 35개 `v8::fast_api::CFunction` 바인딩, `WeakRef`/`FinalizationRegistry` + `Slab<Node>` 자동 회수, 코어 폰트 선별 로딩(`AppleSDGothicNeo.ttc` 포함) 및 Parley 레이아웃 캐싱
- [x] DevTools JSON API (`keel dt`) + 무재컴파일 Fast Refresh HMR + Chrome 비교 하네스(`compat`) 이식: 대역 외 TCP NDJSON 서버(`ping`/`tree`/`box`/`find`/`style`/`click`/`screenshot`/`eval`/`hmr`/`stats`/`scroll`/`ime`/`a11y`), Stylo CSS 핫스왑·TSX Fast Refresh·오류 롤백, 16개 태스크 `scripts/compat.mjs` 비교 하네스
- [x] 독립 컴포지터 스레드 + 트랙패드 스크롤 + 한글/CJK IME + `AccessKit 0.24.1`: 메인(winit/wgpu/ScrollController/TransitionController/AccessKit) vs 엔진(V8/DOM/Stylo/Taffy/Parley) 스레드 분리, `GpuLayer` 스토리지 버퍼 `update_layers` 무재빌드 120–240Hz 갱신, 유휴 `ControlFlow::Wait`, `winit 0.30` IME 프리애딧/오버레이, `accesskit_winit 0.33.2` 어댑터
- [x] v1 실측 벤치마크 (macOS arm64, `release`, `target/release/keel-shell`):
  - **부팅·메모리 (`scripts/bench-boot.mjs`, `n=20`, 664.6 KB 스냅샷)**:
    - `examples/react-tailwind`: `V8 boot+DOM` p50 **1.47 ms** (스냅샷 미사용 `2.26 ms` / v0 `6.47 ms` 대비 4.4× 단축) · 첫 프레임 `Taffy+Parley` **0.46 ms** (v0 `70.47 ms` 대비 153× 단축) · `Total (no GPU)` p50 **8.85 ms** · Click 라운드트립(`n=20`) p50 **0.230 ms** · Max RSS p50 **28.69 MB**
    - `examples/radix-shadcn`: `V8 boot+DOM` p50 **1.45 ms** · `Taffy+Parley` **0.08 ms** · `Total (no GPU)` p50 **18.13 ms** · Max RSS p50 **39.48 MB**
  - **HMR & Chrome 호환성 (`scripts/validate-hmr.mjs`, `scripts/compat.mjs --release`)**:
    - HMR E2E **11/11 통과** (단일 `keel-shell` PID, 바이너리 무변경): CSS 핫스왑 p50 **20.5–21.6 ms** · TSX Fast Refresh p50 **29.0–30.1 ms** · 구문/렌더 오류 롤백 및 상태 보존
    - Chrome `compat` (16개 태스크, 800×600 @ 1x, release): **Track A 전 `match 0 / close 2 / mismatch 14 / fail 0` (평균 픽셀 오차 8.85%, 중앙 박스 오차 77.6px)** → **Track A 후 `match 15 / close 1 / mismatch 0 / fail 0` (94% match, 100% match+close, 334개 요소 중 misplaced/broken 0건, 평균 픽셀 오차 0.55%, 평균 중앙 박스 오차 0.64px)** — 표준 HTML5 UA 스타일, `LineHeight::MetricsRelative(1.0)`, `text-align`, OOF `compute_oof_layout`, Parley 다중 런 IFC·`<br>`·`inline-block`, CSS `table` 레이아웃, `@keyframes` 애니메이션 진행, 면별 보더, `linear-gradient`, 가우시안 SDF `box-shadow`, 둥근 `overflow: hidden` SDF 클리핑, 텍스트 장식선 및 `font-optical-sizing: auto` 적용
  - **실제 창 120Hz GPU 컴포지터 (`--bench-present 60`, Apple Silicon Metal, `PresentMode::Fifo`, 프레임당 V8/Stylo/Taffy 호출 0건)**:
    - `update_layers` p50 **0.032 ms** · `render_to_view` p50 **0.127 ms** · `queue.present` p50 **0.008 ms** · `frame-to-frame dt` p50 **8.330 ms** (**120.1 Hz 고정**)
- [x] v1 후속 OS 네이티브 통합 완료 (`arboard 3.7`, `muda 0.17`, `rfd 0.17`, WebKit/WebCore/JSC 링크 **0건**):
  - **클립보드**: 시스템 클립보드 읽기/쓰기 + `navigator.clipboard.readText`/`writeText` + `ClipboardEvent` + `HTMLInputElement`/`HTMLTextAreaElement` 선택 영역 및 `Cmd+A/C/V/X` 단축키
  - **시스템 테마 자동 추종**: `winit` 초기 `window.theme()` + `WindowEvent::ThemeChanged` → Stylo `Device::set_color_scheme` 재평가 + `window.matchMedia('(prefers-color-scheme: dark)')` `change` 이벤트
  - **네이티브 메뉴바 · 파일 다이얼로그 · 드래그&드롭**: `muda` OS 메뉴바(`Edit`/`File`/`Window` + 커스텀 메뉴 `keel:menu`), 메인 스레드 디스패치 `rfd` 파일 다이얼로그(`<input type="file">` 및 `window.__keelNative`), `HoveredFile`/`DroppedFile` → 히트 테스트 → W3C `DragEvent`/`DataTransfer`
  - **멀티 윈도우**: 단일 `SharedGpuContext` 공유 + `HashMap<WindowId, WindowSlot>` 보조/팝오버 창 생성·독립 엔진 스레드·이벤트/IME/AccessKit 라우팅·`window.open`/`postMessage`/보조 창 종료 시 메인 창 유지
- [x] 동일 앱 대조 벤치마크 하네스 (`scripts/bench-compare.mjs`, `examples/bench-compare`, macOS 27.2.1 arm64 · Apple M5 · Chrome 158, `n=20`, release):
  - **Cold Start (Windowed / First Paint e2e wall)**: Keel(release+snapshot) p50 **188.13 ms** (p95 195.76 ms; Headless no-GPU 내부 **11.44 ms**, Offscreen GPU **70.26 ms**) vs `~/git/webviewless` (`wvl-shell` release) p50 **235.74 ms** (p95 242.54 ms) vs Headless Chrome (`puppeteer-core`) p50 **376.48 ms** (p95 429.73 ms)
  - **인터랙션 라운드트립 (엔진 내부)**: Keel `--bench` p50 **0.642 ms** (p95 1.772 ms; DevTools TCP e2e 4.65 ms) vs Webviewless `frameCpu` p50 **1.02 ms** (p95 5.77 ms; DevTools TCP e2e 4.42 ms) vs Headless Chrome `click→rAF` p50 **16.70 ms** (p95 17.70 ms; CDP e2e 31.99 ms)
  - **Max RSS (실행 프로세스 트리 p50/p95)**: Keel Windowed **121.3 / 121.5 MB** (Headless **31.3 MB**, Offscreen GPU **67.7 MB**) vs Webviewless Windowed **104.8 / 104.9 MB** vs Headless Chrome 트리 합계 **628.9 / 634.0 MB** (~7개 프로세스, 클릭 후 655.6 MB; 메인 단독 189.0 MB)
  - **바이너리/런타임 크기 · 드로우콜**: Keel **58.28 MB** (`keel-shell` 57.57 MB + `base.snapshot` 0.71 MB, **2 draw calls**: 20 quads + 484 glyphs) vs Webviewless **10.88 MB** (드로우콜 미노출) vs Chrome **2,234.2 MB** (드로우콜 미노출)
  - **미설치 비교군(자동 감지 명시)**: Electron, Tauri CLI, GPUI 네이티브 앱, 시스템 PATH Chromium/Playwright CLI (`미설치`)

## v2 — AOT Fast Path & Cross-Platform Release (핵심 기반 완료 · 2026-11-30)
목표: **정적 JSX/Tailwind AOT 고속 경로로 GPUI/네이티브 앱과 정면 승부 + Rust-Native Escape Hatch + Windows/Linux/macOS 배포 패키징 + 모바일(`JsRuntime` Hermes/JSC) 확장.**

- [x] 컴파일 타임 AOT Fast Path (Dual-Path on One Arena DOM: 정적 DOM 템플릿 + V8 Fast API Fine-Grained 슬롯 패치 + 실제 `stylo 0.24` 프리컴파일 스타일 ID 테이블 + `<AotIsland>` React 공존):
  - **실측 (`scripts/bench-aot.mjs`, 100-row 대시보드 ~815 DOM 노드, `n=20`, release + 746.6 KB V8 snapshot)**:
    - 번들 JS 크기: React 18 VDOM `253.6 KB` → AOT Fast Path **`4.8 KB`** (**52.3× 축소**)
    - Eval + 초기 마운트: `8.49 ms` → **`1.15 ms`** (**7.38× 단축**)
    - Stylo 해석: `0.28 ms` → **`0.19 ms`** (**1.47× 단축**, 프리컴파일 14개 스타일, 507 mount hits / 11,010 total hits)
    - Cold Start Total (no GPU): `15.15 ms` → **`6.95 ms`** (**2.18× 단축**; subprocess wall `22.90 ms` → **`13.63 ms`**)
    - 100-row 일괄 갱신 라운드트립: p50 `2.255 ms` (p95 `7.137 ms`) → p50 **`1.906 ms`** (p95 **`4.469 ms`**, 1.18× p50 / 1.60× p95 단축)
    - Max RSS: `37.34 MB` → **`28.38 MB`** (**-8.97 MB 절감**)
    - Dual-Path 공존(`React 18 + <AotIsland>`): 단일 Arena DOM 위 상호작용 및 Stylo AOT 캐시 히트(2,017회) 검증 통과
- [x] Rust-Native Escape Hatch (제로카피 `SharedArrayBuffer` `v8::BackingStore` + 전용 Rust OS 스레드풀 오프로드: SHA-256, `flate2` Zlib DEFLATE/INFLATE, 파일 I/O, 인플레이스 변환):
  - **실측 (`scripts/bench-escape-hatch.mjs`, `n=20`, release, 4 MB 페이로드, 8 워커 스레드)**:
    - 4 MB SHA-256: Pure JS `44.26 ms` (90.4 MB/s) → Rust SAB async **`10.84 ms`** (369.1 MB/s, **4.08×**) / sync **`10.21 ms`** (**4.34×**)
    - 4 MB 인플레이스 변환(XOR + RGBA Grayscale): Pure JS `2.15 ms` → Rust SAB **`0.53 ms`** (7,518.8 MB/s, **4.04×**)
    - 병렬 4×4 MB (16 MB) SHA-256: Pure JS `162.61 ms` (98.4 MB/s) → Rust 스레드풀 async **`11.59 ms`** (1,381.0 MB/s, **14.03×**)
    - 4 MB Zlib DEFLATE+INFLATE 왕복: **`5.45 ms`** (734.1 MB/s)
    - 16 MB 버퍼 할당 시 V8 GC 외부 메모리 증가: Pure JS `+16,384.0 KB` vs Rust `allocShared` **`+0.0 KB`** (`zeroCopyTransfers=272`, `offMainThread=true`)
- [x] 실전 웹 생태계 · 그래픽스 서피스 · `three.js` WebGPU 3D 확장 (Wave 1~4 완료 · 2026-11-30):
  - **핵심 Web Platform API & 안전성**: `KEELSNP1` 스냅샷 ABI 헤더 검증(SIGBUS 방지), `URL`/`URLSearchParams`, `TextEncoder`/`TextDecoder`, `atob`/`btoa`, `crypto`, `structuredClone`, `localStorage`/`sessionStorage`, `window.history`+반응형 `location`, `fetch`/`Headers`/`Request`/`Response`/`Blob`/`FormData`, 실제 HTML 파싱 `innerHTML`/`DOMParser`/`Range`, `<form>` 암묵적 `submit`, 체크박스/라디오 토글, `DOMMatrix`/`new Image()` (스냅샷 66/66 전역 일치)
  - **현대 CSS & 레이아웃 보강**: 혼합 `%+px` `calc`/`clamp`/`min`/`max`(`stylo_taffy::convert::resolve_calc_value`), `white-space: pre`/`nowrap`+`text-overflow: ellipsis`, `box-shadow` 내부 마스킹+`inset`, `outline`, `radial-gradient`, 2D `transform: rotate()/scale()`, `position: sticky`, `:has()`, 가로 `inline-block` 배치, `<ul>`/`<ol>` 불릿, 체크박스/라디오 네이티브 외형, `::before`/`::after` `content`
  - **Textured Quad + `<img>` + `<svg>` (`resvg`) + `<canvas>` 2D (`tiny-skia`) + `navigator.gpu` WebGPU (`wgpu 30`)**: `<img>` (`object-fit`·`data:`·로컬), 인라인 `<svg>` (`lucide-react`·`Recharts` `<text>` 포함), CSS `background-image: url(...)`, `CanvasRenderingContext2D` (`Chart.js`), `navigator.gpu` → `wgpu 30` 제로카피 Metal 합성
  - **실전 생태계 검증 결과 (`target/release/keel-shell` 63.2 MiB, WebView 링크 0건, 128/128 cargo tests, `compat` `15 match / 1 close / 0 mismatch`, `validate-hmr` 11/11)**:
    - 글로벌 심 없이 통과: `zustand`+`persist`, `@tanstack/react-table`, `react-hook-form`+`zod`(네이티브 `<button type="submit">`), `lucide-react`, `framer-motion`, `react-markdown`+`remark-gfm`, `gabrielecirulli/2048`(화살표 키 병합·`::after`·`localStorage`), `tastejs/todomvc`(React 19), `satnaing/shadcn-admin`(React 19+Tailwind v4+Radix+Lucide+Recharts 대시보드), `Recharts 3.11`(SVG) & `Chart.js 4.6`(Canvas 2D), **`three@0.187.0` `WebGPURenderer` 4× MSAA PBR 3D 큐브 Metal 렌더링**
- [ ] Windows(DirectComposition/DX12), Linux(Wayland/X11/Vulkan), macOS(Metal/CAMetalLayer) 패키징 및 CI 벤치마크 게이트
