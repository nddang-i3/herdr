use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::api::schema::{AgentHandoffReviewParams, ReviewTarget};
use crate::app::actions::PaneStateUpdate;
use crate::app::App;
use crate::detect::{Agent, AgentState};

use super::responses::encode_error;

#[derive(Debug, Clone)]
pub(crate) struct PendingReviewReport {
    pub(crate) review_id: String,
    pub(crate) parent_pane_id: String,
    pub(crate) reviewer_pane_id: String,
    pub(crate) harness_label: String,
    pub(crate) requested_model: Option<String>,
    pub(crate) requested_effort: Option<String>,
    pub(crate) target_summary: String,
    pub(crate) report_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingReviewDelivery {
    pub(crate) parent_pane_id: String,
    pub(crate) message: String,
}

impl App {
    pub(super) fn handle_agent_handoff_review(
        &mut self,
        id: String,
        params: AgentHandoffReviewParams,
    ) -> String {
        let kind = match crate::api::review::harness(&params.kind) {
            Ok(kind) => kind,
            Err(message) => return encode_error(id, "review_unavailable", message),
        };
        let cwd = PathBuf::from(&params.worktree);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return encode_error(
                id,
                "invalid_review_worktree",
                "worktree must be an absolute path to an existing directory on the server",
            );
        }
        let Some(ws_idx) = self.parse_workspace_id(&params.workspace_id) else {
            return encode_error(id, "workspace_not_found", "review workspace not found");
        };
        if let Err(message) = validate_review_params(&params) {
            return encode_error(id, "invalid_review_packet", message);
        }
        let reports_dir = review_reports_dir();
        let (review_id, report_path) =
            match allocate_review_report(&reports_dir, &mut self.next_review_seq) {
                Ok(allocated) => allocated,
                Err(err) => {
                    return encode_error(
                        id,
                        "review_launch_failed",
                        format!("could not allocate review report path: {err}"),
                    );
                }
            };
        let (label, target_summary, argv) =
            match review_launch(kind, &params, &review_id, &report_path) {
                Ok(launch) => launch,
                Err(message) => {
                    let _ = std::fs::remove_file(&report_path);
                    return encode_error(id, "invalid_review_packet", message);
                }
            };
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let appearance = self.pane_host_terminal_appearance();
        let report_path_str = report_path.to_string_lossy().into_owned();
        let result = self.state.workspaces[ws_idx].create_tab_argv_command(
            rows,
            cols,
            cwd,
            &argv,
            vec![
                ("HERDR_AGENT_ROLE".into(), "reviewer".into()),
                ("HERDR_REVIEW_ID".into(), review_id.clone()),
                ("HERDR_REVIEW_REPORT".into(), report_path_str.clone()),
            ],
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            appearance,
        );
        match result {
            Ok((tab_idx, mut terminal, runtime)) => {
                use crate::api::review::{
                    AGENT_ROLE, REVIEW_EFFORT, REVIEW_ID, REVIEW_MODEL, REVIEW_PARENT,
                    REVIEW_REPORT,
                };

                // The role belongs to the terminal even without a visible author.
                let parent = params
                    .parent_pane_id
                    .as_deref()
                    .and_then(|id| self.parse_pane_id(id))
                    .filter(|(idx, _)| *idx == ws_idx)
                    .and_then(|(idx, pane)| self.public_pane_id(idx, pane));
                terminal.metadata_tokens.patch(
                    [
                        (AGENT_ROLE.to_owned(), Some("reviewer".into())),
                        (REVIEW_ID.to_owned(), Some(review_id.clone())),
                        (REVIEW_REPORT.to_owned(), Some(report_path_str)),
                        (REVIEW_PARENT.to_owned(), parent.clone()),
                        (REVIEW_MODEL.to_owned(), params.model.clone()),
                        (REVIEW_EFFORT.to_owned(), params.effort.clone()),
                    ]
                    .into(),
                    None,
                    std::time::Instant::now(),
                );
                self.register_api_tab(ws_idx, tab_idx, terminal, runtime, Some(label));
                if let Some(parent_pane_id) = parent {
                    let reviewer_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
                    let reviewer_pane_id = self
                        .public_pane_id(ws_idx, reviewer_pane)
                        .unwrap_or_else(|| format!("p{}", reviewer_pane.raw()));
                    self.pending_review_reports.insert(
                        reviewer_pane,
                        PendingReviewReport {
                            review_id,
                            parent_pane_id,
                            reviewer_pane_id,
                            harness_label: crate::detect::agent_label(kind).into(),
                            requested_model: params.model,
                            requested_effort: params.effort,
                            target_summary,
                            report_path,
                        },
                    );
                }
                self.finish_api_tab_create(id, ws_idx, tab_idx)
            }
            Err(err) => {
                let _ = std::fs::remove_file(&report_path);
                encode_error(
                    id,
                    "review_launch_failed",
                    format!("could not launch native reviewer {}: {err}", argv[0]),
                )
            }
        }
    }

