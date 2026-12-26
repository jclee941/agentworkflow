//! CLI implementation for `agentwf` (zero external CLI crate dependencies).

use serde_json::{json, Value};
use std::env;
use std::path::{Path, PathBuf};

use crate::codex::{is_valid_codex_event, run_codex_hook_from_stdio};
use crate::config::{
    load_project_config, load_project_config_with_global_path, resolve_global_config_path,
    save_global_config_override, ConfigOverride,
};
use crate::context::{
    detect_git_head_info, detect_repo_verify_hints, format_workspace_context_hint,
};
use crate::dup::{
    audit_repo_work_duplicates, check_duplicates_against_snapshot, fetch_repo_work_snapshot_via_gh,
    DuplicateCandidate, DuplicateKind, DuplicatePair, DuplicateQuery, GithubWorkCacheStore,
    RepoWorkSnapshot,
};
use crate::github::{
    assign_issue_milestone_via_gh, create_repo_milestone_via_gh, detect_repo_from_git_config,
    discover_github_templates, fetch_repo_milestones_via_gh,
    fetch_unassigned_items_via_gh_filtered, normalize_due_on_iso, parse_issue_url,
    parse_milestone_value, today_utc_ymd, update_repo_milestone_via_gh, IssueToolEvent,
    MilestoneCacheStore, MilestoneInfo,
};
use crate::hooks::{resolve_workspace_path, run_hook_from_stdio};
use crate::install::{detect_repo_root, run_install, InstallMode, InstallOptions, InstallTarget};
use crate::metrics::MetricsStore;
use crate::plan::load_plan_summary;
use crate::pr::{parse_pr_number, parse_pr_repo, parse_pr_state, parse_review_status, PrTracking};
use crate::routing::{
    merge_catalog_providers, normalize_mode_str, parse_orchestrator_capabilities_detailed,
    refresh_catalog_from_opencode, resolve_global_routing_config_path, resolve_routing,
    save_global_routing_override, CatalogStore,
};
use crate::state::{
    now_secs, truncate_chars, BoulderStore, LoadStatus, DEFAULT_MAX_CONTINUATIONS,
};

fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    if *i + 1 >= args.len() {
        return Err(format!("missing value for {}", flag));
    }
    let val = &args[*i + 1];
    if val.starts_with('-') {
        return Err(format!("missing value for {} (got flag '{}')", flag, val));
    }
    *i += 1;
    Ok(val.clone())
}

fn parse_flag_val(tok: &str, args: &[String], i: &mut usize, name: &str) -> Result<Option<String>, String> {
    if tok == name {
        Ok(Some(next_val(args, i, name)?))
    } else if let Some(rest) = tok.strip_prefix(&format!("{}=", name)) {
        if rest.is_empty() {
            Err(format!("missing value for {}", name))
        } else {
            Ok(Some(rest.to_string()))
        }
    } else {
        Ok(None)
    }
}

fn set_single_cid(slot: &mut Option<String>, val: String) -> Result<(), String> {
    if slot.is_some() {
        return Err("duplicate --conversation-id flag".to_string());
    }
    if val.trim().is_empty() {
        return Err("--conversation-id must be non-empty".to_string());
    }
    *slot = Some(val);
    Ok(())
}

fn match_flag(tok: &str, args: &[String], i: &mut usize, names: &[&str]) -> Result<Option<String>, String> {
    for name in names {
        if let Some(val) = parse_flag_val(tok, args, i, name)? {
            return Ok(Some(val));
        }
    }
    Ok(None)
}

/// Return true if `event` is a supported Antigravity lifecycle hook name.
pub fn is_valid_hook_event(event: &str) -> bool {
    matches!(
        event.trim().to_ascii_lowercase().as_str(),
        "sessionstart" | "preinvocation" | "postinvocation" | "pretooluse" | "posttooluse" | "stop"
    )
}

fn print_usage() {
    eprintln!(
        "Usage: agentwf [--state-dir DIR] <command> [options]\n\
         Commands:\n  \
           status   [-c ID] [--json]\n  \
           init     -c ID -g GOAL [-i ITEM]... [--plan PATH] [--mode boulder|ultrawork|auto_swarm] [--max-continuations N] [-w PATH]...\n  \
           pause    -c ID\n  \
           resume   -c ID\n  \
           done     -c ID -i SELECTOR\n  \
           clear    (-c ID | --all | --older-than DAYS)\n  \
           plan     status -c ID [--cwd DIR] [--json]\n  \
           plan     bind -c ID PATH\n  \
           plan     clear -c ID\n  \
           issue    status -c ID [--json]\n  \
           issue    link -c ID --url URL [--title TITLE] [--board-added] [--milestone VALUE]\n  \
           issue    clear -c ID\n  \
           issue    templates [--cwd DIR] [--json]\n  \
           issue    sync [--repo OWNER/REPO] [--cwd DIR] [--with-files] [--gh-bin PATH] [--json]\n  \
           issue    check-dup [--title TEXT] [--body TEXT] [--issue N] [--pr N] [-c ID] [--files CSV]... [--threshold FLOAT] [--repo OWNER/REPO] [--cwd DIR] [--refresh] [--strict] [--gh-bin PATH] [--json]\n  \
           issue    audit [--repo OWNER/REPO] [--cwd DIR] [--with-files] [--threshold FLOAT] [--strict] [--gh-bin PATH] [--json]\n  \
           issue    ack-dup -c ID (--number N... | --clear)\n  \
           milestone status -c ID [--cwd DIR] [--json]\n  \
           milestone list [--repo OWNER/REPO] [--cwd DIR] [--refresh] [--gh-bin PATH] [--json]\n  \
           milestone sync [--repo OWNER/REPO] [--cwd DIR] [--state open|closed|all] [--gh-bin PATH] [--json]\n  \
           milestone create --title TITLE [--due YYYY-MM-DD] [--description DESC] [--repo OWNER/REPO] [--cwd DIR] [--gh-bin PATH] [--json]\n  \
           milestone update --number N [--title TITLE] [--due YYYY-MM-DD|none] [--description DESC] [--state open|closed] [--repo OWNER/REPO] [--cwd DIR] [--gh-bin PATH] [--json]\n  \
           milestone close --number N [--repo OWNER/REPO] [--cwd DIR] [--gh-bin PATH] [--json]\n  \
           milestone assign [-c ID] (--number N | --title TITLE) [--issue N | --pr-number N] [--pr] [--apply] [--repo OWNER/REPO] [--cwd DIR] [--gh-bin PATH]\n  \
           milestone audit [--repo OWNER/REPO] [--cwd DIR] [--exclude N]... [--exclude-label LABEL]... [--strict] [--gh-bin PATH] [--json]\n  \
           milestone clear -c ID\n  \
           swarm    status -c ID [--json]\n  \
           swarm    clear -c ID\n  \
           routing  status [--cwd DIR] [--category CAT] [--prompt TEXT] [--json]\n  \
           routing  refresh [--from-capabilities FILE|-] [--opencode-bin PATH] [--json]\n  \
           routing  set [--mode hybrid|gemini|deepseek] [--deepseek true|false] [--deepseek-driver NAME] [--deepseek-instance ID] [--deepseek-deep MODEL] [--deepseek-fast MODEL] [--gemini-verifier MODEL] [--clear-pins] [--config PATH]\n  \
           routing  clear-cache\n  \
           config   status [--cwd DIR] [--config PATH] [--json]\n  \
           config   set [--require-peer-review true|false] [--require-pr-merged true|false] [--require-issue-link true|false] [--require-swarm-verifier true|false] [--require-milestone auto|true|false] [--require-no-duplicates auto|true|false] [--pre-tool-guards true|false] [--inject-workspace-context true|false] [--auto-promote-on-edit true|false] [--check-comment-slop true|false] [--disable-quality-guard true|false] [--max-continuations N] [--context-rot-steps N] [--context-rot-bytes N] [--clear] [--config PATH]\n  \
           context  [--cwd DIR] [-c ID] [--json]\n  \
           pr       status -c ID [--json]\n  \
           pr       set -c ID [--url URL] [--state OPEN|MERGED|CLOSED] [--auto-merge true|false] [--milestone VALUE]\n  \
           pr       review -c ID --provider NAME --status none|pending|approved|changes_requested [--model MODEL]\n  \
           pr       clear -c ID\n  \
           stats    [--json] [--reset]\n  \
           hook     [--codex] <Event>\n  \
           install  (--dry-run | --apply | --uninstall) [--target antigravity|codex|all]\n           \
                    [--plugin-dir PATH] [--hooks-file PATH] [--codex-hooks-file PATH]\n           \
                    [--bin-dir PATH] [--backup-dir PATH] [--json]"
    );
}

fn format_milestone_label(num: Option<u64>, title: &str) -> Option<String> {
    let trimmed = title.trim();
    match (num.filter(|&n| n >= 1), !trimmed.is_empty()) {
        (Some(n), true) => Some(format!("#{} {}", n, trimmed)),
        (Some(n), false) => Some(format!("#{}", n)),
        (None, true) => Some(trimmed.to_string()),
        (None, false) => None,
    }
}

fn apply_milestone_update(
    cur_num: &mut Option<u64>,
    cur_title: &mut String,
    new_num: Option<u64>,
    new_title: Option<&str>,
    allow_clear: bool,
) {
    let clean_num = new_num.filter(|&n| n >= 1);
    let clean_title = new_title
        .map(|s| truncate_chars(s.trim(), 120))
        .filter(|s| {
            !s.is_empty() && !s.eq_ignore_ascii_case("none") && !s.eq_ignore_ascii_case("null")
        });
    match (clean_num, clean_title) {
        (Some(n), Some(t)) => {
            *cur_num = Some(n);
            *cur_title = t;
        }
        (Some(n), None) => {
            if *cur_num != Some(n) {
                cur_title.clear();
            }
            *cur_num = Some(n);
        }
        (None, Some(t)) => {
            if !cur_title.eq_ignore_ascii_case(&t) {
                *cur_num = None;
            }
            *cur_title = t;
        }
        (None, None) => {
            if allow_clear {
                *cur_num = None;
                cur_title.clear();
            }
        }
    }
}

fn current_dir_fallback(cwd: Option<String>) -> String {
    cwd.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string())
    })
}

fn milestone_alerts<'a>(
    milestones: &'a [MilestoneInfo],
    today_ymd: &str,
) -> (Vec<&'a MilestoneInfo>, Vec<&'a MilestoneInfo>) {
    let mut completable = Vec::new();
    let mut overdue = Vec::new();
    for m in milestones {
        if !m.state.eq_ignore_ascii_case("open") {
            continue;
        }
        if m.open_issues == 0 && m.closed_issues > 0 {
            completable.push(m);
        }
        if m.open_issues > 0 {
            if let Some(due_day) = m.due_on.get(..10) {
                if due_day.is_ascii() && due_day < today_ymd {
                    overdue.push(m);
                }
            }
        }
    }
    (completable, overdue)
}

