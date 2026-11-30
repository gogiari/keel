# Keel Agent Guide

## 핵심 원칙

1. **진짜 DOM + 표준 웹 엔진 부품**: 자체 CSS 파서나 Chrome 엣지케이스 수작업 보정으로 회귀하지 않습니다. CSS는 `stylo`, 레이아웃은 `taffy` + `parley`, JS는 `JsRuntime`(데스크톱 `v8`) 뒤에 둡니다.
2. **제로카피 경계**: JS ↔ Rust DOM 경계에 JSON 직렬화 배치를 두지 않습니다. V8 Fast API / 직접 호스트 바인딩과 Lazy DOM Wrapper를 사용합니다.
3. **측정 없는 성능 주장 금지**: 네이티브 동등·이상 주장은 반드시 동일 조건(release 빌드, 표본 수, p50/p95, Cold Start, RSS, frame time)으로 측정해 기록합니다.
4. **무재컴파일 DX 유지**: TSX/CSS 수정이 Rust 재컴파일을 유발하면 안 됩니다.
5. **결정 기록**: 아키텍처·기술 스택 결정을 바꾸거나 추가할 때 [docs/DECISIONS.md](docs/DECISIONS.md)에 기록합니다.

## 명령

```bash
cargo test --workspace
pnpm build:js
cargo run -p keel-shell -- --bundle examples/react-tailwind/.keel/bundle.js --css examples/react-tailwind/.keel/bundle.css --offscreen /tmp/keel-v0.png
```

## 커밋 메시지 규칙

- 형식: `[TYPE] 한글 요약 (#이슈번호)` (이슈 없으면 번호 생략)
- TYPE: `FEAT`, `FIX`, `REFACTOR`, `PERF`, `DOCS`, `TEST`, `CHORE`
- 요약은 한글 50자 안팎, 마침표 없이 명사형으로 끝냄.
