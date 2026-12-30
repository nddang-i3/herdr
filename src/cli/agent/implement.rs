use std::io::Read;
use std::path::Path;

use clap::{Arg, ArgGroup, ArgMatches, Command, ValueHint};

use crate::api::schema::{
    AgentHandoffImplementAtParams, AgentHandoffImplementCloseParams, AgentHandoffImplementParams,
    AgentHandoffImplementReplyParams, ImplementTarget, ImplementTask, Method, PaneCurrentParams,
    Request,
};
use crate::cli::projection::ParseError;

const MAX_INPUT_BYTES: usize = 512 * 1024;

pub(crate) enum ImplementOperation {
    Launch(AgentHandoffImplementParams),
    LaunchAt(AgentHandoffImplementAtParams),
    Reply(AgentHandoffImplementReplyParams),
    Close(AgentHandoffImplementCloseParams),
}

pub(super) fn command() -> Command {
    Command::new("handoff-implement")
        .about("Launch and communicate with an nstack implementer in a local background tab")
        .subcommand_required(true)
        .subcommand(
            Command::new("launch")
                .about("Launch an nstack implementer with a plan")
                .override_usage("herdr agent handoff-implement launch <HARNESS> --plan <FILE|-> [OPTIONS]")
                .arg(
                    Arg::new("harness")
                        .value_name("HARNESS")
                        .required(true)
                        .help("Native implementer harness: codex, claude, or agy"),
                )
                .arg(
                    Arg::new("plan")
                        .long("plan")
                        .value_name("FILE")
                        .value_hint(ValueHint::FilePath)
                        .required(true)
                        .help("Markdown plan file path, or '-' to read from stdin"),
                )
                .arg(
                    Arg::new("mode")
                        .long("mode")
                        .value_name("MODE")
                        .default_value("git")
                        .value_parser(["git", "bet", "direct"])
                        .help("Working directory provisioning mode"),
                )
                .arg(
                    Arg::new("cwd")
                        .long("cwd")
                        .value_name("PATH")
                        .value_hint(ValueHint::DirPath)
                        .help("Existing working directory (required only in direct mode)"),
                )
                .arg(
                    Arg::new("repo")
                        .long("repo")
                        .value_name("PATH")
                        .value_hint(ValueHint::DirPath)
                        .help("Source Git repository path (defaults to the current Git repo root)"),
                )
                .arg(
                    Arg::new("workspace")
                        .long("workspace")
                        .value_name("ID")
                        .help("Destination workspace (defaults to the calling Herdr workspace)"),
                )
                .arg(
                    Arg::new("branch")
                        .long("branch")
                        .value_name("BRANCH")
                        .help("New branch name for the implementer worktree (auto-generated if omitted)"),
                )
                .arg(
                    Arg::new("base")
                        .long("base")
                        .value_name("REF")
                        .help("Base Git ref to branch the worktree from (defaults to HEAD)"),
                )
                .arg(
                    Arg::new("model")
                        .long("model")
                        .value_name("MODEL")
                        .help("Harness model override"),
                )
                .arg(
                    Arg::new("effort")
                        .long("effort")
                        .value_name("LEVEL")
                        .help("Harness reasoning effort override"),
                )
                .arg(
                    Arg::new("env")
                        .long("env")
                        .value_name("TEXT")
                        .help("Nonstandard environment instructions"),
                )
                .after_help("Git creates a fresh branch and worktree. BET creates a Perforce worktree with bet. Direct uses --cwd as supplied. BET and direct require nstack 1.4.0+."),
        )
        .subcommand(
            Command::new("reply")
                .about("Send a decision or follow-up instruction to a live implementer handoff")
                .override_usage("herdr agent handoff-implement reply <IMPL_ID> [<TEXT> | --file <PATH|->]")
                .arg(
                    Arg::new("impl_id")
                        .value_name("IMPL_ID")
                        .required(true)
                        .help("Implementer handoff ID (e.g. impl-1)"),
                )
                .arg(
                    Arg::new("text")
                        .value_name("TEXT")
                        .help("Reply text to submit to the implementer"),
                )
                .arg(
                    Arg::new("file")
                        .long("file")
                        .value_name("PATH")
                        .value_hint(ValueHint::FilePath)
                        .help("Read reply text from a file, or '-' for stdin"),
                )
                .group(ArgGroup::new("reply_body").args(["text", "file"]).required(true)),
        )
        .subcommand(
            Command::new("close")
                .about("Close a finished implementer tab without removing files or worktrees")
                .override_usage("herdr agent handoff-implement close <IMPL_ID>")
                .arg(
                    Arg::new("impl_id")
                        .value_name("IMPL_ID")
                        .required(true)
                        .help("Implementer handoff ID (e.g. impl-1)"),
                ),
        )
}

