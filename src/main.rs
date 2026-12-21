//! `agentwf` binary entry point with a fast-path dispatcher for lifecycle hooks.

use std::env;
use std::path::Path;

enum FastHookTarget<'a> {
    Antigravity(&'a str, Option<&'a str>),
    Codex(&'a str, Option<&'a str>),
}

fn fast_parse_hook_args(args: &[String]) -> Option<FastHookTarget<'_>> {
    let mut state_dir: Option<&str> = None;
    let mut event: Option<&str> = None;
    let mut saw_hook = false;
    let mut is_codex = false;
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--state-dir" {
            if i + 1 >= args.len() || args[i + 1].starts_with('-') {
                return None;
            }
            state_dir = Some(args[i + 1].as_str());
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--state-dir=") {
            if val.is_empty() {
                return None;
            }
            state_dir = Some(val);
            i += 1;
            continue;
        }
        if !saw_hook && tok == "hook" {
            saw_hook = true;
            i += 1;
            continue;
        }
        if saw_hook && !is_codex && tok == "--codex" {
            is_codex = true;
            i += 1;
            continue;
        }
        if saw_hook && event.is_none() && !tok.starts_with('-') {
            event = Some(tok);
            i += 1;
            continue;
        }
        return None;
    }
    if !saw_hook {
        return None;
    }
    let ev = event?;
    if is_codex {
        agentworkflow::codex::is_valid_codex_event(ev)
            .then_some(FastHookTarget::Codex(ev, state_dir))
    } else {
        agentworkflow::cli::is_valid_hook_event(ev)
            .then_some(FastHookTarget::Antigravity(ev, state_dir))
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = match fast_parse_hook_args(&args) {
        Some(FastHookTarget::Antigravity(event, state_dir)) => {
            agentworkflow::hooks::run_hook_from_stdio(event, state_dir.map(Path::new))
        }
        Some(FastHookTarget::Codex(event, state_dir)) => {
            agentworkflow::codex::run_codex_hook_from_stdio(event, state_dir.map(Path::new))
        }
        None => agentworkflow::cli::run(&args),
    };
    std::process::exit(code);
}
