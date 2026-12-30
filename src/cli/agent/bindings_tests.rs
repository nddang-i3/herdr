use super::bindings::{self, Operation};
use crate::api::schema::{Method, Request};
use crate::cli::projection::{self, ParseError};

fn parse(args: &[&str]) -> Result<Operation, ParseError> {
    projection::parse(
        super::command(),
        &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
        bindings::from_matches,
    )
}

fn params(args: &[&str]) -> serde_json::Value {
    let method = match parse(args).unwrap() {
        Operation::Get(params) => Method::AgentGet(params),
        Operation::Focus(params) => Method::AgentFocus(params),
        Operation::Read(params) => Method::AgentRead(params),
        Operation::SendKeys(params) => Method::AgentSendKeys(params),
        Operation::Rename(params) => Method::AgentRename(params),
        Operation::Wait(params) => Method::AgentWait(params),
        Operation::Prompt(params) => Method::AgentPrompt(params),
        Operation::Start(params) => Method::AgentStart(params),
        _ => panic!("expected API params"),
    };
    serde_json::to_value(Request {
        id: "test".into(),
        method,
    })
    .unwrap()["params"]
        .clone()
}

#[test]
fn agent_projection_defaults_and_ordered_read_policy() {
    for (args, expected) in [
        (
            vec!["read", "opaque"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"text", "strip_ansi":true}),
        ),
        (
            vec!["read", "opaque", "--format", "ansi"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false}),
        ),
        (
            vec!["read", "opaque", "--ansi", "--format", "text"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"text", "strip_ansi":true}),
        ),
        (
            vec!["read", "opaque", "--format", "text", "--ansi"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false}),
        ),
        (
            vec!["read", "opaque", "--source=recent_unwrapped", "--lines=0"],
            serde_json::json!({"target":"opaque", "source":"recent_unwrapped", "lines":0, "format":"text", "strip_ansi":true}),
        ),
    ] {
        assert_eq!(params(&args), expected, "{args:?}");
    }
    assert_eq!(
        params(&["read", "--format=ansi", "opaque"]),
        serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false})
    );
    assert_eq!(
        params(&["wait", "opaque"]),
        serde_json::json!({"target":"opaque"})
    );
}

#[test]
fn agent_projection_nested_wait_omission_and_repeated_statuses() {
    for text in ["--wait", "--until", "--timeout", "--help", ""] {
        assert_eq!(
            params(&["prompt", "opaque", text]),
            serde_json::json!({"target":"opaque", "text":text})
        );
        assert_eq!(
            params(&["prompt", "opaque", text, "--wait"]),
            serde_json::json!({"target":"opaque", "text":text, "wait":{}})
        );
    }
    assert_eq!(
        params(&["prompt", "opaque", "exact text"]),
        serde_json::json!({"target":"opaque", "text":"exact text"})
    );
    assert_eq!(
        params(&["prompt", "opaque", "exact text", "--wait"]),
        serde_json::json!({"target":"opaque", "text":"exact text", "wait":{}})
    );
    assert_eq!(
        params(&[
            "prompt",
            "opaque",
            "exact text",
            "--until",
            "idle",
            "--until",
            "idle",
            "--until",
            "blocked",
            "--timeout=0",
            "--wait"
        ]),
        serde_json::json!({"target":"opaque", "text":"exact text", "wait":{"until":["idle","idle","blocked"], "timeout_ms":0}})
    );
    assert_eq!(
        params(&[
            "wait",
            "opaque",
            "--until",
            "done",
            "--until",
            "done",
            "--timeout",
            "10",
            "--timeout",
            "0"
        ]),
        serde_json::json!({"target":"opaque", "until":["done","done"], "timeout_ms":0})
    );
}

