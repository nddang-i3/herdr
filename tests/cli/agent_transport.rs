use super::harness::*;

#[test]
fn agent_start_waits_through_unknown_then_rejects_blocked() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("herdr.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server = thread::spawn(move || {
        let (mut pane_stream, pane_line) = accept_fake_cli_operation(&listener);
        let pane: serde_json::Value = serde_json::from_str(&pane_line).unwrap();
        assert_eq!(pane["method"], "pane.get");
        assert_eq!(pane["params"]["pane_id"], "w1:p1");
        writeln!(
            pane_stream,
            "{}",
            serde_json::json!({
                "id": pane["id"],
                "result": {
                    "type": "pane_info",
                    "pane": { "terminal_id": "term_1" }
                }
            })
        )
        .unwrap();
        pane_stream.flush().unwrap();

        let (mut start_stream, start_line) = accept_fake_cli_operation(&listener);
        let start: serde_json::Value = serde_json::from_str(&start_line).unwrap();
        assert_eq!(start["method"], "agent.start");
        writeln!(
            start_stream,
            "{}",
            serde_json::json!({
                "id": start["id"],
                "result": {
                    "type": "agent_started",
                    "agent": {
                        "pane_id": "w1:p1",
                        "terminal_id": "term_1",
                        "name": "reviewer"
                    },
                    "argv": ["opencode"]
                }
            })
        )
        .unwrap();
        start_stream.flush().unwrap();

        let (mut get_stream, get_line) = accept_fake_cli_operation(&listener);
        let get: serde_json::Value = serde_json::from_str(&get_line).unwrap();
        assert_eq!(get["method"], "agent.get");
        assert_eq!(get["params"]["target"], "reviewer");
        writeln!(
            get_stream,
            "{}",
            serde_json::json!({
                "id": get["id"],
                "result": {
                    "type": "agent_info",
                    "agent": {
                        "agent": null,
                        "agent_status": "unknown",
                        "interactive_ready": true,
                        "launch_pending": false,
                        "name": "reviewer",
                        "pane_id": "w1:p1",
                        "terminal_id": "term_1"
                    }
                }
            })
        )
        .unwrap();
        get_stream.flush().unwrap();

        let (mut get_stream, get_line) = accept_fake_cli_operation(&listener);
        let get: serde_json::Value = serde_json::from_str(&get_line).unwrap();
        assert_eq!(get["method"], "agent.get");
        assert_eq!(get["params"]["target"], "reviewer");
        writeln!(
            get_stream,
            "{}",
            serde_json::json!({
                "id": get["id"],
                "result": {
                    "type": "agent_info",
                    "agent": {
                        "agent": "opencode",
                        "agent_status": "blocked",
                        "interactive_ready": true,
                        "launch_pending": false,
                        "name": "reviewer",
                        "pane_id": "w1:p1",
                        "terminal_id": "term_1"
                    }
                }
            })
        )
        .unwrap();
        get_stream.flush().unwrap();
    });

    let started = run_cli(
        &socket_path,
        &[
            "agent", "start", "reviewer", "--kind", "opencode", "--pane", "w1:p1",
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    assert!(started.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_not_ready");

    server.join().unwrap();
    cleanup_test_base(&base);
}

#[test]
fn agent_start_does_not_retry_after_the_target_terminal_changes() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("herdr.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, line) = accept_fake_cli_operation(&listener);
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "pane.get");
            writeln!(
                stream,
                "{}",
                serde_json::json!({
                    "id": request["id"],
                    "result": {
                        "type": "pane_info",
                        "pane": { "terminal_id": "term_1" }
                    }
                })
            )
            .unwrap();
            stream.flush().unwrap();

            let (mut stream, line) = accept_fake_cli_operation(&listener);
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            if request["method"] == "agent.start" {
                writeln!(
                    stream,
                    "{}",
                    serde_json::json!({
                        "id": request["id"],
                        "error": {
                            "code": "agent_pane_busy",
                            "message": "agent target pane w1:p1 is not an available shell"
                        }
                    })
                )
                .unwrap();
                stream.flush().unwrap();
            } else {
                assert_eq!(request["method"], "pane.process_info");
                writeln!(
                    stream,
                    "{}",
                    serde_json::json!({
                        "id": request["id"],
                        "result": {
                            "type": "pane_process_info",
                            "process_info": {
                                "pane_id": "w1:p1",
                                "shell_pid": 10,
                                "foreground_process_group_id": 10,
                                "foreground_processes": [
                                    { "pid": 10, "name": "bash" },
                                    { "pid": 11, "name": "startup-helper" }
                                ]
                            }
                        }
                    })
                )
                .unwrap();
                stream.flush().unwrap();
            }
        }

        let (mut stream, line) = accept_fake_cli_operation(&listener);
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], "pane.get");
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "id": request["id"],
                "result": {
                    "type": "pane_info",
                    "pane": { "terminal_id": "term_2" }
                }
            })
        )
        .unwrap();
        stream.flush().unwrap();
    });

    let started = run_cli(
        &socket_path,
        &[
            "agent", "start", "reviewer", "--kind", "pi", "--pane", "w1:p1",
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_pane_busy");

    server.join().unwrap();
    cleanup_test_base(&base);
}

#[test]
fn prompt_wait_is_sent_as_one_agent_request() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("herdr.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server = thread::spawn(move || {
        let (mut prompt_stream, prompt_line) = accept_fake_cli_operation(&listener);
        let prompt: serde_json::Value = serde_json::from_str(&prompt_line).unwrap();
        assert_eq!(prompt["method"], "agent.prompt");
        assert_eq!(prompt["params"]["target"], "w1:p1");
        assert_eq!(
            prompt["params"]["wait"]["until"],
            serde_json::json!(["idle"])
        );
        assert!(prompt["params"]["wait"].get("timeout_ms").is_none());
        writeln!(
            prompt_stream,
            "{}",
            serde_json::json!({
                "id": prompt["id"],
                "result": {
                    "type": "agent_prompted",
                    "agent": {
                        "pane_id": "w1:p1",
                        "terminal_id": "term_1",
                        "name": "reviewer",
                        "agent": "pi",
                        "agent_status": "idle",
                        "workspace_id": "w1",
                        "tab_id": "w1:t1",
                        "focused": true,
                        "revision": 0
                    }
                }
            })
        )
        .unwrap();
        prompt_stream.flush().unwrap();
    });

    let prompted = run_cli(
        &socket_path,
        &[
            "agent",
            "prompt",
            "w1:p1",
            "review this",
            "--wait",
            "--until",
            "idle",
        ],
    );
    assert!(
        prompted.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&prompted.stderr)
    );
    let prompted: serde_json::Value = serde_json::from_slice(&prompted.stdout).unwrap();
    assert_eq!(prompted["result"]["agent"]["name"], "reviewer");

    server.join().unwrap();
    cleanup_test_base(&base);
}

