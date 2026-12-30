use std::path::Path;

use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command, ValueHint};

use crate::api::schema::{
    AgentHandoffReviewParams, Method, PaneCurrentParams, Request, ReviewTarget,
};
use crate::cli::projection::ParseError;

pub(super) fn command() -> Command {
    Command::new("handoff-review")
        .about("Launch an nstack reviewer in a local background tab")
        .override_usage("herdr agent handoff-review <HARNESS> [--mode MODE] --intent TEXT [OPTIONS]")
        .arg(Arg::new("harness").value_name("HARNESS").required_unless_present("kind")
            .help("Native reviewer harness: codex, claude, or agy"))
        .arg(Arg::new("kind").long("kind").conflicts_with("harness").hide(true))
        .arg(Arg::new("mode").long("mode").value_name("MODE").default_value("git")
            .value_parser(["git", "bet", "direct"]).help("Choose the review target type"))
        .arg(Arg::new("worktree").long("worktree").value_name("PATH_OR_NAME")
            .value_hint(ValueHint::DirPath).help("Git worktree path or existing BET name/path (defaults to current worktree)"))
        .arg(Arg::new("cl").long("cl").value_name("N").value_parser(clap::value_parser!(std::num::NonZeroU32))
            .help("Review one pending or submitted BET changelist"))
        .arg(Arg::new("shelved").long("shelved").action(ArgAction::SetTrue).requires("cl")
            .help("Review the shelved version of --cl instead of local edits"))
        .arg(Arg::new("cwd").long("cwd").value_name("PATH").value_hint(ValueHint::DirPath)
            .help("Existing working directory on this machine (required in direct mode)"))
        .arg(Arg::new("scope").long("scope").value_name("TEXT")
            .help("Files, artifacts or remote host to inspect in direct mode"))
        .arg(Arg::new("workspace").long("workspace").value_name("ID")
            .help("Destination workspace (defaults to the calling Herdr workspace)"))
        .arg(Arg::new("branch").long("branch").value_name("BRANCH").conflicts_with_all(["commit", "uncommitted"])
            .help("Override the branch inferred from the worktree"))
        .arg(Arg::new("base").long("base").value_name("BASE")
            .help("Base branch for comparison"))
        .arg(Arg::new("commit").long("commit").value_name("SHA").help("Review one commit"))
        .arg(Arg::new("uncommitted").long("uncommitted").action(ArgAction::SetTrue)
            .help("Review the current uncommitted changes"))
        .group(ArgGroup::new("target").args(["base", "commit", "uncommitted"]))
        .arg(Arg::new("model").long("model").value_name("MODEL").help("Harness model override"))
        .arg(Arg::new("effort").long("effort").value_name("LEVEL").help("Harness reasoning effort override"))
        .arg(Arg::new("env").long("env").value_name("TEXT").help("Nonstandard environment instructions"))
        .arg(Arg::new("intent").long("intent").value_name("TEXT").action(ArgAction::Append)
            .required(true).help("Problem or desired behavior (repeatable)"))
        .arg(Arg::new("constraint").long("constraint").value_name("TEXT").action(ArgAction::Append)
            .help("Agreed boundary or non-goal (repeatable)"))
        .arg(Arg::new("keep_open").long("keep-open").action(ArgAction::SetTrue)
            .help("Keep the reviewer tab open after the review finishes"))
        .after_help("Git requires --base, --commit or --uncommitted. BET reviews all opened files unless --cl is supplied. Direct requires --cwd. BET and direct require nstack 1.5.0+.\nSupply 2–5 statements in total, including at least one intent.")
}

pub(super) fn params(matches: &ArgMatches) -> Result<AgentHandoffReviewParams, ParseError> {
    let value = |key| matches.get_one::<String>(key).cloned();
    let kind = value("harness").or_else(|| value("kind")).ok_or_else(|| {
        ParseError::Usage("choose a reviewer harness: codex, claude, or agy".into())
    })?;
    // Keep the established packet and wire format. Constraints are labelled
    // inside the same 2–5 bullet section the reviewer already receives.
    let mut intent = Vec::new();
    for key in ["intent", "constraint"] {
        for item in matches.get_many::<String>(key).into_iter().flatten() {
            if item.trim().is_empty() || item.chars().any(char::is_control) {
                return Err(ParseError::Usage(format!(
                    "--{key} requires a nonempty single line"
                )));
            }
            if key == "constraint" {
                intent.push(format!("**Constraint** {}", item.trim()));
            } else {
                intent.push(item.clone());
            }
        }
    }
    if !(2..=5).contains(&intent.len()) {
        return Err(ParseError::Usage(
            "supply two to five --intent and --constraint statements in total".into(),
        ));
    }

    let (worktree, target) = review_target(matches)?;
    let parent_pane_id = crate::cli::target::caller_pane_id().filter(|_| {
        std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR)
            .is_some_and(|socket| Path::new(&socket) == crate::api::socket_path())
    });
    Ok(AgentHandoffReviewParams {
        parent_pane_id,
        workspace_id: value("workspace").unwrap_or_default(),
        worktree,
        target,
        kind,
        model: value("model"),
        effort: value("effort"),
        env: value("env"),
        intent,
        keep_open: matches.get_flag("keep_open"),
    })
}

