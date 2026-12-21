//! CLI implementation for `agentwf` (zero external CLI crate dependencies).

use serde_json::{json, Value};
use std::env;
use std::path::{Path, PathBuf};

use crate::codex::{is_valid_codex_event, run_codex_hook_from_stdio};
use crate::hooks::run_hook_from_stdio;
use crate::install::{detect_repo_root, run_install, InstallMode, InstallOptions, InstallTarget};
use crate::metrics::MetricsStore;
use crate::pr::{parse_pr_number, parse_pr_repo, parse_pr_state, parse_review_status, PrTracking};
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
        "sessionstart" | "preinvocation" | "postinvocation" | "posttooluse" | "stop"
    )
}

fn print_usage() {
    eprintln!(
        "Usage: agentwf [--state-dir DIR] <command> [options]\n\
         Commands:\n  \
           status   [-c ID] [--json]\n  \
           init     -c ID -g GOAL [-i ITEM]... [--mode boulder|ultrawork|auto_swarm] [--max-continuations N] [-w PATH]...\n  \
           pause    -c ID\n  \
           resume   -c ID\n  \
           done     -c ID -i SELECTOR\n  \
           clear    (-c ID | --all)\n  \
           pr       status -c ID [--json]\n  \
           pr       set -c ID [--url URL] [--state OPEN|MERGED|CLOSED] [--auto-merge true|false]\n  \
           pr       review -c ID --provider NAME --status none|pending|approved|changes_requested\n  \
           pr       clear -c ID\n  \
           stats    [--json] [--reset]\n  \
           hook     [--codex] <Event>\n  \
           install  (--dry-run | --apply | --uninstall) [--target antigravity|codex|all]\n           \
                    [--plugin-dir PATH] [--hooks-file PATH] [--codex-hooks-file PATH]\n           \
                    [--bin-dir PATH] [--backup-dir PATH] [--json]"
    );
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
                Ok(Some(v)) => cid = Some(v),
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
        println!(
            "Active: {} | Paused: {} | Mode: {} | Continuation: {}/{}",
            state.active, state.paused, state.mode, state.continuation_count, state.max_continuations
        );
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
        if !state.pr.url.is_empty()
            || !state.pr.state.is_empty()
            || !state.pr.review_status.is_empty()
            || state.pr.auto_merge_enabled
        {
            println!(
                "PR: state={} number={:?} auto_merge={} review={} ({}) url={}",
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

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                cid = Some(v);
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
    match store.init_boulder(&id, &g, &items, &mode, max_c, &workspaces) {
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
            Ok(Some(v)) => cid = Some(v),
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
                cid = Some(v);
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
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--all" {
            all = true;
        } else {
            match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
                Ok(Some(v)) => cid = Some(v),
                Ok(None) => {
                    eprintln!("Unknown argument for clear: {}", tok);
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
    if all == cid.is_some() {
        eprintln!("clear requires exactly one of --conversation-id or --all");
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
                Ok(Some(v)) => cid = Some(v),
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
    println!(
        "PR [{}] ({:?}): state={} number={:?} auto_merge={} review={} provider={} url={}",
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

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                cid = Some(v);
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
    if url.is_none() && pr_state.is_none() && auto_merge.is_none() {
        eprintln!("pr set requires at least one of --url, --state, or --auto-merge");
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
            state.pr.review_task_id.clear();
            state.pr.auto_merge_enabled = false;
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
    let mut review_status: Option<&'static str> = None;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        let matched = match match_flag(tok, args, &mut i, &["--conversation-id", "-c"]) {
            Ok(Some(v)) => {
                cid = Some(v);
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

    state.pr.review_provider = clean_provider;
    state.pr.review_status = if status_norm == "none" {
        String::new()
    } else {
        status_norm.to_string()
    };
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
                "SessionStart|PreInvocation|PostInvocation|PostToolUse|Stop"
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
                "Error: invalid hook event '{}' (expected SessionStart|PreInvocation|PostInvocation|PostToolUse|Stop)",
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