fn read_text_source(path: &str, label: &str) -> Result<String, ParseError> {
    let mut bytes = Vec::new();
    let limit = (MAX_INPUT_BYTES + 1) as u64;
    if path == "-" {
        std::io::stdin().take(limit).read_to_end(&mut bytes)?;
    } else {
        let file = std::fs::File::open(path).map_err(|err| {
            ParseError::Usage(format!("could not read {label} file {path}: {err}"))
        })?;
        file.take(limit).read_to_end(&mut bytes)?;
    }
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(ParseError::Usage(format!(
            "{label} exceeds maximum size (512 KiB)"
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| ParseError::Usage(format!("{label} must be valid UTF-8")))?;
    if text.trim().is_empty() {
        return Err(ParseError::Usage(format!("{label} must not be empty")));
    }
    Ok(text)
}

pub(super) fn params(matches: &ArgMatches) -> Result<ImplementOperation, ParseError> {
    let Some((sub, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage(
            "choose a handoff-implement subcommand: launch, reply, or close".into(),
        ));
    };
    match sub {
        "launch" => launch_params(matches),
        "reply" => reply_params(matches).map(ImplementOperation::Reply),
        "close" => close_params(matches).map(ImplementOperation::Close),
        _ => Err(ParseError::Usage(format!(
            "unknown handoff-implement subcommand: {sub}"
        ))),
    }
}

fn launch_params(matches: &ArgMatches) -> Result<ImplementOperation, ParseError> {
    let value = |key| matches.get_one::<String>(key).cloned();
    let kind = value("harness").ok_or_else(|| {
        ParseError::Usage("choose an implementer harness: codex, claude, or agy".into())
    })?;
    let plan_source = value("plan")
        .ok_or_else(|| ParseError::Usage("--plan FILE (or '-' for stdin) is required".into()))?;
    let plan = read_text_source(&plan_source, "plan")?;

    let parent_pane_id = crate::cli::target::caller_pane_id().filter(|_| {
        std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR)
            .is_some_and(|socket| Path::new(&socket) == crate::api::socket_path())
    });

    let task = ImplementTask {
        parent_pane_id,
        workspace_id: value("workspace").unwrap_or_default(),
        kind,
        plan,
        model: value("model"),
        effort: value("effort"),
        env: value("env"),
    };
    let mode = value("mode").unwrap_or_default();
    if mode != "git" {
        if ["repo", "branch", "base"]
            .iter()
            .any(|arg| value(arg).is_some())
        {
            return Err(ParseError::Usage(
                "--repo, --branch and --base require Git mode".into(),
            ));
        }
        let target = match (mode.as_str(), value("cwd")) {
            ("direct", Some(path)) if !path.trim().is_empty() => ImplementTarget::Direct {
                cwd: crate::cli::worktree::normalize_path_arg(&path)?,
            },
            ("direct", _) => {
                return Err(ParseError::Usage(
                    "--mode direct requires --cwd PATH".into(),
                ))
            }
            ("bet", None) => ImplementTarget::Bet,
            _ => return Err(ParseError::Usage("--cwd requires --mode direct".into())),
        };
        return Ok(ImplementOperation::LaunchAt(
            AgentHandoffImplementAtParams { task, target },
        ));
    }
    if value("cwd").is_some() {
        return Err(ParseError::Usage("--cwd requires --mode direct".into()));
    }
    let repo_root = match value("repo") {
        Some(path) if path.trim().is_empty() => {
            return Err(ParseError::Usage("--repo requires a path".into()))
        }
        Some(path) => crate::cli::worktree::normalize_path_arg(&path)?,
        None => {
            let cwd = std::env::current_dir()?;
            let info = crate::workspace::git_worktree_info(&cwd)
                .filter(|info| !info.is_bare)
                .ok_or_else(|| {
                    ParseError::Usage("run inside a Git repository or specify --repo PATH".into())
                })?;
            info.repo_root
                .into_os_string()
                .into_string()
                .map_err(|_| ParseError::Usage("repository path must be valid UTF-8".into()))?
        }
    };

    if let Some(branch) = value("branch").as_deref() {
        let trimmed = branch.trim();
        if trimmed.is_empty()
            || branch.chars().any(char::is_control)
            || trimmed.starts_with('-')
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err(ParseError::Usage(
                "--branch requires a valid single-line branch name not starting with '-'".into(),
            ));
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "main" || lower == "master" {
            return Err(ParseError::Usage(
                "implementer branch must not be main or master".into(),
            ));
        }
    }
    if let Some(base) = value("base").as_deref() {
        let trimmed = base.trim();
        if trimmed.is_empty()
            || base.chars().any(char::is_control)
            || trimmed.starts_with('-')
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err(ParseError::Usage(
                "--base requires a valid single-line Git ref not starting with '-'".into(),
            ));
        }
    }

    Ok(ImplementOperation::Launch(AgentHandoffImplementParams {
        task,
        repo_root,
        branch: value("branch"),
        base: value("base"),
    }))
}

