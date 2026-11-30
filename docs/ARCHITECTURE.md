# Keel Master Architecture

> 상태: Active Design (v0) · 2026-11-30

## 1. 비전과 목표 기준선

**웹 생태계의 장점(HTML, CSS, TypeScript, React, Tailwind, Radix/shadcn, 방대한 npm 라이브러리와 인력 풀)을 무수정으로 가져오면서, 실행 성능·메모리·입력 지연·OS 통합은 시스템 WebView 없이 네이티브 앱(AppKit/WinUI/Qt/GPUI 등)과 동등하거나 그 이상으로 끌어올린다.**

- **타겟 우선순위**: 데스크톱(macOS · Windows · Linux) 최우선 + 웹 공용(표준 브라우저 빌드). 모바일(iOS · Android)은 데스크톱 엔진 안정화 이후 `JsRuntime` 어댑터(Hermes/JSC)로 확장.
- **웹 호환성 기준선**: 커스텀 `react-reconciler`로 `document`를 숨기는 방식 대신, **표준 `react-dom`과 실제 DOM API 서브셋**(`document`, `HTMLElement`, `EventTarget`, `getBoundingClientRect`, `getComputedStyle`, `ResizeObserver`, `MutationObserver`, `IntersectionObserver`, 포커스/포털)을 Rust Arena DOM에 직접 노출해 주요 React/UI 라이브러리가 무수정으로 동작하게 한다.

## 2. 네이티브 앱 동등·이상을 위한 4대 아키텍처 축

### 축 1. 프레임·입력 지연 (120–240Hz GPU-First + AOT Fast Path)
- **GPU-First Instanced 파이프라인 (`keel-render`)**: GPUI와 같은 `wgpu` Instanced SDF 사각형·테두리·그림자·이미지 + 글리프 아틀라스 파이프라인을 기본으로 삼아 95%의 웹 UI를 최소 드로우콜로 그린다. 복잡한 SVG/Canvas/벡터 경로만 Vello 또는 CPU/GPU 하이브리드 경로로 분리한다.
- **독립 컴포지터 모델**: 스크롤 물리·CSS Transition/Animation·제스처·GPU 프레임 제출은 JS 실행 및 V8 GC와 분리해 120–240Hz 프레임 예산을 지킨다.
- **컴파일 타임 AOT 고속 경로 (Dual-Path on One Arena DOM)**:
  - **Fast Path (앱 코드)**: 빌드 타임 컴파일러가 정적 JSX·Tailwind 클래스·단순 상태 바인딩을 Virtual DOM/Fiber 없이 Rust Arena DOM 슬롯과 프리컴파일 스타일 ID로 직접 패치한다.
  - **Full Compat Path (서드파티 npm)**: Radix/차트 등 동적 라이브러리는 같은 Arena DOM 위에서 표준 `react-dom` + V8 Fast API 경로를 탄다.

### 축 2. 부팅·메모리·전력
- **Cold Start < 50–100ms 목표**: V8 Startup Snapshot으로 DOM 전역 클래스 + React 런타임을 사전 직렬화하고, 정적 CSS는 빌드 타임 프리컴파일 캐시를 사용한다.
- **Lazy V8 DOM Wrapper**: 정적 DOM 노드는 Rust Arena에만 존재하고, JS가 실제로 접근하는 노드만 V8 래퍼를 지연 생성해 JS↔Rust 이중 메모리 점유를 최소화한다.
- **Idle CPU/GPU 0%**: 변경 이벤트·애니메이션이 없으면 렌더 루프와 타이머를 완전히 대기 상태로 전환한다.

### 축 3. 표준 웹 엔진 부품 조합 + 소유권 경계
- **직접 소유하는 것**: `keel-dom` (Arena DOM, Dirty 추적, 이벤트/옵저버), `keel-render` (GPUI식 GPU 렌더러/컴포지터), `keel-js` (`JsRuntime` 추상화 및 Fast API 바인딩), `keel-shell` (OS 통합, DevTools, HMR), AOT 컴파일러.
- **검증된 Rust 표준 부품**:
  - CSS 파싱·셀렉터·병렬 캐스케이드·Tailwind v4: **Mozilla `stylo` 0.24**
  - Flexbox / Grid / Block 레이아웃: **`taffy` 0.16** + **`stylo_taffy`**
  - 리치 텍스트 셰이핑·줄바꿈·폰트 매칭: **`parley` 0.13** + **`swash`**
  - JS 엔진 (데스크톱): **`v8` (`rusty_v8`)** — `JsRuntime` 트레이트 뒤에 배치해 추후 모바일 시 Hermes/JSC 교체 가능.

### 축 4. OS 네이티브 통합
- 동기 리사이즈(`CAMetalLayer` / `DirectComposition`), 네이티브 한글/CJK IME 및 후보창 위치, 트랙패드 관성·러버밴딩, 멀티 윈도우(팝오버/메뉴가 메인 창 밖으로 분리), 네이티브 메뉴바·파일 다이얼로그·드래그&드롭·클립보드, Vibrancy/Mica, 시스템 테마 자동 추종, `AccessKit` 기반 OS 접근성 트리, Rust↔JS 제로카피 로컬 시스템 API.

## 3. 크레이트 및 패키지 경계

```text
crates/
  keel-dom/       # Slab 기반 Arena DOM, Stylo TNode/TElement/TDocument 구현, Event/Observer, Dirty flags
  keel-style/     # Stylo 0.24 스타일 엔진 래퍼, UA/Author 스타일시트, 병렬 restyle, 프리컴파일 캐시 훅
  keel-layout/    # Taffy 0.16 + stylo_taffy + Parley 0.13 텍스트 측정/레이아웃 + hit-test + getBoundingClientRect
  keel-js/        # JsRuntime 트레이트, V8 Snapshot + V8 Fast API DOM 바인딩, 이벤트 루프, 마이크로태스크/타이머
  keel-render/    # GPUI식 wgpu Instanced SDF/글리프 아틀라스 파이프라인, 디스플레이 리스트, 오프스크린 PNG 캡처
  keel-shell/     # winit 창/입력/IME, 컴포지터 루프, HMR 수신, DevTools JSON API (`keel dt`), AccessKit 훅
packages/
  runtime-js/     # V8 Snapshot용 W3C DOM/Window JS 클래스 프렐류드 (react-dom, Tailwind, Radix 호환 표면)
  cli/            # `keel dev`, `keel bundle`, `keel build`, `keel dt`, `keel bench`
examples/
  react-tailwind/ # v0 수직 슬라이스: 표준 react-dom + Tailwind CSS + 인터랙티브 UI + 벤치마크 대상
```

## 4. 물리적 경계에 대한 명시적 원칙
- AOT 고속 경로 + Rust 컴포지터·GPU·OS 통합 계층은 네이티브 앱 전반과 동등 또는 그 이상을 목표로 한다.
- 임의의 비최적화 동적 서드파티 npm 라이브러리(대형 React Fiber 트리 등)는 V8 JIT + Fast API로 Electron/Tauri를 압도하되, 라이브러리 자체의 JS/GC 비용은 컴파일러 최적화 및 Rust Escape Hatch로 최소화한다.
