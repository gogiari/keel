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

## v1 — Real-World Ecosystem & Native Parity
목표: **Radix UI / shadcn (Dialog, Popover, Tabs, Select) 무수정 실행 + 네이티브 OS 통합 + `webviewless` 대비/네이티브 대비 벤치마크.**

- [ ] DOM API 확장: `ResizeObserver`, `MutationObserver`, `IntersectionObserver`, `getComputedStyle`, Portal, Focus/Tab 순서, Form/Input/IME
- [ ] V8 Fast API 최적화 + Lazy V8 DOM Wrapper (JS↔Rust 이중 메모리 제거)
- [ ] 독립 컴포지터 스레드 (120–240Hz 스크롤·CSS transition·리사이즈)
- [ ] DevTools JSON API (`keel dt`) + 무재컴파일 Fast Refresh HMR + Chrome 비교 하네스(`compat`) 이식
- [ ] OS 네이티브 통합: `AccessKit`, 멀티 윈도우, 메뉴바, 클립보드, 드래그&드롭, 시스템 테마

## v2 — AOT Fast Path & Cross-Platform Release
목표: **정적 JSX/Tailwind AOT 고속 경로로 GPUI/네이티브 앱과 정면 승부 + Windows/Linux/macOS 배포 패키징 + 모바일(`JsRuntime` Hermes/JSC) 확장.**

- [ ] 컴파일 타임 AOT Fast Path (정적 DOM 템플릿 + Fine-grained 슬롯 패치 + 프리컴파일 스타일 테이블)
- [ ] Rust-Native Escape Hatch (제로카피 `SharedArrayBuffer` / 네이티브 로컬 API)
- [ ] Windows(DirectComposition/DX12), Linux(Wayland/X11/Vulkan), macOS(Metal/CAMetalLayer) 패키징 및 CI 벤치마크 게이트