fn reply_params(matches: &ArgMatches) -> Result<AgentHandoffImplementReplyParams, ParseError> {
    let impl_id = matches
        .get_one::<String>("impl_id")
        .cloned()
        .ok_or_else(|| ParseError::Usage("impl_id is required".into()))?;
    if impl_id.trim().is_empty() {
        return Err(ParseError::Usage("impl_id must not be empty".into()));
    }
    let text = if let Some(file) = matches.get_one::<String>("file") {
        read_text_source(file, "reply")?
    } else if let Some(text) = matches.get_one::<String>("text") {
        if text.trim().is_empty() {
            return Err(ParseError::Usage("reply text must not be empty".into()));
        }
        text.clone()
    } else {
        return Err(ParseError::Usage(
            "provide reply text or --file PATH".into(),
        ));
    };
    Ok(AgentHandoffImplementReplyParams { impl_id, text })
}

fn close_params(matches: &ArgMatches) -> Result<AgentHandoffImplementCloseParams, ParseError> {
    let impl_id = matches
        .get_one::<String>("impl_id")
        .cloned()
        .ok_or_else(|| ParseError::Usage("impl_id is required".into()))?;
    if impl_id.trim().is_empty() {
        return Err(ParseError::Usage("impl_id must not be empty".into()));
    }
    Ok(AgentHandoffImplementCloseParams { impl_id })
}

pub(super) fn run(op: ImplementOperation) -> std::io::Result<i32> {
    match op {
        ImplementOperation::Launch(params) => launch(Method::AgentHandoffImplement(params)),
        ImplementOperation::LaunchAt(params) => launch(Method::AgentHandoffImplementAt(params)),
        ImplementOperation::Reply(params) => reply(params),
        ImplementOperation::Close(params) => close(params),
    }
}

fn launch(mut method: Method) -> std::io::Result<i32> {
    let params = match &mut method {
        Method::AgentHandoffImplement(p) => &mut p.task,
        Method::AgentHandoffImplementAt(p) => &mut p.task,
        _ => unreachable!("only implement launch methods"),
    };
    let id = "cli:agent:handoff-implement:launch";
    if params.workspace_id.is_empty() {
        let Some(caller) = params.parent_pane_id.clone() else {
            eprintln!(
                "handoff-implement launch requires --workspace outside the calling Herdr workspace"
            );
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
        method,
    })?;
    if response["error"]["code"] == "invalid_request"
        && response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown variant `agent.handoff_implement"))
    {
        response = serde_json::json!({
            "id": id,
            "error": {
                "code": "implement_unavailable",
                "message": "the selected Herdr server does not support this implement handoff mode"
            }
        });
    }
    crate::cli::print_response(&response)
}

fn reply(params: AgentHandoffImplementReplyParams) -> std::io::Result<i32> {
    let id = "cli:agent:handoff-implement:reply";
    let response = crate::cli::send_request(&Request {
        id: id.into(),
        method: Method::AgentHandoffImplementReply(params),
    })?;
    crate::cli::print_response(&response)
}

fn close(params: AgentHandoffImplementCloseParams) -> std::io::Result<i32> {
    let id = "cli:agent:handoff-implement:close";
    let response = crate::cli::send_request(&Request {
        id: id.into(),
        method: Method::AgentHandoffImplementClose(params),
    })?;
    crate::cli::print_response(&response)
}
