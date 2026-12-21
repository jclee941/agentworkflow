//! CLI implementation for `agentwf` (zero external CLI crate dependencies).

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::hooks::{run_hook_from_stdio, STRICT_SCHEMA_EVENTS};
use crate::state::{BoulderStore, LoadStatus, DEFAULT_MAX_CONTINUATIONS};

const FLAT_EVENTS: &[&str] = &["SessionStart", "PreInvocation", "PostInvocation", "Stop"];
const GROUPED_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];

#[derive(Serialize)]
struct BundleValidation {
    valid: bool,
    errors: Vec<String>,
    plugin_dir: String,
    manifest: String,
    hooks_json: String,
    skill_md: String,
    bin_agentwf: String,
    events: Vec<String>,
    strict_schemas: Vec<String>,
}

#[derive(Serialize)]
struct TargetInfo {
    path: String,
    exists: bool,
    is_symlink: bool,
    is_dir: bool,
}

fn repo_root() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        let mut dir = exe.parent();
        while let Some(d) = dir {
            if d.join("plugin").join("plugin.json").is_file() {
                return d.to_path_buf();
            }
            dir = d.parent();
        }
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.join("plugin").join("plugin.json").is_file() {
            return cwd;
        }
    }
    PathBuf::from(".")
}

fn inspect_target(path: &Path) -> TargetInfo {
    let meta = fs::symlink_metadata(path).ok();
    TargetInfo {
        path: path.to_string_lossy().into_owned(),
        exists: meta.is_some(),
        is_symlink: meta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false),
        is_dir: fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false),
    }
}

fn validate_matcher_syntax(matcher: &str) -> Result<(), String> {
    if matcher.is_empty() || matcher == "*" {
        return Ok(());
    }
    if matcher.starts_with('|') || matcher.ends_with('|') || matcher.contains("||") {
        return Err("empty alternation in matcher".to_string());
    }
    let mut paren = 0i32;
    let mut bracket = false;
    let mut escaped = false;
    for ch in matcher.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if bracket {
            if ch == ']' {
                bracket = false;
            }
            continue;
        }
        match ch {
            '[' => bracket = true,
            ']' => return Err("unmatched ']' in matcher".to_string()),
            '(' => paren += 1,
            ')' => {
                paren -= 1;
                if paren < 0 {
                    return Err("unmatched ')' in matcher".to_string());
                }
            }
            _ => {}
        }
    }
    if escaped {
        return Err("dangling escape in matcher".to_string());
    }
    if bracket {
        return Err("unclosed '[' in matcher".to_string());
    }
    if paren != 0 {
        return Err("unclosed '(' in matcher".to_string());
    }
    Ok(())
}

