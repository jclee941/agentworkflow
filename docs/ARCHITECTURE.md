# `agentworkflow` 아키텍처 및 개발 로드맵

## 1. OmO 핵심 아이디어 vs `agentworkflow` 네이티브 재해석

| OmO (`oh-my-opencode`) 개념 | `agentworkflow` 네이티브 구현 | 핵심 차이 |
| --- | --- | --- |
| **Sisyphus / `ultrawork` (`ulw`)** | `PreInvocation` (`invocationNum == 0`) 의도·복잡도 분류기 + `auto-swarm` 스킬 자동 주입 | 키워드(`ulw` 등) 수동 입력 불필요; `"끝까지"`/`"다해"`/≥2 독립 슬라이스 감지 시 자동 승격 |
| **`.sisyphus/boulder.json`** | `$XDG_STATE_HOME/agentworkflow/state/<conversationId>.json` (기본 `~/.local/state/agentworkflow/state`, 원자적 고유 `tmp` + `fs::rename`; AGY ACP·`agy` CLI·Codex·`agentwf` CLI 단일 통일, `PLUGIN_DATA`는 fallback) | 목표, 체크리스트, `dirty_files`, 검증 시각/명령, `continuation_count`, `paused`, PR 상태 영속화 |
| **Todo-Continuation-Enforcer** | Antigravity `Stop` 훅 (`terminationReason == "NO_TOOL_CALL"`, `fullyIdle`, `continuationActive` 검사) | 미완료·미검증·백그라운드 미종료 시 `{"decision":"continue","reason":"..."}` 반환 (루프 브레이커 내) |
| **Post-edit LSP / Test Gate** | Antigravity `PostToolUse` 훅 (`toolCall.name`, `toolCall.args`, `error`) | 편집 도구(`edit_file`, `write_file`, `apply_edits`) 감지 시 `dirty_files` 기록; 테스트/린트 명령 성공 시 `verified_at` 갱신 및 `dirty` 해제 |
| **Multi-layer Agent Team** | Antigravity 네이티브 `swarm` (`auto-swarm` 스킬: workers + `@verifier` + `@monitor`, `workspace: "share"`) + T3 Code `delegate_task` | 자체 오케스트레이터/역할 20종 대신 런타임 네이티브 + `antigravity ↔ codex` 교차 리뷰 재사용 |

### 의도적으로 버리는 것 (Anti-goals)
- 커스텀 LSP / Git-Bash MCP 서버 (과거 `omo-antigravity`에서 초기화 지연·알림 오응답 유발)
- 20개 하드코딩 역할 / 48개 슬래시 명령어 / 중복 프롬프트 주입
- 별도 메모리 DB 사일로 (정본 `~/.agents/knowledge/` 단독 조회 원칙 유지)
- 무거운 런타임/외부 크레이트 의존성 (`serde`, `serde_json` 외 외부 크레이트 0개, MSRV 1.75 호환)

---

## 2. Antigravity `hooks.json` 프로토콜 계약

`agy-customizations/docs/hooks.md` 기준 엄격한 camelCase protojson 스키마를 준수합니다. 모든 출력 구조체는 `#[serde(deny_unknown_fields, rename_all = "camelCase")]`로 컴파일 타임·런타임 검증을 강제하며, 알 수 없는 최상위 키가 섞이면 역직렬화/검증이 실패합니다.

