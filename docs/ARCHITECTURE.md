# `agentworkflow` 아키텍처 및 개발 로드맵

## 1. OmO 핵심 아이디어 vs `agentworkflow` 네이티브 재해석

| OmO (`oh-my-opencode`) 개념 | `agentworkflow` 네이티브 구현 | 핵심 차이 |
| --- | --- | --- |
| **Sisyphus / `ultrawork` (`ulw`)** | `PreInvocation` (`invocationNum == 0`) 의도·복잡도 분류기 + `auto-swarm` 스킬 자동 주입 | 키워드(`ulw` 등) 수동 입력 불필요; `"끝까지"`/`"다해"`/≥2 독립 슬라이스 감지 시 자동 승격 |
| **`.sisyphus/boulder.json`** | `$PLUGIN_DATA/state/<conversationId>.json` (원자적 `tmp + os.replace`) | 목표, 체크리스트, `dirty_files`, 검증 시각/명령, `continuation_count`, `paused`, PR 상태 영속화 |
| **Todo-Continuation-Enforcer** | Antigravity `Stop` 훅 (`terminationReason == "NO_TOOL_CALL"`, `fullyIdle`, `continuationActive` 검사) | 미완료·미검증·백그라운드 미종료 시 `{"decision": "continue", "reason": "..."}` 반환 (루프 브레이커 내) |
| **Post-edit LSP / Test Gate** | Antigravity `PostToolUse` 훅 (`toolCall.name`, `toolCall.args`, `error`) | 편집 도구(`edit_file`, `write_file`, `apply_edits`) 감지 시 `dirty_files` 기록; 테스트/린트 명령 성공 시 `verified_at` 갱신 및 `dirty` 해제 |
| **Multi-layer Agent Team** | Antigravity 네이티브 `swarm` (`auto-swarm` 스킬: workers + `@verifier` + `@monitor`, `workspace: "share"`) + T3 Code `delegate_task` | 자체 오케스트레이터/역할 20종 대신 런타임 네이티브 + `antigravity ↔ codex` 교차 리뷰 재사용 |

### 의도적으로 버리는 것 (Anti-goals)
- 커스텀 LSP / Git-Bash MCP 서버 (과거 `omo-antigravity`에서 초기화 지연·알림 오응답 유발)
- 20개 하드코딩 역할 / 48개 슬래시 명령어 / 중복 프롬프트 주입
- 별도 메모리 DB 사일로 (정본 `~/.agents/knowledge/` 단독 조회 원칙 유지)

---

## 2. Antigravity `hooks.json` 프로토콜 계약

`agy-customizations/docs/hooks.md` 기준 엄격한 camelCase protojson 스키마를 준수합니다. 알 수 없는 최상위 키가 섞이면 역직렬화가 실패하므로 테스트에서 스키마를 엄격 검증합니다.

| 이벤트 | 주요 입력 (`stdin`) | 출력 (`stdout`) | 핵심 규칙 |
| --- | --- | --- | --- |
| `SessionStart` | `conversationId`, `workspacePaths`, `modelName` | `{"injectSteps": [{"systemMessage": {"systemMessage": "..."}}]}` 또는 `{}` | 활성 Boulder가 있으면 세션 시작 시 복원 요약 1회 주입 |
| `PreInvocation` | `invocationNum`, `initialNumSteps`, `lastUserInput`, `artifactDirectoryPath` | `{"injectSteps": [...], "terminationBehavior": ""}` | **`invocationNum == 0` 디바운스 필수**; `scratch/.hook_state.json`으로 동일 턴 중복 주입 방지 |
| `PostToolUse` | `toolCall.name`, `toolCall.args`, `error`, `stepIdx` | `{}` | 편집/검증 이벤트만 초고속 상태 갱신 |
| `Stop` | `terminationReason`, `fullyIdle`, `continuationActive`, `executionNum`, `error` | 계속: `{"decision": "continue", "reason": "..."}` / 종료 허용: `{}` | 루프 브레이커 및 읽기 전용 가드 최우선 통과 |

---

## 3. 안전 가드 (Loop-Breaker & Read-Only Guard)

다음 조건 중 하나라도 해당하면 `Stop` 훅은 **즉시 `{}`를 반환해 종료를 허용**합니다.
1. `terminationReason != "NO_TOOL_CALL"` (`USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED`, `TERMINAL_*`, `INJECTED_RESPONSE` 절대 차단 금지)
2. 순수 질문 / 읽기 전용 턴 (`dirty_files` 비어 있음 + 활성 Boulder 미완료 항목 없음)
3. `continuation_count >= max_continuations` (기본 `3`)
4. 사용자가 일시정지함 (`paused == true`, `agentwf pause`)
5. 상태 파일 손상, 잘못된 JSON 입력, 예상치 못한 I/O 예외 (**fail-open**)

성능 목표: 모든 훅 호출(`<15ms`)을 Python 3.12 stdlib만으로 처리합니다.

---

## 4. 모듈 레이아웃 및 로드맵

```text
agentworkflow/
├── bin/agentwf                        # CLI 실행 진입점
├── src/agentworkflow/
│   ├── state.py                       # 원자적 Boulder 상태 저장소
│   ├── classifier.py                  # 한국어/영어 의도·복잡도·울트라워크 분류기
│   ├── hooks.py                       # SessionStart/PreInvocation/PostToolUse/Stop 핸들러
│   └── cli.py                         # status/init/pause/resume/clear/hook/install --dry-run
├── plugin/
│   ├── plugin.json                    # Antigravity 플러그인 매니페스트
│   ├── hooks.json                     # 생명주기 훅 등록
│   └── skills/auto-swarm/SKILL.md     # 네이티브 swarm 자동 기동 스킬
└── tests/                             # LLM 호출 없는 격리 단위·계약·지연 테스트
```

- **Phase 1 (MVP Core)**: 위 모듈 레이아웃 전체 구현 + 엄격 protojson 스키마/디바운스/루프브레이커/편집→미검증 차단→테스트 통과 허용/`install --dry-run`/지연(`<15ms`) 테스트 100% 통과.
- **Phase 2 (Antigravity Plugin & Codex Hook Parity)**: `agentwf install --antigravity|--codex --dry-run|--apply` (자동 `tar.zst` 백업·무결성 검증 포함) 및 Codex `hooks.json` 연동.
- **Phase 3 (T3 Code & PR Gate Integration)**: PR `MERGED` 상태·크로스 프로바이더 리뷰 완료 여부 추적 및 요약 리포트.
- **Phase 4 (Observability & Tuning)**: `agentwf status --json`, 오탐/루프 메트릭, 프로젝트별 `.agentworkflow.json` 오버라이드.