#[test]
fn agent_projection_raw_vectors_and_start_defaults() {
    assert_eq!(
        params(&["send-keys", "opaque", "esc", "--literal", "two words", ""]),
        serde_json::json!({"target":"opaque", "keys":["esc","--literal","two words",""]})
    );
    assert_eq!(
        params(&["start", "name", "--kind", "codex", "--pane", "1"]),
        serde_json::json!({"name":"name", "kind":"codex", "pane_id":"1"})
    );
    assert_eq!(
        params(&["start", "name", "--kind=claude-code", "--pane=1"]),
        serde_json::json!({"name":"name", "kind":"claude-code", "pane_id":"1"})
    );
    assert_eq!(
        params(&[
            "start",
            "name",
            "--kind=codex",
            "--pane=1",
            "--timeout=0",
            "--",
            "--help",
            "two words",
            "",
            "--"
        ]),
        serde_json::json!({"name":"name", "kind":"codex", "pane_id":"1", "timeout_ms":0, "args":["--help","two words","","--"]})
    );
}

#[test]
fn agent_projection_rename_and_local_adapters() {
    assert_eq!(
        params(&["rename", "opaque", "name"]),
        serde_json::json!({"target":"opaque", "name":"name"})
    );
    assert_eq!(
        params(&["rename", "opaque", "--clear"]),
        serde_json::json!({"target":"opaque"})
    );
    let Operation::Attach(params) = parse(&["attach", "opaque", "--takeover"]).unwrap() else {
        panic!("attach")
    };
    assert_eq!(params.target, "opaque");
    assert!(params.takeover);
    let Operation::Explain(params) = parse(&[
        "explain",
        "--file",
        "file",
        "--agent",
        "codex",
        "--json",
        "--format=text",
        "-v",
    ])
    .unwrap() else {
        panic!("explain")
    };
    assert_eq!(params.file.as_deref(), Some("file"));
    assert_eq!(params.agent.as_deref(), Some("codex"));
    assert!(!params.json);
    assert!(params.verbose);
}

#[test]
fn agent_projection_clap_relations_and_help_before_transport() {
    super::command().debug_assert();
    for args in [
        vec!["get"],
        vec!["rename", "opaque"],
        vec!["rename", "opaque", "name", "--clear"],
        vec!["prompt", "opaque", "text", "--until=idle"],
        vec!["prompt", "opaque", "text", "--timeout=0"],
        vec!["wait", "opaque", "--timeout=bad"],
        vec!["wait", "opaque", "--until=invalid"],
        vec!["start", "name", "--kind=codex"],
        vec!["explain", "--file=file"],
        vec!["explain", "opaque", "--agent=codex"],
    ] {
        assert!(
            matches!(parse(&args), Err(ParseError::Clap(error)) if error.exit_code() == 2),
            "{args:?}"
        );
    }
    for leaf in super::command().get_subcommands() {
        assert!(
            matches!(parse(&[leaf.get_name(), "--help"]), Err(ParseError::Clap(error)) if error.exit_code() == 0),
            "{}",
            leaf.get_name()
        );
    }
}

#[test]
fn handoff_review_preserves_explicit_targets_and_constraints() {
    let cwd = std::env::current_dir().unwrap();
    let path = cwd.to_str().unwrap();
    let args = [
        "handoff-review",
        "claude",
        "--model",
        "opus",
        "--effort",
        "high",
        "--worktree",
        path,
        "--branch",
        "feature",
        "--base",
        "master",
        "--intent",
        "Fix the cache",
        "--constraint",
        "Keep the API",
        "--keep-open",
    ];
    let Operation::HandoffReview(review) = parse(&args).unwrap() else {
        panic!("expected a review handoff")
    };
    assert_eq!(review.kind, "claude");
    assert!(review.keep_open);
    assert_eq!(review.model.as_deref(), Some("opus"));
    assert_eq!(review.effort.as_deref(), Some("high"));
    assert_eq!(review.worktree, path);
    assert_eq!(
        review.target,
        crate::api::schema::ReviewTarget::Branch {
            branch: "feature".into(),
            base: "master".into(),
        }
    );
    assert_eq!(
        review.intent,
        ["Fix the cache", "**Constraint** Keep the API"]
    );

    let legacy = [
        "handoff-review",
        "--kind",
        "codex",
        "--worktree",
        path,
        "--commit",
        "ab12cd",
        "--intent",
        "Simplify formatting",
        "--intent",
        "Preserve zero",
    ];
    let Operation::HandoffReview(review) = parse(&legacy).unwrap() else {
        panic!("expected a review handoff")
    };
    assert_eq!(review.kind, "codex");
    assert!(!review.keep_open);
    assert_eq!(review.intent, ["Simplify formatting", "Preserve zero"]);
    assert_eq!(
        review.target,
        crate::api::schema::ReviewTarget::Commit {
            commit: "ab12cd".into()
        }
    );
}