| 이벤트 | 주요 입력 (`stdin`) | 출력 (`stdout`) | 핵심 규칙 |
| --- | --- | --- | --- |
| `SessionStart` | `conversationId`, `workspacePaths`, `modelName` | `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}` 또는 `{}` | 활성 Boulder가 있으면 세션 시작 시 복원 요약 1회 주입 |
| `PreInvocation` | `invocationNum`, `initialNumSteps`, `lastUserInput`, `artifactDirectoryPath` | `{"injectSteps":[...],"terminationBehavior":""}` | **`invocationNum == 0` 디바운스** + 턴 중 컨텍스트 부패·품질·승격 넛지; `scratch/.hook_state.json`으로 동일 턴 중복 주입 방지 |
| `PreToolUse` | `toolCall.name`, `toolCall.args` | 차단 시 deny 응답 / 허용 시 `{}` | 미착지 `swarm kill` 거부 및 검증 실패·이슈/PR 충돌·중복 상태 PR 생성 사전 가드 |
| `PostToolUse` | `toolCall.name`, `toolCall.args`, `error`, `stepIdx` | `{}` | 편집/검증/`swarm_wait`/`invoke_subagent`/`update_steps` 이벤트 초고속 상태 갱신 |
| `Stop` | `terminationReason`, `fullyIdle`, `continuationActive`, `executionNum`, `error` | 계속: `{"decision":"continue","reason":"..."}` / 종료 허용: `{}` | 루프 브레이커 및 읽기 전용 가드 최우선 통과 |

---

## 3. 안전 가드 (Loop-Breaker & Read-Only Guard)

다음 조건 중 하나라도 해당하면 `Stop` 훅은 **즉시 `{}`를 반환해 종료를 허용**합니다.
1. `terminationReason != "NO_TOOL_CALL"` (`USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED`, `TERMINAL_*`, `INJECTED_RESPONSE` 절대 차단 금지)
2. 순수 질문 / 읽기 전용 턴 (`dirty_files` 비어 있음 + 활성 Boulder 미완료 항목 없음)
3. `continuation_count >= max_continuations` (기본 `3`)
4. 사용자가 일시정지함 (`paused == true`, `agentwf pause`)
5. 상태 파일 손상, 잘못된 JSON 입력, 패닉, 예상치 못한 I/O 예외 (**fail-open**)

성능 목표: Rust 단일 네이티브 바이너리(`opt-level = "s"`, `lto = true`, `strip = true`)로 모든 동기 훅 콜드 스타트를 **`<5ms` 목표 / `<15ms` 상한**으로 유지합니다.

---

## 4. 모듈 레이아웃 및 로드맵

```text
agentworkflow/
├── Cargo.toml                         # Rust edition 2021, MSRV 1.75 (serde, serde_json)
├── Cargo.lock                         # 결정적 빌드 고정
├── src/
│   ├── lib.rs                         # 크레이트 공개 모듈 및 버전
│   ├── main.rs                        # agentwf 진입점 (hook 고속 경로 포함)
│   ├── state.rs                       # 원자적 Boulder 상태 저장소(plan_file, issues, swarm, edited_this_turn, active_blockers, pending_verifications, last_verification_ok, last_turn_id, pending_continuation, record_edit_with_input), TTL 정리(clear_older_than) 및 턴 디바운스
│   ├── classifier.rs                  # 한국어/영어 의도·카테고리(research/quick/deep/visual/ops)·울트라워크·하네스 알림(HarnessNotification) 분류기
│   ├── plan.rs                        # Markdown Plan 체크박스 파서·자동 바인딩·256 KiB 상한 로더 (코드 펜스 무시)
│   ├── quality.rs                     # LineLexState(code_part/comment_part) 기반 편집 파일 품질 가드(충돌 마커, todo!/unimplemented!/NotImplementedError/debugger;, 선택적 comment_slop)
│   ├── github.rs                      # GitHub 이슈·마일스톤 캐시(_milestones_cache.json, 21600s TTL)·.git/config 감지·{owner}/{repo} 해석·패시브 view/link_pull_request 백필·Working... 스피너 허용 JSON 추출(extract_json_value_from_text)·Closes #<n>·.github/ 템플릿
│   ├── dup.rs                         # GitHub 중복 이슈·활성 PR/파일 충돌 캐시(_github_work_cache.json, 3600s TTL)·유사도/하드 충돌 검사·ack-dup 상태 관리
│   ├── swarm.rs                       # Swarm/Worktree 원장, git push/범위/refspec 착지, 엄격 소유권 경로 추출, 반복 차단 에스컬레이션
│   ├── routing.rs                     # Gemini+OpenCode DeepSeek 동적 모델 탐색·버전 랭킹·계층 설정·디렉티브 포맷터
│   ├── hooks.rs                       # 엄격 protojson 핸들러, 종료코드·임시경로 필터, set -o pipefail/set -e·비실행 플래그 거부 검증 파서, ShellOutcome::Running 비동기 추적, last_turn_id/pending_continuation 제어
│   ├── codex.rs                       # Codex CLI 훅 어댑터 (SessionStart/UserPromptSubmit/PostToolUse/Stop, exec_command session_id+write_stdin 비동기 검증 매칭, last_turn_id/pending_continuation 제어)
│   ├── install.rs                     # 검증된 tar.zst 백업·rules/AGENTS.md 번들 검증·비파괴 Codex 병합 설치/제거 엔진
│   ├── pr.rs                          # PR 수명주기(닫힘·마일스톤·응답 URL 추출)·명시 verdict 리뷰 게이트 추적
│   ├── config.rs                      # 전역 ~/.config/agentworkflow/config.json → 프로젝트 .agentworkflow.json 계층 오버라이드 로더·매처 (ConfigOverride, pre_tool_guards, inject_workspace_context, auto_promote_on_edit, context_rot_* 포함)
│   ├── context.rs                     # 무서브프로세스 경계 읽기 Git HEAD·저장소 검증 힌트·언어별 VerifyScope 스코프 검증
│   ├── metrics.rs                     # 락 보호 fail-open 훅 메트릭(_metrics.json)
│   └── cli.rs                         # status/init/pause/resume/done/clear(--older-than)/plan/issue/milestone/swarm/routing/config/context/pr/stats/hook/install CLI
├── plugin/
│   ├── plugin.json                    # Antigravity 플러그인 매니페스트
│   ├── hooks.json                     # 생명주기 훅 등록 (단일 바이너리 탐색 + fail-open)
│   ├── rules/AGENTS.md                # 스킬 호출 없이 항상 로드되는 Zero-Skill 자동 스웜·리뷰 규칙
│   └── skills/auto-swarm/SKILL.md     # 참고용 네이티브 swarm 절차 문서
└── tests/
    └── integration.rs                 # 무LLM 격리 CLI·Codex·설치·PR·설정·메트릭·지연 통합 테스트
```