fn validate_plugin_bundle(root: &Path) -> BundleValidation {
    let mut errors = Vec::new();
    let plugin_dir = root.join("plugin");
    let manifest_path = plugin_dir.join("plugin.json");
    let hooks_path = plugin_dir.join("hooks.json");
    let skill_path = plugin_dir.join("skills").join("auto-swarm").join("SKILL.md");
    let bin_path = env::current_exe().unwrap_or_else(|_| root.join("target/release/agentwf"));

    if manifest_path.is_file() {
        match fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(Value::Object(map))
                if map
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false) => {}
            _ => errors.push("plugin/plugin.json must be a JSON object with non-empty 'name'".to_string()),
        }
    } else {
        errors.push("missing plugin/plugin.json".to_string());
    }

    let mut events = BTreeSet::new();
    if hooks_path.is_file() {
        match fs::read_to_string(&hooks_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(Value::Object(root_map)) if !root_map.is_empty() => {
                for (hook_name, spec) in root_map {
                    let Some(spec_map) = spec.as_object() else {
                        errors.push(format!("hooks.{} must be an object", hook_name));
                        continue;
                    };
                    for (key, val) in spec_map {
                        if key == "enabled" {
                            if !val.is_boolean() {
                                errors.push(format!("hooks.{}.enabled must be boolean", hook_name));
                            }
                            continue;
                        }
                        let is_flat = FLAT_EVENTS.contains(&key.as_str());
                        let is_grouped = GROUPED_EVENTS.contains(&key.as_str());
                        if !is_flat && !is_grouped {
                            errors.push(format!("hooks.{} has unsupported event {}", hook_name, key));
                            continue;
                        }
                        events.insert(key.clone());
                        let Some(arr) = val.as_array() else {
                            errors.push(format!("hooks.{}.{} must be a non-empty array", hook_name, key));
                            continue;
                        };
                        if arr.is_empty() {
                            errors.push(format!("hooks.{}.{} must be a non-empty array", hook_name, key));
                            continue;
                        }
                        if is_flat {
                            for (idx, handler) in arr.iter().enumerate() {
                                let ok = handler
                                    .as_object()
                                    .and_then(|m| m.get("command"))
                                    .and_then(|c| c.as_str())
                                    .map(|s| !s.trim().is_empty())
                                    .unwrap_or(false);
                                if !ok {
                                    errors.push(format!(
                                        "hooks.{}.{}[{}] requires non-empty command",
                                        hook_name, key, idx
                                    ));
                                }
                            }
                        } else {
                            for (idx, group) in arr.iter().enumerate() {
                                let Some(gm) = group.as_object() else {
                                    errors.push(format!(
                                        "hooks.{}.{}[{}] must be a matcher group object",
                                        hook_name, key, idx
                                    ));
                                    continue;
                                };
                                match gm.get("matcher").and_then(|m| m.as_str()) {
                                    Some(m) => {
                                        if let Err(err) = validate_matcher_syntax(m) {
                                            errors.push(format!(
                                                "hooks.{}.{}[{}].matcher invalid: {}",
                                                hook_name, key, idx, err
                                            ));
                                        }
                                    }
                                    None => errors.push(format!(
                                        "hooks.{}.{}[{}].matcher must be a string",
                                        hook_name, key, idx
                                    )),
                                }
                                let sub_hooks = gm.get("hooks").and_then(|h| h.as_array());
                                match sub_hooks {
                                    Some(list) if !list.is_empty() => {
                                        for (hidx, handler) in list.iter().enumerate() {
                                            let ok = handler
                                                .as_object()
                                                .and_then(|m| m.get("command"))
                                                .and_then(|c| c.as_str())
                                                .map(|s| !s.trim().is_empty())
                                                .unwrap_or(false);
                                            if !ok {
                                                errors.push(format!(
                                                    "hooks.{}.{}[{}].hooks[{}] requires non-empty command",
                                                    hook_name, key, idx, hidx
                                                ));
                                            }
                                        }
                                    }
                                    _ => errors.push(format!(
                                        "hooks.{}.{}[{}].hooks must be a non-empty array",
                                        hook_name, key, idx
                                    )),
                                }
                            }
                        }
                    }
                }
            }
            _ => errors.push("plugin/hooks.json invalid or empty".to_string()),
        }
    } else {
        errors.push("missing plugin/hooks.json".to_string());
    }

    if skill_path.is_file() {
        match fs::read_to_string(&skill_path) {
            Ok(content)
                if content.starts_with("---\n") && content.contains("name: auto-swarm") => {}
            _ => errors.push("plugin/skills/auto-swarm/SKILL.md missing valid frontmatter".to_string()),
        }
    } else {
        errors.push("missing plugin/skills/auto-swarm/SKILL.md".to_string());
    }

    BundleValidation {
        valid: errors.is_empty(),
        errors,
        plugin_dir: plugin_dir.to_string_lossy().into_owned(),
        manifest: manifest_path.to_string_lossy().into_owned(),
        hooks_json: hooks_path.to_string_lossy().into_owned(),
        skill_md: skill_path.to_string_lossy().into_owned(),
        bin_agentwf: bin_path.to_string_lossy().into_owned(),
        events: events.into_iter().collect(),
        strict_schemas: STRICT_SCHEMA_EVENTS.iter().map(|s| s.to_string()).collect(),
    }
}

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
           hook     <SessionStart|PreInvocation|PostToolUse|Stop>\n  \
           install  --dry-run [--target antigravity|codex|all] [--plugin-dir PATH] [--hooks-file PATH] [--bin-dir PATH] [--json]"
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

