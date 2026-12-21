//! Isolated CLI, plugin bundle, and cold subprocess latency integration tests.

use agentworkflow::hooks::{validate_hook_output, EDIT_TOOL_NAMES, VERIFY_TOOL_NAMES};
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

    let dry = run_bin(&["install", "--dry-run", "--json"], &state_dir, &fake_home, None);
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["wrote_files"], false);
    assert_eq!(report["bundle"]["valid"], true);
    assert_eq!(fs::read_dir(&fake_home).unwrap().count(), 0);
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
    assert_eq!(spec.len(), 4);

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

    let group = &spec["PostToolUse"][0];
    let matcher = group["matcher"].as_str().unwrap();
    let matcher_set: BTreeSet<&str> = matcher.split('|').collect();
    let expected_set: BTreeSet<&str> = EDIT_TOOL_NAMES
        .iter()
        .chain(VERIFY_TOOL_NAMES.iter())
        .copied()
        .collect();
    assert_eq!(matcher_set, expected_set, "PostToolUse matcher must exactly match handler tool lists");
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
}