fn review_target(matches: &ArgMatches) -> Result<(String, ReviewTarget), ParseError> {
    let value = |key| matches.get_one::<String>(key).cloned();
    let mode = matches
        .get_one::<String>("mode")
        .map(String::as_str)
        .unwrap_or("git");
    let git_target = matches.contains_id("target");
    if mode != "git" && (git_target || value("branch").is_some()) {
        return Err(ParseError::Usage(
            "--base, --branch, --commit and --uncommitted require Git mode".into(),
        ));
    }
    let cl = matches.get_one::<std::num::NonZeroU32>("cl").copied();
    if mode != "bet" && cl.is_some() {
        return Err(ParseError::Usage(
            "--cl and --shelved require BET mode".into(),
        ));
    }
    let valid = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
    if mode == "direct" {
        if value("worktree").is_some() {
            return Err(ParseError::Usage(
                "direct mode uses --cwd, not --worktree".into(),
            ));
        }
        let cwd = value("cwd")
            .filter(|s| valid(s))
            .ok_or_else(|| ParseError::Usage("--mode direct requires --cwd PATH".into()))?;
        let scope = value("scope");
        if scope.as_deref().is_some_and(|s| !valid(s)) {
            return Err(ParseError::Usage(
                "--scope requires a nonempty single line".into(),
            ));
        }
        return Ok((
            crate::cli::worktree::normalize_path_arg(&cwd)?,
            ReviewTarget::Direct { scope },
        ));
    }
    if value("cwd").is_some() || value("scope").is_some() {
        return Err(ParseError::Usage(
            "--cwd and --scope require direct mode".into(),
        ));
    }
    if mode == "bet" {
        let worktree = match value("worktree") {
            Some(s) if !valid(&s) => {
                return Err(ParseError::Usage(
                    "--worktree requires a BET name or path".into(),
                ))
            }
            Some(s) if !s.contains('/') && s != "." && s != ".." && s != "~" => s,
            path => crate::cli::worktree::normalize_path_arg(path.as_deref().unwrap_or("."))?,
        };
        return Ok((
            worktree,
            ReviewTarget::Bet {
                cl,
                shelved: matches.get_flag("shelved"),
            },
        ));
    }
    if !git_target {
        return Err(ParseError::Usage(
            "Git mode requires --base, --commit or --uncommitted".into(),
        ));
    }
    let worktree = match value("worktree") {
        Some(path) if path.trim().is_empty() => {
            return Err(ParseError::Usage("--worktree requires a path".into()))
        }
        Some(path) => crate::cli::worktree::normalize_path_arg(&path)?,
        None => {
            let cwd = std::env::current_dir()?;
            let info = crate::workspace::git_worktree_info(&cwd)
                .filter(|info| !info.is_bare)
                .ok_or_else(|| {
                    ParseError::Usage("run inside a Git worktree or specify --worktree PATH".into())
                })?;
            info.repo_root
                .into_os_string()
                .into_string()
                .map_err(|_| ParseError::Usage("worktree path must be valid UTF-8".into()))?
        }
    };
    let target = if let Some(base) = value("base") {
        let branch = value("branch")
            .or_else(|| crate::workspace::git_branch(Path::new(&worktree)))
            .ok_or_else(|| ParseError::Usage("cannot infer a branch for --base. Specify --branch or use --commit or --uncommitted".into()))?;
        ReviewTarget::Branch { branch, base }
    } else if let Some(commit) = value("commit") {
        ReviewTarget::Commit { commit }
    } else {
        ReviewTarget::Uncommitted
    };
    Ok((worktree, target))
}

pub(super) fn launch(mut params: AgentHandoffReviewParams) -> std::io::Result<i32> {
    let id = "cli:agent:handoff-review";
    if params.workspace_id.is_empty() {
        let Some(caller) = params.parent_pane_id.clone() else {
            eprintln!("handoff-review requires --workspace outside the calling Herdr workspace");
            return Ok(2);
        };
        let response = crate::cli::send_request(&Request {
            id: id.into(),
            method: Method::PaneCurrent(PaneCurrentParams {
                caller_pane_id: Some(caller),
            }),
        })?;
        if response.get("error").is_some() {
            return crate::cli::print_response(&response);
        }
        params.workspace_id = response["result"]["pane"]["workspace_id"]
            .as_str()
            .ok_or_else(|| std::io::Error::other("calling pane has no workspace ID"))?
            .into();
    }
    let mode = params.target.mode();
    let mut response = crate::cli::send_request(&Request {
        id: id.into(),
        method: Method::AgentHandoffReview(params),
    })?;
    if response["error"]["code"] == "invalid_request"
        && response["error"]["message"]
            .as_str()
            .is_some_and(|message| {
                message.contains("unknown variant `agent.handoff_review`")
                    || (mode != "git" && message.contains(&format!("unknown variant `{mode}`")))
            })
    {
        response = serde_json::json!({
            "id": id,
            "error": {
                "code": "review_unavailable",
                "message": "the selected Herdr server does not support this review handoff mode"
            }
        });
    }
    crate::cli::print_response(&response)
}