fn cmd_install(args: &[String]) -> i32 {
    let mut dry_run = false;
    let mut target = "all".to_string();
    let mut plugin_dir: Option<String> = None;
    let mut hooks_file: Option<String> = None;
    let mut bin_dir: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--dry-run" {
            dry_run = true;
        } else if tok == "--json" {
            as_json = true;
        } else {
            let matched = match match_flag(tok, args, &mut i, &["--target"]) {
                Ok(Some(v)) => {
                    if !matches!(v.as_str(), "antigravity" | "codex" | "all") {
                        eprintln!("Invalid --target: {} (expected antigravity|codex|all)", v);
                        return 2;
                    }
                    target = v;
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
                        plugin_dir = Some(v);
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
                        hooks_file = Some(v);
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
                        bin_dir = Some(v);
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
        i += 1;
    }

    if !dry_run {
        eprintln!("Refusing to modify live hook/plugin configs without --dry-run (Phase 1 safety gate).");
        return 2;
    }

    let root = repo_root();
    let bundle = validate_plugin_bundle(&root);
    let home = PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()));
    let plugin_target = plugin_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".gemini/config/plugins/agentworkflow"));
    let agy_hooks_target = hooks_file
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".gemini/config/hooks.json"));
    let codex_hooks_target = home.join(".codex/hooks.json");
    let bin_target = bin_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/bin"))
        .join("agentwf");

    let mut actions = Vec::new();
    if target == "antigravity" || target == "all" {
        actions.push(json!({
            "target": "antigravity",
            "action": "link_or_copy_plugin",
            "source": bundle.plugin_dir,
            "destination": inspect_target(&plugin_target),
            "hooks_config_reference": inspect_target(&agy_hooks_target),
            "bin_destination": inspect_target(&bin_target),
        }));
    }
    if target == "codex" || target == "all" {
        actions.push(json!({
            "target": "codex",
            "action": "plan_hooks_json_merge",
            "destination": inspect_target(&codex_hooks_target),
            "note": "Phase 2 parity target (dry-run only; no files written)",
        }));
    }

    let valid = bundle.valid;
    if as_json {
        let report = json!({
            "dry_run": true,
            "wrote_files": false,
            "target": target,
            "bundle": bundle,
            "actions": actions,
        });
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        println!("agentwf install --dry-run (no files modified)");
        println!(
            "Bundle valid: {} (events: {})",
            bundle.valid,
            bundle.events.join(", ")
        );
        for err in &bundle.errors {
            println!("  ERROR: {}", err);
        }
        for act in &actions {
            println!(
                "Target [{}]: {} -> {} (exists={})",
                act["target"].as_str().unwrap_or(""),
                act["action"].as_str().unwrap_or(""),
                act["destination"]["path"].as_str().unwrap_or(""),
                act["destination"]["exists"].as_bool().unwrap_or(false)
            );
        }
    }
    if valid { 0 } else { 1 }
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
        "hook" => {
            if sub_args.len() != 1 || sub_args[0].starts_with('-') || !is_valid_hook_event(&sub_args[0]) {
                eprintln!(
                    "Error: hook requires one valid event (SessionStart|PreInvocation|PostInvocation|PostToolUse|Stop)"
                );
                return 2;
            }
            run_hook_from_stdio(&sub_args[0], sd)
        }
        "install" => cmd_install(sub_args),
        other => {
            eprintln!("Unknown command: {}", other);
            print_usage();
            2
        }
    }
}