- **Phase 1 (MVP Core, 완료)**: 위 기본 코어 모듈 구현 + 엄격 protojson 스키마/디바운스/루프브레이커/편집→미검증 차단→테스트 통과 허용/`install --dry-run`/콜드 스타트 지연(`<15ms`) 테스트 통과.
- **Phase 2 (Antigravity Plugin & Codex Hook Parity, 완료)**: `agentwf install (--dry-run|--apply|--uninstall) --target antigravity|codex|all` (자동 `tar.zst` 백업·`zstd -t` 검증·기존 Codex 훅 보존) 및 `agentwf hook --codex` 연동.
- **Phase 3 (T3 Code & PR Gate Integration, 완료)**: `PrTracking` (`state.pr` 하위호환 확장), `agentwf pr status|set|review|clear`, 도구 호출 감지(`gh pr`, `pull_request_create`, `delegate_task`, `task_status`), `require_peer_review`/`require_pr_merged` 게이트.
- **Phase 4 (Observability & Tuning, 완료)**: `agentwf stats [--json] [--reset]` (`_metrics.json`), `.agentworkflow.json` 프로젝트별 오버라이드(`disabled`, `max_continuations`, `extra_verify_commands`, `ignore_dirty_paths`, `require_peer_review`, `require_pr_merged`).
- **Phase 5 (OmO Core Flows & GitHub Sync, 완료)**:
  - `plan.rs` / `agentwf plan` / `init --plan`: `PLAN.md`, `.agentworkflow/plan.md`, `docs/plans/*.md`, `.sisyphus/plans/*.md` 자동 바인딩 및 미체크 항목 `Stop` 차단 (코드 펜스 무시).
  - `quality.rs`: `edited_this_turn` 기반 병합 충돌 마커·미완성 스텁(`todo!()`, `unimplemented!()`, `NotImplementedError`, `debugger;`, `TODO/FIXME/TBD: implement`) 및 선택적 `comment_slop` 차단 (`disable_quality_guard`, `check_comment_slop`).
  - `classifier.rs` `category` 라우팅: Antigravity(`swarm`) 및 Codex(`delegate_task`) 전용 `category=<cat> route=<target>` 힌트.
  - `github.rs` / `agentwf issue` / `.github/`: 이슈·프로젝트 보드 추적(`create_issue`, `link_issue`, `gh issue create|edit`, `gh project item-add`, `Closes #<n>`), `require_issue_link`, `inject_github_templates`(기본 `true`).
  - 검증 파서·설치 안내: `final_clause_verification_segments`로 `set -o pipefail` 파이프라인만 허용(`final_clause_safe_and_segments`는 PR/이슈에서 엄격 유지), `InstallReport.notes`로 Codex `.hook-trust` 1회 승인 및 Antigravity/T3 Code 새 세션 재시작 안내 출력.
