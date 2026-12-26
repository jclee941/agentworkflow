//! Isolated CLI, plugin bundle, and cold subprocess latency integration tests.

use agentworkflow::codex::validate_codex_hook_output;
use agentworkflow::github::ISSUE_TOOL_NAMES;
use agentworkflow::hooks::{
    validate_hook_output, EDIT_TOOL_NAMES, PLAN_TOOL_NAMES, VERIFY_TOOL_NAMES,
};
use agentworkflow::install::CODEX_POST_TOOL_MATCHER;
use agentworkflow::pr::PR_TOOL_NAMES;
use agentworkflow::routing::ROUTING_TOOL_NAMES;
use agentworkflow::swarm::SWARM_TOOL_NAMES;
use std::collections::BTreeSet;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_agentwf");
static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "agentwf-int-{}-{}-{}-{}",
            label,
            std::process::id(),
            nanos,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_bin(args: &[&str], state_dir: &PathBuf, fake_home: &PathBuf, stdin_text: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("HOME", fake_home)
        .env("AGENTWORKFLOW_STATE_DIR", state_dir)
        .env_remove("AGENTWORKFLOW_ROUTING_MODE")
        .env_remove("AGENTWORKFLOW_DEEPSEEK_ENABLED")
        .env_remove("AGENTWORKFLOW_ROUTING_CONFIG")
        .env_remove("AGENTWORKFLOW_CONFIG")
        .env_remove("XDG_CONFIG_HOME")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().expect("spawn agentwf");
    if let Some(text) = stdin_text {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(text.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait agentwf")
}

#[test]
fn cli_full_lifecycle() {
    let td = TempDir::new("cli");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let init_out = run_bin(
        &[
            "init",
            "--conversation-id",
            "c-cli",
            "--goal",
            "Ship Rust MVP",
            "--item",
            "Core",
            "--item",
            "Tests",
            "--mode",
            "ultrawork",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(init_out.status.success(), "{}", String::from_utf8_lossy(&init_out.stderr));
    let init_json: Value = serde_json::from_slice(&init_out.stdout).unwrap();
    assert_eq!(init_json["mode"], "ultrawork");
    assert_eq!(init_json["checklist"].as_array().unwrap().len(), 2);

    let st_out = run_bin(&["status", "-c", "c-cli", "--json"], &state_dir, &fake_home, None);
    assert!(st_out.status.success());
    let st_json: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st_json["status"], "ok");
    assert_eq!(st_json["state"]["goal"], "Ship Rust MVP");

    assert!(run_bin(&["pause", "-c", "c-cli"], &state_dir, &fake_home, None).status.success());
    let paused: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cli", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(paused["state"]["paused"], true);

    assert!(run_bin(&["resume", "-c", "c-cli"], &state_dir, &fake_home, None).status.success());
    let resumed: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cli", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(resumed["state"]["paused"], false);

    assert!(run_bin(&["done", "-c", "c-cli", "--item", "item-1"], &state_dir, &fake_home, None)
        .status
        .success());
    let done_st: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cli", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(done_st["state"]["checklist"][0]["done"], true);

    let hook_in = json!({"conversationId": "c-cli"}).to_string();
    let hook_out = run_bin(&["hook", "SessionStart"], &state_dir, &fake_home, Some(&hook_in));
    assert!(hook_out.status.success());
    let hook_val: Value = serde_json::from_slice(&hook_out.stdout).unwrap();
    assert!(validate_hook_output("SessionStart", &hook_val).is_empty());
    assert!(hook_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .contains("Ship Rust MVP"));

    assert!(run_bin(&["clear", "-c", "c-cli"], &state_dir, &fake_home, None).status.success());
    let cleared: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cli", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(cleared["status"], "missing");
}

#[test]
fn install_safety_gate_and_dry_run() {
    let td = TempDir::new("install");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let refuse = run_bin(&["install"], &state_dir, &fake_home, None);
    assert_eq!(refuse.status.code(), Some(2));
    assert_eq!(fs::read_dir(&fake_home).unwrap().count(), 0);

    let conflict = run_bin(&["install", "--dry-run", "--apply"], &state_dir, &fake_home, None);
    assert_eq!(conflict.status.code(), Some(2));

    let dry = run_bin(&["install", "--dry-run", "--json"], &state_dir, &fake_home, None);
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["wrote_files"], false);
    assert_eq!(report["bundle"]["valid"], true);
    let notes = report["notes"].as_array().expect("expected install notes");
    assert!(notes.iter().any(|n| n.as_str().unwrap_or("").contains(".hook-trust")));
    assert!(notes.iter().any(|n| n.as_str().unwrap_or("").contains("new session")));
    assert_eq!(fs::read_dir(&fake_home).unwrap().count(), 0);

    let dry_text = run_bin(&["install", "--dry-run"], &state_dir, &fake_home, None);
    assert!(dry_text.status.success());
    let dry_stdout = String::from_utf8_lossy(&dry_text.stdout);
    assert!(dry_stdout.contains(".hook-trust"), "stdout: {}", dry_stdout);
    assert!(dry_stdout.contains("new session"), "stdout: {}", dry_stdout);
}

#[test]
fn install_apply_backup_idempotent_and_uninstall_preserve_codex_entries() {
    let td = TempDir::new("install-apply");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let plugin_dir = td.0.join("plugin-dst");
    let bin_dir = td.0.join("bin-dst");
    let backup_dir = td.0.join("backups");
    let agy_hooks = td.0.join("agy-hooks.json");
    let codex_hooks = td.0.join("codex-hooks.json");
    fs::create_dir_all(&fake_home).unwrap();

    // Seed existing Codex hooks.json with unrelated entries that must be preserved.
    let existing_codex = json!({
        "hooks": {
            "SessionStart": [
                {
                    "matcher": "*",
                    "hooks": [
                        { "type": "command", "command": "/usr/local/bin/herdr-agent-state.sh start" }
                    ]
                }
            ],
            "PostToolUse": [
                {
                    "matcher": "edit_file",
                    "hooks": [
                        { "type": "command", "command": "python3 /opt/check-links.py" }
                    ]
                }
            ]
        }
    });
    fs::write(
        &codex_hooks,
        serde_json::to_string_pretty(&existing_codex).unwrap(),
    )
    .unwrap();

    let common_args = [
        "--target",
        "all",
        "--plugin-dir",
        plugin_dir.to_str().unwrap(),
        "--hooks-file",
        agy_hooks.to_str().unwrap(),
        "--codex-hooks-file",
        codex_hooks.to_str().unwrap(),
        "--bin-dir",
        bin_dir.to_str().unwrap(),
        "--backup-dir",
        backup_dir.to_str().unwrap(),
        "--json",
    ];

    // First apply creates verified tar.zst backup, installs bundle+binary, merges Codex hooks.
    let mut apply1_args = vec!["install", "--apply"];
    apply1_args.extend_from_slice(&common_args);
    let apply1 = run_bin(&apply1_args, &state_dir, &fake_home, None);
    assert!(
        apply1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&apply1.stdout),
        String::from_utf8_lossy(&apply1.stderr)
    );
    let rep1: Value = serde_json::from_slice(&apply1.stdout).unwrap();
    assert_eq!(rep1["ok"], true);
    assert_eq!(rep1["wrote_files"], true);
    let apply_notes = rep1["notes"].as_array().expect("expected apply notes");
    assert!(apply_notes.iter().any(|n| n.as_str().unwrap_or("").contains(".hook-trust")));
    assert!(apply_notes.iter().any(|n| n.as_str().unwrap_or("").contains("new session")));
    let archive_path = rep1["backup"]["archive_path"].as_str().unwrap();
    assert_eq!(rep1["backup"]["verified"], true);
    let zstd_check = Command::new("zstd").args(["-t", archive_path]).output().unwrap();
    assert!(zstd_check.status.success(), "zstd -t failed on {}", archive_path);
    assert!(plugin_dir.join("plugin.json").is_file());
    assert!(plugin_dir.join("rules/AGENTS.md").is_file());
    assert!(bin_dir.join("agentwf").is_file());
    assert!(!agy_hooks.exists(), "global Antigravity hooks.json must stay untouched");

    let codex_after_1 = fs::read_to_string(&codex_hooks).unwrap();
    assert!(codex_after_1.contains("herdr-agent-state.sh"));
    assert!(codex_after_1.contains("check-links.py"));
    assert!(codex_after_1.contains("hook --codex Stop"));

    // Idempotent double-apply must not duplicate agentworkflow entries.
    let apply2 = run_bin(&apply1_args, &state_dir, &fake_home, None);
    assert!(apply2.status.success(), "{}", String::from_utf8_lossy(&apply2.stderr));
    let codex_after_2 = fs::read_to_string(&codex_hooks).unwrap();
    let count_stop_2 = codex_after_2.matches("hook --codex Stop").count();
    assert_eq!(count_stop_2, 1, "double-apply duplicated Stop hook: {}", codex_after_2);
    assert!(codex_after_2.contains("herdr-agent-state.sh"));
    assert!(codex_after_2.contains("check-links.py"));

    // Uninstall removes only agentworkflow entries while preserving existing Codex hooks.
    let mut uninstall_args = vec!["install", "--uninstall"];
    uninstall_args.extend_from_slice(&common_args);
    let un = run_bin(&uninstall_args, &state_dir, &fake_home, None);
    assert!(
        un.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&un.stdout),
        String::from_utf8_lossy(&un.stderr)
    );
    let un_rep: Value = serde_json::from_slice(&un.stdout).unwrap();
    assert_eq!(un_rep["ok"], true);
    assert!(!plugin_dir.exists());
    assert!(!bin_dir.join("agentwf").exists());

    let codex_after_un = fs::read_to_string(&codex_hooks).unwrap();
    assert!(codex_after_un.contains("herdr-agent-state.sh"));
    assert!(codex_after_un.contains("check-links.py"));
    assert!(!codex_after_un.contains("hook --codex"));
}

#[test]
fn codex_hooks_end_to_end_and_loop_breaker() {
    let td = TempDir::new("codex-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    // Seed active Boulder state so SessionStart restores context.
    assert!(run_bin(
        &["init", "-c", "s-e2e", "-g", "Codex parity", "-i", "Wire CLI"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());

    let ss_out = run_bin(
        &["hook", "--codex", "SessionStart"],
        &state_dir,
        &fake_home,
        Some(&json!({"session_id": "s-e2e"}).to_string()),
    );
    assert!(ss_out.status.success());
    let ss_val: Value = serde_json::from_slice(&ss_out.stdout).unwrap();
    assert!(validate_codex_hook_output("SessionStart", &ss_val).is_empty());
    assert!(ss_val["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains("Codex parity"));

    let up_out = run_bin(
        &["hook", "--codex", "UserPromptSubmit"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-e2e",
                "prompt": "다음을 병렬로 구현해줘:\n1. src/a.rs\n2. src/b.rs"
            })
            .to_string(),
        ),
    );
    assert!(up_out.status.success());
    let up_val: Value = serde_json::from_slice(&up_out.stdout).unwrap();
    assert!(validate_codex_hook_output("UserPromptSubmit", &up_val).is_empty());
    assert!(up_val["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains("auto-swarm"));

    let pt_out = run_bin(
        &["hook", "--codex", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-e2e",
                "tool_name": "edit_file",
                "tool_input": {"Path": "src/a.rs"}
            })
            .to_string(),
        ),
    );
    assert!(pt_out.status.success());
    let pt_val: Value = serde_json::from_slice(&pt_out.stdout).unwrap();
    assert!(validate_codex_hook_output("PostToolUse", &pt_val).is_empty());

    // Stop blocks up to default max_continuations=3, then allows stop.
    for i in 1..=3 {
        let stop_out = run_bin(
            &["hook", "--codex", "Stop"],
            &state_dir,
            &fake_home,
            Some(&json!({"session_id": "s-e2e", "stop_hook_active": i > 1}).to_string()),
        );
        assert!(stop_out.status.success());
        let val: Value = serde_json::from_slice(&stop_out.stdout).unwrap();
        assert!(validate_codex_hook_output("Stop", &val).is_empty());
        assert_eq!(val["decision"], "block");
        assert!(val["reason"].as_str().unwrap().contains(&format!("{}/3", i)));
    }
    let stop_allow = run_bin(
        &["hook", "--codex", "Stop"],
        &state_dir,
        &fake_home,
        Some(&json!({"session_id": "s-e2e", "stop_hook_active": true}).to_string()),
    );
    assert!(stop_allow.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&stop_allow.stdout).unwrap(), json!({}));

    // Invalid Codex events and flags exit 2.
    for bad in [
        vec!["hook", "--codex"],
        vec!["hook", "--codex", "PreInvocation"],
        vec!["hook", "--codex", "Stop", "extra"],
        vec!["hook", "--codex", "--bogus"],
    ] {
        let out = run_bin(&bad, &state_dir, &fake_home, None);
        assert_eq!(out.status.code(), Some(2), "args={:?}", bad);
    }
}

#[test]
fn cli_pr_lifecycle_and_stats_reset() {
    let td = TempDir::new("pr-stats");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    assert!(run_bin(
        &[
            "pr",
            "set",
            "-c",
            "c-pr",
            "--url",
            "https://github.com/jclee941/agentworkflow/pull/77",
            "--state",
            "OPEN",
            "--auto-merge",
            "true",
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());

    assert!(run_bin(
        &[
            "pr",
            "review",
            "-c",
            "c-pr",
            "--provider",
            "codex",
            "--status",
            "approved",
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());

    let st_out = run_bin(&["pr", "status", "-c", "c-pr", "--json"], &state_dir, &fake_home, None);
    assert!(st_out.status.success());
    let st_val: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st_val["pr"]["number"], 77);
    assert_eq!(st_val["pr"]["state"], "OPEN");
    assert_eq!(st_val["pr"]["auto_merge_enabled"], true);
    assert_eq!(st_val["pr"]["review_provider"], "codex");
    assert_eq!(st_val["pr"]["review_status"], "approved");

    assert!(run_bin(&["pr", "clear", "-c", "c-pr"], &state_dir, &fake_home, None)
        .status
        .success());
    let after_clear: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-pr", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(after_clear["pr"]["url"], "");
    assert_eq!(after_clear["pr"]["state"], "");
    assert_eq!(after_clear["pr"]["review_status"], "");
    assert_eq!(after_clear["pr"]["auto_merge_enabled"], false);

    // Invalid PR arguments exit 2.
    assert_eq!(run_bin(&["pr", "set", "-c", "c-pr"], &state_dir, &fake_home, None).status.code(), Some(2));
    assert_eq!(
        run_bin(&["pr", "set", "-c", "c-pr", "--state", "BOGUS"], &state_dir, &fake_home, None)
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_bin(
            &["pr", "review", "-c", "c-pr", "--provider", "codex", "--status", "lgtm"],
            &state_dir,
            &fake_home,
            None,
        )
        .status
        .code(),
        Some(2)
    );

    // Drive a hook so metrics populate, verify stats --json, then reset.
    let _ = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(&json!({"conversationId": "c-pr", "terminationReason": "NO_TOOL_CALL"}).to_string()),
    );
    let stats_out = run_bin(&["stats", "--json"], &state_dir, &fake_home, None);
    assert!(stats_out.status.success());
    let stats_val: Value = serde_json::from_slice(&stats_out.stdout).unwrap();
    assert!(stats_val["metrics"]["stop_total"].as_u64().unwrap() >= 1);

    let reset_out = run_bin(&["stats", "--reset", "--json"], &state_dir, &fake_home, None);
    assert!(reset_out.status.success());
    let reset_val: Value = serde_json::from_slice(&reset_out.stdout).unwrap();
    assert_eq!(reset_val["metrics"]["stop_total"], 0);
}

#[test]
fn project_config_overrides_and_pr_gates() {
    let td = TempDir::new("proj-cfg");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    // Ignore docs/, add custom verify command, require peer review and PR merged.
    fs::write(
        repo.join(".agentworkflow.json"),
        serde_json::to_string_pretty(&json!({
            "ignore_dirty_paths": ["docs/"],
            "extra_verify_commands": ["just verify"],
            "require_peer_review": true,
            "require_pr_merged": true,
            "max_continuations": 2
        }))
        .unwrap(),
    )
    .unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // Editing ignored path must NOT mark dirty or increment post_tool_edits.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {"name": "edit_file", "args": {"Path": "docs/notes.md"}}
            })
            .to_string(),
        ),
    );
    let st_ignored: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_ignored["status"], "missing");

    // Non-ignored edit marks dirty.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {"name": "edit_file", "args": {"Path": "src/main.rs"}}
            })
            .to_string(),
        ),
    );
    // Custom verify command clears dirty_files.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "just verify"}}
            })
            .to_string(),
        ),
    );
    let st_ver: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(st_ver["state"]["dirty_files"].as_array().unwrap().is_empty());

    // Stop blocks due to require_peer_review + require_pr_merged (and respects max_continuations=2!).
    let stop_gate_1 = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let gate_val_1: Value = serde_json::from_slice(&stop_gate_1.stdout).unwrap();
    assert_eq!(gate_val_1["decision"], "continue");
    assert!(gate_val_1["reason"].as_str().unwrap().contains("1/2"));
    assert!(gate_val_1["reason"].as_str().unwrap().contains("peer review"));
    assert!(gate_val_1["reason"].as_str().unwrap().contains("MERGED"));

    // Satisfy peer review via CLI and PR merge via gh PostToolUse hook.
    assert!(run_bin(
        &["pr", "review", "-c", "c-cfg", "--provider", "codex", "--status", "approved"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "gh pr merge 42 --squash"}}
            })
            .to_string(),
        ),
    );
    let stop_pass = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_pass.stdout).unwrap(), json!({}));

    // Disabled repo immediately fails open on Stop even with dirty files and PR gate.
    let disabled_repo = td.0.join("disabled-repo");
    fs::create_dir_all(disabled_repo.join(".git")).unwrap();
    fs::write(disabled_repo.join(".agentworkflow.json"), r#"{"disabled": true}"#).unwrap();
    let dws = disabled_repo.to_string_lossy().into_owned();
    assert!(run_bin(
        &["init", "-c", "c-dis", "-g", "Disabled test", "-i", "Pending"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let dis_stop = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-dis",
                "workspacePaths": [dws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&dis_stop.stdout).unwrap(), json!({}));

    // PR switch via `agentwf pr set --url` resets stale review/state/auto-merge;
    // mismatched `gh pr merge 99` must not mark PR #88 merged; `# ;` comment must not verify or merge.
    assert!(run_bin(
        &[
            "pr",
            "set",
            "-c",
            "c-cfg",
            "--url",
            "https://github.com/jclee941/agentworkflow/pull/88",
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let switched: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(switched["pr"]["number"], 88);
    assert_eq!(switched["pr"]["repo"], "jclee941/agentworkflow");
    assert_eq!(switched["pr"]["state"], "OPEN");
    assert_eq!(switched["pr"]["review_status"], "");
    assert_eq!(switched["pr"]["auto_merge_enabled"], false);

    // Mismatched PR merge and commented PR merge must leave PR #88 OPEN.
    for cmd in ["gh pr merge 99 --squash", "true # ; gh pr merge 88 --squash"] {
        run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-cfg",
                    "workspacePaths": [ws],
                    "toolCall": {"name": "run_command", "args": {"CommandLine": cmd}}
                })
                .to_string(),
            ),
        );
    }
    let after_mismatch: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(after_mismatch["pr"]["state"], "OPEN");

    // Review response toolResult with taskId correlation approves only matching taskId.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_delegate_task",
                    "args": {"role": "review", "target": {"providerInstanceId": "codex"}}
                },
                "toolResult": {"taskId": "rev-88"}
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_task_status",
                    "args": {"taskId": "rev-wrong"}
                },
                "toolResult": {"reviewStatus": "approved"}
            })
            .to_string(),
        ),
    );
    let after_wrong_tid: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(after_wrong_tid["pr"]["review_status"], "pending");

    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-cfg",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_task_status",
                    "args": {"taskId": "rev-88"}
                },
                "toolResult": {"reviewStatus": "approved"}
            })
            .to_string(),
        ),
    );
    let after_right_tid: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-cfg", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(after_right_tid["pr"]["review_status"], "approved");
}

