# `agentworkflow`

OmO(`oh-my-opencode`)의 핵심 자율 제어 루프에서 영감을 받아, **명령어 입력 없이(`/swarm`, `ulw` 불필요) 무개입으로 끝까지 완주하는** Antigravity / Codex / T3 Code 네이티브 워크플로 엔진 및 플러그인입니다.

과거 `omo-antigravity`의 교훈을 반영해 20개 커스텀 역할, 자체 LSP/Git-Bash MCP 서버, 중복 메모리 DB 같은 비대 요소를 과감히 제거하고, 런타임 네이티브 기능(`hooks.json`, `swarm`, `delegate_task`, 중앙 `1MCP`) 위에서 **얇고 빠른 Rust 단일 바이너리(`agentwf`, `serde`/`serde_json` 최소 의존, 훅 지연 `<5ms` 목표 / `<15ms` 상한)** 제어 루프만 제공합니다.

## 핵심 축

1. **무명령어 자동 오케스트레이션**: `PreInvocation` 의도·복잡도 분류기가 입력을 판별하고, ≥2개 독립 슬라이스면 `auto-swarm` 스킬을 통해 Antigravity 네이티브 `swarm`(또는 T3 Code `delegate_task`)을 자동 기동합니다.
2. **영속 Boulder 상태**: `conversationId`별 목표·체크리스트·수정 파일(`dirty_files`)·검증 기록·연속 개입 횟수·PR 상태를 원자적으로 저장해 컨텍스트 압축과 서버 재시작을 버팁니다.
3. **프로그래매틱 계속 실행 & 검증 게이트**: `PostToolUse`가 편집/검증 결과를 추적하고, `Stop` 훅(OmO Todo-Continuation-Enforcer의 Antigravity `hooks.json` 네이티브 구현)이 미완료·미검증·실행 중 백그라운드 작업 시 루프 브레이커 안에서만 `decision: "continue"`로 재진입합니다.
4. **크로스 프로바이더 검증 & 자동 머지**: T3 Code에서 비자명한 멀티파일/PR 변경 시 활성 상대 프로바이더(`antigravity` ↔ `codex`)로 읽기 전용 `delegate_task(role: "review")`를 수행하고, 유효 P0/P1/P2 수정 후 `MERGED`까지 완결합니다.
5. **경량 `agentwf` 단일 바이너리 & 격리 통합 테스트**: `status`, `init`, `pause`, `resume`, `done`, `clear`, `hook <event>`, `install --dry-run` 및 라이브 설정을 건드리지 않는 `cargo test` 단위/통합/지연 테스트.

## 빌드 및 검증

```bash
cargo test
cargo build --release
./target/release/agentwf install --dry-run
```

## 문서

- 아키텍처 및 로드맵: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- 프로젝트 규칙 및 불변식: [AGENTS.md](AGENTS.md)