- **Phase 6 (Zero-Skill Swarm Ledger & Rules, 완료)**:
  - `plugin/rules/AGENTS.md`: Antigravity 플러그인 공식 자동 로드 규칙으로 스킬 호출 없이 Turn 1 네이티브 `swarm`·크로스 프로바이더 리뷰·완주 프로토콜 활성화.
  - `swarm.rs` / `agentwf swarm status|clear`: `share`/`branch` 미착지 워커 차단, `VERDICT: FAIL` 차단 및 `require_swarm_verifier`, 소유권 경로 충돌 경고, Turn 1 `fullyIdle=false` 비동기 대기 허용, 동일 차단 `>=2x` 에스컬레이션(`monitor`/`narrator` 헬퍼 제외).
- **Phase 7 (Native Swarm Default & Opt-In DeepSeek Routing, 완료)**:
  - `routing.rs` / `agentwf routing status|refresh|set|clear-cache`: 전역(`~/.config/agentworkflow/routing.json`)·프로젝트(`.agentworkflow.json` `routing`)·환경변수(`AGENTWORKFLOW_ROUTING_MODE`, `AGENTWORKFLOW_DEEPSEEK_ENABLED`) 계층 설정과 `_models_cache.json` 동적 모델 카탈로그(fail-open, 훅 경로 서브프로세스 0회). 기본 `mode="gemini"`로 네이티브 Gemini `swarm` + 읽기 전용 `@verifier`(`gemini-4-neon-xhigh`)만 자동 주입합니다.
  - `PostToolUse`가 `orchestrator_capabilities` 응답(부분 `search`/`omittedModels` 병합 보존)을 자동 캐시하며, 프롬프트 명시(`"딥시크로"`) 또는 `mode=hybrid|deepseek` 설정 시에만 `parse_model_version` 기반 버전/티어 랭킹으로 최신 DeepSeek pro/flash 구현 워커를 하드코딩 없이 선택합니다. 리뷰는 항상 네이티브 Gemini `@verifier`(Codex에서는 `Antigravity delegate_task(role:'review')`)만 사용합니다(기존 `cross_review`/`review_*` JSON 키는 fail-open 무시).
  - `pr.rs` / `swarm.rs`가 `delegate_task`의 `driverKind` / 모델 접두사 기반 프로바이더 추론과 `review_model` · `DelegatedChild.model`을 추적합니다.
