# Decisions

| ID | 상태 | 결정 및 근거 |
| --- | --- | --- |
| D-001 | 결정 | **그린필드 출발**: 기존 `webviewless` v0.1 프로토타입(QuickJS + 자체 CSS/레이아웃 + JSON 배치 커스텀 reconciler)을 인플레이스 리팩터하지 않고 `~/git/keel`에서 새로 시작한다. `webviewless`는 비교 기준선 및 검증·셰이더·캔버스 자산 레퍼런스로 동결 보존한다. |
| D-002 | 결정 | **실제 DOM + 표준 `react-dom`**: 커스텀 `react-reconciler`로 `document`를 숨기지 않고, Rust Arena DOM 위에 W3C DOM API 서브셋을 노출해 표준 `react-dom`, Tailwind CSS, Radix/shadcn 등 npm 생태계가 무수정으로 실행되게 한다. |
| D-003 | 결정 | **타겟 순서**: 데스크톱(macOS·Windows·Linux) 최우선 + 웹 공용 빌드. 모바일(iOS·Android)은 데스크톱 엔진 안정화 후 확장한다. |
| D-004 | 결정 | **성능 기준선**: Electron/Tauri를 압도하고, OS 네이티브 앱 전반(AppKit/WinUI/Qt/GPUI 등)과 동등하거나 그 이상을 목표로 한다. 이를 위해 ① GPUI식 `wgpu` Instanced GPU 파이프라인, ② 독립 컴포지터, ③ V8 Snapshot + Fast API + Lazy DOM Wrapper, ④ 정적 JSX/CSS AOT 고속 경로, ⑤ OS 네이티브 통합(IME·A11y·멀티윈도우)을 핵심 축으로 설계한다. |
| D-005 | 결정 | **표준 Rust 웹 부품 조합**: CSS는 `stylo 0.24`, 레이아웃은 `taffy 0.16` + `stylo_taffy`, 텍스트는 `parley 0.13`을 채택해 수작업 Chrome 엣지케이스 보정 늪을 제거한다. Arena DOM·GPU 렌더러·JS 바인딩·AOT 계층은 직접 소유한다. |
| D-006 | 결정 | **JS 엔진**: `JsRuntime` 추상화 뒤에 데스크톱 기본 엔진으로 `v8 (rusty_v8 152)`을 채택한다. V8 Startup Snapshot으로 콜드 스타트를 줄이고, V8 Fast API로 JSON 직렬화 없이 Rust Arena DOM을 직접 호출한다. 추후 iOS 확장 시 동일 추상화 뒤에 Hermes/JSC를 붙일 수 있게 경계를 유지한다. |
| D-007 | 결정 | **GPU 렌더러**: GPUI식 자체 `wgpu` Instanced SDF·글리프 아틀라스 파이프라인을 기본으로 하고, 복잡한 벡터/SVG/Canvas2D만 Vello 또는 하이브리드 래스터라이저로 분리한다. |