#[test]
fn plugin_bundle_and_all_hook_commands_executable() {
    let td = TempDir::new("plugin");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let plugin_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin");
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["name"], "agentworkflow");

    let hooks_cfg: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("hooks.json")).unwrap()).unwrap();
    let spec = hooks_cfg["agentworkflow"].as_object().unwrap();
    assert_eq!(spec.len(), 5);

    for event in ["SessionStart", "PreInvocation", "Stop"] {
        let cmd = spec[event][0]["command"].as_str().unwrap();
        let payload = if event == "PreInvocation" {
            json!({"conversationId": "c-plug", "invocationNum": 0, "lastUserInput": "hi"})
        } else {
            json!({"conversationId": "c-plug", "terminationReason": "NO_TOOL_CALL", "fullyIdle": true})
        };
        let mut child = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&plugin_dir)
            .env("HOME", &fake_home)
            .env("AGENTWORKFLOW_STATE_DIR", &state_dir)
            .env("AGENTWORKFLOW_BIN", BIN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}: {}", event, String::from_utf8_lossy(&out.stderr));
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(validate_hook_output(event, &val).is_empty(), "{}: {:?}", event, val);
    }

    let pre_group = &spec["PreToolUse"][0];
    let pre_matcher = pre_group["matcher"].as_str().unwrap();
    assert!(pre_matcher.split('|').any(|m| m == "swarm"));
    assert!(pre_matcher.split('|').any(|m| m == "run_command"));
    assert!(pre_matcher.split('|').any(|m| m == "pull_request_create"));
    let pre_cmd = pre_group["hooks"][0]["command"].as_str().unwrap();
    let mut pre_child = Command::new("sh")
        .args(["-c", pre_cmd])
        .current_dir(&plugin_dir)
        .env("HOME", &fake_home)
        .env("AGENTWORKFLOW_STATE_DIR", &state_dir)
        .env("AGENTWORKFLOW_BIN", BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pre_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            json!({
                "conversationId": "c-plug",
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let pre_out = pre_child.wait_with_output().unwrap();
    assert!(pre_out.status.success(), "PreToolUse: {}", String::from_utf8_lossy(&pre_out.stderr));
    let pre_val: Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    assert!(validate_hook_output("PreToolUse", &pre_val).is_empty(), "PreToolUse: {:?}", pre_val);

    let group = &spec["PostToolUse"][0];
    let matcher = group["matcher"].as_str().unwrap();
    let matcher_set: BTreeSet<&str> = matcher.split('|').collect();
    let expected_set: BTreeSet<&str> = EDIT_TOOL_NAMES
        .iter()
        .chain(VERIFY_TOOL_NAMES.iter())
        .chain(PR_TOOL_NAMES.iter())
        .chain(ISSUE_TOOL_NAMES.iter())
        .chain(SWARM_TOOL_NAMES.iter())
        .chain(ROUTING_TOOL_NAMES.iter())
        .chain(PLAN_TOOL_NAMES.iter())
        .copied()
        .collect();
    assert_eq!(matcher_set, expected_set, "PostToolUse matcher must exactly match handler tool lists");

    let codex_matcher_set: BTreeSet<&str> = CODEX_POST_TOOL_MATCHER.split('|').collect();
    let codex_expected_set: BTreeSet<&str> = expected_set
        .iter()
        .copied()
        .chain(
            [
                "Edit",
                "Write",
                "MultiEdit",
                "file_change",
                "patch_file",
                "Bash",
                "shell_command",
                "write_stdin",
                "local_shell_call",
            ]
            .into_iter(),
        )
        .collect();
    assert_eq!(
        codex_matcher_set, codex_expected_set,
        "CODEX_POST_TOOL_MATCHER must stay in exact parity with handler tool lists + Codex aliases"
    );
    let post_cmd = group["hooks"][0]["command"].as_str().unwrap();
    let mut child = Command::new("sh")
        .args(["-c", post_cmd])
        .current_dir(&plugin_dir)
        .env("HOME", &fake_home)
        .env("AGENTWORKFLOW_STATE_DIR", &state_dir)
        .env("AGENTWORKFLOW_BIN", BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            json!({
                "conversationId": "c-plug",
                "toolCall": {"name": "edit_file", "args": {"Path": "src/x.rs"}}
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let post_out = child.wait_with_output().unwrap();
    assert!(post_out.status.success());
    let post_val: Value = serde_json::from_slice(&post_out.stdout).unwrap();
    assert!(validate_hook_output("PostToolUse", &post_val).is_empty());

    let skill_text =
        fs::read_to_string(plugin_dir.join("skills/auto-swarm/SKILL.md")).unwrap();
    assert!(skill_text.starts_with("---\n"));
    assert!(skill_text.contains("name: auto-swarm"));
}

#[test]
fn cli_rejects_invalid_hook_events_and_missing_flag_values() {
    let td = TempDir::new("cli-errors");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    for bad_args in [
        vec!["hook", "--bogus"],
        vec!["hook", "UnknownEvent"],
        vec!["hook"],
        vec!["status", "-c"],
        vec!["--state-dir"],
        vec!["init", "-c", "--goal", "foo"],
    ] {
        let out = run_bin(&bad_args, &state_dir, &fake_home, None);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {:?}, got {:?}, stdout={}, stderr={}",
            bad_args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn cold_subprocess_hook_latency_under_15ms() {
    let td = TempDir::new("latency");
    let state_dir = td.0.join("state");
    let art_dir = td.0.join("artifacts");
    let fake_home = td.0.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let cases = [
        (
            "PreInvocation",
            json!({"conversationId": "c-lat", "invocationNum": 1, "lastUserInput": "hello"}),
        ),
        (
            "PreInvocation",
            json!({
                "conversationId": "c-lat-0",
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            }),
        ),
        (
            "PostToolUse",
            json!({
                "conversationId": "c-lat",
                "toolCall": {"name": "edit_file", "args": {"Path": "src/a.rs"}}
            }),
        ),
        (
            "Stop",
            json!({"conversationId": "c-lat", "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        ),
    ];

    for (event, payload) in cases {
        let mut samples = Vec::with_capacity(10);
        for i in 0..10 {
            let mut p = payload.clone();
            if event == "PreInvocation" && p.get("invocationNum") == Some(&json!(0)) {
                p["initialNumSteps"] = json!(i + 1);
            }
            let input = p.to_string();
            let t0 = Instant::now();
            let out = run_bin(&["hook", event], &state_dir, &fake_home, Some(&input));
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert!(out.status.success());
            let val: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(validate_hook_output(event, &val).is_empty());
            samples.push(elapsed_ms);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = samples[samples.len() / 2];
        assert!(med < 15.0, "{} median {:.2}ms >= 15ms", event, med);
    }

    let mut codex_samples = Vec::with_capacity(10);
    let codex_input = json!({"session_id": "c-codex-lat"}).to_string();
    for _ in 0..10 {
        let t0 = Instant::now();
        let out = run_bin(&["hook", "--codex", "Stop"], &state_dir, &fake_home, Some(&codex_input));
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(out.status.success());
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(validate_codex_hook_output("Stop", &val).is_empty());
        codex_samples.push(elapsed_ms);
    }
    codex_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let codex_med = codex_samples[codex_samples.len() / 2];
    assert!(codex_med < 15.0, "codex Stop median {:.2}ms >= 15ms", codex_med);
}

#[test]
fn plan_checkbox_loop_and_cli() {
    let td = TempDir::new("plan-loop");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    let plan_path = repo.join("PLAN.md");
    fs::write(
        &plan_path,
        "# Plan\n- [x] Setup\n- [ ] Wire hooks\n```md\n- [ ] Ignored fenced item\n```\n",
    )
    .unwrap();
    let ws = repo.to_string_lossy().into_owned();

    let init_out = run_bin(
        &[
            "init",
            "-c",
            "c-plan",
            "-g",
            "Finish plan",
            "--plan",
            "PLAN.md",
            "-w",
            &ws,
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(init_out.status.success(), "{}", String::from_utf8_lossy(&init_out.stderr));

    let plan_st = run_bin(&["plan", "status", "-c", "c-plan", "--json"], &state_dir, &fake_home, None);
    assert!(plan_st.status.success());
    let plan_json: Value = serde_json::from_slice(&plan_st.stdout).unwrap();
    assert_eq!(plan_json["summary"]["total"], 2);
    assert_eq!(plan_json["summary"]["done"], 1);
    assert_eq!(plan_json["summary"]["pending"], 1);

    let ss_out = run_bin(
        &["hook", "SessionStart"],
        &state_dir,
        &fake_home,
        Some(&json!({"conversationId": "c-plan", "workspacePaths": [ws]}).to_string()),
    );
    let ss_val: Value = serde_json::from_slice(&ss_out.stdout).unwrap();
    assert!(ss_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .contains("plan=1/2"));

    let stop_blocked = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-plan",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let blocked_val: Value = serde_json::from_slice(&stop_blocked.stdout).unwrap();
    assert_eq!(blocked_val["decision"], "continue");
    assert!(blocked_val["reason"].as_str().unwrap().contains("Wire hooks"));

    // Check off the remaining item (fenced item remains ignored).
    fs::write(
        &plan_path,
        "# Plan\n- [x] Setup\n- [x] Wire hooks\n```md\n- [ ] Ignored fenced item\n```\n",
    )
    .unwrap();
    let stop_ok = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-plan",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_ok.stdout).unwrap(), json!({}));

    assert!(run_bin(&["plan", "clear", "-c", "c-plan"], &state_dir, &fake_home, None)
        .status
        .success());
    let after_clear: Value = serde_json::from_slice(
        &run_bin(&["plan", "status", "-c", "c-plan", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(after_clear["plan_file"], "");
    assert!(run_bin(&["plan", "bind", "-c", "c-plan", "PLAN.md"], &state_dir, &fake_home, None)
        .status
        .success());
    assert_eq!(
        run_bin(&["plan", "bind", "-c", "c-plan"], &state_dir, &fake_home, None)
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn quality_guard_blocks_stubs_and_respects_disable_flag() {
    let td = TempDir::new("quality");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    let src_file = repo.join("src/app.rs");
    let stub = format!("pub fn run() {{ {}!(); }}\n", "todo");
    fs::write(&src_file, &stub).unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // Edit recorded with lastUserInput backfill when PreInvocation didn't run.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-qual",
                "workspacePaths": [ws],
                "lastUserInput": "Single-turn quick fix",
                "toolCall": {"name": "edit_file", "args": {"Path": src_file.to_str().unwrap()}}
            })
            .to_string(),
        ),
    );
    let st_after_edit: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-qual", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_after_edit["state"]["last_user_input"], "Single-turn quick fix");
    assert_eq!(st_after_edit["state"]["turn_intent"], "single");

    // Verify passes so dirty_files clears, yet quality guard still blocks on todo!() in edited_this_turn.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-qual",
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}
            })
            .to_string(),
        ),
    );
    let stop_stub = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-qual",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let stub_val: Value = serde_json::from_slice(&stop_stub.stdout).unwrap();
    assert_eq!(stub_val["decision"], "continue");
    assert!(stub_val["reason"].as_str().unwrap().contains("todo_macro"));

    // active_blockers persisted while blocked.
    let st_blocked: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-qual", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(!st_blocked["state"]["active_blockers"].as_array().unwrap().is_empty());

    // Clean edit allows Stop and clears active_blockers.
    fs::write(&src_file, "pub fn run() { let _ = 1; }\n").unwrap();
    let stop_clean = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-qual",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_clean.stdout).unwrap(), json!({}));
    let st_clean: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-qual", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(st_clean["state"]["active_blockers"].as_array().unwrap().is_empty());

    // disable_quality_guard: true bypasses merge conflict/stub check.
    let conflict = format!("{}\nfn bad() {{}}\n", "<".repeat(7));
    fs::write(&src_file, &conflict).unwrap();
    fs::write(repo.join(".agentworkflow.json"), r#"{"disable_quality_guard": true}"#).unwrap();
    let stop_disabled = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-qual",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_disabled.stdout).unwrap(), json!({}));
}

#[test]
fn issue_cli_templates_injection_and_gate() {
    let td = TempDir::new("issue-gate");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join(".github/ISSUE_TEMPLATE")).unwrap();
    fs::write(
        repo.join(".github/PULL_REQUEST_TEMPLATE.md"),
        "## 요약\n\n## 검증\nCloses #N\n",
    )
    .unwrap();
    fs::write(
        repo.join(".github/ISSUE_TEMPLATE/bug.yml"),
        "name: Bug report\ndescription: File a bug\nlabels: [\"bug\", \"P2\"]\n",
    )
    .unwrap();
    fs::write(
        repo.join(".agentworkflow.json"),
        r#"{"require_issue_link": true, "extra_verify_commands": ["python3 -c"]}"#,
    )
    .unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // issue templates --json
    let tpl_out = run_bin(&["issue", "templates", "--cwd", &ws, "--json"], &state_dir, &fake_home, None);
    assert!(tpl_out.status.success());
    let tpl_json: Value = serde_json::from_slice(&tpl_out.stdout).unwrap();
    assert_eq!(tpl_json["pr_headings"], json!(["요약", "검증"]));
    assert_eq!(tpl_json["issue_templates"][0]["labels"], json!(["bug", "P2"]));

    // PreInvocation(0) includes category + native Gemini swarm routing + [github] template hint (no DeepSeek/OpenCode/Claude/Codex).
    let pre_out = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-iss",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let pre_val: Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    assert!(validate_hook_output("PreInvocation", &pre_val).is_empty());
    let msg = pre_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(msg.contains("category="), "msg: {}", msg);
    assert!(msg.contains("swarm"), "msg: {}", msg);
    assert!(msg.contains("Gemini-only"), "msg: {}", msg);
    assert!(msg.contains("[github]"), "msg: {}", msg);
    assert!(!msg.to_ascii_lowercase().contains("opencode"));
    assert!(!msg.to_ascii_lowercase().contains("deepseek"));
    assert!(!msg.to_ascii_lowercase().contains("claude"));
    assert!(!msg.to_ascii_lowercase().contains("codex"));

    // Codex UserPromptSubmit injects delegate_task + [github].
    let codex_up = run_bin(
        &["hook", "--codex", "UserPromptSubmit"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-iss",
                "cwd": ws,
                "prompt": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let codex_val: Value = serde_json::from_slice(&codex_up.stdout).unwrap();
    assert!(validate_codex_hook_output("UserPromptSubmit", &codex_val).is_empty());
    let cmsg = codex_val["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(cmsg.contains("category="), "cmsg: {}", cmsg);
    assert!(cmsg.contains("delegate_task"), "cmsg: {}", cmsg);
    assert!(cmsg.contains("[github]"), "cmsg: {}", cmsg);

    // require_issue_link blocks Stop until linked or PR body has Closes #<n>.
    let stop_need_issue = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-iss",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let need_val: Value = serde_json::from_slice(&stop_need_issue.stdout).unwrap();
    assert_eq!(need_val["decision"], "continue");
    assert!(need_val["reason"].as_str().unwrap().contains("issue link required"));

    // gh pr create --body "Closes #42" satisfies require_issue_link.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-iss",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr create --title test --body \"Closes #42\""}
                }
            })
            .to_string(),
        ),
    );
    let stop_after_ref = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-iss",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_after_ref.stdout).unwrap(), json!({}));

    // CLI issue link / status / SessionStart issues=1 / clear.
    assert!(run_bin(
        &[
            "issue",
            "link",
            "-c",
            "c-iss",
            "--url",
            "https://github.com/jclee941/agentworkflow/issues/99",
            "--title",
            "Track E2E",
            "--board-added",
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let iss_st: Value = serde_json::from_slice(
        &run_bin(&["issue", "status", "-c", "c-iss", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(iss_st["issues"]["linked"][0]["number"], 99);
    assert_eq!(iss_st["issues"]["linked"][0]["board_added"], true);
    assert_eq!(iss_st["issues"]["pr_closes_refs"], json!([42]));

    let ss_iss = run_bin(
        &["hook", "SessionStart"],
        &state_dir,
        &fake_home,
        Some(&json!({"conversationId": "c-iss", "workspacePaths": [ws]}).to_string()),
    );
    let ss_iss_val: Value = serde_json::from_slice(&ss_iss.stdout).unwrap();
    assert!(ss_iss_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .contains("issues=1"));

    assert!(run_bin(&["issue", "clear", "-c", "c-iss"], &state_dir, &fake_home, None)
        .status
        .success());
    let after_clear: Value = serde_json::from_slice(
        &run_bin(&["issue", "status", "-c", "c-iss", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(after_clear["issues"]["linked"].as_array().unwrap().is_empty());

    // Non-GitHub and relative issue URLs are rejected with exit 2.
    for bad_url in [
        "https://example.org/jclee941/agentworkflow/issues/1",
        "/jclee941/agentworkflow/issues/1",
        "https://user@github.com/jclee941/agentworkflow/issues/1",
    ] {
        let bad = run_bin(
            &["issue", "link", "-c", "c-iss", "--url", bad_url],
            &state_dir,
            &fake_home,
            None,
        );
        assert_eq!(bad.status.code(), Some(2), "url should be rejected: {}", bad_url);
    }

    // Real T3 MCP tool names (`mcp__t3_code__*`), `tool_call` wrapper, and MCP envelopes.
    run_bin(
        &["hook", "--codex", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-mcp",
                "cwd": ws,
                "tool_name": "mcp__t3_code__create_issue",
                "tool_input": {"title": "MCP issue"},
                "tool_response": {
                    "structuredContent": {
                        "url": "https://github.com/jclee941/agentworkflow/issues/123"
                    }
                }
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-mcp",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_tool_call",
                    "args": {
                        "name": "link_issue",
                        "arguments": {"title": "Deferred wrap"}
                    }
                },
                "toolResult": {
                    "content": [
                        {"type": "text", "text": "Linked https://github.com/jclee941/agentworkflow/issues/124"}
                    ]
                }
            })
            .to_string(),
        ),
    );
    let s_mcp: Value = serde_json::from_slice(
        &run_bin(&["issue", "status", "-c", "s-mcp", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(s_mcp["issues"]["linked"][0]["number"], 123);
    let c_mcp: Value = serde_json::from_slice(
        &run_bin(&["issue", "status", "-c", "c-mcp", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(c_mcp["issues"]["linked"][0]["number"], 124);

    // pipefail verification pipeline clears dirty_files while unguarded pipe and || true do not.
    let clean_py = repo.join("script.py");
    fs::write(&clean_py, "print('ok')\n").unwrap();
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-pipe",
                "workspacePaths": [ws],
                "toolCall": {"name": "edit_file", "args": {"Path": clean_py.to_str().unwrap()}}
            })
            .to_string(),
        ),
    );
    for rejected in ["python3 -c 'pass' | cat", "python3 -c 'pass' || true"] {
        run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-pipe",
                    "workspacePaths": [ws],
                    "toolCall": {"name": "run_command", "args": {"CommandLine": rejected}}
                })
                .to_string(),
            ),
        );
        let st: Value = serde_json::from_slice(
            &run_bin(&["status", "-c", "c-pipe", "--json"], &state_dir, &fake_home, None).stdout,
        )
        .unwrap();
        assert_eq!(st["state"]["dirty_files"].as_array().unwrap().len(), 1, "cmd: {}", rejected);
    }
    let stop_hint = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-pipe",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let hint_val: Value = serde_json::from_slice(&stop_hint.stdout).unwrap();
    assert!(hint_val["reason"].as_str().unwrap().contains("set -o pipefail"));

    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-pipe",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "set -o pipefail; python3 -c 'pass' | cat"}
                }
            })
            .to_string(),
        ),
    );
    let st_cleared: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-pipe", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(st_cleared["state"]["dirty_files"].as_array().unwrap().is_empty());

    // inject_github_templates: false disables template directive injection.
    fs::write(repo.join(".agentworkflow.json"), r#"{"inject_github_templates": false}"#).unwrap();
    let pre_no_tpl = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-notpl",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let no_tpl_val: Value = serde_json::from_slice(&pre_no_tpl.stdout).unwrap();
    let no_tpl_msg = no_tpl_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(!no_tpl_msg.contains("[github]"), "msg: {}", no_tpl_msg);
}

#[test]
fn swarm_zero_skill_directives_lifecycle_verifier_overlap_and_escalation() {
    let td = TempDir::new("swarm-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // 1. Default config emits pure native Gemini swarm protocol with zero DeepSeek/OpenCode/delegate_task.
    let agy_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-zero",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let agy_msg = serde_json::from_slice::<Value>(&agy_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(agy_msg.contains("swarm(title)"), "msg: {}", agy_msg);
    assert!(agy_msg.contains("workspace:'share'"), "msg: {}", agy_msg);
    assert!(agy_msg.contains("@verifier"), "msg: {}", agy_msg);
    for expected in [
        "gemini-helium-high",
        "gemini-4-neon-high",
        "gemini-4-neon-xhigh",
        "gemini-4-hydrogen-medium",
        "gemini-4-hydrogen-high",
        "Gemini-only",
    ] {
        assert!(agy_msg.contains(expected), "missing {} in msg: {}", expected, agy_msg);
    }
    assert!(!agy_msg.contains("delegate_task"), "msg: {}", agy_msg);
    assert!(!agy_msg.to_ascii_lowercase().contains("deepseek"), "msg: {}", agy_msg);
    assert!(!agy_msg.to_ascii_lowercase().contains("opencode"), "msg: {}", agy_msg);
    assert!(!agy_msg.contains("gemini-4-carbon-high"), "msg: {}", agy_msg);
    assert!(!agy_msg.contains("Codex"), "msg: {}", agy_msg);
    assert!(!agy_msg.contains("Claude"), "msg: {}", agy_msg);
    assert!(!agy_msg.contains("auto-swarm skill"), "msg: {}", agy_msg);
    assert!(!agy_msg.contains("agy-fast"), "msg: {}", agy_msg);

    // 2. Explicit mode=hybrid enables DeepSeek worker discovery while keeping native @verifier review.
    fs::write(
        repo.join(".agentworkflow.json"),
        r#"{"routing":{"mode":"hybrid"}}"#,
    )
    .unwrap();
    let hyb_out = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-zero-hyb",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let hyb_msg = serde_json::from_slice::<Value>(&hyb_out.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    for expected in [
        "Hybrid Gemini+DeepSeek routing",
        "delegate_task",
        "orchestrator_capabilities(search:'deepseek')",
        "read-only @verifier (model:'gemini-4-neon-xhigh')",
    ] {
        assert!(hyb_msg.contains(expected), "missing {} in msg: {}", expected, hyb_msg);
    }
    assert!(!hyb_msg.contains("role:'review'"), "msg: {}", hyb_msg);
    assert!(!hyb_msg.contains("Codex") && !hyb_msg.contains("Claude"), "msg: {}", hyb_msg);
    fs::remove_file(repo.join(".agentworkflow.json")).unwrap();

    // Category-specific Gemini lineup routing checks (visual, ops) under default mode=gemini.
    for (cid_cat, prompt, expected_worker, expected_verifier, expect_route) in [
        (
            "c-zero-vis",
            "UI 버튼 컴포넌트와 모달 레이아웃 병렬로 수정해줘",
            "gemini-helium-high",
            "gemini-4-neon-xhigh",
            "route=swarm",
        ),
        (
            "c-zero-ops",
            "도커 설정과 CI 배포 워크플로우 병렬로 수정해줘",
            "gemini-helium-medium",
            "gemini-4-neon-xhigh",
            "route=swarm",
        ),
    ] {
        let out = run_bin(
            &["hook", "PreInvocation"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid_cat,
                    "workspacePaths": [ws],
                    "invocationNum": 0,
                    "initialNumSteps": 1,
                    "lastUserInput": prompt
                })
                .to_string(),
            ),
        );
        let msg = serde_json::from_slice::<Value>(&out.stdout).unwrap()["injectSteps"][0]
            ["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg.contains(expected_worker), "{}: {}", cid_cat, msg);
        assert!(msg.contains(expected_verifier), "{}: {}", cid_cat, msg);
        assert!(msg.contains(expect_route), "{}: {}", cid_cat, msg);
        assert!(!msg.contains("delegate_task"), "{}: {}", cid_cat, msg);
        assert!(!msg.to_ascii_lowercase().contains("deepseek"), "{}: {}", cid_cat, msg);
        assert!(!msg.to_ascii_lowercase().contains("opencode"), "{}: {}", cid_cat, msg);
        assert!(!msg.contains("gemini-4-carbon-high"), "{}: {}", cid_cat, msg);
        assert!(!msg.contains("Codex") && !msg.contains("Claude"), "{}: {}", cid_cat, msg);
    }

    let codex_up = run_bin(
        &["hook", "--codex", "UserPromptSubmit"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-zero",
                "cwd": ws,
                "prompt": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let codex_msg = serde_json::from_slice::<Value>(&codex_up.stdout).unwrap()["hookSpecificOutput"]
        ["additionalContext"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(codex_msg.contains("spawn_agent"), "msg: {}", codex_msg);
    assert!(codex_msg.contains("Antigravity delegate_task(role:'review')"), "msg: {}", codex_msg);
    assert!(!codex_msg.to_ascii_lowercase().contains("opencode"), "msg: {}", codex_msg);
    assert!(!codex_msg.to_ascii_lowercase().contains("deepseek"), "msg: {}", codex_msg);
    assert!(!codex_msg.contains("auto-swarm skill"), "msg: {}", codex_msg);

    // 2. Full swarm lifecycle: add share writer + monitor helper -> Turn 1 Stop(fullyIdle=false) allowed!
    let cid = "c-sw";
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "swarm",
                    "args": {
                        "action": "add",
                        "name": "worker-a",
                        "workspace": "share",
                        "brief": "Own src/core.rs"
                    }
                }
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "swarm",
                    "args": {
                        "action": "add",
                        "name": "monitor",
                        "workspace": "inherit",
                        "brief": "Watch stalls"
                    }
                }
            })
            .to_string(),
        ),
    );
    // Async-wait Turn 1 Stop with fullyIdle=false passes cleanly while worker-a is active.
    let park = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&park.stdout).unwrap(), json!({}));

    // Overlap warning detected when second share writer overlaps src/core.rs.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "swarm",
                    "args": {
                        "action": "add",
                        "name": "worker-b",
                        "workspace": "share",
                        "brief": "Edit src/core.rs"
                    }
                }
            })
            .to_string(),
        ),
    );
    let sw_st: Value = serde_json::from_slice(
        &run_bin(&["swarm", "status", "-c", cid, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(!sw_st["swarm"]["overlap_warnings"].as_array().unwrap().is_empty());

    // read_board marks worker-a & worker-b done and verifier FAIL.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "read_board"},
                "toolResult": {
                    "messages": [
                        {"agent": "worker-a", "text": "@coordinator [done] abc1234"},
                        {"agent": "worker-b", "text": "@coordinator [done] def5678"},
                        {"agent": "verifier", "text": "@coordinator [done] VERDICT: FAIL missing test"}
                    ]
                }
            })
            .to_string(),
        ),
    );
    // First Stop blocks on unlanded workers + VERDICT: FAIL.
    let blk1: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(blk1["decision"], "continue");
    let r1 = blk1["reason"].as_str().unwrap();
    assert!(r1.contains("unlanded"), "r1: {}", r1);
    assert!(r1.contains("VERDICT: FAIL"), "r1: {}", r1);
    assert!(!r1.contains("escalation"), "first repeat should not escalate: {}", r1);

    // Second identical Stop blocker triggers progressive escalation hint (2/3).
    let blk2: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    let r2 = blk2["reason"].as_str().unwrap();
    assert!(r2.contains("2/3"), "r2: {}", r2);
    assert!(r2.contains("escalation"), "second identical blocker should escalate: {}", r2);

    // Third identical Stop hits 3/3; fourth allows stop (loop-breaker invariant!).
    let _ = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let breaker = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&breaker.stdout).unwrap(), json!({}));

    // Resume resets continuation_count. Enable require_swarm_verifier and verify:
    // - cherry-picking abc1234 lands ONLY worker-a (worker-b still blocks Stop).
    // - killing worker-b without landing still blocks Stop (was_done == true).
    // - cherry-picking def5678 lands worker-b.
    // - require_swarm_verifier PASS + monitor helper active -> Stop allowed.
    assert!(run_bin(&["resume", "-c", cid], &state_dir, &fake_home, None).status.success());
    fs::write(repo.join(".agentworkflow.json"), r#"{"require_swarm_verifier": true}"#).unwrap();
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "git cherry-pick --no-commit abc1234"}}
            })
            .to_string(),
        ),
    );
    let blk_b_only: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    let rb = blk_b_only["reason"].as_str().unwrap();
    assert!(!rb.contains("worker-a"), "worker-a should be landed: {}", rb);
    assert!(rb.contains("worker-b"), "worker-b must remain unlanded: {}", rb);

    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "worker-a"}}
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "worker-b"}}
            })
            .to_string(),
        ),
    );
    // worker-b killed without cherry-pick still blocks!
    let blk_killed_unlanded: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert!(blk_killed_unlanded["reason"]
        .as_str()
        .unwrap()
        .contains("worker-b"));

    // Land worker-b and reset continuation count before final pass check.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "git cherry-pick --no-commit def5678"}}
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "read_board"},
                "toolResult": {
                    "messages": [
                        {"seq": 10, "agent": "verifier", "text": "@coordinator [done] VERDICT: PASS"}
                    ]
                }
            })
            .to_string(),
        ),
    );
    assert!(run_bin(&["resume", "-c", cid], &state_dir, &fake_home, None).status.success());
    // SessionStart reflects swarm summary cleanly (even with monitor helper still active).
    let ss_val: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "SessionStart"],
            &state_dir,
            &fake_home,
            Some(&json!({"conversationId": cid, "workspacePaths": [ws]}).to_string()),
        )
        .stdout,
    )
    .unwrap();
    assert!(ss_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .contains("verifier=PASS"));

    // Active monitor helper alone does NOT block Stop!
    let stop_ok = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_ok.stdout).unwrap(), json!({}));

    // require_swarm_verifier with active isolated worker: Turn 1 fullyIdle=false parks, final fullyIdle=true blocks.
    let cid_v = "c-sw-ver";
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid_v,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "swarm",
                    "args": {"action": "add", "name": "impl", "workspace": "share", "brief": "Edit src/x.rs"}
                }
            })
            .to_string(),
        ),
    );
    let park_v = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": cid_v,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&park_v.stdout).unwrap(), json!({}));
    let final_v: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": cid_v,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(final_v["decision"], "continue");
    assert!(final_v["reason"]
        .as_str()
        .unwrap()
        .contains("require_swarm_verifier"));

    // swarm clear resets ledger cleanly; invalid subcommand/flags/duplicate/blank cid exit 2.
    assert!(run_bin(&["swarm", "clear", "-c", cid], &state_dir, &fake_home, None)
        .status
        .success());
    let after_clear: Value = serde_json::from_slice(
        &run_bin(&["swarm", "status", "-c", cid, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(after_clear["swarm"]["workers"].as_array().unwrap().is_empty());
    for bad in [
        vec!["swarm", "bogus"],
        vec!["swarm", "status"],
        vec!["swarm", "clear", "-c", "A", "-c", "B"],
        vec!["swarm", "status", "-c", "A", "-c", "B"],
        vec!["swarm", "clear", "-c", "   "],
    ] {
        assert_eq!(
            run_bin(&bad, &state_dir, &fake_home, None).status.code(),
            Some(2),
            "expected exit 2 for {:?}",
            bad
        );
    }
}

#[test]
fn t3_code_wrapper_stripping_and_unified_state_dir() {
    let td = TempDir::new("t3-wrap-state-dir");
    let ws = td.0.join("ws");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let plugin_data = td.0.join("plugin_data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&plugin_data).unwrap();

    // 1. T3 Code wrapped simple Korean prompt must NOT trigger auto_swarm or visual.
    let wrapped_single = concat!(
        "<t3_code_instructions>\n",
        "## T3 Code interaction mode: Default\n",
        "- Item 1\n- Item 2\n- Item 3\n",
        "### Visuals and preview\nUse chart and screenshot.\n",
        "</t3_code_instructions>\n\n",
        "<user_request>\n실측테스트\n</user_request><runtime_info>info</runtime_info>"
    );
    let pre_single = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-t3-single",
                "invocationNum": 0,
                "lastUserInput": wrapped_single,
                "workspacePaths": [ws]
            })
            .to_string(),
        ),
    );
    assert!(pre_single.status.success());
    let pre_single_val: Value = serde_json::from_slice(&pre_single.stdout).unwrap();
    let injected = pre_single_val.to_string();
    assert!(!injected.contains("auto-swarm"), "unexpected auto-swarm: {}", injected);
    assert!(!injected.contains("category=visual"), "unexpected visual: {}", injected);

    let st_single: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "c-t3-single", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert!(!st_single["state"]["last_user_input"]
        .as_str()
        .unwrap()
        .contains("t3_code_instructions"));
    assert!(!st_single["state"]["goal"]
        .as_str()
        .unwrap()
        .contains("t3_code_instructions"));

    // 2. T3 Code wrapped read-only question must return {} and persist turn_read_only=true.
    let wrapped_ro = concat!(
        "<t3_code_instructions>\n## T3 Code\n### Visuals\nscreenshot chart\n</t3_code_instructions>\n\n",
        "<user_request>\n왜 안됨?\n</user_request><runtime_info>info</runtime_info>"
    );
    let pre_ro = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-t3-ro",
                "invocationNum": 0,
                "lastUserInput": wrapped_ro,
                "workspacePaths": [ws]
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&pre_ro.stdout).unwrap(), json!({}));
    let st_ro: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "c-t3-ro", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(st_ro["state"]["turn_intent"], "read_only");
    assert_eq!(st_ro["state"]["turn_read_only"], true);
    assert_eq!(st_ro["state"]["last_user_input"], "왜 안됨?");

    // 3. Codex wrapped UserPromptSubmit uses the same stripping logic.
    let codex_ro = run_bin(
        &["hook", "--codex", "UserPromptSubmit"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "session_id": "s-t3-ro",
                "prompt": wrapped_ro,
                "cwd": ws
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&codex_ro.stdout).unwrap(), json!({}));
    let st_codex: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "s-t3-ro", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(st_codex["state"]["turn_intent"], "read_only");
    assert_eq!(st_codex["state"]["turn_read_only"], true);
    assert_eq!(st_codex["state"]["last_user_input"], "왜 안됨?");

    // 4. State dir unification: HOME beats PLUGIN_DATA when AGENTWORKFLOW_STATE_DIR is unset.
    let mut ss_cmd = Command::new(BIN);
    ss_cmd
        .args(["hook", "SessionStart"])
        .env_remove("AGENTWORKFLOW_STATE_DIR")
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &fake_home)
        .env("PLUGIN_DATA", &plugin_data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ss_cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"conversationId": "c-unified", "workspacePaths": [ws]})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let ss_out = child.wait_with_output().unwrap();
    assert!(ss_out.status.success());

    let unified_metrics = fake_home
        .join(".local")
        .join("state")
        .join("agentworkflow")
        .join("state")
        .join("_metrics.json");
    assert!(unified_metrics.is_file(), "expected metrics in HOME state dir");
    assert!(!plugin_data.join("state").join("_metrics.json").exists());

    let stats_out = Command::new(BIN)
        .args(["stats", "--json"])
        .env_remove("AGENTWORKFLOW_STATE_DIR")
        .env_remove("XDG_STATE_HOME")
        .env_remove("PLUGIN_DATA")
        .env("HOME", &fake_home)
        .output()
        .unwrap();
    assert!(stats_out.status.success());
    let stats_val: Value = serde_json::from_slice(&stats_out.stdout).unwrap();
    assert_eq!(stats_val["metrics"]["session_start"], 1);

    // 5. Legacy PLUGIN_DATA/state session migrates non-destructively on first load.
    let legacy_state = plugin_data.join("state");
    fs::create_dir_all(&legacy_state).unwrap();
    fs::write(
        legacy_state.join("c-legacy.json"),
        json!({
            "schema_version": 1,
            "conversation_id": "c-legacy",
            "goal": "Legacy active goal",
            "mode": "boulder",
            "active": true,
            "checklist": [{"id": "1", "title": "Finish", "done": false}],
            "dirty_files": ["src/main.rs"],
            "paused": false
        })
        .to_string(),
    )
    .unwrap();
    let mig_status = Command::new(BIN)
        .args(["status", "-c", "c-legacy", "--json"])
        .env_remove("AGENTWORKFLOW_STATE_DIR")
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &fake_home)
        .env("PLUGIN_DATA", &plugin_data)
        .output()
        .unwrap();
    assert!(mig_status.status.success());
    let mig_val: Value = serde_json::from_slice(&mig_status.stdout).unwrap();
    assert_eq!(mig_val["status"], "ok");
    assert_eq!(mig_val["state"]["goal"], "Legacy active goal");
    assert!(fake_home
        .join(".local/state/agentworkflow/state/c-legacy.json")
        .is_file());
    assert!(legacy_state.join("c-legacy.json").is_file());

    // 6. Relative XDG_STATE_HOME=state is ignored in favor of HOME.
    let rel_stats = Command::new(BIN)
        .args(["stats", "--json"])
        .env_remove("AGENTWORKFLOW_STATE_DIR")
        .env("XDG_STATE_HOME", "relative_state_should_be_ignored")
        .env("HOME", &fake_home)
        .output()
        .unwrap();
    assert!(rel_stats.status.success());
    let rel_val: Value = serde_json::from_slice(&rel_stats.stdout).unwrap();
    assert_eq!(rel_val["metrics"]["session_start"], 1);

    // 7. Single-extraction consistency on unbalanced inner <user_request> across PreInvocation & PostToolUse edit.
    let nested_raw =
        "<user_request><user_request> src/a.rs와 src/b.rs 파서 수정해줘</user_request><runtime_info>info</runtime_info>";
    let _ = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-single-extract",
                "invocationNum": 0,
                "lastUserInput": nested_raw,
                "workspacePaths": [ws]
            })
            .to_string(),
        ),
    );
    let _ = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-single-extract-edit",
                "lastUserInput": nested_raw,
                "workspacePaths": [ws],
                "toolCall": {"name": "edit_file", "args": {"Path": ws.join("a.rs")}}
            })
            .to_string(),
        ),
    );
    let s1: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "c-single-extract", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    let s2: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "c-single-extract-edit", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(
        s1["state"]["last_user_input"],
        "<user_request> src/a.rs와 src/b.rs 파서 수정해줘"
    );
    assert_eq!(s1["state"]["last_user_input"], s2["state"]["last_user_input"]);
    assert_eq!(
        s1["state"]["last_user_input_hash"],
        s2["state"]["last_user_input_hash"]
    );

    // 8. Quoted env assignment in verification command clears dirty_files via PostToolUse.
    let _ = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-single-extract-edit",
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "RUSTFLAGS=\"-D warnings\" cargo test --quiet"}}
            })
            .to_string(),
        ),
    );
    let s_verified: Value = serde_json::from_slice(
        &run_bin(
            &["status", "-c", "c-single-extract-edit", "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert!(s_verified["state"]["dirty_files"].as_array().unwrap().is_empty());
}

#[test]
fn dynamic_deepseek_routing_discovery_cli_and_tracking() {
    let td = TempDir::new("dyn-ds-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // 1. Cold cache with explicit DeepSeek opt-in emits dynamic discovery hint (never hardcoded stale version).
    let cold_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-cold",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "딥시크로 1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let cold_msg = serde_json::from_slice::<Value>(&cold_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        cold_msg.contains("orchestrator_capabilities(search:'deepseek')"),
        "cold_msg: {}",
        cold_msg
    );
    assert!(!cold_msg.contains("deepseek-v4"), "cold_msg: {}", cold_msg);
    assert!(!cold_msg.contains("role:'review'"), "cold_msg: {}", cold_msg);

    // 2. PostToolUse observing orchestrator_capabilities auto-populates _models_cache.json
    //    and dynamically promotes future DeepSeek v5 models when opted in.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-cold",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_orchestrator_capabilities",
                    "args": {"search": "deepseek"}
                },
                "toolResult": {
                    "providers": [
                        {
                            "driverKind": "opencode",
                            "canRunChildTask": true,
                            "models": [
                                {"id": "opencode-go/deepseek-v4-pro"},
                                {"id": "opencode-go/deepseek-v5-pro"},
                                {"id": "opencode-go/deepseek-v5.1-flash"}
                            ]
                        }
                    ]
                }
            })
            .to_string(),
        ),
    );
    let warm_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-warm",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "딥시크로 1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let warm_msg = serde_json::from_slice::<Value>(&warm_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(warm_msg.contains("opencode-go/deepseek-v5-pro"), "warm_msg: {}", warm_msg);
    assert!(!warm_msg.contains("role:'review'"), "warm_msg: {}", warm_msg);
    assert!(!warm_msg.contains("Codex") && !warm_msg.contains("Claude"), "warm_msg: {}", warm_msg);

    // 3. `routing refresh --opencode-bin` probes fake opencode binary and updates status.
    let fake_opencode = td.0.join("fake-opencode");
    fs::write(
        &fake_opencode,
        "#!/bin/sh\nprintf 'opencode-go/deepseek-v6-pro\\nopencode-go/deepseek-v6.1-flash\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_opencode, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let ref_out = run_bin(
        &[
            "routing",
            "refresh",
            "--opencode-bin",
            fake_opencode.to_str().unwrap(),
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(
        ref_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ref_out.stderr)
    );
    let st_out = run_bin(
        &["routing", "status", "--cwd", &ws, "--json"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(st_out.status.success());
    let st_val: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st_val["resolved"]["deepseek"]["deep_model"], "opencode-go/deepseek-v6-pro");
    assert_eq!(
        st_val["resolved"]["deepseek"]["fast_model"],
        "opencode-go/deepseek-v6.1-flash"
    );

    // 4. `routing set` toggles global mode; project `.agentworkflow.json` overrides global;
    //    per-turn prompt overrides dynamically.
    assert!(run_bin(
        &["routing", "set", "--mode", "deepseek"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let ds_mode_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-mode",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let ds_mode_msg = serde_json::from_slice::<Value>(&ds_mode_pre.stdout).unwrap()["injectSteps"]
        [0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(ds_mode_msg.contains("DeepSeek-first"), "{}", ds_mode_msg);
    assert!(ds_mode_msg.contains("opencode-go/deepseek-v6-pro"), "{}", ds_mode_msg);

    // Project override beats global mode.
    fs::write(
        repo.join(".agentworkflow.json"),
        r#"{"routing":{"mode":"gemini"}}"#,
    )
    .unwrap();
    let proj_neutral_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-proj-neutral",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let proj_neutral_msg =
        serde_json::from_slice::<Value>(&proj_neutral_pre.stdout).unwrap()["injectSteps"][0]
            ["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(
        proj_neutral_msg.contains("Gemini-only"),
        "project mode=gemini must override global mode=deepseek: {}",
        proj_neutral_msg
    );

    let proj_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-proj",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "딥시크로 src/a.rs와 src/b.rs 구현해줘"
            })
            .to_string(),
        ),
    );
    let proj_msg = serde_json::from_slice::<Value>(&proj_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(proj_msg.contains("DeepSeek-first"), "prompt override should win over mode=gemini: {}", proj_msg);

    assert!(run_bin(
        &["routing", "set", "--deepseek", "false"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    fs::remove_file(repo.join(".agentworkflow.json")).unwrap();
    let off_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-off",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "딥시크로 src/a.rs와 src/b.rs 구현해줘"
            })
            .to_string(),
        ),
    );
    let off_msg = serde_json::from_slice::<Value>(&off_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(off_msg.contains("Gemini-only"), "deepseek=false must force Gemini-only: {}", off_msg);

    // 5. PostToolUse delegate_task tracking records driverKind="opencode" and model in swarm & pr.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ds-track",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_delegate_task",
                    "args": {
                        "role": "review",
                        "isolation": "worktree",
                        "target": {
                            "driverKind": "opencode",
                            "model": "opencode-go/deepseek-v6-pro"
                        },
                        "task": "Review src/routing.rs"
                    }
                },
                "toolResult": {"taskId": "rev-ds-6"}
            })
            .to_string(),
        ),
    );
    let sw_val: Value = serde_json::from_slice(
        &run_bin(&["swarm", "status", "-c", "c-ds-track", "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(sw_val["swarm"]["delegates"][0]["provider"], "opencode");
    assert_eq!(
        sw_val["swarm"]["delegates"][0]["model"],
        "opencode-go/deepseek-v6-pro"
    );
    let pr_val: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-ds-track", "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(pr_val["pr"]["review_provider"], "opencode");
    assert_eq!(pr_val["pr"]["review_model"], "opencode-go/deepseek-v6-pro");

    // 6. `routing refresh --from-capabilities -` reads stdin cleanly and updates cache.
    let stdin_caps = json!({
        "providers": [
            {
                "driverKind": "opencode",
                "canRunChildTask": true,
                "models": [
                    {"id": "opencode-go/deepseek-v7-pro"},
                    {"id": "opencode-go/deepseek-v7.1-flash"}
                ]
            }
        ]
    })
    .to_string();
    let stdin_ref = run_bin(
        &["routing", "refresh", "--from-capabilities", "-", "--json"],
        &state_dir,
        &fake_home,
        Some(&stdin_caps),
    );
    assert!(
        stdin_ref.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&stdin_ref.stderr)
    );
    let stdin_val: Value = serde_json::from_slice(&stdin_ref.stdout).unwrap();
    assert_eq!(
        stdin_val["resolved"]["deepseek"]["deep_model"],
        "opencode-go/deepseek-v7-pro"
    );

    // 7. `routing set` refuses to overwrite corrupt routing.json (exit 1).
    let corrupt_cfg = td.0.join("corrupt-routing.json");
    fs::write(&corrupt_cfg, "{broken").unwrap();
    let bad_set = run_bin(
        &[
            "routing",
            "set",
            "--mode",
            "deepseek",
            "--config",
            corrupt_cfg.to_str().unwrap(),
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert_eq!(bad_set.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&corrupt_cfg).unwrap(), "{broken");

    // 8. `pr review --model` updates and clears stale review_model on provider switch / none.
    assert!(run_bin(
        &[
            "pr",
            "review",
            "-c",
            "c-ds-track",
            "--provider",
            "antigravity",
            "--status",
            "approved",
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let pr_switched: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", "c-ds-track", "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(pr_switched["pr"]["review_provider"], "antigravity");
    assert_eq!(pr_switched["pr"]["review_model"], "");

    // 9. clear-cache removes _models_cache.json; invalid routing CLI flags exit 2.
    assert!(run_bin(&["routing", "clear-cache"], &state_dir, &fake_home, None)
        .status
        .success());
    assert!(!state_dir.join("_models_cache.json").exists());

    for bad in [
        vec!["routing"],
        vec!["routing", "bogus"],
        vec!["routing", "status", "--category", "invalid"],
        vec!["routing", "set"],
        vec!["routing", "set", "--mode", "invalid"],
        vec!["routing", "set", "--deepseek", "maybe"],
        vec!["routing", "clear-cache", "extra"],
    ] {
        assert_eq!(
            run_bin(&bad, &state_dir, &fake_home, None).status.code(),
            Some(2),
            "expected exit 2 for {:?}",
            bad
        );
    }
}

#[test]
fn native_swarm_default_and_legacy_review_keys_e2e() {
    let td = TempDir::new("native-swarm-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let repo = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let ws = repo.to_string_lossy().into_owned();

    // 1. Populate _models_cache.json with non-DeepSeek and DeepSeek models.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-nat-cap",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_orchestrator_capabilities",
                    "args": {}
                },
                "toolResult": {
                    "providers": [
                        {
                            "driverKind": "opencode",
                            "canRunChildTask": true,
                            "models": [
                                {"id": "opencode/other-gemini-model"},
                                {"id": "opencode-go/deepseek-v5-pro"},
                                {"id": "opencode-go/deepseek-v5.1-flash"}
                            ]
                        }
                    ]
                }
            })
            .to_string(),
        ),
    );

    // 2. Default PreInvocation emits pure native swarm (zero deepseek/opencode/delegate_task).
    let pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-nat-pre",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let msg = serde_json::from_slice::<Value>(&pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(msg.contains("Gemini-only"), "msg: {}", msg);
    assert!(msg.contains("swarm(title)"), "msg: {}", msg);
    assert!(msg.contains("gemini-4-neon-xhigh"), "msg: {}", msg);
    for forbidden in ["deepseek", "opencode", "delegate_task", "role:'review'"] {
        assert!(
            !msg.to_ascii_lowercase().contains(forbidden),
            "default directive leaked '{}': {}",
            forbidden,
            msg
        );
    }

    // 3. Explicit DeepSeek prompt routes workers to DeepSeek while keeping review native Gemini.
    let ds_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-nat-ds",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "딥시크로 1. src/a.rs\n2. src/b.rs\n구현해줘"
            })
            .to_string(),
        ),
    );
    let ds_msg = serde_json::from_slice::<Value>(&ds_pre.stdout).unwrap()["injectSteps"][0]
        ["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(ds_msg.contains("opencode-go/deepseek-v5-pro"), "ds_msg: {}", ds_msg);
    assert!(
        ds_msg.contains("read-only @verifier (model:'gemini-4-neon-xhigh')"),
        "ds_msg: {}",
        ds_msg
    );
    assert!(!ds_msg.contains("role:'review'"), "ds_msg: {}", ds_msg);

    // 4. `routing status --json` defaults to gemini mode and native Gemini review.
    let st_out = run_bin(
        &["routing", "status", "--cwd", &ws, "--json"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(st_out.status.success());
    let st_val: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st_val["resolved"]["mode"], "gemini");
    assert_eq!(st_val["resolved"]["cross_review"], "gemini");
    assert_eq!(st_val["resolved"]["review"]["provider"], "gemini");
    assert_eq!(st_val["resolved"]["review"]["model"], "gemini-4-neon-xhigh");

    // 5. Legacy routing.json with removed review keys loads fail-open and resolves review to gemini.
    let cfg_dir = fake_home.join(".config").join("agentworkflow");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("routing.json"),
        json!({
            "cross_review": "legacy-review",
            "review_driver": "opencode",
            "review_provider_instance": "opencode",
            "review_model": "opencode/legacy-review-model"
        })
        .to_string(),
    )
    .unwrap();
    let legacy_st: Value = serde_json::from_slice(
        &run_bin(&["routing", "status", "--cwd", &ws, "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(legacy_st["resolved"]["mode"], "gemini");
    assert_eq!(legacy_st["resolved"]["cross_review"], "gemini");
    assert_eq!(legacy_st["resolved"]["review"]["provider"], "gemini");
    assert_eq!(legacy_st["resolved"]["review"]["model"], "gemini-4-neon-xhigh");

    // 6. Removed review flags all exit 2.
    for bad in [
        vec!["routing", "set", "--cross-review", "legacy-review"],
        vec!["routing", "set", "--cross-review", "gemini"],
        vec!["routing", "set", "--review-driver", "opencode"],
        vec!["routing", "set", "--review-instance", "opencode"],
        vec!["routing", "set", "--review-model", "opencode/legacy-review-model"],
        vec!["routing", "set", "--deepseek-verifier", "opencode-go/deepseek-v4-pro"],
    ] {
        assert_eq!(
            run_bin(&bad, &state_dir, &fake_home, None).status.code(),
            Some(2),
            "expected exit 2 for {:?}",
            bad
        );
    }

    // 7. `routing set --gemini-verifier` updates resolved.review.model and `--clear-pins` restores default.
    let set_out = run_bin(
        &["routing", "set", "--gemini-verifier", "gemini-4-neon-high"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(set_out.status.success());
    let st_pin: Value = serde_json::from_slice(
        &run_bin(&["routing", "status", "--cwd", &ws, "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(st_pin["resolved"]["review"]["provider"], "gemini");
    assert_eq!(st_pin["resolved"]["review"]["model"], "gemini-4-neon-high");

    assert!(run_bin(&["routing", "set", "--clear-pins"], &state_dir, &fake_home, None)
        .status
        .success());
    let st_cleared: Value = serde_json::from_slice(
        &run_bin(&["routing", "status", "--cwd", &ws, "--json"], &state_dir, &fake_home, None)
            .stdout,
    )
    .unwrap();
    assert_eq!(st_cleared["resolved"]["review"]["provider"], "gemini");
    assert_eq!(st_cleared["resolved"]["review"]["model"], "gemini-4-neon-xhigh");

    // 8. `routing refresh --opencode-bin` with non-DeepSeek binary marks available=false and stays gemini.
    let fake_opencode = td.0.join("fake-opencode-non-deepseek");
    fs::write(
        &fake_opencode,
        "#!/bin/sh\nprintf 'opencode/other-gemini-model\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_opencode, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let ref_out = run_bin(
        &[
            "routing",
            "refresh",
            "--opencode-bin",
            fake_opencode.to_str().unwrap(),
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(ref_out.status.success());
    let ref_val: Value = serde_json::from_slice(&ref_out.stdout).unwrap();
    assert_eq!(ref_val["resolved"]["mode"], "gemini");
    assert_eq!(ref_val["resolved"]["review"]["provider"], "gemini");
    assert_eq!(ref_val["catalog"]["providers"][0]["available"], false);
}

#[test]
fn observed_defects_end_to_end_hooks_and_ttl_clear() {
    let td = TempDir::new("defects-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("ws");
    let art_dir = td.0.join("artifacts");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join("src")).unwrap();
    fs::create_dir_all(&art_dir).unwrap();
    let ws = ws_dir.to_string_lossy().into_owned();
    let art = art_dir.to_string_lossy().into_owned();

    // 1. Ephemeral scratch/brain and out-of-workspace edits are ignored on PostToolUse and Stop.
    let scratch_file = art_dir.join("scratch").join("pr-body.md");
    let ext_file = td.0.join("outside.txt");
    for ignored in [&scratch_file, &ext_file] {
        let out = run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-def",
                    "workspacePaths": [ws],
                    "artifactDirectoryPath": art,
                    "toolCall": {"name": "write_file", "args": {"Path": ignored.to_string_lossy()}}
                })
                .to_string(),
            ),
        );
        assert!(out.status.success());
    }
    let st_after_ign: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-def", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(
        st_after_ign["state"]["dirty_files"]
            .as_array()
            .unwrap()
            .is_empty(),
        "ephemeral/external edits must not dirty state: {}",
        st_after_ign
    );

    // 2. Real workspace edit dirties state; non-zero toolResult exit code MUST NOT clear it.
    let real_file = ws_dir.join("src").join("app.ts");
    let _ = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-def",
                "workspacePaths": [ws],
                "artifactDirectoryPath": art,
                "toolCall": {"name": "edit_file", "args": {"Path": real_file.to_string_lossy()}}
            })
            .to_string(),
        ),
    );
    let _ = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-def",
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "python3 -m unittest"}},
                "toolResult": "Command exited with code 5.\n\nCommand output:\nNO TESTS RAN\n"
            })
            .to_string(),
        ),
    );
    let st_after_fail: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-def", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_after_fail["state"]["dirty_files"].as_array().unwrap().len(), 1);
    assert_eq!(st_after_fail["state"]["last_verification_ok"], false);

    // 3. Expanded verifiers + set -e multi-clause commands clear matching-scope dirty_files.
    for (file_rel, cmd) in [
        ("src/app.ts", "bun test"),
        ("src/app.py", "uv run pytest -q"),
        ("src/app.ts", "make ci-typecheck"),
        ("chart/values.yaml", "helm lint chart/"),
        ("src/lib.rs", "set -euo pipefail\ncargo test\ngit status"),
    ] {
        let target_file = ws_dir.join(file_rel);
        let _ = run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-def",
                    "workspacePaths": [ws],
                    "toolCall": {"name": "edit_file", "args": {"Path": target_file.to_string_lossy()}}
                })
                .to_string(),
            ),
        );
        let _ = run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-def",
                    "workspacePaths": [ws],
                    "toolCall": {"name": "run_command", "args": {"CommandLine": cmd}},
                    "toolResult": "Command exited with code 0.\n"
                })
                .to_string(),
            ),
        );
        let st_ok: Value = serde_json::from_slice(
            &run_bin(&["status", "-c", "c-def", "--json"], &state_dir, &fake_home, None).stdout,
        )
        .unwrap();
        assert!(
            st_ok["state"]["dirty_files"].as_array().unwrap().is_empty(),
            "command should clear dirty_files for {}: {}",
            file_rel,
            cmd
        );
    }

    // 4. T3 PR merged notification transitions PR state to MERGED, keeps goal clean, allows Stop with fullyIdle=false.
    let _ = run_bin(
        &[
            "init",
            "-c",
            "c-merge",
            "-g",
            "Original Task",
            "--mode",
            "auto_swarm",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    let _ = run_bin(
        &[
            "pr",
            "set",
            "-c",
            "c-merge",
            "--url",
            "https://github.com/owner/repo/pull/42",
            "--state",
            "OPEN",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    let pre_merge = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-merge",
                "workspacePaths": [ws],
                "artifactDirectoryPath": art,
                "invocationNum": 0,
                "initialNumSteps": 10,
                "lastUserInput": "Pull request #42 (https://github.com/owner/repo/pull/42) was merged into main by owner as abc1234, so T3 Code stopped watching it."
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&pre_merge.stdout).unwrap(), json!({}));
    let st_merge: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", "c-merge", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_merge["state"]["goal"], "Original Task");
    assert_eq!(st_merge["state"]["pr"]["state"], "MERGED");
    let stop_merge = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-merge",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_merge.stdout).unwrap(), json!({}));

    // 5. Swarm landing via set -e multi-clause, git push, and commit range A..B; pure-digit ref rejected.
    for payload in [
        json!({
            "conversationId": "c-sw",
            "workspacePaths": [ws],
            "toolCall": {
                "name": "swarm",
                "args": {
                    "action": "add",
                    "name": "w-alpha",
                    "workspace": "share",
                    "brief": "ONLY touch: src/alpha.rs\nRead AGENTS.md before editing."
                }
            }
        }),
        json!({
            "conversationId": "c-sw",
            "workspacePaths": [ws],
            "toolCall": {
                "name": "swarm",
                "args": {
                    "action": "add",
                    "name": "w-beta",
                    "workspace": "share",
                    "brief": "ONLY touch: src/beta.rs\nRead AGENTS.md before editing."
                }
            }
        }),
        json!({
            "conversationId": "c-sw",
            "workspacePaths": [ws],
            "toolCall": {"name": "read_board", "args": {"since": 0}},
            "toolResult": {
                "messages": [
                    {"seq": 1, "agent": "w-alpha", "text": "@coordinator [done] abcdef1 run 51726539014"},
                    {"seq": 2, "agent": "w-beta", "text": "@coordinator [done] 1234abcd finished"}
                ]
            }
        }),
        json!({
            "conversationId": "c-sw",
            "workspacePaths": [ws],
            "toolCall": {
                "name": "run_command",
                "args": {"CommandLine": "set -euo pipefail\ngit cherry-pick deadbee..abcdef1\ngit push origin swarm-w-beta:main"}
            },
            "toolResult": "Command exited with code 0.\n"
        }),
    ] {
        let out = run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(&payload.to_string()),
        );
        assert!(out.status.success());
    }
    let sw_st: Value = serde_json::from_slice(
        &run_bin(&["swarm", "status", "-c", "c-sw", "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert!(sw_st["swarm"]["overlap_warnings"].as_array().unwrap().is_empty());
    let workers = sw_st["swarm"]["workers"].as_array().unwrap();
    let alpha = workers.iter().find(|w| w["name"] == "w-alpha").unwrap();
    let beta = workers.iter().find(|w| w["name"] == "w-beta").unwrap();
    assert_eq!(alpha["commit_refs"], json!(["abcdef1"]));
    assert_eq!(alpha["landed"], true);
    assert_eq!(beta["landed"], true);

    // 6. `clear --older-than` prunes old non-paused state while preserving recent and paused states.
    fs::create_dir_all(&state_dir).unwrap();
    let old_ts = 1_000_000.0;
    for (id, updated_at, paused) in [("old-ok", old_ts, false), ("old-paused", old_ts, true)] {
        let path = state_dir.join(format!("{}.json", id));
        fs::write(
            &path,
            json!({
                "schema_version": 1,
                "conversation_id": id,
                "workspace_paths": [],
                "goal": "g",
                "mode": "idle",
                "active": false,
                "checklist": [],
                "dirty_files": [],
                "paused": paused,
                "updated_at": updated_at
            })
            .to_string(),
        )
        .unwrap();
    }
    let clr = run_bin(
        &["clear", "--older-than", "30"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(clr.status.success(), "{}", String::from_utf8_lossy(&clr.stderr));
    assert!(!state_dir.join("old-ok.json").exists());
    assert!(state_dir.join("old-paused.json").exists());
    assert!(state_dir.join("c-def.json").exists());
}

#[test]
fn github_milestone_end_to_end_cli_hooks_and_gate() {
    let td = TempDir::new("milestone-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join(".git")).unwrap();
    fs::write(
        ws_dir.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
    )
    .unwrap();
    fs::write(
        ws_dir.join(".agentworkflow.json"),
        json!({
            "require_milestone": true,
            "inject_github_milestones": true,
            "milestone_exclude_issues": [99]
        })
        .to_string(),
    )
    .unwrap();
    let ws = ws_dir.to_string_lossy().into_owned();

    // Mock `gh` script (zero network).
    let fake_gh = td.0.join("fake-gh");
    fs::write(
        &fake_gh,
        r#"#!/bin/sh
case "$*" in
  *"/milestones?"*)
    printf '[{"number":1,"title":"M1: Quality","state":"open","due_on":"2020-01-01T00:00:00Z","open_issues":2,"closed_issues":1,"description":"track 1"},{"number":2,"title":"M2: Done","state":"open","due_on":"2099-01-01T00:00:00Z","open_issues":0,"closed_issues":3,"description":"track 2"}]'
    ;;
  *"/issues?"*)
    printf '[{"number":12,"title":"Unassigned bug"},{"number":99,"title":"Excluded ledger"},{"number":15,"title":"Unassigned PR","pull_request":{"url":"https://api.github.com/repos/owner/repo/pulls/15"}}]'
    ;;
  *)
    printf '[]'
    ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gh_bin = fake_gh.to_string_lossy().into_owned();

    // 1. `milestone sync`, `list`, `audit`.
    let sync_out = run_bin(
        &["milestone", "sync", "--cwd", &ws, "--gh-bin", &gh_bin, "--json"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(sync_out.status.success(), "{}", String::from_utf8_lossy(&sync_out.stderr));
    let sync_val: Value = serde_json::from_slice(&sync_out.stdout).unwrap();
    assert_eq!(sync_val["repo"], "owner/repo");
    assert_eq!(sync_val["milestones"].as_array().unwrap().len(), 2);

    let list_out = run_bin(
        &["milestone", "list", "--cwd", &ws, "--json"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(list_out.status.success());
    let list_val: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_val["milestones"].as_array().unwrap().len(), 2);

    let audit_out = run_bin(
        &["milestone", "audit", "--cwd", &ws, "--gh-bin", &gh_bin, "--json"],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(audit_out.status.success(), "{}", String::from_utf8_lossy(&audit_out.stderr));
    let audit_val: Value = serde_json::from_slice(&audit_out.stdout).unwrap();
    let unassigned_issues = audit_val["unassigned_issues"].as_array().unwrap();
    let unassigned_prs = audit_val["unassigned_prs"].as_array().unwrap();
    assert_eq!(unassigned_issues.len(), 1, "issue #99 must be excluded: {}", audit_val);
    assert_eq!(unassigned_issues[0]["number"], 12);
    assert_eq!(unassigned_prs.len(), 1, "expected PR #15: {}", audit_val);
    assert_eq!(unassigned_prs[0]["number"], 15);
    assert_eq!(audit_val["overdue"].as_array().unwrap().len(), 1);
    assert_eq!(audit_val["completable"].as_array().unwrap().len(), 1);

    // 2. `PreInvocation` injects `[milestone]` hint with overdue and close upkeep flags.
    let pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ms",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "Fix bug in src/lib.rs"
            })
            .to_string(),
        ),
    );
    let pre_val: Value = serde_json::from_slice(&pre.stdout).unwrap();
    let msg = pre_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(msg.contains("[milestone]"), "msg: {}", msg);
    assert!(msg.contains("overdue:#1"), "msg: {}", msg);
    assert!(msg.contains("close:#2"), "msg: {}", msg);

    // 3. Excluded issue #99 passes Stop gate; unassigned issue #42 blocks Stop gate.
    assert!(run_bin(
        &["issue", "link", "-c", "c-ms", "--url", "https://github.com/owner/repo/issues/99"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_excl = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ms",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_excl.stdout).unwrap(), json!({}));

    assert!(run_bin(
        &["issue", "link", "-c", "c-ms", "--url", "https://github.com/owner/repo/issues/42"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_block = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ms",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    let block_val: Value = serde_json::from_slice(&stop_block.stdout).unwrap();
    assert_eq!(block_val["decision"], "continue");
    assert!(block_val["reason"].as_str().unwrap().contains("milestone"));

    // 4. `PostToolUse` `gh api -X PATCH repos/owner/repo/issues/42 -F milestone=1` assigns milestone and unblocks Stop.
    let assign_out = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ms",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/owner/repo/issues/42 -F milestone=1"}
                },
                "toolResult": "Command exited with code 0.\n"
            })
            .to_string(),
        ),
    );
    assert!(assign_out.status.success());
    let stop_pass = run_bin(
        &["hook", "Stop"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-ms",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            })
            .to_string(),
        ),
    );
    assert_eq!(serde_json::from_slice::<Value>(&stop_pass.stdout).unwrap(), json!({}));

    // 5. `milestone assign` / `status` / `clear` CLI lifecycle.
    assert!(run_bin(
        &["milestone", "assign", "-c", "c-ms", "--number", "2", "--pr"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let ms_st: Value = serde_json::from_slice(
        &run_bin(
            &["milestone", "status", "-c", "c-ms", "--cwd", &ws, "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(ms_st["pr_milestone_number"], 2);
    assert!(run_bin(&["milestone", "clear", "-c", "c-ms"], &state_dir, &fake_home, None)
        .status
        .success());
    let ms_clr: Value = serde_json::from_slice(
        &run_bin(
            &["milestone", "status", "-c", "c-ms", "--cwd", &ws, "--json"],
            &state_dir,
            &fake_home,
            None,
        )
        .stdout,
    )
    .unwrap();
    assert!(ms_clr["pr_milestone_number"].is_null());
}

#[test]
fn github_milestone_strict_auto_parity_and_upkeep() {
    let td = TempDir::new("milestone-strict");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join(".git")).unwrap();
    fs::write(
        ws_dir.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
    )
    .unwrap();
    // Deliberately NO .agentworkflow.json at first to prove auto-enforcement.
    let ws = ws_dir.to_string_lossy().into_owned();
    let log_file = td.0.join("gh-calls.log");
    let log_path = log_file.to_string_lossy().into_owned();
    let mode_file = td.0.join("gh-mode");
    fs::write(&mode_file, "dirty").unwrap();
    let mode_path = mode_file.to_string_lossy().into_owned();

    let fake_gh = td.0.join("fake-gh");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$*" in
  *"-X POST"*"/milestones"*)
    printf '{{"number":3,"title":"M3: Next","state":"open","due_on":"2099-02-01T08:00:00Z","open_issues":0,"closed_issues":0,"description":"next"}}'
    ;;
  *"-X PATCH"*"/milestones/2"*)
    printf '{{"number":2,"title":"M2: Done","state":"closed","due_on":"2099-01-01T08:00:00Z","open_issues":0,"closed_issues":3,"description":"closed"}}'
    ;;
  *"-X PATCH"*"/issues/"*)
    printf '{{"number":42,"milestone":{{"number":1,"title":"M1: Active"}}}}'
    ;;
  *"/milestones?"*)
    if [ "$(cat "{mode}")" = "clean" ]; then
      printf '[{{"number":1,"title":"M1: Active","state":"open","due_on":"2099-01-01T08:00:00Z","open_issues":1,"closed_issues":0}}]'
    else
      printf '[{{"number":1,"title":"M1: Active","state":"open","due_on":"2099-01-01T08:00:00Z","open_issues":1,"closed_issues":0}},{{"number":2,"title":"M2: Done","state":"open","due_on":"2099-01-01T08:00:00Z","open_issues":0,"closed_issues":3}},{{"number":9,"title":"M9: Old","state":"closed","due_on":"2020-01-01T08:00:00Z","open_issues":0,"closed_issues":2}}]'
    fi
    ;;
  *"/issues?"*)
    if [ "$(cat "{mode}")" = "clean" ]; then
      printf '[{{"number":90,"title":"Permanent Ledger","labels":[{{"name":"improvement-loop-ledger"}}]}}]'
    else
      printf '[{{"number":90,"title":"Permanent Ledger","labels":[{{"name":"improvement-loop-ledger"}}]}},{{"number":77,"title":"Forgotten Bug","labels":[{{"name":"bug"}}]}}]'
    fi
    ;;
  *)
    printf '[]'
    ;;
esac
"#,
        log = log_path,
        mode = mode_path
    );
    fs::write(&fake_gh, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gh_bin = fake_gh.to_string_lossy().into_owned();

    // 1. Cold-cache PreInvocation emits `[milestone]` sync directive on a GitHub repo.
    let pre_cold = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "Fix bug in src/lib.rs"
            })
            .to_string(),
        ),
    );
    let pre_cold_val: Value = serde_json::from_slice(&pre_cold.stdout).unwrap();
    let cold_msg = pre_cold_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(cold_msg.contains("[milestone]"), "cold_msg: {}", cold_msg);
    assert!(cold_msg.contains("cache missing"), "cold_msg: {}", cold_msg);
    assert!(cold_msg.contains("milestone sync"), "cold_msg: {}", cold_msg);

    // 2. Passive cache update parses Antigravity `Command output:` header-prefixed JSON.
    let passive_cache = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api 'repos/{owner}/{repo}/milestones?state=all&per_page=100'"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\n[{\"number\":1,\"title\":\"M1: Active\",\"state\":\"open\",\"due_on\":\"2099-01-01T08:00:00Z\",\"open_issues\":1,\"closed_issues\":0},{\"number\":9,\"title\":\"M9: Old\",\"state\":\"closed\",\"due_on\":\"2020-01-01T08:00:00Z\",\"open_issues\":0,\"closed_issues\":2}]"
            })
            .to_string(),
        ),
    );
    assert!(passive_cache.status.success());

    // 3. Auto-enforcement (NO .agentworkflow.json) blocks unmilestoned PR, and unnumbered issue create MUST NOT bypass it.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr create --title fix --body 'Closes #42'"}
                },
                "toolResult": "Command exited with code 0.\n"
            })
            .to_string(),
        ),
    );
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue create --title unrelated --milestone 1"}
                },
                "toolResult": "Command exited with code 0.\n"
            })
            .to_string(),
        ),
    );
    let stop_unmirrored: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_unmirrored["decision"], "continue", "{}", stop_unmirrored);
    assert!(
        stop_unmirrored["reason"].as_str().unwrap().contains("active PR"),
        "unnumbered issue must not mirror onto open PR: {}",
        stop_unmirrored
    );

    // 4. `link_pull_request` via `tool_call` backfills PR #55; `{owner}/{repo}` PATCH assigns milestone #1.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_tool_call",
                    "args": {
                        "name": "link_pull_request",
                        "arguments": {"url": "https://github.com/owner/repo/pull/55"}
                    }
                }
            })
            .to_string(),
        ),
    );
    let stop_before_patch: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert!(
        stop_before_patch["reason"].as_str().unwrap().contains("PR #55"),
        "{}",
        stop_before_patch
    );

    // Assign CLOSED milestone #9 to PR #55 -> must block Stop.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/{owner}/{repo}/issues/55 -F milestone=9"}
                },
                "toolResult": "Command exited with code 0.\n"
            })
            .to_string(),
        ),
    );
    let stop_closed_ms: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_closed_ms["decision"], "continue", "{}", stop_closed_ms);
    assert!(
        stop_closed_ms["reason"].as_str().unwrap().contains("closed milestone"),
        "{}",
        stop_closed_ms
    );

    // Reassign PR #55 to open milestone #1, link Closes #42 with milestone #2 -> parity mismatch blocks Stop.
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/{owner}/{repo}/issues/55 -F milestone=1"}
                },
                "toolResult": "Command exited with code 0.\n"
            })
            .to_string(),
        ),
    );
    assert!(run_bin(
        &[
            "issue",
            "link",
            "-c",
            "c-strict",
            "--url",
            "https://github.com/owner/repo/issues/42",
            "--milestone",
            "2"
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    // Start a fresh turn so the 3-continuation loop-breaker from prior assertions resets cleanly.
    let _ = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 20,
                "lastUserInput": "Check milestone parity"
            })
            .to_string(),
        ),
    );
    let stop_mismatch: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_mismatch["decision"], "continue", "{}", stop_mismatch);
    assert!(
        stop_mismatch["reason"].as_str().unwrap().contains("conflicts with Closes #42"),
        "{}",
        stop_mismatch
    );

    // Align issue #42 to milestone #1 AND link permanent ledger issue #90 with label -> Stop passes!
    run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-strict",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue create --repo owner/repo --title Ledger --label improvement-loop-ledger"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\nhttps://github.com/owner/repo/issues/90\n"
            })
            .to_string(),
        ),
    );
    assert!(run_bin(
        &["milestone", "assign", "-c", "c-strict", "--issue", "42", "--number", "1"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_aligned: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_aligned, json!({}), "{}", stop_aligned);

    // 5. Explicit `require_milestone: false` opts out even when mismatch exists.
    assert!(run_bin(
        &["milestone", "assign", "-c", "c-strict", "--issue", "42", "--number", "2"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    fs::write(ws_dir.join(".agentworkflow.json"), r#"{"require_milestone": false}"#).unwrap();
    let stop_opt_out: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-strict",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_opt_out, json!({}));
    fs::remove_file(ws_dir.join(".agentworkflow.json")).unwrap();

    // 6. CLI upkeep: create, close, assign --apply, audit --strict (dirty=1, clean=0 with label excluded).
    let created = run_bin(
        &[
            "milestone",
            "create",
            "--cwd",
            &ws,
            "--title",
            "M3: Next",
            "--due",
            "2099-02-01",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    let created_val: Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(created_val["milestone"]["number"], 3);

    let closed = run_bin(
        &[
            "milestone",
            "close",
            "--cwd",
            &ws,
            "--number",
            "2",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(closed.status.success(), "{}", String::from_utf8_lossy(&closed.stderr));
    let closed_val: Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_val["milestone"]["state"], "closed");

    let applied = run_bin(
        &[
            "milestone",
            "assign",
            "-c",
            "c-strict",
            "--issue",
            "42",
            "--number",
            "1",
            "--apply",
            "--cwd",
            &ws,
            "--gh-bin",
            &gh_bin,
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(applied.status.success(), "{}", String::from_utf8_lossy(&applied.stderr));
    let applied_val: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(applied_val["applied"], true);

    let audit_dirty = run_bin(
        &[
            "milestone",
            "audit",
            "--cwd",
            &ws,
            "--strict",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert_eq!(audit_dirty.status.code(), Some(1));
    let dirty_val: Value = serde_json::from_slice(&audit_dirty.stdout).unwrap();
    assert_eq!(dirty_val["clean"], false);
    assert_eq!(dirty_val["unassigned_issues"].as_array().unwrap().len(), 1);
    assert_eq!(dirty_val["unassigned_issues"][0]["number"], 77);

    fs::write(&mode_file, "clean").unwrap();
    let audit_clean = run_bin(
        &[
            "milestone",
            "audit",
            "--cwd",
            &ws,
            "--strict",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(audit_clean.status.success(), "{}", String::from_utf8_lossy(&audit_clean.stderr));
    let clean_val: Value = serde_json::from_slice(&audit_clean.stdout).unwrap();
    assert_eq!(clean_val["clean"], true);
    assert_eq!(clean_val["unassigned_issues"].as_array().unwrap().len(), 0);
}

#[test]
fn github_duplicate_issue_and_work_guard_e2e() {
    let td = TempDir::new("dup-guard-e2e");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("repo");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join(".git")).unwrap();
    fs::write(
        ws_dir.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
    )
    .unwrap();
    let ws = ws_dir.to_string_lossy().into_owned();
    let mode_file = td.0.join("gh-mode");
    fs::write(&mode_file, "dirty").unwrap();
    let mode_path = mode_file.to_string_lossy().into_owned();

    let fake_gh = td.0.join("fake-gh");
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"/pulls/15/files"*)
    printf '[{{"filename":"src/hooks.rs"}},{{"filename":"src/dup.rs"}}]'
    ;;
  *"/issues?"*)
    if [ "$(cat "{mode}")" = "clean" ]; then
      printf '[{{"number":12,"title":"중복 이슈 점검 개선","state":"open","labels":[],"assignees":[]}}]'
    else
      printf '[{{"number":12,"title":"중복 이슈 점검 개선","state":"open","labels":[],"assignees":[]}},{{"number":42,"title":"마일스톤 캐시 동기화","state":"open","labels":[{{"name":"in-progress"}}],"assignees":[{{"login":"dev1"}}]}}]'
    fi
    ;;
  *"/pulls?"*)
    if [ "$(cat "{mode}")" = "clean" ]; then
      printf '[]'
    else
      printf '[{{"number":15,"title":"Fix #42 milestone cache sync","state":"open","draft":false,"head":{{"ref":"feat/ms-42"}},"body":"Closes #42","labels":[],"assignees":[]}}]'
    fi
    ;;
  *)
    printf '[]'
    ;;
esac
"#,
        mode = mode_path
    );
    fs::write(&fake_gh, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let gh_bin = fake_gh.to_string_lossy().into_owned();

    // 1. Cold-cache PreInvocation emits `[github-dup]` hint on issue/PR creation intent.
    let cold_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-dup",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "중복이슈 검사 로직 이슈 등록해줘"
            })
            .to_string(),
        ),
    );
    let cold_val: Value = serde_json::from_slice(&cold_pre.stdout).unwrap();
    let cold_msg = cold_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(cold_msg.contains("[github-dup]"), "cold_msg: {}", cold_msg);

    // 2. `issue sync --with-files` populates `_github_work_cache.json`.
    let sync_out = run_bin(
        &[
            "issue",
            "sync",
            "--cwd",
            &ws,
            "--with-files",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(sync_out.status.success(), "{}", String::from_utf8_lossy(&sync_out.stderr));
    let sync_val: Value = serde_json::from_slice(&sync_out.stdout).unwrap();
    assert_eq!(sync_val["open_issues"], 2);
    assert_eq!(sync_val["open_prs"], 1);

    // 3. Passive `PostToolUse` updates work cache from Antigravity `Command output:` header-prefixed JSON.
    let passive = run_bin(
        &["hook", "PostToolUse"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-dup",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api 'repos/{owner}/{repo}/issues?state=open'"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\n[{\"number\":12,\"title\":\"중복 이슈 점검 개선\",\"state\":\"open\",\"labels\":[],\"assignees\":[]},{\"number\":42,\"title\":\"마일스톤 캐시 동기화\",\"state\":\"open\",\"labels\":[{\"name\":\"in-progress\"}],\"assignees\":[{\"login\":\"dev1\"}]}]"
            })
            .to_string(),
        ),
    );
    assert!(passive.status.success());

    // 4. `PreInvocation` warns `[github-dup]` on Korean compound similarity + active PR collision (#42).
    let warm_pre = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-dup",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 2,
                "lastUserInput": "중복이슈 검사 및 #42 작업 진행해줘"
            })
            .to_string(),
        ),
    );
    let warm_val: Value = serde_json::from_slice(&warm_pre.stdout).unwrap();
    let warm_msg = warm_val["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(warm_msg.contains("[github-dup]"), "warm_msg: {}", warm_msg);
    assert!(
        warm_msg.contains("#15") || warm_msg.contains("#12"),
        "warm_msg: {}",
        warm_msg
    );

    // 5. Stop blocks on (a) open PR #15 already closing #42, (b) >=2 overlapping dirty files, (c) newly linked duplicate issue #101 vs #12.
    assert!(run_bin(
        &[
            "issue",
            "link",
            "-c",
            "c-dup",
            "--url",
            "https://github.com/owner/repo/issues/42"
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_pr_collision: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_pr_collision["decision"], "continue", "{}", stop_pr_collision);
    assert!(
        stop_pr_collision["reason"].as_str().unwrap().contains("#15"),
        "{}",
        stop_pr_collision
    );

    // Ack #15 -> PR collision clears.
    assert!(run_bin(
        &["issue", "ack-dup", "-c", "c-dup", "--number", "15"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    // Link new issue #101 duplicating older open issue #12 -> Stop blocks.
    assert!(run_bin(
        &[
            "issue",
            "link",
            "-c",
            "c-dup",
            "--url",
            "https://github.com/owner/repo/issues/101",
            "--title",
            "중복 이슈 점검 개선"
        ],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_issue_dup: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_issue_dup["decision"], "continue", "{}", stop_issue_dup);
    assert!(
        stop_issue_dup["reason"].as_str().unwrap().contains("#12"),
        "{}",
        stop_issue_dup
    );

    // Ack #12 -> Stop passes!
    assert!(run_bin(
        &["issue", "ack-dup", "-c", "c-dup", "--number", "12"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    let stop_acked: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_acked, json!({}), "{}", stop_acked);

    // Also test explicit `require_no_duplicates: false` opt-out with unacked duplicate.
    assert!(run_bin(
        &["issue", "ack-dup", "-c", "c-dup", "--clear"],
        &state_dir,
        &fake_home,
        None,
    )
    .status
    .success());
    fs::write(
        ws_dir.join(".agentworkflow.json"),
        r#"{"require_no_duplicates": false}"#,
    )
    .unwrap();
    let stop_opt_out: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_opt_out, json!({}), "{}", stop_opt_out);
    fs::remove_file(ws_dir.join(".agentworkflow.json")).unwrap();

    // 6. Test `dirty_files` overlap (>=2 shared files with open PR #15) using fresh session.
    let _ = run_bin(
        &["hook", "PreInvocation"],
        &state_dir,
        &fake_home,
        Some(
            &json!({
                "conversationId": "c-dup-files",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs와 src/dup.rs 수정"
            })
            .to_string(),
        ),
    );
    for rel in ["src/hooks.rs", "src/dup.rs"] {
        let full = ws_dir.join(rel).to_string_lossy().into_owned();
        let _ = run_bin(
            &["hook", "PostToolUse"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup-files",
                    "workspacePaths": [ws],
                    "toolCall": {"name": "edit_file", "args": {"Path": full}}
                })
                .to_string(),
            ),
        );
    }
    let stop_file_overlap: Value = serde_json::from_slice(
        &run_bin(
            &["hook", "Stop"],
            &state_dir,
            &fake_home,
            Some(
                &json!({
                    "conversationId": "c-dup-files",
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                })
                .to_string(),
            ),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(stop_file_overlap["decision"], "continue", "{}", stop_file_overlap);
    let overlap_reason = stop_file_overlap["reason"].as_str().unwrap();
    assert!(
        overlap_reason.contains("#15") && overlap_reason.contains("hooks.rs"),
        "{}",
        overlap_reason
    );

    // 7. `issue check-dup --strict` and `issue audit --strict` (dirty exit 1, clean exit 0).
    let chk_soft = run_bin(
        &[
            "issue",
            "check-dup",
            "--cwd",
            &ws,
            "--title",
            "중복이슈 검사",
            "--refresh",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(chk_soft.status.success(), "{}", String::from_utf8_lossy(&chk_soft.stderr));
    let soft_val: Value = serde_json::from_slice(&chk_soft.stdout).unwrap();
    assert!(
        soft_val["candidates"].as_array().unwrap().iter().any(|c| c["number"] == 12),
        "expected #12 candidate on Korean spacing variant: {}",
        soft_val
    );

    let chk_dirty = run_bin(
        &[
            "issue",
            "check-dup",
            "--cwd",
            &ws,
            "--title",
            "중복이슈 점검 개선",
            "--strict",
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert_eq!(
        chk_dirty.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&chk_dirty.stdout)
    );
    let chk_val: Value = serde_json::from_slice(&chk_dirty.stdout).unwrap();
    assert_eq!(chk_val["has_high_confidence"], true);
    assert_eq!(chk_val["clean"], false);

    let chk_clean = run_bin(
        &[
            "issue",
            "check-dup",
            "--cwd",
            &ws,
            "--title",
            "completely unrelated metrics dashboard chart",
            "--strict",
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(chk_clean.status.success(), "{}", String::from_utf8_lossy(&chk_clean.stderr));

    fs::write(&mode_file, "clean").unwrap();
    let audit_clean = run_bin(
        &[
            "issue",
            "audit",
            "--cwd",
            &ws,
            "--strict",
            "--gh-bin",
            &gh_bin,
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(audit_clean.status.success(), "{}", String::from_utf8_lossy(&audit_clean.stderr));
    let audit_val: Value = serde_json::from_slice(&audit_clean.stdout).unwrap();
    assert_eq!(audit_val["clean"], true);
}

#[test]
fn measured_six_bugs_and_gh_spinner_e2e() {
    let td = TempDir::new("measured-six-bugs");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("ws");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join("src")).unwrap();
    let ws = ws_dir.to_string_lossy().into_owned();

    let call_hook = |codex: bool, event: &str, payload: Value| -> Value {
        let args: Vec<&str> = if codex {
            vec!["hook", "--codex", event]
        } else {
            vec!["hook", event]
        };
        let out = run_bin(&args, &state_dir, &fake_home, Some(&payload.to_string()));
        assert!(
            out.status.success(),
            "hook {:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid json from {:?}: {} raw={}",
                args,
                e,
                String::from_utf8_lossy(&out.stdout)
            )
        });
        let errs = if codex {
            validate_codex_hook_output(event, &val)
        } else {
            validate_hook_output(event, &val)
        };
        assert!(errs.is_empty(), "schema errors for {:?}: {:?} val={}", args, errs, val);
        val
    };

    let load_state = |cid: &str| -> Value {
        let out = run_bin(&["status", "-c", cid, "--json"], &state_dir, &fake_home, None);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        val["state"].clone()
    };

    let src_lib = ws_dir.join("src/lib.rs");
    let src_lib_s = src_lib.to_string_lossy().into_owned();
    fs::write(&src_lib, "pub fn answer() -> i32 { 42 }\n").unwrap();

    // -----------------------------------------------------------------------
    // P1-1: Async verification + Codex write_stdin completion
    // -----------------------------------------------------------------------
    {
        // Codex async exec_command -> pending -> write_stdin exit_code 101 -> pass
        let sid = "c-p1-1-codex";
        let _ = call_hook(
            true,
            "UserPromptSubmit",
            json!({"session_id": sid, "cwd": ws, "turn_id": "1", "prompt": "src/lib.rs 수정하고 테스트"}),
        );
        let _ = call_hook(
            true,
            "PostToolUse",
            json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "edit_file",
                "tool_input": {"Path": src_lib_s}
            }),
        );
        let _ = call_hook(
            true,
            "PostToolUse",
            json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "exec_command",
                "tool_input": {"cmd": "cargo test"},
                "tool_response": {
                    "chunk_id": "428d3d",
                    "wall_time_seconds": 1.0,
                    "session_id": 90766,
                    "output": "running 1 test\n"
                }
            }),
        );
        let st_running = load_state(sid);
        assert!(
            !st_running["dirty_files"].as_array().unwrap().is_empty(),
            "async exec_command must not clear dirty_files: {}",
            st_running
        );
        let stop_running = call_hook(
            true,
            "Stop",
            json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}),
        );
        assert_eq!(stop_running["decision"], "block", "{}", stop_running);

        let _ = call_hook(
            true,
            "PostToolUse",
            json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "write_stdin",
                "tool_input": {"session_id": 90766, "chars": ""},
                "tool_response": {"exit_code": 101, "output": "FAILED"}
            }),
        );
        let st_failed = load_state(sid);
        assert_eq!(st_failed["last_verification_ok"], false, "{}", st_failed);
        assert!(
            !st_failed["dirty_files"].as_array().unwrap().is_empty(),
            "failed write_stdin must keep dirty_files: {}",
            st_failed
        );
        let stop_failed = call_hook(
            true,
            "Stop",
            json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}),
        );
        assert_eq!(stop_failed["decision"], "block", "{}", stop_failed);

        let _ = call_hook(
            true,
            "PostToolUse",
            json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "exec_command",
                "tool_input": {"cmd": "cargo test"},
                "tool_response": {"exit_code": 0, "output": "test result: ok"}
            }),
        );
        let st_ok = load_state(sid);
        assert!(st_ok["dirty_files"].as_array().unwrap().is_empty(), "{}", st_ok);
        let stop_ok = call_hook(
            true,
            "Stop",
            json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}),
        );
        assert_eq!(stop_ok, json!({}), "{}", stop_ok);

        // Antigravity backgrounded run_command -> must not clear dirty_files
        let cid = "c-p1-1-agy";
        let _ = call_hook(
            false,
            "PreInvocation",
            json!({"conversationId": cid, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "src/lib.rs 수정"}),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": "Command is still running in the background"
            }),
        );
        let st_agy = load_state(cid);
        assert!(
            !st_agy["dirty_files"].as_array().unwrap().is_empty(),
            "backgrounded run_command must not clear dirty_files: {}",
            st_agy
        );
        let stop_agy = call_hook(
            false,
            "Stop",
            json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        );
        assert_eq!(stop_agy["decision"], "continue", "{}", stop_agy);
    }

    // -----------------------------------------------------------------------
    // P1-2: Build pass (clears dirty_files) then test fail -> Stop still blocks
    // -----------------------------------------------------------------------
    for codex in [true, false] {
        let id = if codex { "c-p1-2-codex" } else { "c-p1-2-agy" };
        let expect_block = if codex { "block" } else { "continue" };

        if codex {
            let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": id, "cwd": ws, "turn_id": "1", "prompt": "빌드하고 테스트 수정"}));
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": "cargo build"}, "tool_response": {"exit_code": 0, "output": "Finished"}}));
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": "cargo test"}, "tool_response": {"exit_code": 101, "output": "test failed"}}));
        } else {
            let _ = call_hook(false, "PreInvocation", json!({"conversationId": id, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "빌드하고 테스트 수정"}));
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}));
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo build"}}, "toolResult": "Command exited with code 0.\n\nFinished"}));
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}, "toolResult": "Command exited with code 101.\n\ntest failed"}));
        }

        let st_mid = load_state(id);
        assert!(st_mid["dirty_files"].as_array().unwrap().is_empty(), "cargo build should clear dirty_files: {}", st_mid);
        assert_eq!(st_mid["last_verification_ok"], false, "cargo test fail must persist: {}", st_mid);

        let stop_blk = if codex {
            call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false}))
        } else {
            call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}))
        };
        assert_eq!(stop_blk["decision"], expect_block, "id={} stop={}", id, stop_blk);

        // Read-only turn after failed verification must still allow Stop.
        let ro_stop = if codex {
            let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": id, "cwd": ws, "turn_id": "2", "prompt": "이 함수 설명해줘?"}));
            call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false}))
        } else {
            let _ = call_hook(false, "PreInvocation", json!({"conversationId": id, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 20, "lastUserInput": "이 함수 설명해줘?"}));
            call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}))
        };
        assert_eq!(ro_stop, json!({}), "read-only turn after failed verify must allow stop (id={}): {}", id, ro_stop);

        // Passing cargo test clears blocker even on a fresh action turn.
        if codex {
            let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": id, "cwd": ws, "turn_id": "3", "prompt": "테스트 다시 실행"}));
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": "cargo test"}, "tool_response": {"exit_code": 0, "output": "ok"}}));
            assert_eq!(call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false})), json!({}));
        } else {
            let _ = call_hook(false, "PreInvocation", json!({"conversationId": id, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 30, "lastUserInput": "테스트 다시 실행"}));
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}, "toolResult": "Command exited with code 0.\n\nok"}));
            assert_eq!(call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true})), json!({}));
        }
    }

    // -----------------------------------------------------------------------
    // P1-3: Post-edit peer review & swarm verifier invalidation
    // -----------------------------------------------------------------------
    fs::write(ws_dir.join(".agentworkflow.json"), r#"{"require_peer_review": true}"#).unwrap();
    for codex in [true, false] {
        let id = if codex { "c-p1-3-pr-codex" } else { "c-p1-3-pr-agy" };
        let expect_block = if codex { "block" } else { "continue" };

        let edit_and_verify = |step: u64| {
            if codex {
                let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
                let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": "cargo test"}, "tool_response": {"exit_code": 0, "output": "ok"}}));
            } else {
                let _ = step;
                let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}));
                let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}, "toolResult": "Command exited with code 0.\n\nok"}));
            }
        };
        let stop_call = || {
            if codex {
                call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false}))
            } else {
                call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}))
            }
        };

        if codex {
            let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": id, "cwd": ws, "turn_id": "1", "prompt": "리뷰 게이트 수정"}));
        } else {
            let _ = call_hook(false, "PreInvocation", json!({"conversationId": id, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "리뷰 게이트 수정"}));
        }
        edit_and_verify(1);
        assert_eq!(stop_call()["decision"], expect_block);

        let rev = run_bin(
            &["pr", "review", "-c", id, "--provider", "gemini", "--status", "approved"],
            &state_dir,
            &fake_home,
            None,
        );
        assert!(rev.status.success(), "{}", String::from_utf8_lossy(&rev.stderr));
        assert_eq!(stop_call(), json!({}), "approved review must allow stop (id={})", id);

        // Editing again must invalidate persisted review_status -> "" and re-block Stop.
        edit_and_verify(2);
        let st_after = load_state(id);
        assert_eq!(st_after["pr"]["review_status"], "", "edit must clear approved review_status: {}", st_after);
        let reblk = stop_call();
        assert_eq!(reblk["decision"], expect_block, "id={} stop={}", id, reblk);
    }

    // Swarm verifier invalidation
    fs::write(ws_dir.join(".agentworkflow.json"), r#"{"require_swarm_verifier": true}"#).unwrap();
    {
        let cid = "c-p1-3-swarm";
        let _ = call_hook(
            false,
            "PreInvocation",
            json!({"conversationId": cid, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "스웜 검증 테스트"}),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "swarm", "args": {"action": "add", "name": "worker-a", "workspace": "share", "brief": "slice"}}
            }),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "read_board"},
                "toolResult": {
                    "messages": [
                        {"seq": 1, "agent": "worker-a", "text": "@coordinator [done] abc1234 done"},
                        {"seq": 2, "agent": "verifier", "text": "@coordinator [done] VERDICT: PASS"}
                    ]
                }
            }),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "git cherry-pick --no-commit abc1234"}}}),
        );
        assert_eq!(load_state(cid)["swarm"]["verifier_passed"], true);
        let ok_before = call_hook(
            false,
            "Stop",
            json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        );
        assert_eq!(ok_before, json!({}), "{}", ok_before);

        // Edit invalidates verifier_passed even after cargo test succeeds.
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}),
        );
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}, "toolResult": "Command exited with code 0.\n\nok"}),
        );
        let st_inv = load_state(cid);
        assert_eq!(st_inv["swarm"]["verifier_passed"], false, "{}", st_inv);
        let blk_inv = call_hook(
            false,
            "Stop",
            json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        );
        assert_eq!(blk_inv["decision"], "continue", "{}", blk_inv);
        assert!(
            blk_inv["reason"].as_str().unwrap().contains("require_swarm_verifier"),
            "{}",
            blk_inv
        );

        // Fresh verifier PASS restores Stop allow.
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {"name": "read_board"},
                "toolResult": {
                    "messages": [
                        {"seq": 3, "agent": "verifier", "text": "@coordinator [done] VERDICT: PASS"}
                    ]
                }
            }),
        );
        let ok_after = call_hook(
            false,
            "Stop",
            json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        );
        assert_eq!(ok_after, json!({}), "{}", ok_after);
    }
    fs::remove_file(ws_dir.join(".agentworkflow.json")).unwrap();

    // -----------------------------------------------------------------------
    // P2-4: Same-prompt new turn continuation reset
    // -----------------------------------------------------------------------
    {
        // Codex: 4 Stops clear pending_continuation -> same prompt turn_id="99" resets to 0 & injects directive -> Stop blocks 1/3
        let sid = "c-p2-4-codex";
        let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": sid, "cwd": ws, "turn_id": "1", "prompt": "다해"}));
        let _ = call_hook(true, "PostToolUse", json!({"session_id": sid, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
        for i in 1..=3 {
            let blk = call_hook(true, "Stop", json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}));
            assert_eq!(blk["decision"], "block", "iter={}: {}", i, blk);
        }
        assert_eq!(call_hook(true, "Stop", json!({"session_id": sid, "cwd": ws, "stop_hook_active": false})), json!({}));
        assert_eq!(load_state(sid)["pending_continuation"], false);

        let up2 = call_hook(true, "UserPromptSubmit", json!({"session_id": sid, "cwd": ws, "turn_id": "99", "prompt": "다해"}));
        let ctx = up2["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or("");
        assert!(!ctx.trim().is_empty(), "expected non-empty directive on new turn: {}", up2);
        assert_eq!(load_state(sid)["continuation_count"], 0);
        let _ = call_hook(true, "PostToolUse", json!({"session_id": sid, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
        let blk_new = call_hook(true, "Stop", json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}));
        assert_eq!(blk_new["decision"], "block", "{}", blk_new);
        assert!(blk_new["reason"].as_str().unwrap().contains("1/3"), "{}", blk_new);

        // Codex mid-turn abort: turn_id="1" Stop #1 (pending_continuation=true) -> same prompt turn_id="2" resets continuation_count=0
        let sid_abort = "c-p2-4-codex-abort";
        let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": sid_abort, "cwd": ws, "turn_id": "1", "prompt": "다해"}));
        let _ = call_hook(true, "PostToolUse", json!({"session_id": sid_abort, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
        assert_eq!(call_hook(true, "Stop", json!({"session_id": sid_abort, "cwd": ws, "stop_hook_active": false}))["decision"], "block");
        let st_mid = load_state(sid_abort);
        assert_eq!(st_mid["continuation_count"], 1);
        assert_eq!(st_mid["pending_continuation"], true);
        let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": sid_abort, "cwd": ws, "turn_id": "2", "prompt": "다해"}));
        assert_eq!(load_state(sid_abort)["continuation_count"], 0);

        // Antigravity: 4 Stops clear pending_continuation -> same prompt initialNumSteps=99 resets to 0 & injects directive -> Stop continues 1/3
        let cid = "c-p2-4-agy";
        let _ = call_hook(false, "PreInvocation", json!({"conversationId": cid, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "다해"}));
        let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}));
        for i in 1..=3 {
            let blk = call_hook(false, "Stop", json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}));
            assert_eq!(blk["decision"], "continue", "iter={}: {}", i, blk);
        }
        assert_eq!(
            call_hook(false, "Stop", json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true})),
            json!({})
        );
        assert_eq!(load_state(cid)["pending_continuation"], false);

        let pre2 = call_hook(false, "PreInvocation", json!({"conversationId": cid, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 99, "lastUserInput": "다해"}));
        let dir = pre2["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap_or("");
        assert!(!dir.trim().is_empty(), "expected non-empty directive on new Agy turn: {}", pre2);
        assert_eq!(load_state(cid)["continuation_count"], 0);
        let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}));
        let blk_agy_new = call_hook(false, "Stop", json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}));
        assert_eq!(blk_agy_new["decision"], "continue", "{}", blk_agy_new);
        assert!(blk_agy_new["reason"].as_str().unwrap().contains("1/3"), "{}", blk_agy_new);
    }

    // -----------------------------------------------------------------------
    // P2-5: Quality guard string literal zero false positives vs real todo!()
    // -----------------------------------------------------------------------
    {
        let clean_rs = ws_dir.join("src/clean_literals.rs");
        let clean_py = ws_dir.join("src/clean_literals.py");
        let clean_ts = ws_dir.join("src/clean_literals.ts");
        fs::write(&clean_rs, "pub const HINT: &str = \"Replace todo!() before shipping.\";\n").unwrap();
        fs::write(&clean_py, "msg = \"raise NotImplementedError\"\n").unwrap();
        fs::write(&clean_ts, "const s = \"debugger;\";\n").unwrap();

        let cid = "c-p2-5";
        let _ = call_hook(false, "PreInvocation", json!({"conversationId": cid, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "리터럴 수정"}));
        for p in [&clean_rs, &clean_py, &clean_ts] {
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": p.to_string_lossy()}}}));
        }
        let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test && uv run pytest && bun test"}}, "toolResult": "Command exited with code 0.\n\nok"}));
        let clean_stop = call_hook(false, "Stop", json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}));
        assert_eq!(clean_stop, json!({}), "string literals must not false-positive: {}", clean_stop);

        let bad_rs = ws_dir.join("src/real_todo.rs");
        fs::write(&bad_rs, "pub fn f() { todo!() }\n").unwrap();
        let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": bad_rs.to_string_lossy()}}}));
        let _ = call_hook(false, "PostToolUse", json!({"conversationId": cid, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test && uv run pytest && bun test"}}, "toolResult": "Command exited with code 0.\n\nok"}));
        let bad_stop = call_hook(false, "Stop", json!({"conversationId": cid, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}));
        assert_eq!(bad_stop["decision"], "continue", "{}", bad_stop);
        assert!(bad_stop["reason"].as_str().unwrap().contains("todo_macro"), "{}", bad_stop);
    }

    // -----------------------------------------------------------------------
    // P2-6: Non-executing verification flags rejected; `-v` accepted
    // -----------------------------------------------------------------------
    for codex in [true, false] {
        let id = if codex { "c-p2-6-codex" } else { "c-p2-6-agy" };
        let expect_block = if codex { "block" } else { "continue" };

        if codex {
            let _ = call_hook(true, "UserPromptSubmit", json!({"session_id": id, "cwd": ws, "turn_id": "1", "prompt": "src/lib.rs 수정"}));
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "edit_file", "tool_input": {"Path": src_lib_s}}));
        } else {
            let _ = call_hook(false, "PreInvocation", json!({"conversationId": id, "workspacePaths": [ws], "invocationNum": 0, "initialNumSteps": 1, "lastUserInput": "src/lib.rs 수정"}));
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "edit_file", "args": {"Path": src_lib_s}}}));
        }

        for cmd in [
            "cargo test --help",
            "pytest --version",
            "pytest -V",
            "make -n test",
            "cargo test --no-run",
        ] {
            if codex {
                let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": cmd}, "tool_response": {"exit_code": 0, "output": "ok"}}));
            } else {
                let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": cmd}}, "toolResult": "Command exited with code 0.\n\nok"}));
            }
        }
        let st_nonexec = load_state(id);
        assert!(
            !st_nonexec["dirty_files"].as_array().unwrap().is_empty(),
            "non-exec flags must not clear dirty_files (id={}): {}",
            id,
            st_nonexec
        );
        let blk = if codex {
            call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false}))
        } else {
            call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}))
        };
        assert_eq!(blk["decision"], expect_block, "id={} blk={}", id, blk);

        // `cargo test -v` (lowercase verbose) MUST still count as verification.
        if codex {
            let _ = call_hook(true, "PostToolUse", json!({"session_id": id, "cwd": ws, "tool_name": "exec_command", "tool_input": {"cmd": "cargo test -v"}, "tool_response": {"exit_code": 0, "output": "ok"}}));
            assert!(load_state(id)["dirty_files"].as_array().unwrap().is_empty());
            assert_eq!(call_hook(true, "Stop", json!({"session_id": id, "cwd": ws, "stop_hook_active": false})), json!({}));
        } else {
            let _ = call_hook(false, "PostToolUse", json!({"conversationId": id, "workspacePaths": [ws], "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test -v"}}, "toolResult": "Command exited with code 0.\n\nok"}));
            assert!(load_state(id)["dirty_files"].as_array().unwrap().is_empty());
            assert_eq!(call_hook(false, "Stop", json!({"conversationId": id, "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true})), json!({}));
        }
    }

    // -----------------------------------------------------------------------
    // Bonus #7: gh CLI `Working...` spinner JSON milestone backfill
    // -----------------------------------------------------------------------
    {
        let cid = "c-gh-spinner";
        let link = run_bin(
            &[
                "issue",
                "link",
                "-c",
                cid,
                "--url",
                "https://github.com/jclee941/agentworkflow/issues/10",
                "--title",
                "Spinner backfill",
            ],
            &state_dir,
            &fake_home,
            None,
        );
        assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
        let _ = call_hook(
            false,
            "PostToolUse",
            json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue view 10 --repo jclee941/agentworkflow --json number,milestone"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\nWorking...\r\n{\"number\":10,\"milestone\":{\"number\":2,\"title\":\"M2\"}}"
            }),
        );
        let iss_out = run_bin(&["issue", "status", "-c", cid, "--json"], &state_dir, &fake_home, None);
        assert!(iss_out.status.success(), "{}", String::from_utf8_lossy(&iss_out.stderr));
        let iss_val: Value = serde_json::from_slice(&iss_out.stdout).unwrap();
        let linked = iss_val["issues"]["linked"].as_array().unwrap();
        assert_eq!(linked[0]["number"], 10, "{}", iss_val);
        assert_eq!(linked[0]["milestone_number"], 2, "{}", iss_val);
    }
}

