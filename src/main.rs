//! `agentwf` binary entry point with a fast-path dispatcher for lifecycle hooks.

use std::env;
use std::path::Path;

fn fast_parse_hook_args(args: &[String]) -> Option<(&str, Option<&str>)> {
    let mut state_dir: Option<&str> = None;
    let mut event: Option<&str> = None;
    let mut saw_hook = false;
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
        if saw_hook && event.is_none() && !tok.starts_with('-') {
            event = Some(tok);
            i += 1;
            continue;
        }
        return None;
    }
    if saw_hook {
        event
            .filter(|e| agentworkflow::cli::is_valid_hook_event(e))
            .map(|e| (e, state_dir))
    } else {
        None
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = if let Some((event, state_dir)) = fast_parse_hook_args(&args) {
        agentworkflow::hooks::run_hook_from_stdio(event, state_dir.map(Path::new))
    } else {
        agentworkflow::cli::run(&args)
    };
    std::process::exit(code);
}