fn cmd_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
                Ok(None) => {
                    eprintln!("Unknown argument for status: {}", tok);
                    return 2;
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        i += 1;
    }

    let store = BoulderStore::new(state_dir);
    if let Some(id) = cid {
        let (state, status) = store.load(&id);
        if as_json {
            let out = json!({
                "status": status,
                "state": state,
                "state_dir": store.state_dir().to_string_lossy(),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            return 0;
        }
        let pending = state.checklist.iter().filter(|item| !item.done).count();
        println!("State dir: {}", store.state_dir().display());
        println!("Conversation: {} ({:?})", state.conversation_id, status);
        let phase = if !state.phase.trim().is_empty() {
            state.phase.as_str()
        } else {
            state.compute_phase()
        };
        println!(
            "Active: {} | Paused: {} | Mode: {} | Continuation: {}/{}",
            state.active, state.paused, state.mode, state.continuation_count, state.max_continuations
        );
        println!("Phase: {}", phase);
        if !state.goal.is_empty() {
            println!("Goal: {}", state.goal);
        }
        println!(
            "Dirty files: {} | Checklist pending: {}/{} | Last verify ok: {:?}",
            state.dirty_files.len(),
            pending,
            state.checklist.len(),
            state.last_verification_ok
        );
        if !state.plan_steps.is_empty() {
            let steps_done = state.plan_steps.iter().filter(|item| item.done).count();
            println!("Plan steps: {}/{}", steps_done, state.plan_steps.len());
        }
        if state.dynamic_promoted {
            println!("Dynamic promoted: true");
        }
        if !state.compound_notes.is_empty() {
            println!("Compound notes: {}", state.compound_notes.len());
        }
        if !state.plan_file.trim().is_empty() {
            println!("Plan: {}", state.plan_file);
        }
        let issue_ms = format_milestone_label(
            state.issues.milestone_number,
            &state.issues.milestone,
        );
        if !state.issues.linked.is_empty()
            || !state.issues.pr_closes_refs.is_empty()
            || issue_ms.is_some()
        {
            println!(
                "Issues: linked={} pr_closes_refs={:?}{}",
                state.issues.linked.len(),
                state.issues.pr_closes_refs,
                issue_ms
                    .map(|m| format!(" milestone={}", m))
                    .unwrap_or_default()
            );
        }
        if let Some(swarm_part) = state.swarm.format_summary_part() {
            println!("Swarm: {}", swarm_part);
        }
        let pr_ms = format_milestone_label(state.pr.milestone_number, &state.pr.milestone);
        if !state.pr.url.is_empty()
            || !state.pr.state.is_empty()
            || !state.pr.review_status.is_empty()
            || state.pr.auto_merge_enabled
            || pr_ms.is_some()
        {
            println!(
                "PR: state={} number={:?} auto_merge={} review={} ({}{}){} url={}",
                if state.pr.state.is_empty() {
                    "-"
                } else {
                    state.pr.state.as_str()
                },
                state.pr.number,
                state.pr.auto_merge_enabled,
                if state.pr.review_status.is_empty() {
                    "none"
                } else {
                    state.pr.review_status.as_str()
                },
                if state.pr.review_provider.is_empty() {
                    "-"
                } else {
                    state.pr.review_provider.as_str()
                },
                if state.pr.review_model.is_empty() {
                    String::new()
                } else {
                    format!(":{}", state.pr.review_model)
                },
                pr_ms
                    .map(|m| format!(" milestone={}", m))
                    .unwrap_or_default(),
                if state.pr.url.is_empty() {
                    "-"
                } else {
                    state.pr.url.as_str()
                }
            );
        }
        return 0;
    }

    let listed = store.list_states();
    if as_json {
        let items: Vec<Value> = listed
            .into_iter()
            .map(|(s, st)| {
                let mut v = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("_status".to_string(), json!(st));
                }
                v
            })
            .collect();
        let out = json!({
            "state_dir": store.state_dir().to_string_lossy(),
            "states": items,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    println!(
        "State dir: {} ({} conversations)",
        store.state_dir().display(),
        listed.len()
    );
    for (s, st) in listed {
        let pending = s.checklist.iter().filter(|item| !item.done).count();
        println!(
            "- {} [{:?}] mode={} active={} paused={} dirty={} pending={} cont={}/{}",
            s.conversation_id,
            st,
            s.mode,
            s.active,
            s.paused,
            s.dirty_files.len(),
            pending,
            s.continuation_count,
            s.max_continuations
        );
    }
    0
}

fn cmd_init(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut goal: Option<String> = None;
    let mut items: Vec<String> = Vec::new();
    let mut mode = "boulder".to_string();
    let mut max_c = DEFAULT_MAX_CONTINUATIONS;
    let mut workspaces: Vec<String> = Vec::new();
    let mut plan_file: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return 2;
                }
                true
            }
            Ok(None) => false,
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--goal", "-g"]) {
                Ok(Some(v)) => {
                    goal = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--item", "-i"]) {
                Ok(Some(v)) => {
                    items.push(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--mode"]) {
                Ok(Some(v)) => {
                    if !matches!(v.as_str(), "boulder" | "ultrawork" | "auto_swarm") {
                        eprintln!("Invalid --mode: {} (expected boulder|ultrawork|auto_swarm)", v);
                        return 2;
                    }
                    mode = v;
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--max-continuations"]) {
                Ok(Some(v)) => {
                    match v.parse::<usize>() {
                        Ok(n) if n >= 1 => max_c = n,
                        _ => {
                            eprintln!("Invalid --max-continuations: {}", v);
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--workspace", "-w"]) {
                Ok(Some(v)) => {
                    workspaces.push(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--plan"]) {
                Ok(Some(v)) => {
                    plan_file = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        if !matched {
            eprintln!("Unknown argument for init: {}", tok);
            return 2;
        }
        i += 1;
    }

    let (Some(id), Some(g)) = (cid, goal) else {
        eprintln!("init requires --conversation-id and --goal");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    match store.init_boulder_with_plan(
        &id,
        &g,
        &items,
        &mode,
        max_c,
        &workspaces,
        plan_file.as_deref(),
    ) {
        Ok(state) => {
            println!("{}", serde_json::to_string_pretty(&state).unwrap());
            0
        }
        Err(err) => {
            eprintln!("Error initializing state: {}", err);
            1
        }
    }
}

fn require_single_cid(args: &[String], cmd: &str) -> Result<String, i32> {
    let mut cid: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return Err(2);
                }
            }
            Ok(None) => {
                eprintln!("Unknown argument for {}: {}", cmd, tok);
                return Err(2);
            }
            Err(err) => {
                eprintln!("Error: {}", err);
                return Err(2);
            }
        }
        i += 1;
    }
    cid.ok_or_else(|| {
        eprintln!("{} requires --conversation-id", cmd);
        2
    })
}

fn cmd_pause_resume(args: &[String], state_dir: Option<&Path>, paused: bool) -> i32 {
    let label = if paused { "pause" } else { "resume" };
    let cid = match require_single_cid(args, label) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.set_paused(&cid, paused);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    if paused {
        println!("Paused {}", state.conversation_id);
    } else {
        println!("Resumed {} (continuation_count reset to 0)", state.conversation_id);
    }
    0
}

fn cmd_done(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut item: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return 2;
                }
                true
            }
            Ok(None) => false,
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--item", "-i"]) {
                Ok(Some(v)) => {
                    item = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        if !matched {
            eprintln!("Unknown argument for done: {}", tok);
            return 2;
        }
        i += 1;
    }
    let (Some(id), Some(sel)) = (cid, item) else {
        eprintln!("done requires --conversation-id and --item");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (state, matched) = store.mark_checklist_done(&id, &sel, true);
    if !matched {
        eprintln!("Error: checklist item not found: {}", sel);
        return 1;
    }
    println!("Marked {} done in {}", sel, state.conversation_id);
    0
}

fn cmd_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut all = false;
    let mut older_than: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--all" {
            all = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--older-than"]) {
                    Ok(Some(v)) => {
                        if older_than.is_some() {
                            eprintln!("Error: duplicate --older-than flag");
                            return 2;
                        }
                        match v.trim().parse::<u64>() {
                            Ok(days) if days >= 1 => older_than = Some(days),
                            _ => {
                                eprintln!(
                                    "Invalid --older-than: {} (expected positive integer >= 1)",
                                    v
                                );
                                return 2;
                            }
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for clear: {}", tok);
                return 2;
            }
        }
        i += 1;
    }
    let selected = usize::from(cid.is_some()) + usize::from(all) + usize::from(older_than.is_some());
    if selected != 1 {
        eprintln!("clear requires exactly one of --conversation-id, --all, or --older-than");
        return 2;
    }
    let store = BoulderStore::new(state_dir);
    if all {
        match store.clear_all() {
            Ok(n) => {
                println!("Cleared {} state file(s)", n);
                0
            }
            Err(err) => {
                eprintln!("Error clearing states: {}", err);
                1
            }
        }
    } else if let Some(days) = older_than {
        match store.clear_older_than(days) {
            Ok(n) => {
                println!(
                    "Cleared {} stale state file(s) older than {} day(s)",
                    n, days
                );
                0
            }
            Err(err) => {
                eprintln!("Error clearing stale states: {}", err);
                1
            }
        }
    } else {
        let id = cid.unwrap();
        match store.clear(&id) {
            Ok(true) => {
                println!("Cleared {}", id);
                0
            }
            Ok(false) => {
                println!("No state file for {}", id);
                0
            }
            Err(err) => {
                eprintln!("Error clearing state: {}", err);
                1
            }
        }
    }
}

fn cmd_pr(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!("pr requires subcommand: status | set | review | clear");
        return 2;
    }
    let sub = args[0].as_str();
    let sub_args = &args[1..];
    match sub {
        "status" => cmd_pr_status(sub_args, state_dir),
        "set" => cmd_pr_set(sub_args, state_dir),
        "review" => cmd_pr_review(sub_args, state_dir),
        "clear" => cmd_pr_clear(sub_args, state_dir),
        other => {
            eprintln!("Unknown pr subcommand: {} (expected status|set|review|clear)", other);
            2
        }
    }
}

fn cmd_pr_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
                Ok(None) => {
                    eprintln!("Unknown argument for pr status: {}", tok);
                    return 2;
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        i += 1;
    }
    let Some(id) = cid else {
        eprintln!("pr status requires --conversation-id");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(&id);
    if as_json {
        let out = json!({
            "status": status,
            "conversation_id": state.conversation_id,
            "pr": state.pr,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    let pr_ms = format_milestone_label(state.pr.milestone_number, &state.pr.milestone);
    println!(
        "PR [{}] ({:?}): state={} number={:?} auto_merge={} review={} provider={}{}{} url={}",
        state.conversation_id,
        status,
        if state.pr.state.is_empty() {
            "-"
        } else {
            state.pr.state.as_str()
        },
        state.pr.number,
        state.pr.auto_merge_enabled,
        if state.pr.review_status.is_empty() {
            "none"
        } else {
            state.pr.review_status.as_str()
        },
        if state.pr.review_provider.is_empty() {
            "-"
        } else {
            state.pr.review_provider.as_str()
        },
        if state.pr.review_model.is_empty() {
            String::new()
        } else {
            format!(" model={}", state.pr.review_model)
        },
        pr_ms
            .map(|m| format!(" milestone={}", m))
            .unwrap_or_default(),
        if state.pr.url.is_empty() {
            "-"
        } else {
            state.pr.url.as_str()
        }
    );
    0
}

fn cmd_pr_set(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut url: Option<String> = None;
    let mut pr_state: Option<&'static str> = None;
    let mut auto_merge: Option<bool> = None;
    let mut milestone: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return 2;
                }
                true
            }
            Ok(None) => false,
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--url"]) {
                Ok(Some(v)) => {
                    url = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--state"]) {
                Ok(Some(v)) => {
                    match parse_pr_state(&v) {
                        Some(norm) => pr_state = Some(norm),
                        None => {
                            eprintln!("Invalid --state: {} (expected OPEN|MERGED|CLOSED)", v);
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--auto-merge"]) {
                Ok(Some(v)) => {
                    match v.trim().to_ascii_lowercase().as_str() {
                        "true" => auto_merge = Some(true),
                        "false" => auto_merge = Some(false),
                        _ => {
                            eprintln!("Invalid --auto-merge: {} (expected true|false)", v);
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--milestone"]) {
                Ok(Some(v)) => {
                    milestone = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        if !matched {
            eprintln!("Unknown argument for pr set: {}", tok);
            return 2;
        }
        i += 1;
    }

    let Some(id) = cid else {
        eprintln!("pr set requires --conversation-id");
        return 2;
    };
    if url.is_none() && pr_state.is_none() && auto_merge.is_none() && milestone.is_none() {
        eprintln!("pr set requires at least one of --url, --state, --auto-merge, or --milestone");
        return 2;
    }

    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(&id) else {
        eprintln!("Error: failed to acquire state lock for {}", id);
        return 1;
    };
    let (mut state, status) = store.load(&id);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
        return 1;
    }

    if let Some(raw_url) = url {
        let trimmed = raw_url.trim();
        let clean = truncate_chars(trimmed, 512);
        let new_num = parse_pr_number(trimmed);
        let new_repo = parse_pr_repo(trimmed).unwrap_or_default();
        let switched = (!state.pr.url.is_empty() && state.pr.url != clean)
            || (state.pr.number.is_some() && new_num.is_some() && state.pr.number != new_num)
            || (!state.pr.repo.is_empty()
                && !new_repo.is_empty()
                && !state.pr.repo.eq_ignore_ascii_case(&new_repo));
        if switched {
            state.pr.state = "OPEN".to_string();
            state.pr.review_status.clear();
            state.pr.review_provider.clear();
            state.pr.review_model.clear();
            state.pr.review_task_id.clear();
            state.pr.auto_merge_enabled = false;
            state.pr.milestone.clear();
            state.pr.milestone_number = None;
        }
        state.pr.number = new_num;
        state.pr.repo = new_repo;
        state.pr.url = clean;
    }
    if let Some(norm_state) = pr_state {
        state.pr.state = norm_state.to_string();
    }
    if let Some(am) = auto_merge {
        state.pr.auto_merge_enabled = am;
    }
    if let Some(raw_ms) = milestone {
        let (ms_num, ms_title) = parse_milestone_value(&raw_ms);
        apply_milestone_update(
            &mut state.pr.milestone_number,
            &mut state.pr.milestone,
            ms_num,
            ms_title.as_deref(),
            true,
        );
    }
    state.pr.updated_at = now_secs();

    if let Err(err) = store.save(&mut state) {
        eprintln!("Error saving PR state: {}", err);
        return 1;
    }
    println!("{}", serde_json::to_string_pretty(&state.pr).unwrap());
    0
}

fn cmd_pr_review(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut review_status: Option<&'static str> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return 2;
                }
                true
            }
            Ok(None) => false,
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--provider"]) {
                Ok(Some(v)) => {
                    provider = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--model"]) {
                Ok(Some(v)) => {
                    model = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        let matched = if matched {
            true
        } else {
            match match_flag(tok, args, &mut i, &["--status"]) {
                Ok(Some(v)) => {
                    match parse_review_status(&v) {
                        Some(norm) => review_status = Some(norm),
                        None => {
                            eprintln!(
                                "Invalid --status: {} (expected none|pending|approved|changes_requested)",
                                v
                            );
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        };
        if !matched {
            eprintln!("Unknown argument for pr review: {}", tok);
            return 2;
        }
        i += 1;
    }

    let (Some(id), Some(prov), Some(status_norm)) = (cid, provider, review_status) else {
        eprintln!("pr review requires --conversation-id, --provider, and --status");
        return 2;
    };
    let clean_provider = truncate_chars(prov.trim(), 64);
    if clean_provider.is_empty() {
        eprintln!("pr review --provider must be non-empty");
        return 2;
    }
    let clean_model = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 128));

    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(&id) else {
        eprintln!("Error: failed to acquire state lock for {}", id);
        return 1;
    };
    let (mut state, load_status) = store.load(&id);
    if load_status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
        return 1;
    }

    let provider_changed = !state.pr.review_provider.is_empty()
        && !state.pr.review_provider.eq_ignore_ascii_case(&clean_provider);
    state.pr.review_provider = clean_provider;
    state.pr.review_status = if status_norm == "none" {
        String::new()
    } else {
        status_norm.to_string()
    };
    if status_norm == "none" {
        state.pr.review_model.clear();
    } else if let Some(m) = clean_model {
        state.pr.review_model = m;
    } else if provider_changed {
        state.pr.review_model.clear();
    }
    state.pr.updated_at = now_secs();

    if let Err(err) = store.save(&mut state) {
        eprintln!("Error saving PR review state: {}", err);
        return 1;
    }
    println!("{}", serde_json::to_string_pretty(&state.pr).unwrap());
    0
}

fn cmd_pr_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let cid = match require_single_cid(args, "pr clear") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(&cid) else {
        eprintln!("Error: failed to acquire state lock for {}", cid);
        return 1;
    };
    let (mut state, load_status) = store.load(&cid);
    if load_status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    if load_status == LoadStatus::Missing {
        println!("No state file for {}", cid);
        return 0;
    }
    state.pr = PrTracking::default();
    if let Err(err) = store.save(&mut state) {
        eprintln!("Error clearing PR state: {}", err);
        return 1;
    }
    println!("Cleared PR state in {}", state.conversation_id);
    0
}

fn cmd_stats(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut as_json = false;
    let mut reset = false;
    for tok in args {
        match tok.as_str() {
            "--json" => as_json = true,
            "--reset" => reset = true,
            other => {
                eprintln!("Unknown argument for stats: {}", other);
                return 2;
            }
        }
    }
    let store = MetricsStore::new(state_dir);
    if reset {
        if let Err(err) = store.reset() {
            eprintln!("Error resetting metrics: {}", err);
            return 1;
        }
        if !as_json {
            println!("Reset metrics at {}", store.path().display());
            return 0;
        }
    }
    let snap = store.load();
    if as_json {
        let out = json!({
            "metrics_file": store.path().to_string_lossy(),
            "metrics": snap,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    println!("Metrics file: {}", store.path().display());
    println!(
        "SessionStart: {} | PreInvocation: {} (injected: {}) | CodexEvents: {}",
        snap.session_start, snap.pre_invocation, snap.pre_invocation_injected, snap.codex_events
    );
    println!(
        "PostToolUse edits: {} | verify ok: {} | verify fail: {}",
        snap.post_tool_edits, snap.post_tool_verifications_ok, snap.post_tool_verifications_fail
    );
    println!(
        "Stop total: {} | continued: {} | loop_breaker_hits: {} | fail_open: {}",
        snap.stop_total, snap.stop_continued, snap.stop_loop_breaker_hits, snap.stop_fail_open
    );
    0
}

fn cmd_hook(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut is_codex = false;
    let mut event: Option<&str> = None;
    for tok in args {
        if tok == "--codex" && !is_codex {
            is_codex = true;
            continue;
        }
        if tok.starts_with('-') {
            eprintln!(
                "Error: unknown hook flag '{}' (usage: agentwf hook [--codex] <Event>)",
                tok
            );
            return 2;
        }
        if event.is_some() {
            eprintln!("Error: hook accepts exactly one event name");
            return 2;
        }
        event = Some(tok.as_str());
    }
    let Some(ev) = event else {
        eprintln!(
            "Error: hook requires one valid event ({})",
            if is_codex {
                "SessionStart|UserPromptSubmit|PostToolUse|Stop"
            } else {
                "SessionStart|PreInvocation|PostInvocation|PreToolUse|PostToolUse|Stop"
            }
        );
        return 2;
    };
    if is_codex {
        if !is_valid_codex_event(ev) {
            eprintln!(
                "Error: invalid Codex hook event '{}' (expected SessionStart|UserPromptSubmit|PostToolUse|Stop)",
                ev
            );
            return 2;
        }
        run_codex_hook_from_stdio(ev, state_dir)
    } else {
        if !is_valid_hook_event(ev) {
            eprintln!(
                "Error: invalid hook event '{}' (expected SessionStart|PreInvocation|PostInvocation|PreToolUse|PostToolUse|Stop)",
                ev
            );
            return 2;
        }
        run_hook_from_stdio(ev, state_dir)
    }
}

fn cmd_install(args: &[String]) -> i32 {
    let mut modes: Vec<InstallMode> = Vec::new();
    let mut target = InstallTarget::All;
    let mut plugin_dir: Option<PathBuf> = None;
    let mut hooks_file: Option<PathBuf> = None;
    let mut codex_hooks_file: Option<PathBuf> = None;
    let mut bin_dir: Option<PathBuf> = None;
    let mut backup_dir: Option<PathBuf> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--dry-run" => modes.push(InstallMode::DryRun),
            "--apply" => modes.push(InstallMode::Apply),
            "--uninstall" => modes.push(InstallMode::Uninstall),
            "--json" => as_json = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--target"]) {
                    Ok(Some(v)) => {
                        match v.as_str() {
                            "antigravity" => target = InstallTarget::Antigravity,
                            "codex" => target = InstallTarget::Codex,
                            "all" => target = InstallTarget::All,
                            _ => {
                                eprintln!(
                                    "Invalid --target: {} (expected antigravity|codex|all)",
                                    v
                                );
                                return 2;
                            }
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--plugin-dir"]) {
                        Ok(Some(v)) => {
                            plugin_dir = Some(PathBuf::from(v));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--hooks-file"]) {
                        Ok(Some(v)) => {
                            hooks_file = Some(PathBuf::from(v));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--codex-hooks-file"]) {
                        Ok(Some(v)) => {
                            codex_hooks_file = Some(PathBuf::from(v));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--bin-dir"]) {
                        Ok(Some(v)) => {
                            bin_dir = Some(PathBuf::from(v));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--backup-dir"]) {
                        Ok(Some(v)) => {
                            backup_dir = Some(PathBuf::from(v));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for install: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    if modes.is_empty() {
        eprintln!("Refusing to modify hook/plugin configs without an explicit mode (--dry-run | --apply | --uninstall).");
        return 2;
    }
    if modes.len() > 1 {
        eprintln!("Error: --dry-run, --apply, and --uninstall are mutually exclusive.");
        return 2;
    }
    let mode = modes[0];
    let home = PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()));
    let mut opts = InstallOptions::from_home(mode, target, detect_repo_root(), home);
    if let Some(p) = plugin_dir {
        opts.plugin_dir = p;
    }
    if let Some(p) = hooks_file {
        opts.agy_hooks_file = p;
    }
    if let Some(p) = codex_hooks_file {
        opts.codex_hooks_file = p;
    }
    if let Some(p) = bin_dir {
        opts.bin_dir = p;
    }
    if let Some(p) = backup_dir {
        opts.backup_dir = p;
    }

    let report = run_install(&opts);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        println!(
            "agentwf install {:?} target={:?} ok={} wrote_files={}",
            report.mode, report.target, report.ok, report.wrote_files
        );
        println!(
            "Bundle valid: {} (events: {})",
            report.bundle.valid,
            report.bundle.events.join(", ")
        );
        if let Some(ref b) = report.backup {
            println!("Backup verified={}: {}", b.verified, b.archive_path);
        }
        for note in &report.notes {
            println!("Note: {}", note);
        }
        for err in &report.errors {
            println!("  ERROR: {}", err);
        }
        for act in &report.actions {
            println!(
                "Target [{}]: {} -> {} (exists={})",
                act.target, act.action, act.destination.path, act.destination.exists
            );
        }
    }
    if report.ok { 0 } else { 1 }
}

fn cmd_plan(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!("plan requires subcommand: status | bind | clear");
        return 2;
    }
    let sub = args[0].as_str();
    let sub_args = &args[1..];
    match sub {
        "status" => cmd_plan_status(sub_args, state_dir),
        "bind" => cmd_plan_bind(sub_args, state_dir),
        "clear" => cmd_plan_clear(sub_args, state_dir),
        other => {
            eprintln!("Unknown plan subcommand: {} (expected status|bind|clear)", other);
            2
        }
    }
}

fn cmd_plan_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for plan status: {}", tok);
                return 2;
            }
        }
        i += 1;
    }
    let Some(id) = cid else {
        eprintln!("plan status requires --conversation-id");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(&id);
    let summary = if state.plan_file.trim().is_empty() {
        None
    } else {
        let resolved =
            resolve_workspace_path(&state.plan_file, &state.workspace_paths, cwd.as_deref());
        load_plan_summary(&resolved)
    };
    if as_json {
        let out = json!({
            "status": status,
            "conversation_id": state.conversation_id,
            "plan_file": state.plan_file,
            "summary": summary,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    if state.plan_file.trim().is_empty() {
        println!("Plan [{}] ({:?}): unbound", state.conversation_id, status);
    } else if let Some(s) = summary {
        println!(
            "Plan [{}] ({:?}): {} ({}/{} done, {} pending)",
            state.conversation_id, status, state.plan_file, s.done, s.total, s.pending
        );
        for item in s.pending_items.iter().take(5) {
            println!("  - [ ] L{}: {}", item.line, item.text);
        }
    } else {
        println!(
            "Plan [{}] ({:?}): {} (unreadable/missing)",
            state.conversation_id, status, state.plan_file
        );
    }
    0
}

fn cmd_plan_bind(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut plan_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                if let Err(err) = set_single_cid(&mut cid, v) {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
            Ok(None) => {
                if tok.starts_with('-') {
                    eprintln!("Unknown argument for plan bind: {}", tok);
                    return 2;
                }
                if plan_path.is_some() {
                    eprintln!("plan bind accepts exactly one plan path");
                    return 2;
                }
                plan_path = Some(tok.clone());
            }
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        }
        i += 1;
    }
    let (Some(id), Some(path)) = (cid, plan_path) else {
        eprintln!("plan bind requires --conversation-id and <path>");
        return 2;
    };
    let clean = path.trim();
    if clean.is_empty() {
        eprintln!("plan bind path must be non-empty");
        return 2;
    }
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.set_plan_file(&id, clean);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
        return 1;
    }
    println!("Bound plan {} to {}", state.plan_file, state.conversation_id);
    0
}

fn cmd_plan_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let cid = match require_single_cid(args, "plan clear") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.set_plan_file(&cid, "");
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    println!("Cleared plan binding in {}", state.conversation_id);
    0
}

fn cmd_issue(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!(
            "issue requires subcommand: status | link | clear | templates | sync | check-dup | audit | ack-dup"
        );
        return 2;
    }
    let sub = args[0].as_str();
    let sub_args = &args[1..];
    match sub {
        "status" => cmd_issue_status(sub_args, state_dir),
        "link" => cmd_issue_link(sub_args, state_dir),
        "clear" => cmd_issue_clear(sub_args, state_dir),
        "templates" => cmd_issue_templates(sub_args),
        "sync" => cmd_issue_sync(sub_args, state_dir),
        "check-dup" => cmd_issue_check_dup(sub_args, state_dir),
        "audit" => cmd_issue_audit(sub_args, state_dir),
        "ack-dup" => cmd_issue_ack_dup(sub_args, state_dir),
        other => {
            eprintln!(
                "Unknown issue subcommand: {} (expected status|link|clear|templates|sync|check-dup|audit|ack-dup)",
                other
            );
            2
        }
    }
}

fn cmd_issue_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
                Ok(None) => {
                    eprintln!("Unknown argument for issue status: {}", tok);
                    return 2;
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        i += 1;
    }
    let Some(id) = cid else {
        eprintln!("issue status requires --conversation-id");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(&id);
    if as_json {
        let out = json!({
            "status": status,
            "conversation_id": state.conversation_id,
            "issues": state.issues,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    let session_ms = format_milestone_label(
        state.issues.milestone_number,
        &state.issues.milestone,
    );
    println!(
        "Issues [{}] ({:?}): linked={} pr_closes_refs={:?}{}",
        state.conversation_id,
        status,
        state.issues.linked.len(),
        state.issues.pr_closes_refs,
        session_ms
            .map(|m| format!(" milestone={}", m))
            .unwrap_or_default()
    );
    for item in &state.issues.linked {
        let item_ms = format_milestone_label(item.milestone_number, &item.milestone);
        println!(
            "  - {}#{} board_added={}{} {} {}",
            if item.repo.is_empty() { "-" } else { &item.repo },
            item.number,
            item.board_added,
            item_ms
                .map(|m| format!(" milestone={}", m))
                .unwrap_or_default(),
            item.url,
            item.title
        );
    }
    0
}

fn cmd_issue_link(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut url: Option<String> = None;
    let mut title: Option<String> = None;
    let mut milestone: Option<String> = None;
    let mut board_added = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--board-added" {
            board_added = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--url"]) {
                    Ok(Some(v)) => {
                        url = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--title"]) {
                    Ok(Some(v)) => {
                        title = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--milestone"]) {
                    Ok(Some(v)) => {
                        milestone = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for issue link: {}", tok);
                return 2;
            }
        }
        i += 1;
    }
    let (Some(id), Some(raw_url)) = (cid, url) else {
        eprintln!("issue link requires --conversation-id and --url");
        return 2;
    };
    let trimmed_url = raw_url.trim();
    let Some((repo, number)) = parse_issue_url(trimmed_url) else {
        eprintln!(
            "Invalid issue --url: {} (expected https://github.com/<owner>/<repo>/issues/<n>)",
            trimmed_url
        );
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (_, status) = store.apply_issue_event(
        &id,
        IssueToolEvent::IssueFiledOrLinked {
            number: Some(number),
            repo: Some(repo.clone()),
            url: Some(trimmed_url.to_string()),
            title,
        },
    );
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
        return 1;
    }
    if board_added {
        let (_, b_status) = store.apply_issue_event(
            &id,
            IssueToolEvent::BoardItemAdded {
                number: Some(number),
                repo: Some(repo.clone()),
                url: Some(trimmed_url.to_string()),
            },
        );
        if b_status == LoadStatus::Corrupt {
            eprintln!("Error: failed to update issue state for {}.", id);
            return 1;
        }
    }
    if let Some(ref raw_ms) = milestone {
        let (ms_num, ms_title) = parse_milestone_value(raw_ms);
        if ms_num.is_some() || ms_title.is_some() {
            let (_, ms_status) = store.apply_issue_event(
                &id,
                IssueToolEvent::MilestoneAssigned {
                    target_number: Some(number),
                    repo: Some(repo),
                    url: Some(trimmed_url.to_string()),
                    milestone_number: ms_num,
                    milestone_title: ms_title,
                },
            );
            if ms_status == LoadStatus::Corrupt {
                eprintln!("Error: failed to update issue milestone state for {}.", id);
                return 1;
            }
        }
    }
    let (state, status) = store.load(&id);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: failed to update issue state for {}.", id);
        return 1;
    }
    println!("{}", serde_json::to_string_pretty(&state.issues).unwrap());
    0
}

fn cmd_issue_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let cid = match require_single_cid(args, "issue clear") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.clear_issues(&cid);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    if status == LoadStatus::Missing {
        println!("No state file for {}", cid);
        return 0;
    }
    println!("Cleared issue state in {}", state.conversation_id);
    0
}

fn cmd_issue_templates(args: &[String]) -> i32 {
    let mut cwd: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            match match_flag(tok, args, &mut i, &["--cwd"]) {
                Ok(Some(v)) => cwd = Some(v),
                Ok(None) => {
                    eprintln!("Unknown argument for issue templates: {}", tok);
                    return 2;
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        i += 1;
    }
    let dir = cwd.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string())
    });
    let templates = discover_github_templates(&[dir]);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&templates).unwrap());
        return 0;
    }
    if templates.is_empty() {
        println!("No .github templates found.");
        return 0;
    }
    if !templates.pr_template_path.is_empty() {
        println!(
            "PR template: {} (headings: {})",
            templates.pr_template_path,
            templates.pr_headings.join(", ")
        );
    }
    for t in &templates.issue_templates {
        println!(
            "Issue template: {} | name={} | labels=[{}]",
            t.file,
            t.name,
            t.labels.join(", ")
        );
    }
    if let Some(hint) = templates.format_directive_hint() {
        println!("Directive: {}", hint);
    }
    0
}

fn parse_threshold_arg(raw: &str) -> Result<f64, String> {
    let val = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("Invalid --threshold: {} (expected float)", raw))?;
    if !val.is_finite() {
        return Err(format!("Invalid --threshold: {} (must be finite)", raw));
    }
    Ok(val.clamp(0.1, 1.0))
}

fn parse_positive_u64_arg(raw: &str, flag: &str) -> Result<u64, String> {
    match raw.trim().parse::<u64>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "Invalid {}: {} (expected positive integer >= 1)",
            flag, raw
        )),
    }
}

fn is_high_confidence_dup(candidates: &[DuplicateCandidate]) -> bool {
    candidates.iter().any(|c| {
        c.score >= 0.60
            || matches!(
                c.kind,
                DuplicateKind::DuplicateWorkPr
                    | DuplicateKind::FileOverlapPr
                    | DuplicateKind::ActiveClaim
            )
    })
}

fn print_duplicate_pairs(heading: &str, pairs: &[DuplicatePair]) {
    if pairs.is_empty() {
        return;
    }
    println!("{} ({}):", heading, pairs.len());
    for p in pairs {
        println!(
            "  - #{} <-> #{} [{:?}] {:.0}% — {}",
            p.left_number,
            p.right_number,
            p.kind,
            p.score * 100.0,
            p.reason
        );
    }
}

fn refresh_work_snapshot(
    cache_store: &GithubWorkCacheStore,
    repo: &str,
    with_files: bool,
    gh_bin: Option<&str>,
) -> Result<RepoWorkSnapshot, String> {
    let (issues, prs) = fetch_repo_work_snapshot_via_gh(repo, with_files, gh_bin)?;
    let cache = cache_store
        .upsert_repo(repo, issues, prs)
        .map_err(|err| format!("failed saving work cache: {}", err))?;
    Ok(cache.find_repo(repo).cloned().unwrap_or_default())
}

fn cmd_issue_sync(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut with_files = false;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--with-files" => with_files = true,
            "--json" => as_json = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for issue sync: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    let Some(repo) = resolve_repo_for_cli(repo_arg, cwd) else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let cache_store = GithubWorkCacheStore::new(state_dir);
    let snap = match refresh_work_snapshot(&cache_store, &repo, with_files, gh_bin.as_deref()) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Error syncing work cache for {}: {}", repo, err);
            return 1;
        }
    };
    let audit = audit_repo_work_duplicates(&snap, 0.60);

    if as_json {
        let out = json!({
            "cache_path": cache_store.path().to_string_lossy(),
            "repo": audit.repo,
            "open_issues": audit.open_issues,
            "open_prs": audit.open_prs,
            "duplicate_issue_pairs": audit.duplicate_issue_pairs.len(),
            "duplicate_pr_pairs": audit.duplicate_pr_pairs.len(),
            "multi_pr_issue_collisions": audit.multi_pr_issue_collisions.len(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    println!(
        "Synced work cache for {} (issues={}, prs={}, with_files={}) -> {}",
        audit.repo,
        audit.open_issues,
        audit.open_prs,
        with_files,
        cache_store.path().display()
    );
    println!(
        "Summary (threshold=0.60): dup_issue_pairs={} dup_pr_pairs={} multi_pr_collisions={}",
        audit.duplicate_issue_pairs.len(),
        audit.duplicate_pr_pairs.len(),
        audit.multi_pr_issue_collisions.len()
    );
    0
}

fn cmd_issue_check_dup(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut title = String::new();
    let mut body = String::new();
    let mut issue_num: Option<u64> = None;
    let mut pr_num: Option<u64> = None;
    let mut cid: Option<String> = None;
    let mut files: Vec<String> = Vec::new();
    let mut threshold = 0.40_f64;
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut refresh = false;
    let mut strict = false;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--refresh" => refresh = true,
            "--strict" => strict = true,
            "--json" => as_json = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--title"]) {
                    Ok(Some(v)) => {
                        title = v;
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--body"]) {
                        Ok(Some(v)) => {
                            body = v;
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--issue"]) {
                        Ok(Some(v)) => {
                            match parse_positive_u64_arg(&v, "--issue") {
                                Ok(n) => issue_num = Some(n),
                                Err(err) => {
                                    eprintln!("{}", err);
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--pr"]) {
                        Ok(Some(v)) => {
                            match parse_positive_u64_arg(&v, "--pr") {
                                Ok(n) => pr_num = Some(n),
                                Err(err) => {
                                    eprintln!("{}", err);
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                        Ok(Some(v)) => {
                            if let Err(err) = set_single_cid(&mut cid, v) {
                                eprintln!("Error: {}", err);
                                return 2;
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--files"]) {
                        Ok(Some(v)) => {
                            for part in v.split(',') {
                                let clean = part.trim();
                                if !clean.is_empty() {
                                    files.push(clean.to_string());
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--threshold"]) {
                        Ok(Some(v)) => {
                            match parse_threshold_arg(&v) {
                                Ok(t) => threshold = t,
                                Err(err) => {
                                    eprintln!("{}", err);
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--repo"]) {
                        Ok(Some(v)) => {
                            repo_arg = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for issue check-dup: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    if title.trim().is_empty() && issue_num.is_none() && pr_num.is_none() && cid.is_none() {
        eprintln!(
            "issue check-dup requires at least one of --title, --issue, --pr, or --conversation-id"
        );
        return 2;
    }

    let mut issue_refs: Vec<u64> = Vec::new();
    let mut exclude_issue_numbers: Vec<u64> = Vec::new();
    let mut exclude_pr_numbers: Vec<u64> = Vec::new();
    let mut acked_numbers: Vec<u64> = Vec::new();
    let mut workspace_paths: Vec<String> = Vec::new();
    let mut state_repo: Option<String> = None;
    let mut state_title_fallback: Option<String> = None;

    if let Some(n) = issue_num {
        issue_refs.push(n);
        exclude_issue_numbers.push(n);
    }
    if let Some(n) = pr_num {
        exclude_pr_numbers.push(n);
    }

    let exclude_linked_issues = title.trim().is_empty();
    if let Some(ref id) = cid {
        let store = BoulderStore::new(state_dir);
        let (st, load_status) = store.load(id);
        if load_status == LoadStatus::Corrupt {
            eprintln!("Error: state file for {} is corrupt.", id);
            return 1;
        }
        for linked in &st.issues.linked {
            if linked.number >= 1 {
                issue_refs.push(linked.number);
                if exclude_linked_issues {
                    exclude_issue_numbers.push(linked.number);
                }
            }
        }
        for &n in &st.issues.pr_closes_refs {
            if n >= 1 {
                issue_refs.push(n);
            }
        }
        if let Some(pn) = st.pr.number.or_else(|| parse_pr_number(&st.pr.url)) {
            exclude_pr_numbers.push(pn);
        }
        files.extend(st.dirty_files.iter().cloned());
        acked_numbers.extend(st.issues.acked_duplicate_numbers.iter().copied());
        workspace_paths = st.workspace_paths.clone();
        if !st.pr.repo.trim().is_empty() {
            state_repo = Some(st.pr.repo.trim().to_string());
        } else {
            state_repo = st
                .issues
                .linked
                .iter()
                .find_map(|item| (!item.repo.trim().is_empty()).then(|| item.repo.trim().to_string()));
        }
        state_title_fallback = st
            .issues
            .linked
            .iter()
            .find_map(|item| {
                let t = item.title.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
            .or_else(|| {
                let g = st.goal.trim();
                (!g.is_empty()).then(|| g.to_string())
            });
    }

    let dir = current_dir_fallback(cwd);
    let repo = repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or(state_repo)
        .or_else(|| detect_repo_from_git_config(&workspace_paths, Some(&dir)));
    let Some(repo) = repo else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let cache_store = GithubWorkCacheStore::new(state_dir);
    let cached_snap = cache_store
        .load()
        .and_then(|c| c.find_repo(&repo).cloned());
    let snap = if refresh || cached_snap.is_none() {
        let fetch_files = !files.is_empty() || pr_num.is_some();
        match refresh_work_snapshot(&cache_store, &repo, fetch_files, gh_bin.as_deref()) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("Error fetching work cache for {}: {}", repo, err);
                return 1;
            }
        }
    } else {
        cached_snap.unwrap()
    };

    if title.trim().is_empty() {
        if let Some(n) = issue_num {
            if let Some(found) = snap.issues.iter().find(|it| it.number == n) {
                title = found.title.clone();
            }
        }
    }
    if let Some(n) = pr_num {
        if let Some(found) = snap.prs.iter().find(|p| p.number == n) {
            if title.trim().is_empty() {
                title = found.title.clone();
            }
            issue_refs.extend(found.closes_issues.iter().copied());
            files.extend(found.files.iter().cloned());
        }
    }
    if title.trim().is_empty() {
        if let Some(fallback) = state_title_fallback {
            title = fallback;
        }
    }

    issue_refs.retain(|&n| n >= 1);
    issue_refs.sort_unstable();
    issue_refs.dedup();
    exclude_issue_numbers.sort_unstable();
    exclude_issue_numbers.dedup();
    exclude_pr_numbers.sort_unstable();
    exclude_pr_numbers.dedup();
    acked_numbers.sort_unstable();
    acked_numbers.dedup();

    let query = DuplicateQuery {
        title: &title,
        body: &body,
        issue_refs: &issue_refs,
        files: &files,
        exclude_issue_numbers: &exclude_issue_numbers,
        exclude_pr_numbers: &exclude_pr_numbers,
        acked_numbers: &acked_numbers,
        workspace_paths: &workspace_paths,
        min_score: threshold,
    };
    let candidates = check_duplicates_against_snapshot(&snap, &query);
    let has_high_confidence = is_high_confidence_dup(&candidates);
    let clean = !has_high_confidence;

    if as_json {
        let out = json!({
            "repo": snap.repo,
            "candidates": candidates,
            "has_high_confidence": has_high_confidence,
            "clean": clean,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else if candidates.is_empty() {
        println!(
            "No duplicates found for {} (threshold={:.2}).",
            snap.repo, threshold
        );
    } else {
        println!(
            "Duplicate check for {} (candidates={}, high_confidence={}, threshold={:.2}):",
            snap.repo,
            candidates.len(),
            has_high_confidence,
            threshold
        );
        for c in &candidates {
            let label = if c.is_pr {
                format!("PR#{}", c.number)
            } else {
                format!("#{}", c.number)
            };
            println!(
                "  - {} [{:?}] {:.0}% {} — {}",
                label,
                c.kind,
                c.score * 100.0,
                c.title,
                c.reason
            );
        }
    }

    if strict && has_high_confidence {
        1
    } else {
        0
    }
}

fn cmd_issue_audit(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut with_files = false;
    let mut threshold = 0.60_f64;
    let mut strict = false;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--with-files" => with_files = true,
            "--strict" => strict = true,
            "--json" => as_json = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--threshold"]) {
                        Ok(Some(v)) => {
                            match parse_threshold_arg(&v) {
                                Ok(t) => threshold = t,
                                Err(err) => {
                                    eprintln!("{}", err);
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for issue audit: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    let Some(repo) = resolve_repo_for_cli(repo_arg, cwd) else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let cache_store = GithubWorkCacheStore::new(state_dir);
    let snap = match refresh_work_snapshot(&cache_store, &repo, with_files, gh_bin.as_deref()) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Error auditing duplicates for {}: {}", repo, err);
            return 1;
        }
    };
    let audit = audit_repo_work_duplicates(&snap, threshold);
    let clean = audit.is_clean();

    if as_json {
        let out = json!({
            "repo": audit.repo,
            "open_issues": audit.open_issues,
            "open_prs": audit.open_prs,
            "duplicate_issue_pairs": audit.duplicate_issue_pairs,
            "duplicate_pr_pairs": audit.duplicate_pr_pairs,
            "multi_pr_issue_collisions": audit.multi_pr_issue_collisions,
            "clean": clean,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "Duplicate audit for {} (open_issues={}, open_prs={}, threshold={:.2}, clean={})",
            audit.repo, audit.open_issues, audit.open_prs, threshold, clean
        );
        print_duplicate_pairs("Multi-PR issue collisions", &audit.multi_pr_issue_collisions);
        print_duplicate_pairs("Duplicate PR pairs", &audit.duplicate_pr_pairs);
        print_duplicate_pairs("Duplicate issue pairs", &audit.duplicate_issue_pairs);
    }

    if strict && !clean {
        1
    } else {
        0
    }
}

fn cmd_issue_ack_dup(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut numbers: Vec<u64> = Vec::new();
    let mut clear = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--clear" {
            clear = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--number"]) {
                    Ok(Some(v)) => {
                        match parse_positive_u64_arg(&v, "--number") {
                            Ok(n) => numbers.push(n),
                            Err(err) => {
                                eprintln!("{}", err);
                                return 2;
                            }
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for issue ack-dup: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let Some(id) = cid else {
        eprintln!("issue ack-dup requires --conversation-id");
        return 2;
    };
    if clear == !numbers.is_empty() {
        eprintln!("issue ack-dup requires either --number N or --clear (mutually exclusive)");
        return 2;
    }

    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(&id) else {
        eprintln!("Error: failed to acquire state lock for {}", id);
        return 1;
    };
    let (mut state, status) = store.load(&id);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
        return 1;
    }

    if clear {
        state.issues.acked_duplicate_numbers.clear();
    } else {
        state.issues.acked_duplicate_numbers.extend(numbers);
        state.issues.acked_duplicate_numbers.sort_unstable();
        state.issues.acked_duplicate_numbers.dedup();
    }
    state.issues.last_updated_at = now_secs();

    if let Err(err) = store.save(&mut state) {
        eprintln!("Error saving acked duplicates: {}", err);
        return 1;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "conversation_id": state.conversation_id,
            "acked_duplicate_numbers": state.issues.acked_duplicate_numbers,
        }))
        .unwrap()
    );
    0
}

fn cmd_milestone(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!(
            "milestone requires subcommand: status | list | sync | create | update | close | assign | audit | clear"
        );
        return 2;
    }
    match args[0].as_str() {
        "status" => cmd_milestone_status(&args[1..], state_dir),
        "list" => cmd_milestone_list(&args[1..], state_dir),
        "sync" => cmd_milestone_sync(&args[1..], state_dir),
        "create" => cmd_milestone_create(&args[1..], state_dir),
        "update" => cmd_milestone_update(&args[1..], state_dir),
        "close" => cmd_milestone_close(&args[1..], state_dir),
        "assign" => cmd_milestone_assign(&args[1..], state_dir),
        "audit" => cmd_milestone_audit(&args[1..], state_dir),
        "clear" => cmd_milestone_clear(&args[1..], state_dir),
        other => {
            eprintln!(
                "Unknown milestone subcommand: {} (expected status|list|sync|create|update|close|assign|audit|clear)",
                other
            );
            2
        }
    }
}

fn cmd_milestone_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for milestone status: {}", tok);
                return 2;
            }
        }
        i += 1;
    }
    let Some(id) = cid else {
        eprintln!("milestone status requires --conversation-id");
        return 2;
    };

    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(&id);
    let repo = if !state.pr.repo.trim().is_empty() {
        Some(state.pr.repo.trim().to_string())
    } else if let Some(linked_repo) = state
        .issues
        .linked
        .iter()
        .find_map(|item| (!item.repo.trim().is_empty()).then(|| item.repo.trim().to_string()))
    {
        Some(linked_repo)
    } else {
        let eff_cwd = cwd.as_deref().map(str::to_string).or_else(|| {
            if state.workspace_paths.is_empty() {
                env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            }
        });
        detect_repo_from_git_config(&state.workspace_paths, eff_cwd.as_deref())
    };

    let cache_store = MilestoneCacheStore::new(state_dir);
    let cached_milestones: Vec<MilestoneInfo> = repo
        .as_deref()
        .and_then(|r| {
            cache_store
                .load()
                .and_then(|c| c.find_repo(r).map(|entry| entry.milestones.clone()))
        })
        .unwrap_or_default();
    let today = today_utc_ymd();
    let (completable, overdue) = milestone_alerts(&cached_milestones, &today);

    if as_json {
        let out = json!({
            "status": status,
            "conversation_id": state.conversation_id,
            "repo": repo,
            "cache_path": cache_store.path().to_string_lossy(),
            "issue_milestone": state.issues.milestone,
            "issue_milestone_number": state.issues.milestone_number,
            "linked_issues": state.issues.linked,
            "pr_milestone": state.pr.milestone,
            "pr_milestone_number": state.pr.milestone_number,
            "cached_milestones": cached_milestones,
            "completable": completable,
            "overdue": overdue,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    let issue_ms = format_milestone_label(state.issues.milestone_number, &state.issues.milestone)
        .unwrap_or_else(|| "-".to_string());
    let pr_ms = format_milestone_label(state.pr.milestone_number, &state.pr.milestone)
        .unwrap_or_else(|| "-".to_string());
    println!(
        "Milestone [{}] ({:?}): repo={} issue={} pr={}",
        state.conversation_id,
        status,
        repo.as_deref().unwrap_or("-"),
        issue_ms,
        pr_ms
    );
    for item in &state.issues.linked {
        let item_ms = format_milestone_label(item.milestone_number, &item.milestone)
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  - issue {}#{} milestone={}",
            if item.repo.is_empty() { "-" } else { &item.repo },
            item.number,
            item_ms
        );
    }
    if cached_milestones.is_empty() {
        println!("Cached milestones: none");
    } else {
        println!("Cached milestones ({}):", cached_milestones.len());
        for m in &cached_milestones {
            println!(
                "  - #{} {} [{}] due={} open={} closed={}",
                m.number,
                m.title,
                m.state,
                if m.due_on.is_empty() { "-" } else { &m.due_on },
                m.open_issues,
                m.closed_issues
            );
        }
    }
    for m in &completable {
        println!(
            "ALERT completable: #{} {} (open=0, closed={})",
            m.number, m.title, m.closed_issues
        );
    }
    for m in &overdue {
        println!(
            "ALERT overdue: #{} {} (due={}, open={})",
            m.number, m.title, m.due_on, m.open_issues
        );
    }
    0
}

fn cmd_milestone_list(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut refresh = false;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--refresh" => refresh = true,
            "--json" => as_json = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for milestone list: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    let dir = current_dir_fallback(cwd);
    let Some(repo) = repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| detect_repo_from_git_config(&[dir.clone()], Some(&dir)))
    else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let cache_store = MilestoneCacheStore::new(state_dir);
    let (milestones, updated_at) = if refresh {
        let fetched = match fetch_repo_milestones_via_gh(&repo, "open", gh_bin.as_deref()) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("Error fetching milestones for {}: {}", repo, err);
                return 1;
            }
        };
        let cache = match cache_store.upsert_repo(&repo, fetched) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("Error saving milestone cache: {}", err);
                return 1;
            }
        };
        if let Some(entry) = cache.find_repo(&repo) {
            (entry.milestones.clone(), entry.updated_at)
        } else {
            (Vec::new(), 0.0)
        }
    } else if let Some(entry) = cache_store.load().and_then(|c| c.find_repo(&repo).cloned()) {
        (entry.milestones, entry.updated_at)
    } else {
        (Vec::new(), 0.0)
    };

    let today = today_utc_ymd();
    let (completable, overdue) = milestone_alerts(&milestones, &today);
    if as_json {
        let out = json!({
            "cache_path": cache_store.path().to_string_lossy(),
            "repo": repo,
            "updated_at": updated_at,
            "milestones": milestones,
            "completable": completable,
            "overdue": overdue,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    if milestones.is_empty() {
        println!(
            "No cached milestones for {} (use --refresh or `agentwf milestone sync`)",
            repo
        );
        return 0;
    }
    println!("Milestones for {} ({}):", repo, milestones.len());
    for m in &milestones {
        println!(
            "  - #{} {} [{}] due={} open={} closed={}",
            m.number,
            m.title,
            m.state,
            if m.due_on.is_empty() { "-" } else { &m.due_on },
            m.open_issues,
            m.closed_issues
        );
    }
    for m in &completable {
        println!(
            "ALERT completable: #{} {} (open=0, closed={})",
            m.number, m.title, m.closed_issues
        );
    }
    for m in &overdue {
        println!(
            "ALERT overdue: #{} {} (due={}, open={})",
            m.number, m.title, m.due_on, m.open_issues
        );
    }
    0
}

fn cmd_milestone_sync(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut state_filter = "open".to_string();
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--repo"]) {
                Ok(Some(v)) => {
                    repo_arg = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--state"]) {
                    Ok(Some(v)) => {
                        let norm = v.trim().to_ascii_lowercase();
                        if !matches!(norm.as_str(), "open" | "closed" | "all") {
                            eprintln!("Invalid --state: {} (expected open|closed|all)", v);
                            return 2;
                        }
                        state_filter = norm;
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                    Ok(Some(v)) => {
                        gh_bin = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for milestone sync: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let dir = current_dir_fallback(cwd);
    let Some(repo) = repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| detect_repo_from_git_config(&[dir.clone()], Some(&dir)))
    else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let fetched = match fetch_repo_milestones_via_gh(&repo, &state_filter, gh_bin.as_deref()) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("Error syncing milestones for {}: {}", repo, err);
            return 1;
        }
    };
    let cache_store = MilestoneCacheStore::new(state_dir);
    let cache = match cache_store.upsert_repo(&repo, fetched) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Error saving milestone cache: {}", err);
            return 1;
        }
    };
    let milestones = cache
        .find_repo(&repo)
        .map(|e| e.milestones.clone())
        .unwrap_or_default();
    let today = today_utc_ymd();
    let (completable, overdue) = milestone_alerts(&milestones, &today);

    if as_json {
        let out = json!({
            "cache_path": cache_store.path().to_string_lossy(),
            "repo": repo,
            "state": state_filter,
            "count": milestones.len(),
            "milestones": milestones,
            "completable": completable,
            "overdue": overdue,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    println!(
        "Synced {} milestone(s) for {} (state={}) -> {}",
        milestones.len(),
        repo,
        state_filter,
        cache_store.path().display()
    );
    for m in &completable {
        println!(
            "ALERT completable: #{} {} (open=0, closed={})",
            m.number, m.title, m.closed_issues
        );
    }
    for m in &overdue {
        println!(
            "ALERT overdue: #{} {} (due={}, open={})",
            m.number, m.title, m.due_on, m.open_issues
        );
    }
    0
}

fn resolve_repo_for_cli(repo_arg: Option<String>, cwd: Option<String>) -> Option<String> {
    let dir = current_dir_fallback(cwd);
    repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| detect_repo_from_git_config(&[dir.clone()], Some(&dir)))
}

fn print_milestone_mutation(
    action: &str,
    repo: &str,
    cache_store: &MilestoneCacheStore,
    milestone: &MilestoneInfo,
    as_json: bool,
) {
    if as_json {
        let out = json!({
            "cache_path": cache_store.path().to_string_lossy(),
            "repo": repo,
            "milestone": milestone,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "{} milestone #{} {} [{}] due={} for {} -> {}",
            action,
            milestone.number,
            milestone.title,
            milestone.state,
            if milestone.due_on.is_empty() {
                "-"
            } else {
                &milestone.due_on
            },
            repo,
            cache_store.path().display()
        );
    }
}

fn cmd_milestone_create(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut title: Option<String> = None;
    let mut due_on: Option<String> = None;
    let mut description: Option<String> = None;
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--title"]) {
                Ok(Some(v)) => {
                    if v.trim().is_empty() {
                        eprintln!("--title must be non-empty");
                        return 2;
                    }
                    title = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--due"]) {
                    Ok(Some(v)) => {
                        match normalize_due_on_iso(&v) {
                            Ok(iso) => due_on = Some(iso),
                            Err(err) => {
                                eprintln!("Invalid --due: {}", err);
                                return 2;
                            }
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--description"]) {
                    Ok(Some(v)) => {
                        description = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                    Ok(Some(v)) => {
                        gh_bin = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for milestone create: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let Some(title) = title else {
        eprintln!("milestone create requires --title");
        return 2;
    };
    let Some(repo) = resolve_repo_for_cli(repo_arg, cwd) else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let created = match create_repo_milestone_via_gh(
        &repo,
        &title,
        due_on.as_deref(),
        description.as_deref(),
        gh_bin.as_deref(),
    ) {
        Ok(ms) => ms,
        Err(err) => {
            eprintln!("Error creating milestone for {}: {}", repo, err);
            return 1;
        }
    };
    let cache_store = MilestoneCacheStore::new(state_dir);
    if let Err(err) = cache_store.upsert_single(&repo, created.clone()) {
        eprintln!("Error saving milestone cache: {}", err);
        return 1;
    }
    print_milestone_mutation("Created", &repo, &cache_store, &created, as_json);
    0
}

fn cmd_milestone_update(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut number: Option<u64> = None;
    let mut title: Option<String> = None;
    let mut due_on: Option<String> = None;
    let mut clear_due_on = false;
    let mut description: Option<String> = None;
    let mut state: Option<String> = None;
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--number"]) {
                Ok(Some(v)) => {
                    match v.trim().parse::<u64>() {
                        Ok(n) if n >= 1 => number = Some(n),
                        _ => {
                            eprintln!(
                                "Invalid --number: {} (expected positive integer >= 1)",
                                v
                            );
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--title"]) {
                    Ok(Some(v)) => {
                        if v.trim().is_empty() {
                            eprintln!("--title must be non-empty");
                            return 2;
                        }
                        title = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--due"]) {
                    Ok(Some(v)) => {
                        let trimmed = v.trim();
                        if trimmed.eq_ignore_ascii_case("none")
                            || trimmed.eq_ignore_ascii_case("null")
                        {
                            clear_due_on = true;
                            due_on = None;
                        } else {
                            match normalize_due_on_iso(trimmed) {
                                Ok(iso) => {
                                    due_on = Some(iso);
                                    clear_due_on = false;
                                }
                                Err(err) => {
                                    eprintln!("Invalid --due: {}", err);
                                    return 2;
                                }
                            }
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--description"]) {
                    Ok(Some(v)) => {
                        description = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--state"]) {
                    Ok(Some(v)) => {
                        let norm = v.trim().to_ascii_lowercase();
                        if !matches!(norm.as_str(), "open" | "closed") {
                            eprintln!("Invalid --state: {} (expected open|closed)", v);
                            return 2;
                        }
                        state = Some(norm);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                    Ok(Some(v)) => {
                        gh_bin = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for milestone update: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let Some(number) = number else {
        eprintln!("milestone update requires --number");
        return 2;
    };
    if title.is_none()
        && due_on.is_none()
        && !clear_due_on
        && description.is_none()
        && state.is_none()
    {
        eprintln!(
            "milestone update requires at least one of --title, --due, --description, or --state"
        );
        return 2;
    }
    let Some(repo) = resolve_repo_for_cli(repo_arg, cwd) else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let updated = match update_repo_milestone_via_gh(
        &repo,
        number,
        title.as_deref(),
        due_on.as_deref(),
        clear_due_on,
        description.as_deref(),
        state.as_deref(),
        gh_bin.as_deref(),
    ) {
        Ok(ms) => ms,
        Err(err) => {
            eprintln!("Error updating milestone #{} for {}: {}", number, repo, err);
            return 1;
        }
    };
    let cache_store = MilestoneCacheStore::new(state_dir);
    if let Err(err) = cache_store.upsert_single(&repo, updated.clone()) {
        eprintln!("Error saving milestone cache: {}", err);
        return 1;
    }
    print_milestone_mutation("Updated", &repo, &cache_store, &updated, as_json);
    0
}

fn cmd_milestone_close(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut number: Option<u64> = None;
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--number"]) {
                Ok(Some(v)) => {
                    match v.trim().parse::<u64>() {
                        Ok(n) if n >= 1 => number = Some(n),
                        _ => {
                            eprintln!(
                                "Invalid --number: {} (expected positive integer >= 1)",
                                v
                            );
                            return 2;
                        }
                    }
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--cwd"]) {
                    Ok(Some(v)) => {
                        cwd = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                    Ok(Some(v)) => {
                        gh_bin = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for milestone close: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let Some(number) = number else {
        eprintln!("milestone close requires --number");
        return 2;
    };
    let Some(repo) = resolve_repo_for_cli(repo_arg, cwd) else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let closed = match update_repo_milestone_via_gh(
        &repo,
        number,
        None,
        None,
        false,
        None,
        Some("closed"),
        gh_bin.as_deref(),
    ) {
        Ok(ms) => ms,
        Err(err) => {
            eprintln!("Error closing milestone #{} for {}: {}", number, repo, err);
            return 1;
        }
    };
    let cache_store = MilestoneCacheStore::new(state_dir);
    if let Err(err) = cache_store.upsert_single(&repo, closed.clone()) {
        eprintln!("Error saving milestone cache: {}", err);
        return 1;
    }
    print_milestone_mutation("Closed", &repo, &cache_store, &closed, as_json);
    0
}

fn cmd_milestone_assign(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut ms_number: Option<u64> = None;
    let mut ms_title: Option<String> = None;
    let mut issue_num: Option<u64> = None;
    let mut pr_number: Option<u64> = None;
    let mut assign_pr = false;
    let mut apply = false;
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut gh_bin: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--pr" => assign_pr = true,
            "--apply" => apply = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                    Ok(Some(v)) => {
                        if let Err(err) = set_single_cid(&mut cid, v) {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--number"]) {
                        Ok(Some(v)) => {
                            match v.trim().parse::<u64>() {
                                Ok(n) if n >= 1 => ms_number = Some(n),
                                _ => {
                                    eprintln!(
                                        "Invalid --number: {} (expected positive integer >= 1)",
                                        v
                                    );
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--title"]) {
                        Ok(Some(v)) => {
                            if v.trim().is_empty() {
                                eprintln!("--title must be non-empty");
                                return 2;
                            }
                            ms_title = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--issue"]) {
                        Ok(Some(v)) => {
                            match v.trim().parse::<u64>() {
                                Ok(n) if n >= 1 => issue_num = Some(n),
                                _ => {
                                    eprintln!(
                                        "Invalid --issue: {} (expected positive integer >= 1)",
                                        v
                                    );
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--pr-number"]) {
                        Ok(Some(v)) => {
                            match v.trim().parse::<u64>() {
                                Ok(n) if n >= 1 => pr_number = Some(n),
                                _ => {
                                    eprintln!(
                                        "Invalid --pr-number: {} (expected positive integer >= 1)",
                                        v
                                    );
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--repo"]) {
                        Ok(Some(v)) => {
                            repo_arg = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for milestone assign: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    if issue_num.is_some() && pr_number.is_some() {
        eprintln!("milestone assign cannot accept both --issue and --pr-number");
        return 2;
    }
    if ms_number.is_some() == ms_title.is_some() {
        eprintln!("milestone assign requires exactly one of --number or --title");
        return 2;
    }

    if !apply {
        let Some(id) = cid else {
            eprintln!("milestone assign requires --conversation-id");
            return 2;
        };
        if pr_number.is_some() {
            eprintln!("--pr-number requires --apply");
            return 2;
        }
        let store = BoulderStore::new(state_dir);
        let Some(_lock) = store.lock_for(&id) else {
            eprintln!("Error: failed to acquire state lock for {}", id);
            return 1;
        };
        let (mut state, status) = store.load(&id);
        if status == LoadStatus::Corrupt {
            eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
            return 1;
        }

        let now = now_secs();
        let update_default = issue_num.is_none() && !assign_pr;
        if issue_num.is_some() || update_default {
            apply_milestone_update(
                &mut state.issues.milestone_number,
                &mut state.issues.milestone,
                ms_number,
                ms_title.as_deref(),
                false,
            );
            state.issues.last_updated_at = now;
        }
        if let Some(target_issue) = issue_num {
            for item in &mut state.issues.linked {
                if item.number == target_issue {
                    apply_milestone_update(
                        &mut item.milestone_number,
                        &mut item.milestone,
                        ms_number,
                        ms_title.as_deref(),
                        false,
                    );
                    item.updated_at = now;
                }
            }
        }
        let pr_open_or_numbered =
            state.pr.state.eq_ignore_ascii_case("OPEN") || state.pr.number.is_some();
        if assign_pr || (update_default && pr_open_or_numbered) {
            apply_milestone_update(
                &mut state.pr.milestone_number,
                &mut state.pr.milestone,
                ms_number,
                ms_title.as_deref(),
                false,
            );
            state.pr.updated_at = now;
        }

        if let Err(err) = store.save(&mut state) {
            eprintln!("Error saving milestone state: {}", err);
            return 1;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "conversation_id": state.conversation_id,
                "issues": state.issues,
                "pr": state.pr,
            }))
            .unwrap()
        );
        return 0;
    }

    // --apply path: resolve repo, milestone_number, and target_number before calling gh.
    let store = BoulderStore::new(state_dir);
    let snapshot = if let Some(ref id) = cid {
        let (st, status) = store.load(id);
        if status == LoadStatus::Corrupt {
            eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
            return 1;
        }
        Some(st)
    } else {
        if issue_num.is_none() && pr_number.is_none() {
            eprintln!(
                "milestone assign --apply without --conversation-id requires --issue or --pr-number"
            );
            return 2;
        }
        None
    };

    let dir = current_dir_fallback(cwd);
    let repo = repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| {
            snapshot.as_ref().and_then(|st| {
                let pr_repo = st.pr.repo.trim();
                if !pr_repo.is_empty() {
                    Some(pr_repo.to_string())
                } else {
                    st.issues.linked.iter().find_map(|item| {
                        let r = item.repo.trim();
                        (!r.is_empty()).then(|| r.to_string())
                    })
                }
            })
        })
        .or_else(|| {
            let ws = snapshot
                .as_ref()
                .map(|st| st.workspace_paths.as_slice())
                .unwrap_or(&[]);
            detect_repo_from_git_config(ws, Some(&dir))
        });
    let Some(repo) = repo else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let resolved_ms_number = if let Some(n) = ms_number {
        n
    } else {
        let title_needle = ms_title.as_deref().unwrap_or("").trim();
        let cache_store = MilestoneCacheStore::new(state_dir);
        let found = cache_store.load().and_then(|cache| {
            cache.find_repo(&repo).and_then(|entry| {
                entry
                    .milestones
                    .iter()
                    .find(|m| {
                        m.state.eq_ignore_ascii_case("open")
                            && m.title.trim().eq_ignore_ascii_case(title_needle)
                    })
                    .or_else(|| {
                        entry
                            .milestones
                            .iter()
                            .find(|m| m.title.trim().eq_ignore_ascii_case(title_needle))
                    })
                    .map(|m| m.number)
            })
        });
        let Some(n) = found else {
            eprintln!(
                "Error: milestone {:?} not found in cache for {}; pass --number or run `agentwf milestone sync --repo {}`",
                title_needle, repo, repo
            );
            return 1;
        };
        n
    };

    let target_number = if let Some(n) = issue_num {
        n
    } else if let Some(n) = pr_number {
        n
    } else if let Some(ref st) = snapshot {
        let pr_open = st.pr.state.eq_ignore_ascii_case("OPEN")
            || (st.pr.state.is_empty() && st.pr.number.is_some());
        if (assign_pr || pr_open) && st.pr.number.is_some() {
            st.pr.number.unwrap()
        } else {
            eprintln!(
                "Error: could not resolve target issue/PR number from state; pass --issue N or --pr-number N"
            );
            return 2;
        }
    } else {
        eprintln!(
            "milestone assign --apply without --conversation-id requires --issue or --pr-number"
        );
        return 2;
    };

    if let Err(err) = assign_issue_milestone_via_gh(
        &repo,
        target_number,
        resolved_ms_number,
        gh_bin.as_deref(),
    ) {
        eprintln!(
            "Error assigning milestone #{} to {}#{}: {}",
            resolved_ms_number, repo, target_number, err
        );
        return 1;
    }

    if let Some(id) = cid {
        let Some(_lock) = store.lock_for(&id) else {
            eprintln!("Error: failed to acquire state lock for {}", id);
            return 1;
        };
        let (mut state, status) = store.load(&id);
        if status == LoadStatus::Corrupt {
            eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", id);
            return 1;
        }

        let now = now_secs();
        let effective_assign_pr = assign_pr || pr_number.is_some();
        let update_default = issue_num.is_none() && !effective_assign_pr;
        if issue_num.is_some() || update_default {
            apply_milestone_update(
                &mut state.issues.milestone_number,
                &mut state.issues.milestone,
                Some(resolved_ms_number),
                ms_title.as_deref(),
                false,
            );
            state.issues.last_updated_at = now;
        }
        if let Some(target_issue) = issue_num {
            for item in &mut state.issues.linked {
                if item.number == target_issue {
                    apply_milestone_update(
                        &mut item.milestone_number,
                        &mut item.milestone,
                        Some(resolved_ms_number),
                        ms_title.as_deref(),
                        false,
                    );
                    item.updated_at = now;
                }
            }
        }
        let pr_open_or_numbered =
            state.pr.state.eq_ignore_ascii_case("OPEN") || state.pr.number.is_some();
        if effective_assign_pr || (update_default && pr_open_or_numbered) {
            apply_milestone_update(
                &mut state.pr.milestone_number,
                &mut state.pr.milestone,
                Some(resolved_ms_number),
                ms_title.as_deref(),
                false,
            );
            state.pr.updated_at = now;
        }

        if let Err(err) = store.save(&mut state) {
            eprintln!("Error saving milestone state: {}", err);
            return 1;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "applied": true,
                "repo": repo,
                "target_number": target_number,
                "milestone_number": resolved_ms_number,
                "conversation_id": state.conversation_id,
                "issues": state.issues,
                "pr": state.pr,
            }))
            .unwrap()
        );
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "applied": true,
                "repo": repo,
                "target_number": target_number,
                "milestone_number": resolved_ms_number,
            }))
            .unwrap()
        );
    }
    0
}

fn cmd_milestone_audit(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut repo_arg: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut cli_excludes: Vec<u64> = Vec::new();
    let mut cli_exclude_labels: Vec<String> = Vec::new();
    let mut strict = false;
    let mut gh_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        match tok.as_str() {
            "--json" => as_json = true,
            "--strict" => strict = true,
            _ => {
                let matched = match match_flag(tok, args, &mut i, &["--repo"]) {
                    Ok(Some(v)) => {
                        repo_arg = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--cwd"]) {
                        Ok(Some(v)) => {
                            cwd = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--exclude"]) {
                        Ok(Some(v)) => {
                            match v.trim().parse::<u64>() {
                                Ok(n) if n >= 1 => cli_excludes.push(n),
                                _ => {
                                    eprintln!(
                                        "Invalid --exclude: {} (expected positive integer >= 1)",
                                        v
                                    );
                                    return 2;
                                }
                            }
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--exclude-label"]) {
                        Ok(Some(v)) => {
                            let trimmed = v.trim();
                            if trimmed.is_empty() {
                                eprintln!("--exclude-label must be non-empty");
                                return 2;
                            }
                            cli_exclude_labels.push(trimmed.to_string());
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                let matched = if matched {
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--gh-bin"]) {
                        Ok(Some(v)) => {
                            gh_bin = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                };
                if !matched {
                    eprintln!("Unknown argument for milestone audit: {}", tok);
                    return 2;
                }
            }
        }
        i += 1;
    }

    let dir = current_dir_fallback(cwd);
    let Some(repo) = repo_arg
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| detect_repo_from_git_config(&[dir.clone()], Some(&dir)))
    else {
        eprintln!("Error: could not determine GitHub repository; pass --repo OWNER/REPO");
        return 2;
    };

    let cfg = load_project_config(&[], Some(&dir));
    let mut excludes = cfg.milestone_exclude_issues;
    excludes.extend(cli_excludes);
    excludes.retain(|&n| n >= 1);
    excludes.sort_unstable();
    excludes.dedup();

    let mut exclude_labels: Vec<String> = cfg
        .milestone_exclude_labels
        .into_iter()
        .chain(cli_exclude_labels)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    exclude_labels.sort();
    exclude_labels.dedup();

    let fetched = match fetch_repo_milestones_via_gh(&repo, "open", gh_bin.as_deref()) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("Error fetching open milestones for {}: {}", repo, err);
            return 1;
        }
    };
    let cache_store = MilestoneCacheStore::new(state_dir);
    let cache = match cache_store.upsert_repo(&repo, fetched) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Error saving milestone cache: {}", err);
            return 1;
        }
    };
    let open_milestones = cache
        .find_repo(&repo)
        .map(|e| e.milestones.clone())
        .unwrap_or_default();

    let unassigned = match fetch_unassigned_items_via_gh_filtered(
        &repo,
        &excludes,
        &exclude_labels,
        gh_bin.as_deref(),
    ) {
        Ok(items) => items,
        Err(err) => {
            eprintln!("Error fetching unassigned items for {}: {}", repo, err);
            return 1;
        }
    };
    let mut unassigned_issues = Vec::new();
    let mut unassigned_prs = Vec::new();
    for (num, title, is_pr) in unassigned {
        let entry = json!({ "number": num, "title": title });
        if is_pr {
            unassigned_prs.push(entry);
        } else {
            unassigned_issues.push(entry);
        }
    }

    let today = today_utc_ymd();
    let (completable, overdue) = milestone_alerts(&open_milestones, &today);
    let clean = unassigned_issues.is_empty()
        && unassigned_prs.is_empty()
        && completable.is_empty()
        && overdue.is_empty();

    if as_json {
        let out = json!({
            "repo": repo,
            "excluded_issues": excludes,
            "excluded_labels": exclude_labels,
            "clean": clean,
            "open_milestones": open_milestones,
            "unassigned_issues": unassigned_issues,
            "unassigned_prs": unassigned_prs,
            "completable": completable,
            "overdue": overdue,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "Milestone audit for {} (open_milestones={}, excluded={:?}, excluded_labels={:?}, clean={})",
            repo,
            open_milestones.len(),
            excludes,
            exclude_labels,
            clean
        );
        println!(
            "Unassigned issues: {} | Unassigned PRs: {}",
            unassigned_issues.len(),
            unassigned_prs.len()
        );
        for item in &unassigned_issues {
            println!(
                "  - issue #{} {}",
                item["number"].as_u64().unwrap_or(0),
                item["title"].as_str().unwrap_or("")
            );
        }
        for item in &unassigned_prs {
            println!(
                "  - pr #{} {}",
                item["number"].as_u64().unwrap_or(0),
                item["title"].as_str().unwrap_or("")
            );
        }
        for m in &completable {
            println!(
                "ALERT completable: #{} {} (open=0, closed={})",
                m.number, m.title, m.closed_issues
            );
        }
        for m in &overdue {
            println!(
                "ALERT overdue: #{} {} (due={}, open={})",
                m.number, m.title, m.due_on, m.open_issues
            );
        }
    }

    if strict && !clean {
        1
    } else {
        0
    }
}

fn cmd_milestone_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let cid = match require_single_cid(args, "milestone clear") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(&cid) else {
        eprintln!("Error: failed to acquire state lock for {}", cid);
        return 1;
    };
    let (mut state, status) = store.load(&cid);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    if status == LoadStatus::Missing {
        println!("No state file for {}", cid);
        return 0;
    }

    let now = now_secs();
    state.issues.milestone.clear();
    state.issues.milestone_number = None;
    for item in &mut state.issues.linked {
        item.milestone.clear();
        item.milestone_number = None;
        item.updated_at = now;
    }
    state.issues.last_updated_at = now;
    state.pr.milestone.clear();
    state.pr.milestone_number = None;
    state.pr.updated_at = now;

    if let Err(err) = store.save(&mut state) {
        eprintln!("Error clearing milestone state: {}", err);
        return 1;
    }
    println!("Cleared milestone state in {}", state.conversation_id);
    0
}

fn cmd_swarm(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!("swarm requires subcommand: status | clear");
        return 2;
    }
    match args[0].as_str() {
        "status" => cmd_swarm_status(&args[1..], state_dir),
        "clear" => cmd_swarm_clear(&args[1..], state_dir),
        other => {
            eprintln!("Unknown swarm subcommand: {} (expected status|clear)", other);
            2
        }
    }
}

fn cmd_swarm_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cid: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => {
                    if let Err(err) = set_single_cid(&mut cid, v) {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
                Ok(None) => {
                    eprintln!("Unknown argument for swarm status: {}", tok);
                    return 2;
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        i += 1;
    }
    let Some(id) = cid else {
        eprintln!("swarm status requires --conversation-id");
        return 2;
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(&id);
    if as_json {
        let out = json!({
            "status": status,
            "conversation_id": state.conversation_id,
            "swarm": state.swarm,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }
    let summary = state
        .swarm
        .format_summary_part()
        .unwrap_or_else(|| "idle".to_string());
    println!("Swarm [{}] ({:?}): {}", state.conversation_id, status, summary);
    for w in &state.swarm.workers {
        println!(
            "  - worker={} ws={} status={} landed={} verifier={} paths={:?}",
            w.name, w.workspace, w.status, w.landed, w.is_verifier, w.owned_paths
        );
    }
    for d in &state.swarm.delegates {
        println!(
            "  - delegate={} role={} isolation={}{}{} status={} paths={:?}",
            d.task_id,
            d.role,
            d.isolation,
            if d.provider.is_empty() {
                String::new()
            } else {
                format!(" provider={}", d.provider)
            },
            if d.model.is_empty() {
                String::new()
            } else {
                format!(" model={}", d.model)
            },
            d.status,
            d.owned_paths
        );
    }
    for warn in &state.swarm.overlap_warnings {
        println!("  WARNING: {}", warn);
    }
    0
}

fn cmd_swarm_clear(args: &[String], state_dir: Option<&Path>) -> i32 {
    let cid = match require_single_cid(args, "swarm clear") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.clear_swarm(&cid);
    if status == LoadStatus::Corrupt {
        eprintln!("Error: state file for {} is corrupt; refusing to overwrite.", cid);
        return 1;
    }
    if status == LoadStatus::Missing {
        println!("No state file for {}", cid);
        return 0;
    }
    println!("Cleared swarm state in {}", state.conversation_id);
    0
}

fn cmd_routing(args: &[String], state_dir: Option<&Path>) -> i32 {
    if args.is_empty() {
        eprintln!("routing requires subcommand: status | refresh | set | clear-cache");
        return 2;
    }
    match args[0].as_str() {
        "status" => cmd_routing_status(&args[1..], state_dir),
        "refresh" => cmd_routing_refresh(&args[1..], state_dir),
        "set" => cmd_routing_set(&args[1..]),
        "clear-cache" => cmd_routing_clear_cache(&args[1..], state_dir),
        other => {
            eprintln!(
                "Unknown routing subcommand: {} (expected status|refresh|set|clear-cache)",
                other
            );
            2
        }
    }
}

fn cmd_routing_status(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cwd: Option<String> = None;
    let mut category = "deep".to_string();
    let mut prompt = String::new();
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--cwd"]) {
                Ok(Some(v)) => {
                    cwd = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--category"]) {
                    Ok(Some(v)) => {
                        let norm = v.trim().to_ascii_lowercase();
                        if !matches!(
                            norm.as_str(),
                            "quick" | "research" | "ops" | "visual" | "deep"
                        ) {
                            eprintln!(
                                "Invalid --category: {} (expected quick|research|ops|visual|deep)",
                                v
                            );
                            return 2;
                        }
                        category = norm;
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--prompt"]) {
                    Ok(Some(v)) => {
                        prompt = v;
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for routing status: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let eff_cwd = cwd.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string())
    });
    let proj_cfg = load_project_config(&[], Some(&eff_cwd));
    let resolved = resolve_routing(&category, &prompt, &proj_cfg.routing, state_dir);
    let catalog_store = CatalogStore::new(state_dir);
    let catalog = catalog_store.load();
    let config_path = resolve_global_routing_config_path();

    if as_json {
        let out = json!({
            "config_path": config_path.to_string_lossy(),
            "cache_path": catalog_store.path().to_string_lossy(),
            "project_override": proj_cfg.routing,
            "resolved": resolved,
            "catalog": catalog,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    println!("Routing config: {}", config_path.display());
    println!("Catalog cache: {}", catalog_store.path().display());
    println!(
        "Mode: {} (configured={}, prompt_pref={:?}, deepseek_enabled={})",
        resolved.mode.as_str(),
        resolved.configured_mode,
        resolved.prompt_pref,
        resolved.deepseek_enabled
    );
    println!(
        "Category: {} | provider={} | route={} | cross_review={}",
        resolved.category,
        resolved.category_provider,
        resolved.category_route_label(false),
        resolved.cross_review
    );
    println!(
        "Gemini: worker={} quick={} research={} ops={} visual={} deep={} xhigh={} verifier={}",
        resolved.gemini.worker,
        resolved.gemini.quick,
        resolved.gemini.research,
        resolved.gemini.ops,
        resolved.gemini.visual,
        resolved.gemini.deep,
        resolved.gemini.xhigh,
        resolved.gemini.verifier
    );
    println!(
        "DeepSeek ({}): driver={} instance={} deep={} fast={} available={:?} stale={}",
        resolved.deepseek.source,
        resolved.deepseek.driver_kind,
        resolved
            .deepseek
            .provider_instance_id
            .as_deref()
            .unwrap_or("-"),
        resolved.deepseek.deep_model.as_deref().unwrap_or("-"),
        resolved.deepseek.fast_model.as_deref().unwrap_or("-"),
        resolved.deepseek.catalog_available,
        resolved.deepseek.catalog_stale
    );
    println!(
        "Review ({}): provider={} driver={} model={}",
        resolved.review.source,
        resolved.review.provider,
        resolved.review.driver_kind,
        resolved.review.model.as_deref().unwrap_or("-")
    );
    0
}

fn cmd_routing_refresh(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut from_caps: Option<String> = None;
    let mut opencode_bin: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = if tok == "--from-capabilities" {
                if i + 1 >= args.len() {
                    eprintln!("Error: missing value for --from-capabilities");
                    return 2;
                }
                let next = &args[i + 1];
                if next == "-" {
                    from_caps = Some("-".to_string());
                    i += 1;
                    true
                } else {
                    match match_flag(tok, args, &mut i, &["--from-capabilities"]) {
                        Ok(Some(v)) => {
                            from_caps = Some(v);
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                }
            } else {
                match match_flag(tok, args, &mut i, &["--from-capabilities"]) {
                    Ok(Some(v)) => {
                        from_caps = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--opencode-bin"]) {
                    Ok(Some(v)) => {
                        opencode_bin = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for routing refresh: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    if from_caps.is_some() && opencode_bin.is_some() {
        eprintln!("Error: --from-capabilities and --opencode-bin are mutually exclusive");
        return 2;
    }

    let (incoming_providers, preserve_existing) = if let Some(src) = from_caps {
        let raw = if src == "-" {
            use std::io::Read;
            let mut buf = String::new();
            if let Err(err) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("Error reading capabilities from stdin: {}", err);
                return 1;
            }
            buf
        } else {
            match std::fs::read_to_string(&src) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error reading capabilities file '{}': {}", src, err);
                    return 1;
                }
            }
        };
        let val: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("Error parsing capabilities JSON: {}", err);
                return 1;
            }
        };
        let (providers, has_omitted) = parse_orchestrator_capabilities_detailed(&val);
        if providers.is_empty() {
            eprintln!("Error: no providers found in capabilities payload");
            return 1;
        }
        (providers, has_omitted)
    } else {
        match refresh_catalog_from_opencode(opencode_bin.as_deref()) {
            Ok(provider) => (vec![provider], false),
            Err(err) => {
                eprintln!("Error refreshing routing catalog: {}", err);
                return 1;
            }
        }
    };

    let store = CatalogStore::new(state_dir);
    let catalog = match store.update(|cat| {
        merge_catalog_providers(cat, incoming_providers, preserve_existing);
    }) {
        Ok(cat) => cat,
        Err(err) => {
            eprintln!("Error saving catalog cache: {}", err);
            return 1;
        }
    };

    let resolved = resolve_routing("deep", "", &Default::default(), state_dir);
    if as_json {
        let out = json!({
            "cache_path": store.path().to_string_lossy(),
            "catalog": catalog,
            "resolved": resolved,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!("Updated catalog cache: {}", store.path().display());
        for p in &catalog.providers {
            println!(
                "  - provider={} available={} models={}",
                p.driver_kind,
                p.available,
                p.models.len()
            );
        }
        println!(
            "Resolved DeepSeek: deep={} fast={}",
            resolved.deepseek.deep_model.as_deref().unwrap_or("-"),
            resolved.deepseek.fast_model.as_deref().unwrap_or("-")
        );
        println!(
            "Resolved Review: provider={} model={}",
            resolved.review.provider,
            resolved.review.model.as_deref().unwrap_or("-")
        );
    }
    0
}

fn cmd_routing_set(args: &[String]) -> i32 {
    let mut mode: Option<String> = None;
    let mut deepseek_enabled: Option<bool> = None;
    let mut deepseek_driver: Option<String> = None;
    let mut deepseek_instance: Option<String> = None;
    let mut deepseek_deep: Option<String> = None;
    let mut deepseek_fast: Option<String> = None;
    let mut gemini_verifier: Option<String> = None;
    let mut clear_pins = false;
    let mut config_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--clear-pins" {
            clear_pins = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--mode"]) {
                Ok(Some(v)) => match normalize_mode_str(&v) {
                    Some(norm) => {
                        mode = Some(norm);
                        true
                    }
                    None => {
                        eprintln!("Invalid --mode: {} (expected hybrid|gemini|deepseek)", v);
                        return 2;
                    }
                },
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--deepseek"]) {
                    Ok(Some(v)) => match v.trim().to_ascii_lowercase().as_str() {
                        "true" | "1" | "on" => {
                            deepseek_enabled = Some(true);
                            true
                        }
                        "false" | "0" | "off" => {
                            deepseek_enabled = Some(false);
                            true
                        }
                        _ => {
                            eprintln!("Invalid --deepseek: {} (expected true|false)", v);
                            return 2;
                        }
                    },
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--deepseek-driver"]) {
                    Ok(Some(v)) => {
                        deepseek_driver = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--deepseek-instance"]) {
                    Ok(Some(v)) => {
                        deepseek_instance = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--deepseek-deep"]) {
                    Ok(Some(v)) => {
                        deepseek_deep = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--deepseek-fast"]) {
                    Ok(Some(v)) => {
                        deepseek_fast = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--gemini-verifier"]) {
                    Ok(Some(v)) => {
                        gemini_verifier = Some(v);
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--config"]) {
                    Ok(Some(v)) => {
                        config_path = Some(PathBuf::from(v));
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for routing set: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    if mode.is_none()
        && deepseek_enabled.is_none()
        && deepseek_driver.is_none()
        && deepseek_instance.is_none()
        && deepseek_deep.is_none()
        && deepseek_fast.is_none()
        && gemini_verifier.is_none()
        && !clear_pins
    {
        eprintln!("routing set requires at least one option");
        return 2;
    }

    match save_global_routing_override(config_path.as_deref(), |ov| {
        if clear_pins {
            ov.deepseek_provider_instance = None;
            ov.deepseek_models = Default::default();
            ov.gemini_models = Default::default();
        }
        if let Some(m) = mode {
            ov.mode = Some(m);
        }
        if let Some(en) = deepseek_enabled {
            ov.deepseek_enabled = Some(en);
        }
        if let Some(drv) = deepseek_driver {
            ov.deepseek_driver = Some(drv);
        }
        if let Some(inst) = deepseek_instance {
            ov.deepseek_provider_instance = Some(inst);
        }
        if let Some(v) = deepseek_deep {
            ov.deepseek_models.deep = Some(v);
        }
        if let Some(v) = deepseek_fast {
            ov.deepseek_models.fast = Some(v);
        }
        if let Some(v) = gemini_verifier {
            ov.gemini_models.verifier = Some(v);
        }
    }) {
        Ok((path, ov)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "config_path": path.to_string_lossy(),
                    "routing": ov,
                }))
                .unwrap()
            );
            0
        }
        Err(err) => {
            eprintln!("Error saving routing config: {}", err);
            1
        }
    }
}

fn cmd_routing_clear_cache(args: &[String], state_dir: Option<&Path>) -> i32 {
    if !args.is_empty() {
        eprintln!("Unknown argument for routing clear-cache: {}", args[0]);
        return 2;
    }
    let store = CatalogStore::new(state_dir);
    match store.clear() {
        Ok(true) => {
            println!("Cleared model cache at {}", store.path().display());
            0
        }
        Ok(false) => {
            println!("No model cache at {}", store.path().display());
            0
        }
        Err(err) => {
            eprintln!("Error clearing model cache: {}", err);
            1
        }
    }
}

fn parse_bool_arg(raw: &str, flag: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("Invalid {}: {} (expected true|false)", flag, raw)),
    }
}

fn parse_tri_bool_arg(raw: &str, flag: &str) -> Result<Option<bool>, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(None),
        "true" => Ok(Some(true)),
        "false" => Ok(Some(false)),
        _ => Err(format!(
            "Invalid {}: {} (expected auto|true|false)",
            flag, raw
        )),
    }
}

fn format_tri_bool(val: Option<bool>) -> &'static str {
    match val {
        None => "auto",
        Some(true) => "true",
        Some(false) => "false",
    }
}

fn cmd_config(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("config requires subcommand: status | set");
        return 2;
    }
    match args[0].as_str() {
        "status" => cmd_config_status(&args[1..]),
        "set" => cmd_config_set(&args[1..]),
        other => {
            eprintln!("Unknown config subcommand: {} (expected status|set)", other);
            2
        }
    }
}

fn cmd_config_status(args: &[String]) -> i32 {
    let mut cwd: Option<String> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--cwd"]) {
                Ok(Some(v)) => {
                    cwd = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--config"]) {
                    Ok(Some(v)) => {
                        config_path = Some(PathBuf::from(v));
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for config status: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let global_path = config_path.unwrap_or_else(resolve_global_config_path);
    let global_exists = global_path.is_file();
    let cwd_str = current_dir_fallback(cwd);
    let cfg = load_project_config_with_global_path(&[], Some(&cwd_str), Some(&global_path));
    let req_ms = format_tri_bool(cfg.require_milestone);
    let req_dup = format_tri_bool(cfg.require_no_duplicates);
    let eff_rot_steps = cfg.effective_context_rot_steps();
    let eff_rot_bytes = cfg.effective_context_rot_bytes();

    if as_json {
        let out = json!({
            "global_config_path": global_path.to_string_lossy(),
            "global_config_exists": global_exists,
            "cwd": cwd_str,
            "effective": {
                "pre_tool_guards": cfg.pre_tool_guards,
                "inject_workspace_context": cfg.inject_workspace_context,
                "auto_promote_on_edit": cfg.auto_promote_on_edit,
                "require_peer_review": cfg.require_peer_review,
                "require_pr_merged": cfg.require_pr_merged,
                "require_issue_link": cfg.require_issue_link,
                "require_swarm_verifier": cfg.require_swarm_verifier,
                "require_milestone": req_ms,
                "require_no_duplicates": req_dup,
                "max_continuations": cfg.max_continuations,
                "context_rot_step_threshold": cfg.context_rot_step_threshold,
                "effective_context_rot_steps": eff_rot_steps,
                "context_rot_bytes_threshold": cfg.context_rot_bytes_threshold,
                "effective_context_rot_bytes": eff_rot_bytes,
                "check_comment_slop": cfg.check_comment_slop,
                "disable_quality_guard": cfg.disable_quality_guard,
            }
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    println!(
        "Global config: {} (exists={})",
        global_path.display(),
        global_exists
    );
    println!("Cwd: {}", cwd_str);
    println!(
        "Guards: pre_tool_guards={} inject_workspace_context={} auto_promote_on_edit={}",
        cfg.pre_tool_guards, cfg.inject_workspace_context, cfg.auto_promote_on_edit
    );
    println!(
        "Gates: require_peer_review={} require_pr_merged={} require_issue_link={} require_swarm_verifier={}",
        cfg.require_peer_review,
        cfg.require_pr_merged,
        cfg.require_issue_link,
        cfg.require_swarm_verifier
    );
    println!(
        "GitHub: require_milestone={} require_no_duplicates={}",
        req_ms, req_dup
    );
    println!(
        "Limits: max_continuations={} context_rot_step_threshold={} context_rot_bytes_threshold={}",
        cfg.max_continuations.unwrap_or(DEFAULT_MAX_CONTINUATIONS),
        eff_rot_steps
            .map(|n| n.to_string())
            .unwrap_or_else(|| "disabled".to_string()),
        eff_rot_bytes
            .map(|n| n.to_string())
            .unwrap_or_else(|| "disabled".to_string()),
    );
    println!(
        "Quality: check_comment_slop={} disable_quality_guard={}",
        cfg.check_comment_slop, cfg.disable_quality_guard
    );
    0
}

fn cmd_config_set(args: &[String]) -> i32 {
    let mut require_peer_review: Option<bool> = None;
    let mut require_pr_merged: Option<bool> = None;
    let mut require_issue_link: Option<bool> = None;
    let mut require_swarm_verifier: Option<bool> = None;
    let mut require_milestone: Option<Option<bool>> = None;
    let mut require_no_duplicates: Option<Option<bool>> = None;
    let mut pre_tool_guards: Option<bool> = None;
    let mut inject_workspace_context: Option<bool> = None;
    let mut auto_promote_on_edit: Option<bool> = None;
    let mut check_comment_slop: Option<bool> = None;
    let mut disable_quality_guard: Option<bool> = None;
    let mut max_continuations: Option<usize> = None;
    let mut context_rot_steps: Option<usize> = None;
    let mut context_rot_bytes: Option<u64> = None;
    let mut clear = false;
    let mut config_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--clear" {
            clear = true;
            i += 1;
            continue;
        }
        let mut handled = false;
        macro_rules! opt_bool {
            ($flag:literal, $slot:expr) => {
                if !handled {
                    match match_flag(tok, args, &mut i, &[$flag]) {
                        Ok(Some(v)) => match parse_bool_arg(&v, $flag) {
                            Ok(b) => {
                                $slot = Some(b);
                                handled = true;
                            }
                            Err(err) => {
                                eprintln!("{}", err);
                                return 2;
                            }
                        },
                        Ok(None) => {}
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                }
            };
        }
        macro_rules! opt_tri_bool {
            ($flag:literal, $slot:expr) => {
                if !handled {
                    match match_flag(tok, args, &mut i, &[$flag]) {
                        Ok(Some(v)) => match parse_tri_bool_arg(&v, $flag) {
                            Ok(tb) => {
                                $slot = Some(tb);
                                handled = true;
                            }
                            Err(err) => {
                                eprintln!("{}", err);
                                return 2;
                            }
                        },
                        Ok(None) => {}
                        Err(err) => {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                    }
                }
            };
        }

        opt_bool!("--require-peer-review", require_peer_review);
        opt_bool!("--require-pr-merged", require_pr_merged);
        opt_bool!("--require-issue-link", require_issue_link);
        opt_bool!("--require-swarm-verifier", require_swarm_verifier);
        opt_tri_bool!("--require-milestone", require_milestone);
        opt_tri_bool!("--require-no-duplicates", require_no_duplicates);
        opt_bool!("--pre-tool-guards", pre_tool_guards);
        opt_bool!("--inject-workspace-context", inject_workspace_context);
        opt_bool!("--auto-promote-on-edit", auto_promote_on_edit);
        opt_bool!("--check-comment-slop", check_comment_slop);
        opt_bool!("--disable-quality-guard", disable_quality_guard);

        if !handled {
            match match_flag(tok, args, &mut i, &["--max-continuations"]) {
                Ok(Some(v)) => match v.trim().parse::<usize>() {
                    Ok(n) if n >= 1 => {
                        max_continuations = Some(n);
                        handled = true;
                    }
                    _ => {
                        eprintln!(
                            "Invalid --max-continuations: {} (expected integer >= 1)",
                            v
                        );
                        return 2;
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        if !handled {
            match match_flag(tok, args, &mut i, &["--context-rot-steps"]) {
                Ok(Some(v)) => match v.trim().parse::<usize>() {
                    Ok(n) => {
                        context_rot_steps = Some(n);
                        handled = true;
                    }
                    Err(_) => {
                        eprintln!(
                            "Invalid --context-rot-steps: {} (expected integer >= 0; 0 disables)",
                            v
                        );
                        return 2;
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        if !handled {
            match match_flag(tok, args, &mut i, &["--context-rot-bytes"]) {
                Ok(Some(v)) => match v.trim().parse::<u64>() {
                    Ok(n) => {
                        context_rot_bytes = Some(n);
                        handled = true;
                    }
                    Err(_) => {
                        eprintln!(
                            "Invalid --context-rot-bytes: {} (expected integer >= 0; 0 disables)",
                            v
                        );
                        return 2;
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }
        if !handled {
            match match_flag(tok, args, &mut i, &["--config"]) {
                Ok(Some(v)) => {
                    config_path = Some(PathBuf::from(v));
                    handled = true;
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            }
        }

        if !handled {
            eprintln!("Unknown argument for config set: {}", tok);
            return 2;
        }
        i += 1;
    }

    let has_update = clear
        || require_peer_review.is_some()
        || require_pr_merged.is_some()
        || require_issue_link.is_some()
        || require_swarm_verifier.is_some()
        || require_milestone.is_some()
        || require_no_duplicates.is_some()
        || pre_tool_guards.is_some()
        || inject_workspace_context.is_some()
        || auto_promote_on_edit.is_some()
        || check_comment_slop.is_some()
        || disable_quality_guard.is_some()
        || max_continuations.is_some()
        || context_rot_steps.is_some()
        || context_rot_bytes.is_some();
    if !has_update {
        eprintln!("config set requires at least one option or --clear");
        return 2;
    }

    match save_global_config_override(config_path.as_deref(), |ov| {
        if clear {
            *ov = ConfigOverride::default();
        }
        if let Some(v) = require_peer_review {
            ov.require_peer_review = Some(v);
        }
        if let Some(v) = require_pr_merged {
            ov.require_pr_merged = Some(v);
        }
        if let Some(v) = require_issue_link {
            ov.require_issue_link = Some(v);
        }
        if let Some(v) = require_swarm_verifier {
            ov.require_swarm_verifier = Some(v);
        }
        if let Some(v) = require_milestone {
            ov.require_milestone = v;
        }
        if let Some(v) = require_no_duplicates {
            ov.require_no_duplicates = v;
        }
        if let Some(v) = pre_tool_guards {
            ov.pre_tool_guards = Some(v);
        }
        if let Some(v) = inject_workspace_context {
            ov.inject_workspace_context = Some(v);
        }
        if let Some(v) = auto_promote_on_edit {
            ov.auto_promote_on_edit = Some(v);
        }
        if let Some(v) = check_comment_slop {
            ov.check_comment_slop = Some(v);
        }
        if let Some(v) = disable_quality_guard {
            ov.disable_quality_guard = Some(v);
        }
        if let Some(v) = max_continuations {
            ov.max_continuations = Some(v);
        }
        if let Some(v) = context_rot_steps {
            ov.context_rot_step_threshold = Some(v);
        }
        if let Some(v) = context_rot_bytes {
            ov.context_rot_bytes_threshold = Some(v);
        }
    }) {
        Ok((path, ov)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "config_path": path.to_string_lossy(),
                    "config": ov,
                }))
                .unwrap()
            );
            0
        }
        Err(err) => {
            eprintln!("Error saving global config: {}", err);
            1
        }
    }
}

fn cmd_context(args: &[String], state_dir: Option<&Path>) -> i32 {
    let mut cwd: Option<String> = None;
    let mut cid: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--cwd"]) {
                Ok(Some(v)) => {
                    cwd = Some(v);
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!("Error: {}", err);
                    return 2;
                }
            };
            let matched = if matched {
                true
            } else {
                match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                    Ok(Some(v)) => {
                        if let Err(err) = set_single_cid(&mut cid, v) {
                            eprintln!("Error: {}", err);
                            return 2;
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        eprintln!("Error: {}", err);
                        return 2;
                    }
                }
            };
            if !matched {
                eprintln!("Unknown argument for context: {}", tok);
                return 2;
            }
        }
        i += 1;
    }

    let explicit_cwd = cwd.clone();
    let cwd_fallback = current_dir_fallback(cwd);
    let (state_ws, phase, last_failed_cmd) = if let Some(ref id) = cid {
        let store = BoulderStore::new(state_dir);
        let (state, _status) = store.load(id);
        let ph = if !state.phase.trim().is_empty() {
            state.phase.clone()
        } else {
            state.compute_phase().to_string()
        };
        let failed = if state.last_verification_ok == Some(false) {
            state
                .verifications
                .iter()
                .rev()
                .find(|v| !v.ok && !v.command.trim().is_empty())
                .map(|v| v.command.clone())
        } else {
            None
        };
        (state.workspace_paths, ph, failed)
    } else {
        (Vec::new(), "explore".to_string(), None)
    };

    let (ws_slice, eff_cwd): (&[String], &str) = if let Some(ref c) = explicit_cwd {
        (&[], c.as_str())
    } else if !state_ws.is_empty() {
        (state_ws.as_slice(), cwd_fallback.as_str())
    } else {
        (&[], cwd_fallback.as_str())
    };

    let git = detect_git_head_info(ws_slice, Some(eff_cwd));
    let verify_hints = detect_repo_verify_hints(ws_slice, Some(eff_cwd));
    let hint = format_workspace_context_hint(
        ws_slice,
        Some(eff_cwd),
        &phase,
        last_failed_cmd.as_deref(),
    );

    if as_json {
        let out = json!({
            "cwd": eff_cwd,
            "conversation_id": cid,
            "git": git,
            "verify_hints": verify_hints,
            "phase": phase,
            "last_failed_cmd": last_failed_cmd,
            "hint": hint,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return 0;
    }

    println!("Cwd: {}", eff_cwd);
    if let Some(ref g) = git {
        println!(
            "Git: branch={} worktree={} detached={}",
            g.branch, g.is_worktree, g.detached
        );
    } else {
        println!("Git: none");
    }
    println!(
        "Verify hints: primary={:?} languages={:?}",
        verify_hints.primary, verify_hints.languages
    );
    println!("Phase: {}", phase);
    if let Some(ref cmd) = last_failed_cmd {
        println!("Last failed cmd: {}", cmd);
    }
    if let Some(ref h) = hint {
        println!("{}", h);
    }
    0
}

pub fn run(args: &[String]) -> i32 {
    if args.is_empty() {
        print_usage();
        return 2;
    }

    let mut state_dir: Option<PathBuf> = None;
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--help" || tok == "-h" {
            print_usage();
            return 0;
        }
        if tok == "--version" || tok == "-V" {
            println!("agentwf {}", crate::VERSION);
            return 0;
        }
        match parse_flag_val(tok, args, &mut i, "--state-dir") {
            Ok(Some(v)) => state_dir = Some(PathBuf::from(v)),
            Ok(None) => rest.push(tok.clone()),
            Err(err) => {
                eprintln!("Error: {}", err);
                return 2;
            }
        }
        i += 1;
    }

    if rest.is_empty() {
        print_usage();
        return 2;
    }

    let sub = rest[0].as_str();
    let sub_args = &rest[1..];
    let sd = state_dir.as_deref();

    match sub {
        "status" => cmd_status(sub_args, sd),
        "init" => cmd_init(sub_args, sd),
        "pause" => cmd_pause_resume(sub_args, sd, true),
        "resume" => cmd_pause_resume(sub_args, sd, false),
        "done" => cmd_done(sub_args, sd),
        "clear" => cmd_clear(sub_args, sd),
        "plan" => cmd_plan(sub_args, sd),
        "issue" => cmd_issue(sub_args, sd),
        "milestone" => cmd_milestone(sub_args, sd),
        "swarm" => cmd_swarm(sub_args, sd),
        "routing" => cmd_routing(sub_args, sd),
        "config" => cmd_config(sub_args),
        "context" => cmd_context(sub_args, sd),
        "pr" => cmd_pr(sub_args, sd),
        "stats" => cmd_stats(sub_args, sd),
        "hook" => cmd_hook(sub_args, sd),
        "install" => cmd_install(sub_args),
        other => {
            eprintln!("Unknown command: {}", other);
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn make_tmp_dir(tag: &str) -> PathBuf {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "agentwf-cli-test-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_args(state_dir: &Path, args: &[&str]) -> i32 {
        let mut full = vec!["--state-dir".to_string(), state_dir.to_string_lossy().into_owned()];
        full.extend(args.iter().map(|s| s.to_string()));
        run(&full)
    }

    #[cfg(unix)]
    fn write_fake_gh(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-gh");
        let body = r#"#!/bin/sh
case "$2" in
  repos/*/milestones*)
    cat <<'EOF'
[
  {"number": 1, "title": "M1 Done", "state": "open", "due_on": "2020-01-01T00:00:00Z", "open_issues": 0, "closed_issues": 3, "description": "ready"},
  {"number": 2, "title": "M2 Active", "state": "open", "due_on": "2020-01-02T00:00:00Z", "open_issues": 2, "closed_issues": 1, "description": "overdue"}
]
EOF
    ;;
  repos/*/issues*)
    cat <<'EOF'
[
  {"number": 10, "title": "Excluded ledger"},
  {"number": 11, "title": "CLI excluded"},
  {"number": 12, "title": "Needs milestone"},
  {"number": 13, "title": "PR needs milestone", "pull_request": {"url": "https://example.invalid/pr/13"}}
]
EOF
    ;;
  *)
    echo "unexpected endpoint: $2" >&2
    exit 1
    ;;
esac
"#;
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[test]
    fn clear_older_than_validation_and_pruning() {
        let tmp = make_tmp_dir("clear-ttl");
        let sd = tmp.join("state");
        fs::create_dir_all(&sd).unwrap();
        let store = BoulderStore::new(Some(&sd));

        // Validation errors.
        assert_eq!(run_args(&sd, &["clear", "--older-than", "0"]), 2);
        assert_eq!(run_args(&sd, &["clear", "--older-than", "abc"]), 2);
        assert_eq!(run_args(&sd, &["clear", "--older-than", "7", "--all"]), 2);
        assert_eq!(run_args(&sd, &["clear", "--older-than", "7", "-c", "c1"]), 2);
        assert_eq!(
            run_args(&sd, &["clear", "--older-than", "7", "--older-than", "14"]),
            2
        );

        let (mut old_state, _) = store.load("old-cid");
        old_state.active = true;
        store.save(&mut old_state).unwrap();
        let old_path = sd.join("old-cid.json");
        let mut old_val: Value = serde_json::from_str(&fs::read_to_string(&old_path).unwrap()).unwrap();
        old_val["updated_at"] = json!(now_secs() - 10.0 * 86_400.0);
        fs::write(&old_path, serde_json::to_string(&old_val).unwrap()).unwrap();

        let (mut fresh_state, _) = store.load("fresh-cid");
        fresh_state.active = true;
        store.save(&mut fresh_state).unwrap();

        assert_eq!(run_args(&sd, &["clear", "--older-than", "7"]), 0);
        assert!(!old_path.exists());
        assert!(sd.join("fresh-cid.json").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn issue_link_pr_set_and_milestone_assign_clear() {
        let tmp = make_tmp_dir("ms-state");
        let sd = tmp.join("state");
        fs::create_dir_all(&sd).unwrap();
        let store = BoulderStore::new(Some(&sd));

        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "link",
                    "-c",
                    "c-ms",
                    "--url",
                    "https://github.com/owner/repo/issues/42",
                    "--title",
                    "Add milestone CLI",
                    "--milestone",
                    "2",
                ]
            ),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.issues.milestone_number, Some(2));
        assert_eq!(st.issues.linked[0].milestone_number, Some(2));

        assert_eq!(
            run_args(
                &sd,
                &[
                    "pr",
                    "set",
                    "-c",
                    "c-ms",
                    "--url",
                    "https://github.com/owner/repo/pull/7",
                    "--state",
                    "OPEN",
                    "--milestone",
                    "2",
                ]
            ),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.pr.milestone_number, Some(2));
        assert_eq!(st.pr.milestone, "");

        // Switching to title clears number; "none" clears both.
        assert_eq!(
            run_args(&sd, &["pr", "set", "-c", "c-ms", "--milestone", "M2 Active"]),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.pr.milestone_number, None);
        assert_eq!(st.pr.milestone, "M2 Active");

        // Default assign updates issues top-level + open PR.
        assert_eq!(
            run_args(&sd, &["milestone", "assign", "-c", "c-ms", "--number", "5"]),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.issues.milestone_number, Some(5));
        assert_eq!(st.pr.milestone_number, Some(5));
        assert_eq!(st.pr.milestone, "");

        // Specific --issue updates linked issue too.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "-c",
                    "c-ms",
                    "--title",
                    "Release 1.0",
                    "--issue",
                    "42",
                ]
            ),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.issues.milestone, "Release 1.0");
        assert_eq!(st.issues.milestone_number, None);
        assert_eq!(st.issues.linked[0].milestone, "Release 1.0");
        assert_eq!(st.issues.linked[0].milestone_number, None);
        assert_eq!(st.pr.milestone_number, Some(5));

        // Validation: mutually exclusive --number / --title.
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "assign", "-c", "c-ms", "--number", "1", "--title", "X"]
            ),
            2
        );
        assert_eq!(run_args(&sd, &["milestone", "assign", "-c", "c-ms"]), 2);

        // status runs cleanly.
        assert_eq!(run_args(&sd, &["status", "-c", "c-ms"]), 0);
        assert_eq!(run_args(&sd, &["issue", "status", "-c", "c-ms"]), 0);
        assert_eq!(run_args(&sd, &["pr", "status", "-c", "c-ms"]), 0);
        assert_eq!(run_args(&sd, &["milestone", "status", "-c", "c-ms", "--cwd", &tmp.to_string_lossy()]), 0);

        // Switching PR URL clears stale PR milestone.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "pr",
                    "set",
                    "-c",
                    "c-ms",
                    "--url",
                    "https://github.com/owner/repo/pull/8",
                ]
            ),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.pr.milestone_number, None);
        assert_eq!(st.pr.milestone, "");

        // pr set --milestone none clears.
        assert_eq!(
            run_args(&sd, &["pr", "set", "-c", "c-ms", "--milestone", "9"]),
            0
        );
        assert_eq!(
            run_args(&sd, &["pr", "set", "-c", "c-ms", "--milestone", "none"]),
            0
        );
        let (st, _) = store.load("c-ms");
        assert_eq!(st.pr.milestone_number, None);
        assert_eq!(st.pr.milestone, "");

        // milestone clear clears issues, linked items, and pr.
        assert_eq!(run_args(&sd, &["milestone", "clear", "-c", "c-ms"]), 0);
        let (st, _) = store.load("c-ms");
        assert_eq!(st.issues.milestone_number, None);
        assert_eq!(st.issues.milestone, "");
        assert_eq!(st.issues.linked[0].milestone_number, None);
        assert_eq!(st.issues.linked[0].milestone, "");
        assert_eq!(st.pr.milestone_number, None);
        assert_eq!(st.pr.milestone, "");

        // Corrupt state refusal.
        fs::write(sd.join("corrupt.json"), "{broken json").unwrap();
        assert_eq!(
            run_args(&sd, &["milestone", "assign", "-c", "corrupt", "--number", "1"]),
            1
        );
        assert_eq!(run_args(&sd, &["milestone", "clear", "-c", "corrupt"]), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn milestone_sync_list_audit_with_fake_gh() {
        let tmp = make_tmp_dir("ms-gh");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"milestone_exclude_issues": [10]}"#,
        )
        .unwrap();
        let gh = write_fake_gh(&tmp);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        // Missing repo without git config returns exit code 2.
        assert_eq!(run_args(&sd, &["milestone", "list", "--cwd", &repo_s]), 2);
        assert_eq!(run_args(&sd, &["milestone", "sync", "--cwd", &repo_s]), 2);
        assert_eq!(run_args(&sd, &["milestone", "audit", "--cwd", &repo_s]), 2);

        // Invalid --state returns 2.
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "sync", "--repo", "owner/repo", "--state", "bogus"]
            ),
            2
        );

        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "sync",
                    "--repo",
                    "owner/repo",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );
        let cache = MilestoneCacheStore::new(Some(&sd)).load().unwrap();
        let entry = cache.find_repo("owner/repo").unwrap();
        assert_eq!(entry.milestones.len(), 2);

        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "list",
                    "--repo",
                    "owner/repo",
                    "--refresh",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );

        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--cwd",
                    &repo_s,
                    "--exclude",
                    "11",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );

        // Check alerts computation directly including non-ASCII due_on safety.
        let sample = vec![
            MilestoneInfo {
                number: 1,
                title: "Done".to_string(),
                state: "open".to_string(),
                due_on: "2020-01-01T00:00:00Z".to_string(),
                open_issues: 0,
                closed_issues: 2,
                description: String::new(),
            },
            MilestoneInfo {
                number: 2,
                title: "Overdue".to_string(),
                state: "open".to_string(),
                due_on: "2020-01-02T00:00:00Z".to_string(),
                open_issues: 1,
                closed_issues: 0,
                description: String::new(),
            },
            MilestoneInfo {
                number: 3,
                title: "Unicode".to_string(),
                state: "open".to_string(),
                due_on: "기한없음".to_string(),
                open_issues: 1,
                closed_issues: 0,
                description: String::new(),
            },
        ];
        let (comp, over) = milestone_alerts(&sample, "2026-12-26");
        assert_eq!(comp.len(), 1);
        assert_eq!(comp[0].number, 1);
        assert_eq!(over.len(), 1);
        assert_eq!(over[0].number, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    fn write_recording_fake_gh(dir: &Path, log_file: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-gh-rec");
        let log_path = log_file.to_string_lossy();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log_path}"
if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "POST" ]; then
  cat <<'EOF'
{{"number": 7, "title": "M7 Launch", "state": "open", "due_on": "2027-01-15T08:00:00Z", "open_issues": 0, "closed_issues": 0, "description": "launch desc"}}
EOF
  exit 0
fi
if [ "$1" = "api" ] && [ "$2" = "-X" ] && [ "$3" = "PATCH" ]; then
  case "$4" in
    repos/*/milestones/*)
      if printf '%s' "$*" | grep -q 'due_on=null'; then
        cat <<'EOF'
{{"number": 7, "title": "M7 Updated", "state": "open", "due_on": null, "open_issues": 1, "closed_issues": 0, "description": "cleared"}}
EOF
      elif printf '%s' "$*" | grep -q 'state=closed'; then
        cat <<'EOF'
{{"number": 7, "title": "M7 Updated", "state": "closed", "due_on": null, "open_issues": 0, "closed_issues": 2, "description": "closed"}}
EOF
      else
        cat <<'EOF'
{{"number": 7, "title": "M7 Updated", "state": "open", "due_on": "2027-02-01T08:00:00Z", "open_issues": 1, "closed_issues": 0, "description": "updated"}}
EOF
      fi
      exit 0
      ;;
    repos/*/issues/*)
      printf '{{"ok": true}}\n'
      exit 0
      ;;
  esac
fi
if [ "$1" = "api" ]; then
  case "$2" in
    repos/*/milestones*)
      if [ -f "{dir}/milestones.json" ]; then
        cat "{dir}/milestones.json"
      else
        printf '[]\n'
      fi
      exit 0
      ;;
    repos/*/issues*)
      if [ -f "{dir}/issues.json" ]; then
        cat "{dir}/issues.json"
      else
        printf '[]\n'
      fi
      exit 0
      ;;
  esac
fi
echo "unexpected gh args: $*" >&2
exit 1
"#,
            log_path = log_path,
            dir = dir.to_string_lossy()
        );
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    fn write_failing_fake_gh(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-gh-fail");
        let body = "#!/bin/sh\necho 'simulated gh failure' >&2\nexit 1\n";
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    #[test]
    fn milestone_create_update_close_with_fake_gh() {
        let tmp = make_tmp_dir("ms-crud");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_recording_fake_gh(&tmp, &log_file);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        // Create validation errors.
        assert_eq!(run_args(&sd, &["milestone", "create", "--repo", "owner/repo"]), 2);
        assert_eq!(
            run_args(&sd, &["milestone", "create", "--repo", "owner/repo", "--title", "   "]),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "create",
                    "--repo",
                    "owner/repo",
                    "--title",
                    "Bad Due",
                    "--due",
                    "not-a-date",
                ]
            ),
            2
        );
        assert_eq!(
            run_args(&sd, &["milestone", "create", "--title", "No Repo", "--cwd", &repo_s]),
            2
        );

        // Create success + cache upsert.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "create",
                    "--repo",
                    "owner/repo",
                    "--title",
                    "M7 Launch",
                    "--due",
                    "2027-01-15",
                    "--description",
                    "launch desc",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );
        let cache = MilestoneCacheStore::new(Some(&sd)).load().unwrap();
        let m = cache.find_repo("owner/repo").unwrap().milestones[0].clone();
        assert_eq!(m.number, 7);
        assert_eq!(m.title, "M7 Launch");
        assert_eq!(m.due_on, "2027-01-15T08:00:00Z");

        // Update validation errors.
        assert_eq!(
            run_args(&sd, &["milestone", "update", "--repo", "owner/repo", "--title", "X"]),
            2
        );
        assert_eq!(
            run_args(&sd, &["milestone", "update", "--repo", "owner/repo", "--number", "7"]),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "update", "--repo", "owner/repo", "--number", "7", "--state", "invalid"]
            ),
            2
        );

        // Update with fields.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "update",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "7",
                    "--title",
                    "M7 Updated",
                    "--due",
                    "2027-02-01",
                    "--description",
                    "updated",
                    "--state",
                    "open",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );
        let cache = MilestoneCacheStore::new(Some(&sd)).load().unwrap();
        let m = cache.find_repo("owner/repo").unwrap().milestones[0].clone();
        assert_eq!(m.title, "M7 Updated");
        assert_eq!(m.due_on, "2027-02-01T08:00:00Z");

        // Update with --due none clears due_on.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "update",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "7",
                    "--due",
                    "NONE",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );
        let cache = MilestoneCacheStore::new(Some(&sd)).load().unwrap();
        assert_eq!(cache.find_repo("owner/repo").unwrap().milestones[0].due_on, "");

        // Close validation + success.
        assert_eq!(run_args(&sd, &["milestone", "close", "--repo", "owner/repo"]), 2);
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "close",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "7",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );
        let cache = MilestoneCacheStore::new(Some(&sd)).load().unwrap();
        assert_eq!(cache.find_repo("owner/repo").unwrap().milestones[0].state, "closed");

        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("POST repos/owner/repo/milestones"));
        assert!(logged.contains("due_on=2027-01-15T08:00:00Z"));
        assert!(logged.contains("-F due_on=null"));
        assert!(logged.contains("-f state=closed"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn milestone_assign_apply_with_and_without_cid() {
        let tmp = make_tmp_dir("ms-assign-apply");
        let sd = tmp.join("state");
        fs::create_dir_all(&sd).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_recording_fake_gh(&tmp, &log_file);
        let gh_fail = write_failing_fake_gh(&tmp);
        let gh_s = gh.to_string_lossy().into_owned();
        let gh_fail_s = gh_fail.to_string_lossy().into_owned();

        // Seed cache for title lookup.
        MilestoneCacheStore::new(Some(&sd))
            .upsert_repo(
                "owner/repo",
                vec![MilestoneInfo {
                    number: 9,
                    title: "Release v2".to_string(),
                    state: "open".to_string(),
                    due_on: "2027-06-01T08:00:00Z".to_string(),
                    open_issues: 1,
                    closed_issues: 0,
                    description: String::new(),
                }],
            )
            .unwrap();

        // Validation errors.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "--apply",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "9",
                    "--issue",
                    "10",
                    "--pr-number",
                    "11",
                ]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "assign", "--apply", "--repo", "owner/repo", "--number", "9"]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "assign", "-c", "c1", "--number", "9", "--pr-number", "11"]
            ),
            2
        );

        // Missing title in cache returns error.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "--apply",
                    "--repo",
                    "owner/repo",
                    "--title",
                    "Does Not Exist",
                    "--issue",
                    "42",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            1
        );

        // Without -c, using --issue and --number.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "--apply",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "9",
                    "--issue",
                    "42",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );

        // Without -c, using --pr-number and case-insensitive --title lookup.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "--apply",
                    "--repo",
                    "owner/repo",
                    "--title",
                    "release v2",
                    "--pr-number",
                    "15",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );

        // With -c and open PR: repo & target_number resolved from state.
        let store = BoulderStore::new(Some(&sd));
        assert_eq!(
            run_args(
                &sd,
                &[
                    "pr",
                    "set",
                    "-c",
                    "c-apply",
                    "--url",
                    "https://github.com/owner/repo/pull/22",
                    "--state",
                    "OPEN",
                ]
            ),
            0
        );
        // Corrupt failure must refuse before gh call.
        fs::write(sd.join("bad.json"), "{not json").unwrap();
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "-c",
                    "bad",
                    "--apply",
                    "--repo",
                    "owner/repo",
                    "--number",
                    "9",
                    "--issue",
                    "55",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            1
        );

        // Failing gh must NOT mutate local Boulder state.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "-c",
                    "c-apply",
                    "--apply",
                    "--number",
                    "9",
                    "--gh-bin",
                    &gh_fail_s,
                ]
            ),
            1
        );
        let (st_before, _) = store.load("c-apply");
        assert_eq!(st_before.pr.milestone_number, None);
        assert_eq!(st_before.issues.milestone_number, None);

        // Successful --apply with -c updates local Boulder state.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "assign",
                    "-c",
                    "c-apply",
                    "--apply",
                    "--title",
                    "RELEASE V2",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );
        let (st_after, _) = store.load("c-apply");
        assert_eq!(st_after.pr.milestone_number, Some(9));
        assert_eq!(st_after.pr.milestone, "RELEASE V2");
        assert_eq!(st_after.issues.milestone_number, Some(9));

        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("PATCH repos/owner/repo/issues/42 -F milestone=9"));
        assert!(logged.contains("PATCH repos/owner/repo/issues/15 -F milestone=9"));
        assert!(logged.contains("PATCH repos/owner/repo/issues/22 -F milestone=9"));
        assert!(!logged.contains("issues/55"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn milestone_audit_exclude_label_and_strict() {
        let tmp = make_tmp_dir("ms-audit-strict");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_recording_fake_gh(&tmp, &log_file);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        // One open, non-overdue, non-completable milestone.
        fs::write(
            tmp.join("milestones.json"),
            r#"[{"number": 1, "title": "M1 Active", "state": "open", "due_on": "2099-01-01T00:00:00Z", "open_issues": 1, "closed_issues": 0, "description": ""}]"#,
        )
        .unwrap();
        // Issue #10 has default excluded label; issue #11 has CLI-excluded label.
        fs::write(
            tmp.join("issues.json"),
            r#"[
  {"number": 10, "title": "Loop ledger", "labels": [{"name": "improvement-loop-ledger"}]},
  {"number": 11, "title": "Skip me", "labels": [{"name": "Custom-Skip"}]}
]"#,
        )
        .unwrap();

        // Empty --exclude-label rejected.
        assert_eq!(
            run_args(
                &sd,
                &["milestone", "audit", "--repo", "owner/repo", "--exclude-label", "  "]
            ),
            2
        );

        // Without --exclude-label custom-skip, issue #11 remains -> --strict exits 1.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--cwd",
                    &repo_s,
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            1
        );

        // With --exclude-label Custom-Skip (case-insensitive), audit is clean -> --strict exits 0.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "milestone",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--cwd",
                    &repo_s,
                    "--exclude-label",
                    "CUSTOM-SKIP",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    fn write_work_fake_gh(dir: &Path, log_file: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-gh-work");
        let log_path = log_file.to_string_lossy();
        let dir_path = dir.to_string_lossy();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{log_path}"
if [ "$1" = "api" ]; then
  case "$2" in
    repos/*/issues*)
      if [ -f "{dir_path}/work_issues.json" ]; then
        cat "{dir_path}/work_issues.json"
      else
        printf '[]\n'
      fi
      exit 0
      ;;
    repos/*/pulls/*/files*)
      pr_num=$(printf '%s' "$2" | sed -E 's|repos/[^/]+/[^/]+/pulls/([0-9]+)/files.*|\1|')
      if [ -f "{dir_path}/pr_files_${{pr_num}}.json" ]; then
        cat "{dir_path}/pr_files_${{pr_num}}.json"
      else
        printf '[]\n'
      fi
      exit 0
      ;;
    repos/*/pulls*)
      if [ -f "{dir_path}/work_prs.json" ]; then
        cat "{dir_path}/work_prs.json"
      else
        printf '[]\n'
      fi
      exit 0
      ;;
  esac
fi
echo "unexpected gh args: $*" >&2
exit 1
"#,
            log_path = log_path,
            dir_path = dir_path
        );
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    #[test]
    fn issue_sync_with_files_updates_work_cache() {
        let tmp = make_tmp_dir("issue-sync-files");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_work_fake_gh(&tmp, &log_file);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        fs::write(
            tmp.join("work_issues.json"),
            r#"[
  {"number": 10, "title": "Fix login timeout bug", "state": "open"},
  {"number": 11, "title": "Fix login timeout bug", "state": "open"},
  {"number": 12, "title": "PR masquerading as issue", "pull_request": {"url": "https://example.invalid/pr/12"}}
]"#,
        )
        .unwrap();
        fs::write(
            tmp.join("work_prs.json"),
            r#"[
  {"number": 20, "title": "Resolve login timeout", "state": "open", "body": "Closes #10"}
]"#,
        )
        .unwrap();
        fs::write(
            tmp.join("pr_files_20.json"),
            r#"[{"filename": "src/auth.rs"}, {"filename": "src/session.rs"}]"#,
        )
        .unwrap();

        // Missing repo without git config exits 2.
        assert_eq!(run_args(&sd, &["issue", "sync", "--cwd", &repo_s]), 2);

        // Failing gh exits 1.
        let gh_fail = write_failing_fake_gh(&tmp);
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "sync",
                    "--repo",
                    "owner/repo",
                    "--gh-bin",
                    &gh_fail.to_string_lossy(),
                ]
            ),
            1
        );

        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "sync",
                    "--repo",
                    "owner/repo",
                    "--with-files",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );

        let cache = GithubWorkCacheStore::new(Some(&sd)).load().unwrap();
        let snap = cache.find_repo("owner/repo").unwrap();
        assert_eq!(snap.issues.len(), 2);
        assert_eq!(snap.prs.len(), 1);
        assert_eq!(snap.prs[0].files, vec!["src/auth.rs", "src/session.rs"]);
        assert_eq!(snap.prs[0].closes_issues, vec![10]);

        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("repos/owner/repo/pulls/20/files"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn issue_check_dup_refresh_strict_and_session_enrichment() {
        let tmp = make_tmp_dir("issue-check-dup");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_work_fake_gh(&tmp, &log_file);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        // Validation errors.
        assert_eq!(run_args(&sd, &["issue", "check-dup", "--repo", "owner/repo"]), 2);
        assert_eq!(
            run_args(
                &sd,
                &["issue", "check-dup", "--title", "   ", "--repo", "owner/repo"]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "check-dup",
                    "--title",
                    "Test",
                    "--threshold",
                    "NaN",
                    "--repo",
                    "owner/repo",
                ]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["issue", "check-dup", "--title", "Test", "--cwd", &repo_s]
            ),
            2
        );

        fs::write(
            tmp.join("work_issues.json"),
            r#"[
  {"number": 42, "title": "Fix login timeout bug", "state": "open"}
]"#,
        )
        .unwrap();
        fs::write(
            tmp.join("work_prs.json"),
            r#"[
  {"number": 50, "title": "Patch auth timeout", "state": "open", "body": "Fixes #42"}
]"#,
        )
        .unwrap();
        fs::write(
            tmp.join("pr_files_50.json"),
            r#"[{"filename": "src/auth.rs"}, {"filename": "src/cli.rs"}]"#,
        )
        .unwrap();

        // High-confidence duplicate with --refresh --strict -> exit 1.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "check-dup",
                    "--title",
                    "Fix login timeout bug",
                    "--repo",
                    "owner/repo",
                    "--refresh",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            1
        );

        // Unrelated title against cached snapshot (no --refresh) -> exit 0.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "check-dup",
                    "--title",
                    "Add dark theme palette switch",
                    "--repo",
                    "owner/repo",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );

        // --issue 42 excludes itself, but PR#50 still targets #42 -> DuplicateWorkPr (exit 1).
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "check-dup",
                    "--issue",
                    "42",
                    "--repo",
                    "owner/repo",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            1
        );

        // File overlap via --files + --refresh fetches PR files -> exit 1.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "check-dup",
                    "--title",
                    "Unrelated refactor",
                    "--files",
                    "src/auth.rs,src/cli.rs",
                    "--repo",
                    "owner/repo",
                    "--refresh",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            1
        );

        // Session enrichment with ack unblocks --strict.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "link",
                    "-c",
                    "c-dup",
                    "--url",
                    "https://github.com/owner/repo/issues/42",
                    "--title",
                    "Fix login timeout bug",
                ]
            ),
            0
        );
        // Without ack, PR#50 collides with linked #42 -> exit 1.
        assert_eq!(
            run_args(&sd, &["issue", "check-dup", "-c", "c-dup", "--strict"]),
            1
        );
        // Ack only competing PR#50 (own linked issue #42 is excluded automatically) -> exit 0.
        assert_eq!(
            run_args(&sd, &["issue", "ack-dup", "-c", "c-dup", "--number", "50"]),
            0
        );
        assert_eq!(
            run_args(&sd, &["issue", "check-dup", "-c", "c-dup", "--strict", "--json"]),
            0
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn issue_audit_strict_dirty_and_clean() {
        let tmp = make_tmp_dir("issue-audit");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let log_file = tmp.join("gh.log");
        let gh = write_work_fake_gh(&tmp, &log_file);
        let gh_s = gh.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        assert_eq!(run_args(&sd, &["issue", "audit", "--cwd", &repo_s]), 2);

        // Dirty: two identical open issues -> --strict exits 1.
        fs::write(
            tmp.join("work_issues.json"),
            r#"[
  {"number": 1, "title": "Add retry backoff logic", "state": "open"},
  {"number": 2, "title": "Add retry backoff logic", "state": "open"}
]"#,
        )
        .unwrap();
        fs::write(tmp.join("work_prs.json"), "[]").unwrap();

        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            1
        );

        // Non-strict returns 0 even when dirty.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--gh-bin",
                    &gh_s,
                ]
            ),
            0
        );

        // Clean: distinct issues and no colliding PRs -> --strict exits 0.
        fs::write(
            tmp.join("work_issues.json"),
            r#"[
  {"number": 1, "title": "Add retry backoff logic", "state": "open"},
  {"number": 2, "title": "Update README install instructions", "state": "open"}
]"#,
        )
        .unwrap();

        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "audit",
                    "--repo",
                    "owner/repo",
                    "--with-files",
                    "--strict",
                    "--gh-bin",
                    &gh_s,
                    "--json",
                ]
            ),
            0
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn issue_ack_dup_add_dedup_clear_and_validation() {
        let tmp = make_tmp_dir("issue-ack-dup");
        let sd = tmp.join("state");
        fs::create_dir_all(&sd).unwrap();
        let store = BoulderStore::new(Some(&sd));

        // Validation errors.
        assert_eq!(run_args(&sd, &["issue", "ack-dup", "--number", "5"]), 2);
        assert_eq!(run_args(&sd, &["issue", "ack-dup", "-c", "c-ack"]), 2);
        assert_eq!(
            run_args(
                &sd,
                &["issue", "ack-dup", "-c", "c-ack", "--number", "5", "--clear"]
            ),
            2
        );
        assert_eq!(
            run_args(&sd, &["issue", "ack-dup", "-c", "c-ack", "--number", "0"]),
            2
        );

        // Add repeatable numbers -> sorted and deduped.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "issue",
                    "ack-dup",
                    "-c",
                    "c-ack",
                    "--number",
                    "12",
                    "--number",
                    "3",
                    "--number",
                    "12",
                ]
            ),
            0
        );
        let (st, _) = store.load("c-ack");
        assert_eq!(st.issues.acked_duplicate_numbers, vec![3, 12]);

        // Subsequent add merges, sorts, and dedups.
        assert_eq!(
            run_args(
                &sd,
                &["issue", "ack-dup", "-c", "c-ack", "--number", "7", "--number", "3"]
            ),
            0
        );
        let (st, _) = store.load("c-ack");
        assert_eq!(st.issues.acked_duplicate_numbers, vec![3, 7, 12]);

        // --clear empties list.
        assert_eq!(
            run_args(&sd, &["issue", "ack-dup", "-c", "c-ack", "--clear"]),
            0
        );
        let (st, _) = store.load("c-ack");
        assert!(st.issues.acked_duplicate_numbers.is_empty());

        // Corrupt state refused.
        fs::write(sd.join("corrupt.json"), "{broken json").unwrap();
        assert_eq!(
            run_args(&sd, &["issue", "ack-dup", "-c", "corrupt", "--number", "9"]),
            1
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn valid_hook_event_includes_pre_tool_use() {
        assert!(is_valid_hook_event("PreToolUse"));
        assert!(is_valid_hook_event("pretooluse"));
        assert!(is_valid_hook_event(" PRETOOLUSE "));
        assert!(!is_valid_hook_event("UnknownEvent"));
    }

    #[test]
    fn config_status_set_and_clear_with_temp_config() {
        let tmp = make_tmp_dir("config-cli");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        let cfg_path = tmp.join("global-config.json");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        let cfg_s = cfg_path.to_string_lossy().into_owned();
        let repo_s = repo_dir.to_string_lossy().into_owned();

        // Missing subcommand / invalid flags -> exit 2.
        assert_eq!(run_args(&sd, &["config"]), 2);
        assert_eq!(run_args(&sd, &["config", "set", "--config", &cfg_s]), 2);
        assert_eq!(
            run_args(
                &sd,
                &["config", "set", "--pre-tool-guards", "maybe", "--config", &cfg_s]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["config", "set", "--require-milestone", "invalid", "--config", &cfg_s]
            ),
            2
        );
        assert_eq!(
            run_args(
                &sd,
                &["config", "set", "--max-continuations", "0", "--config", &cfg_s]
            ),
            2
        );

        // Status before file exists succeeds.
        assert_eq!(
            run_args(
                &sd,
                &["config", "status", "--cwd", &repo_s, "--config", &cfg_s, "--json"]
            ),
            0
        );

        // Set multiple flags including 0 to disable context rot thresholds.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "config",
                    "set",
                    "--config",
                    &cfg_s,
                    "--require-peer-review",
                    "true",
                    "--require-pr-merged",
                    "true",
                    "--require-issue-link",
                    "true",
                    "--require-swarm-verifier",
                    "true",
                    "--require-milestone",
                    "false",
                    "--require-no-duplicates",
                    "true",
                    "--pre-tool-guards",
                    "false",
                    "--inject-workspace-context",
                    "false",
                    "--auto-promote-on-edit",
                    "false",
                    "--check-comment-slop",
                    "true",
                    "--disable-quality-guard",
                    "true",
                    "--max-continuations",
                    "5",
                    "--context-rot-steps",
                    "0",
                    "--context-rot-bytes",
                    "0",
                ]
            ),
            0
        );

        let loaded = load_project_config_with_global_path(&[], Some(&repo_s), Some(&cfg_path));
        assert!(loaded.require_peer_review);
        assert!(loaded.require_pr_merged);
        assert!(loaded.require_issue_link);
        assert!(loaded.require_swarm_verifier);
        assert_eq!(loaded.require_milestone, Some(false));
        assert_eq!(loaded.require_no_duplicates, Some(true));
        assert!(!loaded.pre_tool_guards);
        assert!(!loaded.inject_workspace_context);
        assert!(!loaded.auto_promote_on_edit);
        assert!(loaded.check_comment_slop);
        assert!(loaded.disable_quality_guard);
        assert_eq!(loaded.max_continuations, Some(5));
        assert_eq!(loaded.context_rot_step_threshold, Some(0));
        assert_eq!(loaded.effective_context_rot_steps(), None);
        assert_eq!(loaded.context_rot_bytes_threshold, Some(0));
        assert_eq!(loaded.effective_context_rot_bytes(), None);

        // Reset tri-bools back to auto and test status --json.
        assert_eq!(
            run_args(
                &sd,
                &[
                    "config",
                    "set",
                    "--config",
                    &cfg_s,
                    "--require-milestone",
                    "auto",
                    "--require-no-duplicates",
                    "auto",
                ]
            ),
            0
        );
        let after_auto = load_project_config_with_global_path(&[], Some(&repo_s), Some(&cfg_path));
        assert_eq!(after_auto.require_milestone, None);
        assert_eq!(after_auto.require_no_duplicates, None);

        assert_eq!(
            run_args(
                &sd,
                &["config", "status", "--cwd", &repo_s, "--config", &cfg_s]
            ),
            0
        );

        // --clear resets override back to defaults.
        assert_eq!(
            run_args(&sd, &["config", "set", "--config", &cfg_s, "--clear"]),
            0
        );
        let cleared = load_project_config_with_global_path(&[], Some(&repo_s), Some(&cfg_path));
        assert!(!cleared.require_peer_review);
        assert!(cleared.pre_tool_guards);
        assert!(cleared.inject_workspace_context);
        assert!(cleared.auto_promote_on_edit);
        assert_eq!(cleared.max_continuations, None);
        assert_eq!(cleared.context_rot_step_threshold, None);
        assert_eq!(cleared.context_rot_bytes_threshold, None);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn context_cli_json_and_state_phase() {
        let tmp = make_tmp_dir("context-cli");
        let sd = tmp.join("state");
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&sd).unwrap();
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git").join("HEAD"),
            "ref: refs/heads/feat/phase9-cli\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let repo_s = repo_dir.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&sd));
        store
            .init_boulder_with_plan(
                "ctx-1",
                "Add phase 9 CLI",
                &[],
                "boulder",
                3,
                std::slice::from_ref(&repo_s),
                None,
            )
            .unwrap();
        store.record_edit("ctx-1", &["src/cli.rs".to_string()], Some(std::slice::from_ref(&repo_s)));
        store.record_verification("ctx-1", "cargo test", false, "boom");

        assert_eq!(
            run_args(&sd, &["context", "--cwd", &repo_s, "-c", "ctx-1", "--json"]),
            0
        );
        assert_eq!(run_args(&sd, &["context", "--cwd", &repo_s]), 0);
        assert_eq!(run_args(&sd, &["context", "--bogus"]), 2);

        let hint = format_workspace_context_hint(
            &[],
            Some(&repo_s),
            "verify",
            Some("cargo test"),
        )
        .unwrap();
        assert!(hint.contains("branch=feat/phase9-cli"));
        assert!(hint.contains("verify=cargo test"));
        assert!(hint.contains("phase=verify"));
        assert!(hint.contains("last_fail=cargo test"));

        // Verify cmd_status runs cleanly with phase/plan_steps/dynamic_promoted/compound_notes.
        let (mut st, _) = store.load("ctx-1");
        st.phase = "verify".to_string();
        st.dynamic_promoted = true;
        st.record_compound_note("Keep config overrides sparse");
        store.save(&mut st).unwrap();
        store.record_plan_steps(
            "ctx-1",
            vec![
                crate::state::ChecklistItem {
                    id: "1".to_string(),
                    title: "Step 1".to_string(),
                    done: true,
                },
                crate::state::ChecklistItem {
                    id: "2".to_string(),
                    title: "Step 2".to_string(),
                    done: false,
                },
            ],
        );
        assert_eq!(run_args(&sd, &["status", "-c", "ctx-1"]), 0);

        let _ = fs::remove_dir_all(&tmp);
    }
}