    pub(crate) fn handle_review_pane_state_update(&mut self, update: &PaneStateUpdate) {
        if let Some(pending) = self.pending_review_reports.get(&update.pane_id) {
            let ready = (update.state == AgentState::Idle || update.agent_released)
                && report_file_has_content(&pending.report_path);
            if ready {
                let pending = self
                    .pending_review_reports
                    .remove(&update.pane_id)
                    .expect("pending review report was just checked");
                let (resolved_model, resolved_effort) =
                    self.resolve_review_model_and_effort(update.ws_idx, update.pane_id, &pending);
                let message = format_review_completion_message(
                    &pending.review_id,
                    &pending.harness_label,
                    resolved_model.as_deref(),
                    resolved_effort.as_deref(),
                    &pending.target_summary,
                    &pending.reviewer_pane_id,
                    &pending.report_path,
                );
                self.deliver_or_queue_review_notification(pending.parent_pane_id, message);
            } else if update.agent_released {
                self.pending_review_reports.remove(&update.pane_id);
            }
        }

        if update.agent_released {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.deferred_review_deliveries
                    .retain(|item| item.parent_pane_id != public_pane_id);
            }
        } else if update.state == AgentState::Idle {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.flush_deferred_review_deliveries(&public_pane_id);
            }
        }
    }

    fn resolve_review_model_and_effort(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        pending: &PendingReviewReport,
    ) -> (Option<String>, Option<String>) {
        use crate::api::review::{REVIEW_EFFORT, REVIEW_MODEL};

        let tokens = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .and_then(|tid| self.state.terminals.get(tid))
            .map(|terminal| terminal.metadata_tokens.values());
        let model = tokens
            .as_ref()
            .and_then(|map| map.get("model").or_else(|| map.get(REVIEW_MODEL)))
            .cloned()
            .or_else(|| pending.requested_model.clone());
        let effort = tokens
            .as_ref()
            .and_then(|map| map.get("effort").or_else(|| map.get(REVIEW_EFFORT)))
            .cloned()
            .or_else(|| pending.requested_effort.clone());
        (model, effort)
    }

    fn deliver_or_queue_review_notification(&mut self, parent_pane_id: String, message: String) {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&parent_pane_id) else {
            return;
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return;
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return;
        };
        if matches!(terminal.state, AgentState::Blocked | AgentState::Working)
            || terminal.managed_agent_launch_pending()
        {
            self.deferred_review_deliveries.push(PendingReviewDelivery {
                parent_pane_id,
                message,
            });
            return;
        }
        let Some(expected_agent) = terminal.effective_known_agent() else {
            return;
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return;
        };
        if !super::super::agents::runtime_hosts_agent(runtime, expected_agent) {
            return;
        }
        if let Err(err) = super::agents::queue_agent_prompt_submission(
            runtime,
            Some(expected_agent),
            &message,
            None,
        ) {
            tracing::warn!(
                parent_pane_id = %parent_pane_id,
                err = %err,
                "failed to deliver review completion notification"
            );
        }
    }

    fn flush_deferred_review_deliveries(&mut self, parent_pane_id: &str) {
        if !self
            .deferred_review_deliveries
            .iter()
            .any(|item| item.parent_pane_id == parent_pane_id)
        {
            return;
        }
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for item in std::mem::take(&mut self.deferred_review_deliveries) {
            if item.parent_pane_id == parent_pane_id {
                ready.push(item.message);
            } else {
                remaining.push(item);
            }
        }
        self.deferred_review_deliveries = remaining;
        if ready.is_empty() {
            return;
        }
        let combined = ready.join(" ; ");
        self.deliver_or_queue_review_notification(parent_pane_id.to_owned(), combined);
    }
}