#[test]
fn handoff_review_non_git_modes_are_explicit_and_round_trip() {
    let launch = |extra: &[&str]| {
        let mut args = vec![
            "handoff-review",
            "codex",
            "--intent",
            "Inspect",
            "--constraint",
            "No writes",
            "--keep-open",
        ];
        args.extend_from_slice(extra);
        parse(&args)
    };
    let dir = env!("CARGO_MANIFEST_DIR");
    for (args, path, target) in [
        (
            &["--mode", "bet", "--worktree", "farm"][..],
            "farm",
            serde_json::json!({"type":"bet"}),
        ),
        (
            &[
                "--mode",
                "bet",
                "--worktree",
                "farm",
                "--cl",
                "32",
                "--shelved",
            ],
            "farm",
            serde_json::json!({"type":"bet","cl":32,"shelved":true}),
        ),
        (
            &["--mode", "direct", "--cwd", dir, "--scope", "worker on B"],
            dir,
            serde_json::json!({"type":"direct","scope":"worker on B"}),
        ),
        (
            &["--mode", "direct", "--cwd", dir],
            dir,
            serde_json::json!({"type":"direct"}),
        ),
    ] {
        let Operation::HandoffReview(review) = launch(args).unwrap() else {
            panic!("expected review")
        };
        assert_eq!(review.worktree, path);
        assert!(review.keep_open);
        let method = Method::AgentHandoffReview(review);
        let packet = serde_json::to_value(&method).unwrap();
        assert_eq!(packet["params"]["target"], target);
        assert_eq!(serde_json::from_value::<Method>(packet).unwrap(), method);
    }
    for bad in [
        &[][..],
        &["--mode", "git", "--cwd", dir, "--uncommitted"],
        &["--mode", "direct"],
        &["--mode", "direct", "--cwd", " "],
        &["--mode", "direct", "--cwd", dir, "--scope", "a\nb"],
        &["--mode", "direct", "--cwd", dir, "--cl", "2"],
        &["--mode", "direct", "--cwd", dir, "--worktree", dir],
        &["--mode", "direct", "--cwd", dir, "--uncommitted"],
        &["--mode", "bet", "--cl", "0"],
        &["--mode", "bet", "--cl", "abc"],
        &["--mode", "bet", "--shelved"],
        &["--mode", "bet", "--worktree", "  "],
        &["--mode", "bet", "--branch", "branch"],
        &["--mode", "bet", "--base", "main"],
        &["--mode", "bet", "--commit", "abcd"],
        &["--mode", "bet", "--scope", "test"],
        &["--cl", "1", "--uncommitted"],
    ] {
        assert!(launch(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn handoff_review_rejects_ambiguous_targets_and_invalid_packets() {
    let common = [
        "handoff-review",
        "agy",
        "--uncommitted",
        "--intent",
        "Simplify",
    ];
    for suffix in [
        &["--constraint", "Keep behavior", "--base", "main"][..],
        &["--constraint", "Keep behavior", "--branch", "other"],
        &["--constraint", "Keep behavior", "--kind", "codex"],
        &["--constraint", "  "],
        &["--constraint", "Keep behavior\nAsk: extra"],
        &[
            "--intent",
            "two",
            "--intent",
            "three",
            "--intent",
            "four",
            "--intent",
            "five",
            "--constraint",
            "six",
        ],
        &[],
    ] {
        assert!(
            parse(&[&common[..], suffix].concat()).is_err(),
            "{suffix:?}"
        );
    }
}

#[test]
fn handoff_implement_parses_launch_reply_and_close() {
    use super::implement::ImplementOperation;

    let temp_dir = std::env::temp_dir().join(format!("herdr-bindings-impl-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let plan_file = temp_dir.join("plan.md");
    std::fs::write(&plan_file, "# Plan\nImplement feature X.\n").unwrap();
    let reply_file = temp_dir.join("reply.md");
    std::fs::write(&reply_file, "Go with option B.\n").unwrap();

    let repo_root = env!("CARGO_MANIFEST_DIR");
    let plan_str = plan_file.to_str().unwrap();
    let reply_str = reply_file.to_str().unwrap();

    let args = [
        "handoff-implement",
        "launch",
        "codex",
        "--repo",
        repo_root,
        "--plan",
        plan_str,
        "--branch",
        "feat/impl-x",
        "--base",
        "master",
        "--model",
        "gpt-5.4",
        "--effort",
        "high",
        "--env",
        "uv run",
    ];
    let Operation::HandoffImplement(ImplementOperation::Launch(launch)) = parse(&args).unwrap()
    else {
        panic!("expected implement launch")
    };
    assert_eq!(launch.task.kind, "codex");
    assert_eq!(launch.repo_root, repo_root);
    assert_eq!(launch.task.plan, "# Plan\nImplement feature X.\n");
    assert_eq!(launch.branch.as_deref(), Some("feat/impl-x"));
    assert_eq!(launch.base.as_deref(), Some("master"));
    assert_eq!(launch.task.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(launch.task.effort.as_deref(), Some("high"));
    assert_eq!(launch.task.env.as_deref(), Some("uv run"));

    let launch_with = |extra: &[&str]| {
        let mut args = vec!["handoff-implement", "launch", "claude", "--plan", plan_str];
        args.extend_from_slice(extra);
        parse(&args)
    };
    for (extra, target) in [
        (&["--mode", "bet"][..], serde_json::json!({"mode":"bet"})),
        (
            &["--mode", "direct", "--cwd", repo_root],
            serde_json::json!({"mode":"direct","cwd":repo_root}),
        ),
    ] {
        let Operation::HandoffImplement(ImplementOperation::LaunchAt(at)) =
            launch_with(extra).unwrap()
        else {
            panic!("expected a non-Git launch")
        };
        let method = Method::AgentHandoffImplementAt(at);
        let packet = serde_json::to_value(&method).unwrap();
        assert_eq!(packet["method"], "agent.handoff_implement.at");
        assert_eq!(packet["params"]["target"], target);
        assert!(packet["params"].get("repo_root").is_none());
        assert_eq!(serde_json::from_value::<Method>(packet).unwrap(), method);
    }
    for extra in [
        &["--mode", "direct"][..],
        &["--mode", "direct", "--cwd", ""],
        &[
            "--mode",
            "direct",
            "--cwd",
            repo_root,
            "--branch",
            "feat/ignore",
        ],
        &["--mode", "bet", "--cwd", repo_root],
        &["--mode", "bet", "--repo", repo_root],
        &["--mode", "bet", "--base", "HEAD"],
        &["--cwd", repo_root],
        &["--mode", "unknown"],
    ] {
        assert!(launch_with(extra).is_err(), "{extra:?}");
    }

    let Operation::HandoffImplement(ImplementOperation::Reply(reply)) =
        parse(&["handoff-implement", "reply", "impl-3", "Use option A"]).unwrap()
    else {
        panic!("expected implement reply")
    };
    assert_eq!(reply.impl_id, "impl-3");
    assert_eq!(reply.text, "Use option A");

    let Operation::HandoffImplement(ImplementOperation::Reply(reply_from_file)) =
        parse(&["handoff-implement", "reply", "impl-3", "--file", reply_str]).unwrap()
    else {
        panic!("expected implement reply from file")
    };
    assert_eq!(reply_from_file.impl_id, "impl-3");
    assert_eq!(reply_from_file.text, "Go with option B.\n");

    let Operation::HandoffImplement(ImplementOperation::Close(close)) =
        parse(&["handoff-implement", "close", "impl-3"]).unwrap()
    else {
        panic!("expected implement close")
    };
    assert_eq!(close.impl_id, "impl-3");

    for bad in [
        &[
            "handoff-implement",
            "launch",
            "codex",
            "--repo",
            repo_root,
            "--plan",
            plan_str,
            "--branch",
            "main",
        ][..],
        &[
            "handoff-implement",
            "launch",
            "codex",
            "--repo",
            repo_root,
            "--plan",
            plan_str,
            "--branch",
            "master",
        ],
        &["handoff-implement", "reply", "impl-3"],
        &[
            "handoff-implement",
            "reply",
            "impl-3",
            "inline",
            "--file",
            reply_str,
        ],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}