#[test]
fn handoff_review_infers_the_linked_worktree_and_branch_from_a_subdirectory() {
    let base = unique_test_dir();
    let repo = base.join("repo");
    let checkout = base.join("work tree");
    create_committed_repo(&repo);
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "fix-cache",
            checkout.to_str().unwrap(),
        ],
    );
    let nested = checkout.join("src");
    fs::create_dir(&nested).unwrap();
    let socket = base.join("herdr.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, line) = accept_fake_cli_operation(&listener);
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::json!({"id": request["id"], "result": {}})
        )
        .unwrap();
        request
    });
    let args = [
        "agent",
        "handoff-review",
        "agy",
        "--workspace",
        "w1",
        "--base",
        "main",
        "--intent",
        "Fix stale cache entries",
        "--constraint",
        "Keep the API",
    ];
    let output = run_cli_in_dir(&socket, &args, &nested);
    assert!(output.status.success(), "{output:?}");
    let request = server.join().unwrap();
    assert_eq!(request["method"], "agent.handoff_review");
    assert_eq!(
        request["params"]["worktree"],
        checkout.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(
        request["params"]["target"],
        serde_json::json!({
            "type": "branch", "branch": "fix-cache", "base": "main"
        })
    );

    run_git(&checkout, &["checkout", "--quiet", "--detach"]);
    let detached = run_cli_in_dir(&socket, &args, &nested);
    assert_eq!(detached.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&detached.stderr).contains("--branch"));
    cleanup_test_base(&base);
}

#[test]
fn handoff_implement_launch_reply_and_close_round_trip_over_socket() {
    let base = unique_test_dir();
    let repo = base.join("repo");
    create_committed_repo(&repo);
    let nested = repo.join("sub");
    fs::create_dir(&nested).unwrap();
    let plan_file = base.join("plan.md");
    fs::write(&plan_file, "# Plan\nBuild handoff implement.\n").unwrap();

    let socket = base.join("herdr.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..3 {
            let (mut stream, line) = accept_fake_cli_operation(&listener);
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(
                stream,
                "{}",
                serde_json::json!({"id": request["id"], "result": {"type": "ok"}})
            )
            .unwrap();
            requests.push(request);
        }
        requests
    });

    let launch_out = run_cli_in_dir(
        &socket,
        &[
            "agent",
            "handoff-implement",
            "launch",
            "codex",
            "--workspace",
            "w1",
            "--branch",
            "feat/demo",
            "--plan",
            plan_file.to_str().unwrap(),
        ],
        &nested,
    );
    assert!(launch_out.status.success(), "{launch_out:?}");

    let reply_out = run_cli(
        &socket,
        &[
            "agent",
            "handoff-implement",
            "reply",
            "impl-1",
            "Use option B",
        ],
    );
    assert!(reply_out.status.success(), "{reply_out:?}");

    let close_out = run_cli(&socket, &["agent", "handoff-implement", "close", "impl-1"]);
    assert!(close_out.status.success(), "{close_out:?}");

    let requests = server.join().unwrap();
    assert_eq!(requests[0]["method"], "agent.handoff_implement");
    assert_eq!(
        requests[0]["params"]["repo_root"],
        repo.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(requests[0]["params"]["branch"], "feat/demo");
    assert_eq!(
        requests[0]["params"]["plan"],
        "# Plan\nBuild handoff implement.\n"
    );
    assert_eq!(requests[1]["method"], "agent.handoff_implement.reply");
    assert_eq!(requests[1]["params"]["impl_id"], "impl-1");
    assert_eq!(requests[1]["params"]["text"], "Use option B");
    assert_eq!(requests[2]["method"], "agent.handoff_implement.close");
    assert_eq!(requests[2]["params"]["impl_id"], "impl-1");

    cleanup_test_base(&base);
}