- **Phase 8 (실관측 결함 7건 수정 · GitHub 마일스톤 · TTL 정리, 완료)**:
  - **결함 #1 (종료코드/에러 판정)**: `detect_tool_result_error`가 구조화 종료코드(`exit_code`/`returncode`/`exitCode`), `is_error`/`success`/`status`/`error`, MCP `content[i].text`, 셸 응답 상단 헤더(`Command output:`/`---` 이전 3줄)의 비-0 종료코드를 공통 판정하며, 실패한 편집은 `dirty_files` 기록에서 제외합니다(`hooks.rs`·`codex.rs` 공용).
  - **결함 #2 (임시/외부 편집 필터)**: `is_ephemeral_or_external_edit_path`로 `brain/` 아티팩트 경로와 워크스페이스 외부 절대경로를 쓰기(`PostToolUse`)와 읽기(`Stop`/`SessionStart`) 양쪽에서 걸러 기존 상태도 자동 정화합니다.
  - **결함 #3 (검증 파서 & `errexit`)**: `set -e`/`set -euo pipefail`/`set -o errexit` 무조건적 다중 절(`errexit_safe_and_segments`)과 확장 검증 명령을 지원하되, `final_clause_safe_and_segments`의 `|` 엄격 차단 불변식은 유지합니다.
  - **결함 #4 (Swarm 착지·ref·소유권 오탐 수정)**: 순수 숫자 SHA 거부, `..` 포함 git 범위 경로 거부, 읽기 전용 참조 라인·메타 파일 기본 제외(긍정 소유권 마커 하에서만 허용), `git push`/범위(`..`/`...`)/refspec(`+`, `SRC:DST`) 착지 매칭 및 형제 PR 워크트리에서의 명시적 매칭 인정을 구현합니다.
  - **결함 #5 (하네스 알림 보호 & 읽기 전용 Guard 4)**: `detect_harness_notification`(`PrMerged`/`PrClosed`/`PrUpdate`/`SessionResume`/`DelegatedTaskUpdate`/`InterThreadMessage`)이 세션 목표를 덮어쓰지 않고 상태만 안전하게 갱신하며, `turn_read_only` + 깨끗한 상태에서는 `fullyIdle=false`여도 즉시 종료를 허용합니다.
  - **결함 #6 (PR URL & 리뷰 verdict)**: `gh pr create`의 응답 텍스트/JSON에서 PR URL을 추출하고(`VAR=$(gh pr create ...)` 포함), `task_status`는 명시적 `VERDICT: PASS|FAIL`(`crate::swarm::find_last_verdict`)이 확인될 때만 승인합니다.
  - **결함 #7 (오래된 상태 TTL 정리)**: `BoulderStore::clear_older_than` 및 `agentwf clear --older-than DAYS`로 `paused`·`_*.json`·비소유 JSON을 보호하며 오래된 비일시정지 상태만 정리합니다.
  - **GitHub 마일스톤 통합**: `LinkedIssue`/`IssueTracking`/`PrTracking` 마일스톤 필드, `IssueToolEvent::MilestoneAssigned`, `PrToolEvent::{PrClosed, PrMilestoneSet}`, `_milestones_cache.json`(`MilestoneCacheStore`·기본 `21600`s `milestone_cache_ttl_secs`·`PostToolUse` 패시브 캐싱 및 `gh issue view`/`gh pr view`/`link_pull_request` 백필·훅 무서브프로세스 `.git/config` 저장소 감지·`{owner}/{repo}` 플레이스홀더 해석), 콜드/만료 캐시 포함 턴 시작 디렉티브 힌트(`inject_github_milestones`), 자동 강제 `Stop` 게이트(`require_milestone` 기본 `auto`: 열린 마일스톤 존재 시 자동 활성, `true`/`false` 지원; PR ↔ `Closes #<n>` 마일스톤 일치·닫힌 마일스톤 차단·`milestone_exclude_labels` 기본 `["improvement-loop-ledger", "improvement-loop-state"]`·`milestone_exclude_issues`), `issue link --milestone`, `pr set --milestone`, `agentwf milestone status|list|sync|create|update|close|assign [--apply]|audit [--strict] [--exclude-label LABEL]|clear` CLI 및 `plugin/rules/AGENTS.md` Section 4(`GitHub Milestones (Strict Keep-Current)`) 규칙을 포함합니다.
  - **GitHub 중복 이슈·활성 작업 가드**: `src/dup.rs`와 `_github_work_cache.json`(기본 `3600`s `work_cache_ttl_secs`)으로 열린 이슈·활성 PR 및 PR 대상 파일 목록을 훅 무서브프로세스 캐시로 유지하고, 턴 시작 시 `[github-dup]` 힌트를 주입합니다. `check_github_duplicates`(기본 `true`)와 `require_no_duplicates`(`None`=캐시 존재 시 하드 충돌 자동 차단, `Some(true)`=`>=0.60` 유사도 포함 엄격 차단, `Some(false)`=비활성화) 게이트, `agentwf issue sync|check-dup|audit [--strict]|ack-dup` CLI, `plugin/rules/AGENTS.md` Section 5(`GitHub Duplicate Issue & Active Work Guard`) 규칙을 포함합니다.
  - **비동기 검증·품질 렉서·연속 턴 하드닝**:
    - 비동기/진행 중 검증 추적: `pending_verifications` 및 `ShellOutcome::Running`으로 Codex `exec_command`(`session_id`) + `write_stdin` 매칭·완료와 Antigravity 백그라운드 `run_command`의 조기 통과 방지를 처리합니다.
    - 빌드 후 검증 실패 가드: 선행 빌드가 `dirty_files`를 비운 뒤에도 `last_verification_ok == Some(false)`이면 `Stop`을 차단하며, 읽기 전용/무편집 세션에서는 fail-open을 유지합니다.
    - 편집 후 승인 무효화: `record_edit_with_input`이 stale `pr.review_status="approved"`, `pr.review_task_id`, `swarm.verifier_passed` 및 편집 전 `pending_verifications`를 초기화합니다.
    - 동일 프롬프트 새 턴 연속 초기화: `PreInvocation`/`UserPromptSubmit`에서 `last_turn_id`를 비교해 새 턴이면 `continuation_count`를 초기화하고, 모든 `Stop` 허용 경로에서 `pending_continuation=false`를 정리합니다.
    - 비실행 검증 플래그 거부: `--help`, `-h`, `--version`, `-V`, `--no-run`, `--collect-only`, `--dry-run`, `make -n` 등을 검증 통과에서 제외하되 `-v` 상세 출력과 `bash -n` 구문 검사는 유지합니다.
    - 언어 인식 어휘 스캐너 & `gh` 스피너 허용: `src/quality.rs`의 `LineLexState`가 `code_part`와 `comment_part`를 분리해 문자열 리터럴·인라인 주석 오탐을 막고, `src/github.rs`의 `extract_json_value_from_text`가 `gh` CLI 선행 `Working...` 스피너 출력을 건너뛰어 JSON을 파싱합니다.
