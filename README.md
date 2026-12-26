# `agentworkflow`

OmO(`oh-my-opencode`)의 핵심 자율 제어 루프에서 영감을 받아, **명령어 입력 없이(`/swarm`, `ulw` 불필요) 무개입으로 끝까지 완주하는** Antigravity / Codex / T3 Code 네이티브 워크플로 엔진 및 플러그인입니다.

과거 `omo-antigravity`의 교훈을 반영해 20개 커스텀 역할, 자체 LSP/Git-Bash MCP 서버, 중복 메모리 DB 같은 비대 요소를 과감히 제거하고, 런타임 네이티브 기능(`hooks.json`, `swarm`, `delegate_task`, 중앙 `1MCP`) 위에서 **얇고 빠른 Rust 단일 바이너리(`agentwf`, `serde`/`serde_json` 최소 의존, 훅 지연 `<5ms` 목표 / `<15ms` 상한)** 제어 루프만 제공합니다.

## 핵심 축

1. **무스킬(Zero-Skill) 자동 오케스트레이션 & 동적 라우팅**: 공식 플러그인 규칙(`plugin/rules/AGENTS.md`)이 스킬 호출 없이 항상 로드되며, `src/routing.rs`와 `PreInvocation` / `UserPromptSubmit` 분류기(`research`/`quick`/`deep`/`visual`/`ops`)가 전역(`~/.config/agentworkflow/routing.json`)·프로젝트(`.agentworkflow.json` `routing`)·환경변수 설정과 동적 모델 카탈로그(`_models_cache.json`)를 조합해 기본 `mode="gemini"`(네이티브 Antigravity Gemini `swarm` + 읽기 전용 `@verifier` `gemini-4-neon-xhigh`) 프로토콜을 자동 주입합니다. OpenCode DeepSeek 구현 워커(`delegate_task`)는 프롬프트 명시(`"딥시크로"`) 또는 `mode=hybrid|deepseek` 설정 시에만 선택 활성화되며, 리뷰는 항상 네이티브 Gemini `@verifier`만 사용합니다(`orchestrator_capabilities` 자동 동기화 및 `agentwf routing refresh`; 기존 `cross_review`/`review_*` 키는 fail-open 무시).
2. **Swarm/Worktree 원장 & 착지·검증 게이트**: `src/swarm.rs`가 `swarm`, `post_message`, `read_board`, `delegate_task`, `task_status`, `task_cancel`, `git cherry-pick`/`merge`를 추적해 Turn 1 `fullyIdle=false` 비동기 대기를 허용하면서도, 미착지(`share`/`branch`) 워커·`VERDICT: FAIL`·`require_swarm_verifier`·소유권 경로 충돌·반복 차단 에스컬레이션(`>=2x`)을 루프 브레이커 안에서 관리합니다 (`agentwf swarm status|clear`).
3. **영속 Boulder & Plan 체크박스 루프**: `conversationId`별 목표·체크리스트·`plan_file`(자동 바인딩/CLI)·`edited_this_turn`·`active_blockers`·수정 파일(`dirty_files`)·검증 기록·PR·GitHub 이슈·Swarm 상태를 원자적으로 저장합니다.
4. **프로그래매틱 계속 실행, 품질 가드 & 검증 게이트**: `PostToolUse`가 편집(`record_edit_with_input`으로 단일 턴 `lastUserInput` 백필 및 기존 `pr.review_status="approved"`·`pr.review_task_id`·`swarm.verifier_passed`·`pending_verifications` 무효화)·검증(직접 실행 또는 `set -o pipefail` 파이프라인, `ShellOutcome::Running`/`pending_verifications` 비동기 추적: Codex `exec_command` `session_id`+`write_stdin` 매칭 및 Antigravity 백그라운드 `run_command` 조기 통과 방지)·PR/이슈/Swarm 이벤트를 추적하고, `Stop` 훅이 미완료 Plan 체크박스·`src/quality.rs` `LineLexState` 어휘 스캐너(`code_part`/`comment_part` 분리로 문자열 리터럴·인라인 주석 오탐 방지) 기반 품질 이슈·미검증 파일·이전 빌드 후 실패한 검증(`last_verification_ok == Some(false)`, 읽기 전용/무편집 세션은 fail-open)·PR/이슈/Swarm 게이트를 루프 브레이커 안에서만 차단합니다.
5. **GitHub 이슈·중복/활성 작업 가드·마일스톤·템플릿 & 크로스 프로바이더 검증**: `.github/PULL_REQUEST_TEMPLATE.md` 및 `.github/ISSUE_TEMPLATE/*`를 자동 탐색해 턴 시작 시 주입하고, `create_issue`/`link_issue`/`gh issue create|edit --milestone`/`gh api PATCH .../issues/<n> -F milestone=`/`gh pr create --body "Closes #<n>"`/`pull_request_create` 및 패시브 `gh issue view`/`gh pr view`/`link_pull_request` 백필로 `_milestones_cache.json`(훅 무서브프로세스 캐시·`.git/config` 자동 감지·`{owner}/{repo}` 플레이스홀더 해석·기본 `21600`초 TTL `milestone_cache_ttl_secs`·콜드/만료 캐시 턴 시작 디렉티브 힌트)을 유지합니다. `src/dup.rs`와 `_github_work_cache.json`(기본 `3600`초 TTL `work_cache_ttl_secs`)은 열린 이슈·활성 PR 및 대상 파일 목록을 캐싱해 턴 시작 `[github-dup]` 힌트를 제공하고, `check_github_duplicates`(기본 `true`)·`require_no_duplicates`(`null`=캐시 존재 시 하드 충돌 자동 차단, `true`=`>=0.60` 유사도 포함 엄격 차단, `false`=비활성화)로 중복 이슈·이중 `Closes #<n>`·활성 PR 파일 충돌을 차단합니다 (`agentwf issue sync|check-dup|audit|ack-dup`). `require_milestone`은 기본 `auto`(열린 마일스톤 존재 시 자동 강제, `true`/`false` 설정 가능)로 동작하며, PR ↔ `Closes #<n>` 마일스톤 일치·닫힌 마일스톤 할당 차단·`milestone_exclude_labels`(기본 `["improvement-loop-ledger", "improvement-loop-state"]`) 및 `milestone_exclude_issues` 제외를 `.agentworkflow.json` 정책으로 관리합니다 (`agentwf issue`, `agentwf milestone`, `agentwf pr`).
6. **실관측 결함 보강(Phase 8) & 경량 단일 바이너리**: `detect_tool_result_error`(구조화 종료코드·셸 헤더 판정), 임시·외부 편집 경로 필터(`brain/`·워크스페이스 외 경로 자동 정화), `set -e` 다중 절·비실행 검증 플래그 거부(`--help`/`-h`/`--version`/`-V`/`--no-run`/`--collect-only`/`--dry-run`/`make -n` 등; `-v` 상세 출력 및 `bash -n`은 유지), 동일 프롬프트 새 턴 연속 카운트 초기화(`last_turn_id` 비교 및 모든 Stop 허용 경로에서 `pending_continuation=false` 정리), `src/github.rs` `extract_json_value_from_text`의 `gh` CLI 선행 `Working...` 스피너 허용, `git push`/범위/refspec 착지·엄격 소유권 경로 추출, 하네스 알림(`PrMerged`/`PrClosed`/`PrUpdate`/`SessionResume`/`DelegatedTaskUpdate`/`InterThreadMessage`) 보호, `gh pr create` 응답 URL 추출·`task_status` 명시 verdict 승인, 오래된 상태 TTL 정리(`clear --older-than`)를 포함합니다.
7. **컨텍스트 인식·사전 차단(Phase 9)**: `PreToolUse` 가드가 미착지 `swarm kill`을 거부하고 검증 실패·이슈/PR 충돌·중복 상태에서 PR 생성을 사전 차단합니다. `src/context.rs`가 무서브프로세스 경계 읽기로 Git HEAD·저장소 검증 힌트·언어별 `VerifyScope` 스코프 검증(`ruff format` 제외)을 제공하고, `swarm_wait`/`invoke_subagent`/`update_steps` 추적, 전역 `~/.config/agentworkflow/config.json` → 프로젝트 `.agentworkflow.json` 계층 설정(`agentwf config`), 동적 편집 승격(`dynamic_promoted`), `PrMerged` 정합성 복원 및 Guard 4 알림 보호, 중첩 서브에이전트·하네스 노이즈 필터링, 턴 중 `PreInvocation` 컨텍스트 부패·품질·승격 넛지를 수행합니다.
8. **안전 설치 & 통합 검증**: `status`, `init [--plan]`, `pause`, `resume`, `done`, `clear [--older-than]`, `plan`, `issue`, `milestone`, `swarm`, `routing`, `config`, `context`, `pr`, `stats`, `hook [--codex] <Event>`, `install (--dry-run|--apply|--uninstall)` (검증된 `tar.zst` 백업·`rules/AGENTS.md` 번들 검증·기존 Codex 훅 보존·`.hook-trust`/새 세션 안내 `notes`) 및 격리 통합 테스트.

