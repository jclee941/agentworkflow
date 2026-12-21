## 요약

Closes #N

- **핵심 변경**: ...
- **근본 원인**: ...

## 운영 영향

- [ ] 없음: ...
- [ ] 스키마 변경 (하위 호환 `#[serde(default)]` 확인)
- [ ] 훅 지연시간 영향 (<5ms 목표, <15ms 상한)

## 검증

| 항목 | 명령 | 결과 |
| --- | --- | --- |
| 단위/통합 테스트 | `RUSTFLAGS="-D warnings" cargo test` | 통과 |
| 릴리스 빌드 | `cargo build --release` | 통과 |
| 설치 드라이런 | `./target/release/agentwf install --dry-run` | 통과 |
