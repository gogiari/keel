# Handoff — Keel

이전 설계 인터뷰 및 v0 구축 대화: [Web Tech Stack Native Performance Project](conversation://6d34bc8a-d88d-4125-bdcb-aed203b1e44a)

## 1. 확정된 프로젝트 비전 및 핵심 결정 (D-001 ~ D-007)

- **목표**: HTML/CSS/TypeScript/React + 주요 npm 생태계(Tailwind, Radix/shadcn, 차트 등)를 **무수정**으로 가져가면서, 시스템 WebView 없이 **OS 네이티브 앱 전반(AppKit/WinUI/Qt/GPUI 등)과 동등하거나 그 이상**의 성능·반응성·OS 통합을 달성.
- **타겟 순서**: 데스크톱(macOS · Windows · Linux) 최우선 + 웹 공용 빌드 (모바일은 데스크톱 안정화 후 `JsRuntime` 뒤 Hermes/JSC로 확장).
- **기존 `webviewless`와의 관계**: `~/git/webviewless`는 QuickJS + 자체 CSS/레이아웃 + JSON 배치 커스텀 reconciler 프로토타입으로 동결 보존(비교 기준선 및 검증·셰이더·캔버스 자산 레퍼런스). `keel`은 그린필드 출발.
- **핵심 기술 스택**:
  - `keel-dom`: Slab 기반 Arena DOM + Stylo 0.24 `TNode`/`TElement`/`TDocument` (8B 포인터 핸들) + W3C 이벤트 버블링
  - `keel-style`: Mozilla `stylo 0.24` + `stylo_taffy 0.3.0-beta.6` (`@layer`, `var()`, `:has()`, 병렬 캐스케이드)
  - `keel-layout`: `taffy 0.16` 인플레이스 레이아웃(별도 트리 복제 없음) + `parley 0.13` 텍스트 셰이핑 + `hit_test`
  - `keel-js`: `JsRuntime` 추상화 + `v8 152.2` 직접 네이티브 바인딩(제로 JSON), Startup Snapshot API + W3C DOM 프렐류드(`packages/runtime-js/src/dom-prelude.js`)
  - `keel-render`: GPUI식 `wgpu 30` Instanced SDF 사각형·테두리 + `swash` 글리프 아틀라스(2 드로우콜)
  - `keel-shell`: `winit 0.30` 네이티브 창 + `--offscreen` PNG 캡처 + `--bench` 계측
- **네이티브 앱 동등·이상 달성을 위한 4대 핵심 축** (상세: `docs/ARCHITECTURE.md`):
  1. GPUI식 GPU 파이프라인 + 독립 컴포지터 스레드(120–240Hz) + **정적 JSX/Tailwind AOT 고속 경로(Virtual DOM/Fiber 우회)**
  2. V8 Startup Snapshot + 정적 CSS 프리컴파일 + Lazy V8 DOM Wrapper + Idle CPU 0%
  3. OS 네이티브 통합(동기 리사이즈, 한글/CJK IME, 트랙패드 관성, 멀티 윈도우, `AccessKit` A11y, 네이티브 메뉴/클립보드/파일 다이얼로그, 제로카피 로컬 API)
  4. 동적 서드파티 npm 경로는 V8 JIT + Fast API로 최적화하고 무거운 로직은 Rust Escape Hatch로 분리

## 2. 현재 상태 (v0 수직 슬라이스 완료 · 커밋 `1f00350`)

- `cargo test --workspace` 전 크레이트 통과 (`keel-style`, `keel-layout`, `keel-js`)
- `examples/react-tailwind`: 커스텀 reconciler 없이 표준 `react-dom/client` (`createRoot`) + Tailwind `@layer`/`var()`/`:has()` 앱이 WebView 없이 실행·렌더링·클릭 상태 갱신(`Clicks: 0 -> 2 -> 22`, 탭 전환, 동적 행 추가) 검증 완료
- `otool -L target/release/keel-shell`: WebKit/WebCore/JavaScriptCore 링크 0건

### v0 기준선 실측 (macOS arm64, `release`, `target/release/keel-shell`, `n=20`)
- **Click → V8 → React 18 → Stylo → Taffy+Parley → Scene**: **p50 0.678 ms / p95 0.919 ms / min 0.601 ms**
- **GPU 드로우콜**: 2 draw calls (`20 quads + 470 glyphs`)
- **부팅 단계**: CSS 파싱 `0.68ms` · V8+DOM 부팅 `6.47ms` · React 평가 `9.30ms` · Stylo `0.80ms` · 첫 Taffy+Parley(시스템 폰트 스캔 포함) `70.47ms` · GPU 초기화 `142.10ms`
- **Max RSS** (`/usr/bin/time -l`, 2240×1480 오프스크린 PNG 포함): **84.7 MiB**
- **바이너리 크기**: **56 MiB** (`release`, stripped, thin LTO)
- **미측정**: 실제 창 `queue.present()` 표시 지연, V8 Startup Snapshot 적용 전후 비교, 동일 앱 Electron/Tauri/GPUI 정면 비교

## 3. 바로 이어할 다음 작업 후보 (v1)

1. **실전 생태계 검증 (Radix UI / shadcn)**: `Dialog`, `Popover`, `Tabs`, `Select` 무수정 실행에 필요한 DOM API 확장 (`ResizeObserver`, `MutationObserver`, `getComputedStyle`, Portal, Focus/Tab 순서, 키보드 이벤트, `position: fixed/absolute` 오버레이)
2. **부팅·호출 최적화**: V8 Startup Snapshot 실제 부팅 경로 적용 + 핫 DOM 함수 `v8::fast_api::CFunction` 연결 + 첫 프레임 시스템 폰트 스캔(70ms) 지연/캐싱 + Lazy DOM Wrapper
3. **DX & 검증 인프라 이식 (`webviewless` 자산 활용)**: `keel dt` (DevTools JSON API: `tree`/`click`/`screenshot`/`diagnostics`/`stats`), 무재컴파일 Fast Refresh HMR, Chrome 비교 하네스(`compat`)
4. **네이티브 OS 통합 & 컴포지터**: 스크롤/오버플로우·독립 컴포지터 스레드·한국어 IME·`AccessKit` 접근성 트리