## CLI 요약

- 상태 제어: `agentwf status [-c ID] [--json]`, `init [--plan PATH]`, `pause`, `resume`, `done`, `clear (-c ID | --all | --older-than DAYS)`
- 전역/프로젝트 설정 및 컨텍스트: `agentwf config status|set`, `agentwf context [--cwd DIR] [-c ID] [--json]` (`~/.config/agentworkflow/config.json`)
- Plan 루프: `agentwf plan status|bind|clear`
- Swarm 원장: `agentwf swarm status|clear`
- 동적 모델 라우팅: `agentwf routing status|refresh|set|clear-cache` (`~/.config/agentworkflow/routing.json`, `_models_cache.json`)
- GitHub 이슈·중복 검사·템플릿: `agentwf issue status|link [--milestone VALUE]|sync|check-dup|audit [--strict]|ack-dup|clear|templates` (`_github_work_cache.json`)
- GitHub 마일스톤: `agentwf milestone status|list|sync|create|update|close|assign [--apply]|audit [--strict] [--exclude-label LABEL]|clear` (`_milestones_cache.json`)
- PR/리뷰 게이트: `agentwf pr status|set [--milestone VALUE]|review|clear`
- 관측성 메트릭: `agentwf stats [--json] [--reset]` (`_metrics.json`)
- 설정 오버라이드: 전역 `~/.config/agentworkflow/config.json` + 프로젝트 `.agentworkflow.json` (`disabled`, `max_continuations`, `extra_verify_commands`, `ignore_dirty_paths`, `require_peer_review`, `require_pr_merged`, `require_issue_link`, `inject_github_templates`, `require_milestone` (`auto`/`true`/`false`), `inject_github_milestones`, `milestone_exclude_issues`, `milestone_exclude_labels` 기본 `["improvement-loop-ledger", "improvement-loop-state"]`, `milestone_cache_ttl_secs` 기본 `21600`, `check_github_duplicates` 기본 `true`, `require_no_duplicates` (`null`/`true`/`false`), `work_cache_ttl_secs` 기본 `3600`, `check_comment_slop`, `disable_quality_guard`, `require_swarm_verifier`, `pre_tool_guards` 기본 `true`, `inject_workspace_context` 기본 `true`, `auto_promote_on_edit` 기본 `true`, `context_rot_step_threshold` 기본 `40`, `context_rot_bytes_threshold` 기본 `524288`, `routing`)
- 훅 실행: `agentwf hook <Event>` (Antigravity), `agentwf hook --codex <Event>` (Codex)
- 설치/제거: `agentwf install (--dry-run|--apply|--uninstall) [--target antigravity|codex|all] [--plugin-dir PATH] [--hooks-file PATH] [--codex-hooks-file PATH] [--bin-dir PATH] [--backup-dir PATH] [--json]`

## 설치 후 활성화 안내

- **Codex CLI**: `~/.codex/hooks.json`을 변경한 뒤에는 Codex 대화형 화면에서 최초 1회 `.hook-trust` 승인을 완료해야 훅이 실행됩니다.
- **Antigravity / T3 Code**: 이미 실행 중인 세션은 이전 훅 구성을 유지하므로, 플러그인 설치·업데이트 후 새 세션을 시작해야 반영됩니다.

## 빌드 및 검증

```bash
cargo test
cargo build --release
./target/release/agentwf install --dry-run
```

## 문서

- 아키텍처 및 로드맵: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- 프로젝트 규칙 및 불변식: [AGENTS.md](AGENTS.md)
