use std::path::Path;

use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command, ValueHint};

use crate::api::schema::{
    AgentHandoffReviewParams, Method, PaneCurrentParams, Request, ReviewTarget,
};
use crate::cli::projection::ParseError;

pub(super) fn command() -> Command {
    Command::new("handoff-review")
        .about("Launch an nstack reviewer in a local background tab")
        .override_usage("herdr agent handoff-review <HARNESS> <--base BASE|--commit SHA|--uncommitted> --intent TEXT [OPTIONS]")
        .arg(Arg::new("harness").value_name("HARNESS").required_unless_present("kind")
            .help("Native reviewer harness: codex, claude, or agy"))
        .arg(Arg::new("kind").long("kind").conflicts_with("harness").hide(true))
        .arg(Arg::new("worktree").long("worktree").value_name("PATH")
            .value_hint(ValueHint::DirPath).help("Worktree path (defaults to the current Git worktree root)"))
        .arg(Arg::new("workspace").long("workspace").value_name("ID")
            .help("Destination workspace (defaults to the calling Herdr workspace)"))
        .arg(Arg::new("branch").long("branch").value_name("BRANCH").conflicts_with_all(["commit", "uncommitted"])
            .help("Override the branch inferred from the worktree"))
        .arg(Arg::new("base").long("base").value_name("BASE")
            .help("Base branch for comparison"))
        .arg(Arg::new("commit").long("commit").value_name("SHA").help("Review one commit"))
        .arg(Arg::new("uncommitted").long("uncommitted").action(ArgAction::SetTrue)
            .help("Review the current uncommitted changes"))
        .group(ArgGroup::new("target").args(["base", "commit", "uncommitted"]).required(true))
        .arg(Arg::new("model").long("model").value_name("MODEL").help("Harness model override"))
        .arg(Arg::new("effort").long("effort").value_name("LEVEL").help("Harness reasoning effort override"))
        .arg(Arg::new("env").long("env").value_name("TEXT").help("Nonstandard environment instructions"))
        .arg(Arg::new("intent").long("intent").value_name("TEXT").action(ArgAction::Append)
            .required(true).help("Problem or desired behavior (repeatable)"))
        .arg(Arg::new("constraint").long("constraint").value_name("TEXT").action(ArgAction::Append)
            .help("Agreed boundary or non-goal (repeatable)"))
        .arg(Arg::new("keep_open").long("keep-open").action(ArgAction::SetTrue)
            .help("Keep the reviewer tab open after the review finishes"))
        .after_help("Supply 2–5 statements in total, including at least one intent. Requires nstack's review skill. Returns the tab and root pane IDs.")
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
    let mut response = crate::cli::send_request(&Request {
        id: id.into(),
        method: Method::AgentHandoffReview(params),
    })?;
    if response["error"]["code"] == "invalid_request"
        && response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown variant `agent.handoff_review`"))
    {
        response = serde_json::json!({
            "id": id,
            "error": {
                "code": "review_unavailable",
                "message": "the selected Herdr server does not support native review handoffs"
            }
        });
    }
    crate::cli::print_response(&response)
}