- **Phase 9 (컨텍스트 인식 · `PreToolUse` 사전 차단 · 계층 설정, 진행 중)**:
  - **`PreToolUse` 사전 차단**: 미착지(`share`/`branch`) 워커 `swarm kill`을 실행 전에 거부하고(`find_unlanded_worker_for_kill`), `gh pr create`/`pull_request_create` 호출(`detect_pr_create_call`)을 검증 실패·이슈/PR 충돌·중복 상태에서 사전 가드합니다.
  - **무서브프로세스 컨텍스트 감지 (`src/context.rs`)**: bounded read(`HEAD <= 4 KiB`, 매니페스트 `<= 64 KiB`)로 Git 브랜치/워크트리/detached SHA, 저장소 검증 명령 힌트, 언어별 `VerifyScope` 스코프 검증(`ruff format`은 검증에서 제외)을 제공합니다.
  - **계층 전역 설정 & CLI**: `ConfigOverride`로 전역 `~/.config/agentworkflow/config.json` → 프로젝트 `.agentworkflow.json`을 병합하며 `agentwf config status|set` 및 `agentwf context [--cwd DIR] [-c ID] [--json]` CLI를 추가했습니다.
  - **생명주기·노이즈 필터·턴 중 넛지**: `swarm_wait`/`invoke_subagent`/`update_steps` 추적, `status`의 `phase`/`plan_steps`/`dynamic_promoted`/`compound_notes` 표시, 동적 편집 승격(`dynamic_promoted`, `promotion_hint_pending`), `reconcile_on_pr_settled`(`PrMerged` 정합성 복원 + Guard 4 알림 보호), 중첩 서브에이전트(`detect_nested_subagent_role`)·하네스 노이즈 필터링, 턴 중 `PreInvocation` 컨텍스트 부패(`context_rot_step_threshold`/`context_rot_bytes_threshold`)·품질·승격 넛지를 포함합니다.