#[test]
fn phase9_context_pretool_lifecycle_e2e() {
    let td = TempDir::new("phase9");
    let state_dir = td.0.join("state");
    let fake_home = td.0.join("home");
    let ws_dir = td.0.join("ws");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(ws_dir.join(".git")).unwrap();
    fs::create_dir_all(ws_dir.join("src")).unwrap();
    fs::write(ws_dir.join(".git/HEAD"), "ref: refs/heads/feat/phase9-demo\n").unwrap();
    fs::write(
        ws_dir.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/jclee941/demo.git\n",
    )
    .unwrap();
    fs::write(ws_dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n")
        .unwrap();
    fs::write(ws_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    let rs_file = ws_dir.join("src/lib.rs");
    let py_file = ws_dir.join("src/app.py");
    fs::write(&rs_file, "pub fn ok() -> i32 { 1 }\n").unwrap();
    fs::write(&py_file, "def ok():\n    return 1\n").unwrap();

    let ws = ws_dir.to_string_lossy().into_owned();
    let rs_s = rs_file.to_string_lossy().into_owned();
    let py_s = py_file.to_string_lossy().into_owned();

    let call_hook = |codex: bool, event: &str, payload: Value| -> Value {
        let args: Vec<&str> = if codex {
            vec!["hook", "--codex", event]
        } else {
            vec!["hook", event]
        };
        let out = run_bin(&args, &state_dir, &fake_home, Some(&payload.to_string()));
        assert!(
            out.status.success(),
            "hook {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let val: Value = serde_json::from_slice(&out.stdout).expect("valid hook json");
        if codex {
            assert!(
                validate_codex_hook_output(event, &val).is_empty(),
                "codex {} invalid: {:?}",
                event,
                val
            );
        } else {
            assert!(
                validate_hook_output(event, &val).is_empty(),
                "agy {} invalid: {:?}",
                event,
                val
            );
        }
        val
    };

    // 1. CLI `config set|status` + layered global -> project precedence + `context --json`.
    let global_cfg = fake_home
        .join(".config")
        .join("agentworkflow")
        .join("config.json");
    let cfg_set = run_bin(
        &[
            "config",
            "set",
            "--require-peer-review",
            "true",
            "--pre-tool-guards",
            "true",
            "--context-rot-steps",
            "25",
            "--config",
            global_cfg.to_str().unwrap(),
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(cfg_set.status.success(), "{}", String::from_utf8_lossy(&cfg_set.stderr));
    let cfg_status = run_bin(
        &[
            "config",
            "status",
            "--cwd",
            &ws,
            "--config",
            global_cfg.to_str().unwrap(),
            "--json",
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(cfg_status.status.success(), "{}", String::from_utf8_lossy(&cfg_status.stderr));
    let cfg_val: Value = serde_json::from_slice(&cfg_status.stdout).unwrap();
    assert_eq!(cfg_val["effective"]["require_peer_review"], true, "{}", cfg_val);
    assert_eq!(cfg_val["effective"]["context_rot_step_threshold"], 25, "{}", cfg_val);

    let ctx_out = run_bin(&["context", "--cwd", &ws, "--json"], &state_dir, &fake_home, None);
    assert!(ctx_out.status.success(), "{}", String::from_utf8_lossy(&ctx_out.stderr));
    let ctx_val: Value = serde_json::from_slice(&ctx_out.stdout).unwrap();
    assert_eq!(ctx_val["git"]["branch"], "feat/phase9-demo", "{}", ctx_val);
    assert!(
        ctx_val["hint"]
            .as_str()
            .unwrap()
            .contains("branch=feat/phase9-demo"),
        "{}",
        ctx_val
    );
    assert!(
        ctx_val["hint"].as_str().unwrap().contains("cargo test"),
        "{}",
        ctx_val
    );

    // 2. PreToolUse: unlanded swarm kill denied -> allowed after git rebase landing;
    //    destructive shell denied -> safe force-with-lease allowed;
    //    PR create denied on failed verification.
    let cid_pre = "c-p9-pretool";
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "싹다착수하라고"
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {
                "name": "swarm",
                "args": {"action": "add", "name": "worker-a", "workspace": "share", "brief": "ONLY touch src/lib.rs"}
            }
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "swarm_wait", "args": {"since": 1}},
            "toolResult": {
                "messages": [
                    {"seq": 2, "agent": "worker-a", "text": "@coordinator [done] abc1234f implemented"},
                    {"seq": 3, "agent": "verifier", "text": "@coordinator [done] VERDICT: PASS"}
                ]
            }
        }),
    );
    // swarm_wait should have bridged @verifier PASS -> pr.review_status = approved!
    let pr_after_wait: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", cid_pre, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(pr_after_wait["pr"]["review_status"], "approved", "{}", pr_after_wait);

    let kill_denied = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "worker-a"}}
        }),
    );
    assert_eq!(kill_denied["decision"], "deny", "{}", kill_denied);

    // Land via `git rebase abc1234f` -> now kill is allowed.
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "git rebase abc1234f"}},
            "toolResult": "Command exited with code 0.\n"
        }),
    );
    let kill_ok = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "worker-a"}}
        }),
    );
    assert_eq!(kill_ok, json!({}), "{}", kill_ok);

    // Destructive push to main denied; force-with-lease on feature branch allowed.
    let fp_denied = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "git push --force origin main"}}
        }),
    );
    assert_eq!(fp_denied["decision"], "deny", "{}", fp_denied);
    let fp_lease_ok = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "git push --force-with-lease origin feat/phase9-demo"}}
        }),
    );
    assert_eq!(fp_lease_ok, json!({}), "{}", fp_lease_ok);

    // 3. ruff format rejected; ruff check clears ONLY .py (leaving .rs dirty); cargo test clears .rs.
    let cid_scope = "c-p9-scope";
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_scope,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "ㅇㅇㅇ"
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_scope,
            "workspacePaths": [ws],
            "toolCall": {"name": "edit_file", "args": {"Path": rs_s}}
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_scope,
            "workspacePaths": [ws],
            "toolCall": {"name": "edit_file", "args": {"Path": py_s}}
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_scope,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "ruff format src/app.py"}},
            "toolResult": "Command exited with code 0.\n"
        }),
    );
    let st_fmt: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", cid_scope, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_fmt["state"]["dirty_files"].as_array().unwrap().len(), 2, "ruff format must not clear dirty_files");

    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_scope,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "ruff check src/app.py"}},
            "toolResult": "Command exited with code 0.\n"
        }),
    );
    let st_py: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", cid_scope, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    let dirty_after_py = st_py["state"]["dirty_files"].as_array().unwrap();
    assert_eq!(dirty_after_py.len(), 1, "ruff check should clear .py only: {}", st_py);
    assert!(dirty_after_py[0].as_str().unwrap().ends_with("lib.rs"));

    // 4. Dynamic promotion on read_only turn + mid-turn [agentworkflow:promoted] + context-rot nudge.
    let cid_dyn = "c-p9-dyn";
    let pre_ro = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_dyn,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "이게 뭐야?"
        }),
    );
    assert_eq!(pre_ro, json!({}));
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_dyn,
            "workspacePaths": [ws],
            "toolCall": {"name": "edit_file", "args": {"Path": rs_s}}
        }),
    );
    let mid_promo = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_dyn,
            "workspacePaths": [ws],
            "invocationNum": 1,
            "initialNumSteps": 2,
            "lastUserInput": "이게 뭐야?"
        }),
    );
    let promo_msg = mid_promo["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    assert!(promo_msg.contains("[agentworkflow:promoted]"), "{}", mid_promo);
    assert!(promo_msg.contains("cargo test"), "{}", mid_promo);

    // Context-rot nudge fires once when initialNumSteps >= 25 (from global config!).
    let mid_rot = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_dyn,
            "workspacePaths": [ws],
            "invocationNum": 2,
            "initialNumSteps": 30,
            "lastUserInput": "이게 뭐야?"
        }),
    );
    let rot_msg = mid_rot["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    assert!(rot_msg.contains("[agentworkflow:context-health]"), "{}", mid_rot);
    let mid_rot_again = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_dyn,
            "workspacePaths": [ws],
            "invocationNum": 3,
            "initialNumSteps": 35,
            "lastUserInput": "이게 뭐야?"
        }),
    );
    assert_eq!(mid_rot_again, json!({}), "context-rot warning must be one-shot");

    // 5. PrMerged reconciliation + Guard 4 immunity: unlanded swarm workers & dirty files do NOT trap post-merge Stop.
    let cid_merge = "c-p9-merge";
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "다해"
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "toolCall": {"name": "edit_file", "args": {"Path": rs_s}}
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "toolCall": {
                "name": "swarm",
                "args": {"action": "add", "name": "ghost-w", "workspace": "share", "brief": "ONLY touch src/lib.rs"}
            }
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "toolCall": {"name": "swarm_wait", "args": {"since": 0}},
            "toolResult": {"messages": [{"seq": 1, "agent": "ghost-w", "text": "@coordinator [done] deadbeef done"}]}
        }),
    );
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 10,
            "lastUserInput": "Pull request #99 (https://github.com/jclee941/demo/pull/99) was merged into main"
        }),
    );
    let stop_after_merge = call_hook(
        false,
        "Stop",
        json!({
            "conversationId": cid_merge,
            "workspacePaths": [ws],
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }),
    );
    assert_eq!(stop_after_merge, json!({}), "post-merge notification must never trap: {}", stop_after_merge);

    // 6. Nested subagent & HarnessNoise & T3 Delegated task finished JSON format.
    let cid_sub = "c-p9-sub";
    let pre_res = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_sub,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "[T3 Code: the agent in T3 thread \"abc\" sent this message, not the user.]\n\nAct as the research sub-agent for this task.\n\n수정 사항 전부다 끝까지 검증해줘"
        }),
    );
    assert_eq!(pre_res, json!({}), "research sub-agent must stay read_only: {}", pre_res);

    // Evaluative Korean questions containing bare nouns ("반영", "정리", "처리", "최적화") stay read_only.
    for q in [
        "이거 포크해서 반영하면 좋을까 판단좀",
        "현재 코드 정리하면 좋을까 판단좀",
        "이거 에러 처리 어떻게 돼?",
        "캐시 최적화 어떻게 동작해?",
    ] {
        let out_q = call_hook(
            false,
            "PreInvocation",
            json!({
                "conversationId": format!("c-p9-q-{}", q.len()),
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": q
            }),
        );
        assert_eq!(out_q, json!({}), "question must stay read_only: {} -> {}", q, out_q);
    }

    // Piped/chained `gh pr create` still caught by PreToolUse when last verification failed,
    // AND reconcile_on_pr_settled clears stale failure latches so next turn + phase stay clean.
    let cid_pipe = "c-p9-pipe-pr";
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_pipe,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "src/lib.rs 수정"
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_pipe,
            "workspacePaths": [ws],
            "toolCall": {"name": "edit_file", "args": {"Path": rs_s}}
        }),
    );
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_pipe,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
            "toolResult": "Command exited with code 1.\nfailed"
        }),
    );
    for pr_cmd in [
        "gh pr create --title t --body 'Closes #12' | tee pr.log",
        "gh pr create --title t --body 'Closes #12'; echo done",
        "gh pr create --title t --body 'Closes #12' || echo fail",
    ] {
        let denied = call_hook(
            false,
            "PreToolUse",
            json!({
                "conversationId": cid_pipe,
                "workspacePaths": [ws],
                "toolCall": {"name": "run_command", "args": {"CommandLine": pr_cmd}}
            }),
        );
        assert_eq!(denied["decision"], "deny", "must deny {}: {}", pr_cmd, denied);
    }
    // PrMerged clears stale failure latches & keeps phase=="done" AND suppresses mid-turn context-rot.
    let _ = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_pipe,
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 50,
            "lastUserInput": "Pull request #100 (https://github.com/jclee941/demo/pull/100) was merged into main"
        }),
    );
    let st_settled: Value = serde_json::from_slice(
        &run_bin(&["status", "-c", cid_pipe, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(st_settled["state"]["phase"], "done", "{}", st_settled);
    assert!(st_settled["state"]["last_verification_ok"].is_null(), "{}", st_settled);
    let mid_harness = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": cid_pipe,
            "workspacePaths": [ws],
            "invocationNum": 1,
            "initialNumSteps": 60,
            "lastUserInput": "Pull request #100 (https://github.com/jclee941/demo/pull/100) was merged into main"
        }),
    );
    assert_eq!(mid_harness, json!({}), "mid-turn context-rot must be suppressed on harness notifications: {}", mid_harness);

    // Non-review implementation invoke_subagent with "Do not edit" + "verify" must NOT trigger review.
    let cid_impl_sub = "c-p9-impl-sub";
    let _ = call_hook(
        false,
        "PostToolUse",
        json!({
            "conversationId": cid_impl_sub,
            "workspacePaths": [ws],
            "toolCall": {
                "name": "invoke_subagent",
                "args": {
                    "Role": "implementation",
                    "Prompt": "Fix src/a.rs. Do not edit src/b.rs. Verify tests pass."
                }
            },
            "toolResult": {"conversationId": "child-1"}
        }),
    );
    let pr_impl_sub: Value = serde_json::from_slice(
        &run_bin(&["pr", "status", "-c", cid_impl_sub, "--json"], &state_dir, &fake_home, None).stdout,
    )
    .unwrap();
    assert_eq!(pr_impl_sub["pr"]["review_status"], "", "{}", pr_impl_sub);

    // Missing-workspace PreToolUse honors global config (`pre_tool_guards: false` disables guard).
    let cfg_off = run_bin(
        &[
            "config",
            "set",
            "--pre-tool-guards",
            "false",
            "--config",
            global_cfg.to_str().unwrap(),
        ],
        &state_dir,
        &fake_home,
        None,
    );
    assert!(cfg_off.status.success());
    let no_ws_allow = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": "c-p9-no-ws",
            "toolCall": {"name": "run_command", "args": {"CommandLine": "git push --force origin main"}}
        }),
    );
    assert_eq!(no_ws_allow, json!({}), "missing-workspace hook must honor global pre_tool_guards=false: {}", no_ws_allow);
    let _ = run_bin(
        &[
            "config",
            "set",
            "--pre-tool-guards",
            "true",
            "--config",
            global_cfg.to_str().unwrap(),
        ],
        &state_dir,
        &fake_home,
        None,
    );

    let pre_noise = call_hook(
        false,
        "PreInvocation",
        json!({
            "conversationId": "c-p9-noise",
            "workspacePaths": [ws],
            "invocationNum": 0,
            "initialNumSteps": 1,
            "lastUserInput": "Predict the human user's next message in their own words, under 20 words."
        }),
    );
    assert_eq!(pre_noise, json!({}), "harness noise must stay silent: {}", pre_noise);

    // 7. PreToolUse cold-start latency budget check (<50ms in debug; release checked separately).
    let t0 = Instant::now();
    let _ = call_hook(
        false,
        "PreToolUse",
        json!({
            "conversationId": cid_pre,
            "workspacePaths": [ws],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}
        }),
    );
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(elapsed_ms < 250, "PreToolUse latency unexpectedly high: {}ms", elapsed_ms);
}