fn review_reports_dir() -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from("/tmp/herdr-reviews")
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("herdr-reviews")
    }
}

fn allocate_review_report(dir: &Path, next_seq: &mut u64) -> std::io::Result<(String, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let mut seq = (*next_seq).max(1);
    loop {
        let review_id = format!("review-{seq}");
        let path = dir.join(format!("{review_id}.md"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {
                *next_seq = seq + 1;
                return Ok((review_id, path));
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                seq += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn report_file_has_content(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|content| !content.trim().is_empty())
}

fn format_review_completion_message(
    review_id: &str,
    harness: &str,
    model: Option<&str>,
    effort: Option<&str>,
    target_summary: &str,
    reviewer_pane_id: &str,
    report_path: &Path,
) -> String {
    let mut reviewer = harness.to_owned();
    let mut detail = Vec::new();
    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        detail.push(model);
    }
    if let Some(effort) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        detail.push(effort);
    }
    if !detail.is_empty() {
        reviewer.push_str(" / ");
        reviewer.push_str(&detail.join(" "));
    }
    format!(
        "[{review_id}] finished ({reviewer} · {target_summary} · pane {reviewer_pane_id}): {}",
        report_path.display()
    )
}

fn single_line(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

fn validate_review_params(params: &AgentHandoffReviewParams) -> Result<(), &'static str> {
    if !(2..=5).contains(&params.intent.len())
        || !params.intent.iter().all(|item| single_line(item))
    {
        return Err("supply two to five nonempty, single-line intent or constraint statements");
    }
    if !single_line(&params.worktree)
        || [&params.model, &params.effort, &params.env]
            .into_iter()
            .flatten()
            .any(|value| !single_line(value))
    {
        return Err("worktree, model, effort, and environment must each be a nonempty single line when supplied");
    }
    match &params.target {
        ReviewTarget::Branch { branch, base } if single_line(branch) && single_line(base) => Ok(()),
        ReviewTarget::Commit { commit } if single_line(commit) => Ok(()),
        ReviewTarget::Uncommitted => Ok(()),
        _ => Err("branch, base, and commit must be nonempty single lines"),
    }
}

fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn review_launch(
    kind: Agent,
    params: &AgentHandoffReviewParams,
    review_id: &str,
    report_path: &Path,
) -> Result<(String, String, Vec<String>), &'static str> {
    validate_review_params(params)?;

    let (scope, target_md, target_plain) = match &params.target {
        ReviewTarget::Branch { branch, base } => (
            branch.as_str(),
            format!("branch `{branch}` vs `{base}`"),
            format!("branch {branch} vs {base}"),
        ),
        ReviewTarget::Commit { commit } => (
            commit.as_str(),
            format!("commit `{commit}`"),
            format!("commit {commit}"),
        ),
        ReviewTarget::Uncommitted => (
            "uncommitted",
            "uncommitted changes".into(),
            "uncommitted changes".into(),
        ),
    };
    let skill = match kind {
        Agent::Codex => "$nstack:review",
        Agent::Claude | Agent::Antigravity => "/nstack:review",
        _ => return Err("no native nstack review integration for this harness"),
    };
    let mut prompt = format!(
        "{skill}\n\n**Review ID:** `{review_id}`\n**Target:** `{}`, {target_md}\n**Report file:** `{}`\n",
        params.worktree,
        report_path.display()
    );
    if let Some(env) = &params.env {
        prompt.push_str(&format!("**Env:** {env}\n"));
    }
    prompt.push_str("\n**Intent & Constraints:**\n");
    for item in &params.intent {
        prompt.push_str(&format!("- {}\n", item.trim()));
    }

    let report_dir = report_path.parent().and_then(|path| path.to_str());
    let mut argv = vec![crate::detect::agent_label(kind).into()];
    match kind {
        Agent::Codex => {
            argv.push("--dangerously-bypass-approvals-and-sandbox".into());
            argv.push("--dangerously-bypass-hook-trust".into());
            argv.extend([
                "-c".into(),
                format!(
                    "projects.{}.trust_level=\"trusted\"",
                    toml_basic_string(&params.worktree)
                ),
            ]);
        }
        Agent::Claude => {
            argv.push("--dangerously-skip-permissions".into());
            argv.extend([
                "--settings".into(),
                "{\"skipDangerousModePermissionPrompt\":true}".into(),
            ]);
            if let Some(dir) = report_dir {
                argv.extend(["--add-dir".into(), dir.into()]);
            }
        }
        Agent::Antigravity => {
            argv.push("--dangerously-skip-permissions".into());
            argv.extend(["--add-dir".into(), params.worktree.clone()]);
            if let Some(dir) = report_dir {
                argv.extend(["--add-dir".into(), dir.into()]);
            }
        }
        _ => {}
    }
    if let Some(model) = &params.model {
        argv.push(format!("--model={model}"));
    }
    if let Some(effort) = &params.effort {
        if kind == Agent::Codex {
            argv.extend(["-c".into(), format!("model_reasoning_effort={effort:?}")]);
        } else {
            argv.push(format!("--effort={effort}"));
        }
    }
    if kind == Agent::Antigravity {
        argv.push(format!("--prompt-interactive={prompt}"));
    } else {
        argv.push(prompt);
    }
    Ok((format!("Review · {scope}"), target_plain, argv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Mode;
    use crate::config::Config;
    use crate::workspace::Workspace;

    #[test]
    fn review_launch_passes_automode_flags_and_report_file_to_native_harnesses() {
        let mut params = AgentHandoffReviewParams {
            parent_pane_id: Some("w1:p1".into()),
            workspace_id: "w1".into(),
            worktree: "/work trees/feature".into(),
            target: ReviewTarget::Branch {
                branch: "feature".into(),
                base: "master".into(),
            },
            kind: "codex".into(),
            model: Some("chosen-model".into()),
            effort: Some("high".into()),
            env: Some("uv run".into()),
            intent: vec!["Improve caching".into(), "Keep the API stable".into()],
        };
        let report_path = Path::new("/tmp/herdr-reviews/review-1.md");
        let expected = "\n\n**Review ID:** `review-1`\n**Target:** `/work trees/feature`, branch `feature` vs `master`\n**Report file:** `/tmp/herdr-reviews/review-1.md`\n**Env:** uv run\n\n**Intent & Constraints:**\n- Improve caching\n- Keep the API stable\n";

        let (label, target_plain, codex) =
            review_launch(Agent::Codex, &params, "review-1", report_path).unwrap();
        assert_eq!(label, "Review · feature");
        assert_eq!(target_plain, "branch feature vs master");
        assert_eq!(
            codex,
            [
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "-c",
                "projects.\"/work trees/feature\".trust_level=\"trusted\"",
                "--model=chosen-model",
                "-c",
                "model_reasoning_effort=\"high\"",
                &format!("$nstack:review{expected}"),
            ]
        );

        let (_, _, claude) =
            review_launch(Agent::Claude, &params, "review-1", report_path).unwrap();
        assert_eq!(
            claude,
            [
                "claude",
                "--dangerously-skip-permissions",
                "--settings",
                "{\"skipDangerousModePermissionPrompt\":true}",
                "--add-dir",
                "/tmp/herdr-reviews",
                "--model=chosen-model",
                "--effort=high",
                &format!("/nstack:review{expected}"),
            ]
        );

        let (_, _, agy) =
            review_launch(Agent::Antigravity, &params, "review-1", report_path).unwrap();
        assert_eq!(
            agy,
            [
                "agy",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/work trees/feature",
                "--add-dir",
                "/tmp/herdr-reviews",
                "--model=chosen-model",
                "--effort=high",
                &format!("--prompt-interactive=/nstack:review{expected}"),
            ]
        );

        params.target = ReviewTarget::Commit {
            commit: "2a23c11".into(),
        };
        params.env = None;
        let (_, target_plain, commit) =
            review_launch(Agent::Codex, &params, "review-2", report_path).unwrap();
        assert_eq!(target_plain, "commit 2a23c11");
        assert!(commit.last().unwrap().contains("commit `2a23c11`\n**Report file:**"));
        assert!(!commit.last().unwrap().contains("**Env:**"));

        params.target = ReviewTarget::Uncommitted;
        let (label, target_plain, uncommitted) =
            review_launch(Agent::Codex, &params, "review-3", report_path).unwrap();
        assert_eq!(label, "Review · uncommitted");
        assert_eq!(target_plain, "uncommitted changes");
        assert!(uncommitted.last().unwrap().contains("uncommitted changes"));

        params.intent[0].push_str("\n**Ask:**");
        assert!(review_launch(Agent::Codex, &params, "review-4", report_path).is_err());
    }

    #[test]
    fn allocate_review_report_skips_existing_ids() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-review-alloc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("review-1.md"), "existing").unwrap();

        let mut next_seq = 1;
        let (id1, path1) = allocate_review_report(&dir, &mut next_seq).unwrap();
        assert_eq!(id1, "review-2");
        assert_eq!(path1, dir.join("review-2.md"));
        assert_eq!(next_seq, 3);
        assert!(!report_file_has_content(&path1));

        let (id2, path2) = allocate_review_report(&dir, &mut next_seq).unwrap();
        assert_eq!(id2, "review-3");
        assert_eq!(path2, dir.join("review-3.md"));
        assert_eq!(next_seq, 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn completion_message_formats_provenance_and_report_path() {
        assert_eq!(
            format_review_completion_message(
                "review-1",
                "codex",
                Some("gpt-6.2-sol"),
                Some("xhigh"),
                "branch feat/ttl-cache vs main",
                "w3:p2",
                Path::new("/tmp/herdr-reviews/review-1.md"),
            ),
            "[review-1] finished (codex / gpt-6.2-sol xhigh · branch feat/ttl-cache vs main · pane w3:p2): /tmp/herdr-reviews/review-1.md"
        );
        assert_eq!(
            format_review_completion_message(
                "review-2",
                "claude",
                None,
                None,
                "uncommitted changes",
                "w1:p4",
                Path::new("/tmp/herdr-reviews/review-2.md"),
            ),
            "[review-2] finished (claude · uncommitted changes · pane w1:p4): /tmp/herdr-reviews/review-2.md"
        );
    }

    #[tokio::test]
    async fn review_completion_waits_for_nonempty_report_and_defers_while_parent_is_blocked() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-review-deliver-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut next_seq = 1;
        let (review_id, report_path) = allocate_review_report(&dir, &mut next_seq).unwrap();

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("review-test")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;

        let parent_pane = app.state.workspaces[0].tabs[0].root_pane;
        let parent_public_id = app.public_pane_id(0, parent_pane).unwrap();
        let parent_tid = app.state.workspaces[0].terminal_id(parent_pane).unwrap().clone();
        {
            let parent_terminal = app.state.terminals.get_mut(&parent_tid).unwrap();
            parent_terminal.detected_agent = Some(Agent::Antigravity);
            parent_terminal.state = AgentState::Blocked;
        }
        let (runtime, mut parent_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80, 24, 0, b"", 2,
            );
        app.terminal_runtimes.insert(parent_tid.clone(), runtime);

        let reviewer_pane = crate::layout::PaneId::alloc();
        app.pending_review_reports.insert(
            reviewer_pane,
            PendingReviewReport {
                review_id: review_id.clone(),
                parent_pane_id: parent_public_id.clone(),
                reviewer_pane_id: "w1:p2".into(),
                harness_label: "codex".into(),
                requested_model: Some("gpt-6.2-sol".into()),
                requested_effort: Some("xhigh".into()),
                target_summary: "branch feat/demo vs main".into(),
                report_path: report_path.clone(),
            },
        );

        let empty_presentation = || crate::terminal::EffectivePresentation {
            title: None,
            display_agent: None,
            state_labels: std::collections::HashMap::new(),
        };
        let idle_update = |pane_id| PaneStateUpdate {
            pane_id,
            ws_idx: 0,
            previous_agent_label: Some("codex".into()),
            previous_known_agent: Some(Agent::Codex),
            previous_state: AgentState::Working,
            previous_seen: false,
            previous_presentation: empty_presentation(),
            agent_label: Some("codex".into()),
            known_agent: Some(Agent::Codex),
            state: AgentState::Idle,
            seen: false,
            presentation: empty_presentation(),
            agent_name_changed: false,
            agent_released: false,
            agent_release_status: None,
            suppress_completion: false,
        };

        // Empty report file: do not deliver or clear pending review yet.
        app.handle_review_pane_state_update(&idle_update(reviewer_pane));
        assert!(app.pending_review_reports.contains_key(&reviewer_pane));
        assert!(app.deferred_review_deliveries.is_empty());
        assert!(parent_rx.try_recv().is_err());

        // Write report file and go idle: parent is Blocked, so queue delivery and clear pending review.
        std::fs::write(&report_path, "[P1] Fix bug — a.py:1\n").unwrap();
        app.handle_review_pane_state_update(&idle_update(reviewer_pane));
        assert!(!app.pending_review_reports.contains_key(&reviewer_pane));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert!(parent_rx.try_recv().is_err());
        let expected_msg = format!(
            "[review-1] finished (codex / gpt-6.2-sol xhigh · branch feat/demo vs main · pane w1:p2): {}",
            report_path.display()
        );
        assert_eq!(app.deferred_review_deliveries[0].parent_pane_id, parent_public_id);
        assert_eq!(app.deferred_review_deliveries[0].message, expected_msg);

        // Second idle on reviewer does not duplicate delivery.
        app.handle_review_pane_state_update(&idle_update(reviewer_pane));
        assert_eq!(app.deferred_review_deliveries.len(), 1);

        // Parent becomes Idle: deferred queue drains and submits the 1-line notification to parent PTY.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        app.handle_review_pane_state_update(&idle_update(parent_pane));
        assert!(app.deferred_review_deliveries.is_empty());
        let delivered_text = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            parent_rx.recv(),
        )
        .await
        .expect("review completion text should arrive before timeout")
        .expect("review completion text should reach parent runtime");
        let delivered_enter = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            parent_rx.recv(),
        )
        .await
        .expect("review completion enter should arrive before timeout")
        .expect("review completion submit enter should reach parent runtime");
        assert_eq!(delivered_text, bytes::Bytes::from(expected_msg));
        assert_eq!(delivered_enter, bytes::Bytes::from_static(b"\r"));

        // Plain shell parent (no detected agent) is never written to.
        app.state.terminals.get_mut(&parent_tid).unwrap().detected_agent = None;
        app.deliver_or_queue_review_notification(parent_public_id, "should not send".into());
        assert!(parent_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
