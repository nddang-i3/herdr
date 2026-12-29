use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api::schema::{
    AgentHandoffImplementCloseParams, AgentHandoffImplementParams,
    AgentHandoffImplementReplyParams, ResponseResult,
};
use crate::app::actions::PaneStateUpdate;
use crate::app::App;
use crate::detect::{Agent, AgentState};
use crate::events::AppEvent;

use super::responses::{encode_error, encode_success};

const MAX_PLAN_BYTES: usize = 512 * 1024;
const MAX_REPLY_BYTES: usize = 512 * 1024;
const REPORT_READ_CHUNK_BYTES: usize = 8 * 1024;
const MAX_REPORT_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_DELIVERY_RETRIES: u8 = 3;
const IMPL_DELIVERY_RETRY_DELAY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub(crate) struct PendingImplementation {
    pub(crate) impl_id: String,
    pub(crate) parent_pane_id: Option<String>,
    pub(crate) impl_pane_id: String,
    pub(crate) harness_label: String,
    pub(crate) requested_model: Option<String>,
    pub(crate) requested_effort: Option<String>,
    pub(crate) worktree_path: PathBuf,
    pub(crate) branch: String,
    pub(crate) question_path: PathBuf,
    pub(crate) report_path: PathBuf,
    pub(crate) reply_round: u64,
    pub(crate) notified_question: bool,
    pub(crate) notified_finished: bool,
    pub(crate) notified_blocked: bool,
    pub(crate) notified_idle_without_update: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImplDeliveryKind {
    NeedsDecision,
    Finished,
    Blocked,
    IdleWithoutUpdate,
    ExitedWithPartialReport,
    ExitedWithQuestion,
    ExitedWithoutReport,
    ClosedWithPartialReport,
    ClosedWithQuestion,
    ClosedWithoutReport,
}

impl ImplDeliveryKind {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ExitedWithPartialReport
                | Self::ExitedWithQuestion
                | Self::ExitedWithoutReport
                | Self::ClosedWithPartialReport
                | Self::ClosedWithQuestion
                | Self::ClosedWithoutReport
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotFileState {
    Empty,
    HasText,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingImplDelivery {
    pub(crate) impl_id: String,
    pub(crate) kind: ImplDeliveryKind,
    pub(crate) parent_pane_id: String,
    pub(crate) message: String,
    pub(crate) retries: u8,
}

struct AllocatedImplFiles {
    impl_id: String,
    plan_path: PathBuf,
    question_path: PathBuf,
    report_path: PathBuf,
}

impl App {
    pub(super) fn handle_agent_handoff_implement(
        &mut self,
        id: String,
        params: AgentHandoffImplementParams,
    ) -> String {
        let kind = match crate::api::implement::harness(&params.kind) {
            Ok(kind) => kind,
            Err(message) => return encode_error(id, "implement_unavailable", message),
        };
        let repo_dir = PathBuf::from(&params.repo_root);
        if !repo_dir.is_absolute() || !repo_dir.is_dir() {
            return encode_error(
                id,
                "invalid_implement_repo",
                "repo_root must be an absolute path to an existing Git repository on the server",
            );
        }
        let Some(info) = crate::workspace::git_worktree_info(&repo_dir).filter(|i| !i.is_bare)
        else {
            return encode_error(
                id,
                "invalid_implement_repo",
                "repo_root must point to a non-bare Git repository or worktree",
            );
        };
        let Some(space) = crate::workspace::git_space_metadata(&repo_dir) else {
            return encode_error(
                id,
                "invalid_implement_repo",
                "could not resolve Git repository metadata for repo_root",
            );
        };
        let Some(ws_idx) = self.parse_workspace_id(&params.workspace_id) else {
            return encode_error(id, "workspace_not_found", "implement workspace not found");
        };
        if let Err(message) = validate_implement_params(&params) {
            return encode_error(id, "invalid_implement_packet", message);
        }

        let files_dir = impl_files_dir();
        let allocated = match allocate_impl_files(&files_dir, &mut self.next_impl_seq, &params.plan)
        {
            Ok(allocated) => allocated,
            Err(err) => {
                return encode_error(
                    id,
                    "implement_launch_failed",
                    format!("could not allocate implementer handoff files: {err}"),
                );
            }
        };

        let branch = match params.branch.as_deref().map(str::trim) {
            Some(branch) => branch.to_owned(),
            None => default_impl_branch(&allocated.impl_id),
        };
        let base = params
            .base
            .as_deref()
            .map(str::trim)
            .unwrap_or("HEAD")
            .to_owned();

        let worktree_path = match choose_impl_worktree_path(
            &self.state.worktree_directory,
            &space.repo_name,
            &branch,
            &allocated.impl_id,
        ) {
            Ok(path) => path,
            Err(message) => {
                cleanup_allocated_files(&allocated);
                return encode_error(id, "implement_worktree_failed", message);
            }
        };

        if let Some(parent_dir) = worktree_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent_dir) {
                cleanup_allocated_files(&allocated);
                return encode_error(
                    id,
                    "implement_worktree_failed",
                    format!(
                        "could not create worktree parent directory {}: {err}",
                        parent_dir.display()
                    ),
                );
            }
        }

        let add_cmd = crate::worktree::build_worktree_add_new_branch_command(
            &info.repo_root,
            &worktree_path,
            &branch,
            &base,
            false,
        );
        if let Err(err) = crate::worktree::run_worktree_command(&add_cmd) {
            cleanup_allocated_files(&allocated);
            return encode_error(
                id,
                "implement_worktree_failed",
                format!("could not create isolated implementer worktree on branch {branch}: {err}"),
            );
        }

        let (label, argv) =
            match implement_launch(kind, &params, &allocated, &worktree_path, &branch) {
                Ok(launch) => launch,
                Err(message) => {
                    rollback_impl_worktree(&info.repo_root, &worktree_path, &branch);
                    cleanup_allocated_files(&allocated);
                    return encode_error(id, "invalid_implement_packet", message);
                }
            };

        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let appearance = self.pane_host_terminal_appearance();
        let worktree_str = worktree_path.to_string_lossy().into_owned();
        let plan_str = allocated.plan_path.to_string_lossy().into_owned();
        let question_str = allocated.question_path.to_string_lossy().into_owned();
        let report_str = allocated.report_path.to_string_lossy().into_owned();

        let result = self.state.workspaces[ws_idx].create_tab_argv_command(
            rows,
            cols,
            worktree_path.clone(),
            &argv,
            vec![
                ("HERDR_AGENT_ROLE".into(), "implementer".into()),
                ("HERDR_IMPL_ID".into(), allocated.impl_id.clone()),
                ("HERDR_IMPL_WORKTREE".into(), worktree_str.clone()),
                ("HERDR_IMPL_BRANCH".into(), branch.clone()),
                ("HERDR_IMPL_PLAN".into(), plan_str.clone()),
                ("HERDR_IMPL_QUESTION".into(), question_str.clone()),
                ("HERDR_IMPL_REPORT".into(), report_str.clone()),
            ],
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            appearance,
        );

        match result {
            Ok((tab_idx, mut terminal, runtime)) => {
                use crate::api::implement::{
                    IMPL_BRANCH, IMPL_EFFORT, IMPL_ID, IMPL_MODEL, IMPL_PARENT, IMPL_PLAN,
                    IMPL_QUESTION, IMPL_REPORT, IMPL_WORKTREE,
                };
                use crate::api::review::AGENT_ROLE;

                let trimmed_model = params
                    .model
                    .as_deref()
                    .map(str::trim)
                    .map(ToOwned::to_owned);
                let trimmed_effort = params
                    .effort
                    .as_deref()
                    .map(str::trim)
                    .map(ToOwned::to_owned);

                let parent = params
                    .parent_pane_id
                    .as_deref()
                    .and_then(|pane_id| self.parse_pane_id(pane_id))
                    .filter(|(idx, _)| *idx == ws_idx)
                    .and_then(|(idx, pane)| self.public_pane_id(idx, pane));

                terminal.metadata_tokens.patch(
                    [
                        (AGENT_ROLE.to_owned(), Some("implementer".into())),
                        (IMPL_ID.to_owned(), Some(allocated.impl_id.clone())),
                        (IMPL_PARENT.to_owned(), parent.clone()),
                        (IMPL_WORKTREE.to_owned(), Some(worktree_str)),
                        (IMPL_BRANCH.to_owned(), Some(branch.clone())),
                        (IMPL_PLAN.to_owned(), Some(plan_str)),
                        (IMPL_QUESTION.to_owned(), Some(question_str)),
                        (IMPL_REPORT.to_owned(), Some(report_str)),
                        (IMPL_MODEL.to_owned(), trimmed_model.clone()),
                        (IMPL_EFFORT.to_owned(), trimmed_effort.clone()),
                    ]
                    .into(),
                    None,
                    std::time::Instant::now(),
                );

                self.register_api_tab(ws_idx, tab_idx, terminal, runtime, Some(label));
                let impl_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
                let impl_pane_id = self
                    .public_pane_id(ws_idx, impl_pane)
                    .unwrap_or_else(|| format!("p{}", impl_pane.raw()));
                self.pending_implementations.insert(
                    impl_pane,
                    PendingImplementation {
                        impl_id: allocated.impl_id,
                        parent_pane_id: parent,
                        impl_pane_id,
                        harness_label: crate::detect::agent_label(kind).into(),
                        requested_model: trimmed_model,
                        requested_effort: trimmed_effort,
                        worktree_path,
                        branch,
                        question_path: allocated.question_path,
                        report_path: allocated.report_path,
                        reply_round: 0,
                        notified_question: false,
                        notified_finished: false,
                        notified_blocked: false,
                        notified_idle_without_update: false,
                    },
                );
                self.finish_api_tab_create(id, ws_idx, tab_idx)
            }
            Err(err) => {
                rollback_impl_worktree(&info.repo_root, &worktree_path, &branch);
                cleanup_allocated_files(&allocated);
                encode_error(
                    id,
                    "implement_launch_failed",
                    format!("could not launch native implementer {}: {err}", argv[0]),
                )
            }
        }
    }

    pub(super) fn handle_agent_handoff_implement_reply(
        &mut self,
        id: String,
        params: AgentHandoffImplementReplyParams,
    ) -> String {
        let impl_id = params.impl_id.trim();
        if impl_id.is_empty() {
            return encode_error(id, "invalid_request", "impl_id is required");
        }
        if params.text.trim().is_empty() {
            return encode_error(id, "empty_implement_reply", "reply text must not be empty");
        }
        if params.text.len() > MAX_REPLY_BYTES {
            return encode_error(
                id,
                "invalid_implement_reply",
                "reply text exceeds maximum size (512 KiB)",
            );
        }

        let Some(pane_id) = self
            .pending_implementations
            .iter()
            .find(|(_, entry)| entry.impl_id == impl_id)
            .map(|(pane_id, _)| *pane_id)
        else {
            return encode_error(
                id,
                "impl_not_found",
                format!("no active implementer handoff with id {impl_id}"),
            );
        };

        let Some((ws_idx, _)) = self.find_pane(pane_id) else {
            return encode_error(
                id,
                "impl_not_found",
                format!("implementer pane for {impl_id} no longer exists"),
            );
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return encode_error(
                id,
                "impl_not_ready",
                format!("implementer terminal for {impl_id} is unavailable"),
            );
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return encode_error(
                id,
                "impl_not_ready",
                format!("implementer terminal for {impl_id} is unavailable"),
            );
        };
        if terminal.state == AgentState::Blocked {
            return encode_error(
                id,
                "agent_blocked",
                format!("implementer {impl_id} is blocked on a prompt; inspect its pane directly"),
            );
        }
        if terminal.state == AgentState::Working || terminal.managed_agent_launch_pending() {
            return encode_error(
                id,
                "impl_busy",
                format!("implementer {impl_id} is currently working; wait for it to pause or finish before replying"),
            );
        }
        let Some(expected_agent) = terminal.effective_known_agent() else {
            return encode_error(
                id,
                "impl_not_ready",
                format!("implementer {impl_id} does not have an active agent ready for input"),
            );
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return encode_error(
                id,
                "impl_not_ready",
                format!("implementer {impl_id} runtime is unavailable"),
            );
        };
        if !super::super::agents::runtime_hosts_agent(runtime, expected_agent) {
            return encode_error(
                id,
                "impl_not_ready",
                format!("implementer {impl_id} agent process is no longer active"),
            );
        }

        if let Err(err) = super::agents::queue_agent_prompt_submission(
            runtime,
            Some(expected_agent),
            &params.text,
            None,
        ) {
            return encode_error(
                id,
                "impl_reply_failed",
                format!(
                    "could not submit reply to {impl_id}: {}",
                    err.into_message()
                ),
            );
        }

        if let Some(entry) = self.pending_implementations.get_mut(&pane_id) {
            entry.reply_round = entry.reply_round.saturating_add(1);
            let round = entry.reply_round;
            if let Err(err) = archive_and_clear_slot(&entry.question_path, round) {
                tracing::warn!(
                    impl_id = %entry.impl_id,
                    path = %entry.question_path.display(),
                    err = %err,
                    "failed to archive/clear implementer question file on reply"
                );
            }
            if let Err(err) = archive_and_clear_slot(&entry.report_path, round) {
                tracing::warn!(
                    impl_id = %entry.impl_id,
                    path = %entry.report_path.display(),
                    err = %err,
                    "failed to archive/clear implementer report file on reply"
                );
            }
            entry.notified_question = false;
            entry.notified_finished = false;
            entry.notified_blocked = false;
            entry.notified_idle_without_update = false;
        }
        self.deferred_impl_deliveries
            .retain(|item| item.impl_id != impl_id);

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_agent_handoff_implement_close(
        &mut self,
        id: String,
        params: AgentHandoffImplementCloseParams,
    ) -> String {
        let impl_id = params.impl_id.trim();
        if impl_id.is_empty() {
            return encode_error(id, "invalid_request", "impl_id is required");
        }
        let Some(pane_id) = self
            .pending_implementations
            .iter()
            .find(|(_, entry)| entry.impl_id == impl_id)
            .map(|(pane_id, _)| *pane_id)
        else {
            return encode_error(
                id,
                "impl_not_found",
                format!("no active implementer handoff with id {impl_id}"),
            );
        };

        let Some((ws_idx, tab_idx)) = self.find_tab_for_sole_impl_pane(pane_id) else {
            // Pane already gone or split; still deregister so it never fires stale alerts.
            self.pending_implementations.remove(&pane_id);
            self.deferred_impl_deliveries
                .retain(|item| item.impl_id != impl_id);
            return encode_error(
                id,
                "impl_close_failed",
                format!("implementer tab for {impl_id} is no longer a standalone tab"),
            );
        };
        let Some(ws) = self.state.workspaces.get(ws_idx) else {
            return encode_error(id, "workspace_not_found", "implement workspace not found");
        };
        if ws.tabs.len() <= 1 {
            return encode_error(
                id,
                "last_tab",
                "cannot close the last remaining tab in the workspace",
            );
        }

        // Remove tracking BEFORE closing the tab so shutdown_detached_terminal_runtimes
        // does not treat this intentional close as an unexpected tab closure.
        self.pending_implementations.remove(&pane_id);
        self.deferred_impl_deliveries
            .retain(|item| item.impl_id != impl_id);

        let Some(tab_id) = self.public_tab_id(ws_idx, tab_idx) else {
            return encode_error(
                id,
                "impl_close_failed",
                "could not resolve implementer tab id",
            );
        };
        let workspace_id = self.public_workspace_id(ws_idx);
        let terminal_ids = self.state.terminal_ids_for_tab(ws_idx, tab_idx);
        let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
            return encode_error(id, "workspace_not_found", "implement workspace not found");
        };
        if !ws.close_tab(tab_idx) {
            return encode_error(id, "impl_close_failed", "could not close implementer tab");
        }
        self.state.remove_plugin_pane_records([pane_id]);
        self.state.remove_unattached_terminal_ids(terminal_ids);
        self.shutdown_detached_terminal_runtimes();
        self.schedule_session_save();
        self.emit_event(crate::api::schema::EventEnvelope {
            event: crate::api::schema::EventKind::TabClosed,
            data: crate::api::schema::EventData::TabClosed {
                tab_id,
                workspace_id,
            },
        });
        self.render_dirty.request_generic();
        self.render_notify.notify_one();

        encode_success(id, ResponseResult::Ok {})
    }

    pub(crate) fn handle_impl_pane_process_exit(&mut self, pane_id: crate::layout::PaneId) {
        let Some(pending) = self.pending_implementations.remove(&pane_id) else {
            return;
        };
        if pending.notified_finished {
            return;
        }
        let Some(parent_pane_id) = pending.parent_pane_id.clone() else {
            return;
        };
        let (resolved_model, resolved_effort) = match self.find_pane(pane_id) {
            Some((ws_idx, _)) => self.resolve_impl_model_and_effort(ws_idx, pane_id, &pending),
            None => (
                pending.requested_model.clone(),
                pending.requested_effort.clone(),
            ),
        };
        let (kind, artifact_path) = classify_terminal_exit_files(&pending, false);
        let message = format_impl_status_message(
            &pending,
            kind,
            resolved_model.as_deref(),
            resolved_effort.as_deref(),
            artifact_path,
        );
        self.deliver_or_queue_impl_notification(pending.impl_id, kind, parent_pane_id, message, 0);
    }

    pub(crate) fn handle_impl_pane_state_update(&mut self, update: &PaneStateUpdate) {
        if let Some(pending) = self.pending_implementations.get(&update.pane_id) {
            let impl_id = pending.impl_id.clone();
            let notified_question = pending.notified_question;
            let notified_finished = pending.notified_finished;
            let notified_blocked = pending.notified_blocked;
            let notified_idle_without_update = pending.notified_idle_without_update;

            if update.agent_released {
                let pending = self
                    .pending_implementations
                    .remove(&update.pane_id)
                    .expect("pending implementation was just checked");
                if !pending.notified_finished {
                    if let Some(parent_pane_id) = pending.parent_pane_id.clone() {
                        let (resolved_model, resolved_effort) = self.resolve_impl_model_and_effort(
                            update.ws_idx,
                            update.pane_id,
                            &pending,
                        );
                        let (kind, artifact_path) = classify_terminal_exit_files(&pending, false);
                        let message = format_impl_status_message(
                            &pending,
                            kind,
                            resolved_model.as_deref(),
                            resolved_effort.as_deref(),
                            artifact_path,
                        );
                        self.deliver_or_queue_impl_notification(
                            pending.impl_id,
                            kind,
                            parent_pane_id,
                            message,
                            0,
                        );
                    }
                }
            } else if update.state == AgentState::Idle {
                let question_state = inspect_slot_file(&pending.question_path);
                let report_state = inspect_slot_file(&pending.report_path);
                if let Some(entry) = self.pending_implementations.get_mut(&update.pane_id) {
                    entry.notified_blocked = false;
                }
                self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::Blocked);

                if question_state == SlotFileState::HasText {
                    if !notified_question {
                        let snapshot = {
                            let entry = self
                                .pending_implementations
                                .get_mut(&update.pane_id)
                                .expect("pending implementation was just checked");
                            entry.notified_question = true;
                            entry.notified_idle_without_update = false;
                            entry.clone()
                        };
                        self.evict_stale_impl_deliveries(
                            &impl_id,
                            ImplDeliveryKind::IdleWithoutUpdate,
                        );
                        if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                            let (resolved_model, resolved_effort) = self
                                .resolve_impl_model_and_effort(
                                    update.ws_idx,
                                    update.pane_id,
                                    &snapshot,
                                );
                            let message = format_impl_status_message(
                                &snapshot,
                                ImplDeliveryKind::NeedsDecision,
                                resolved_model.as_deref(),
                                resolved_effort.as_deref(),
                                Some(&snapshot.question_path),
                            );
                            self.deliver_or_queue_impl_notification(
                                snapshot.impl_id,
                                ImplDeliveryKind::NeedsDecision,
                                parent_pane_id,
                                message,
                                0,
                            );
                        }
                    }
                } else if report_state == SlotFileState::HasText {
                    if !notified_finished {
                        let snapshot = {
                            let entry = self
                                .pending_implementations
                                .get_mut(&update.pane_id)
                                .expect("pending implementation was just checked");
                            entry.notified_finished = true;
                            entry.notified_idle_without_update = false;
                            entry.clone()
                        };
                        self.evict_stale_impl_deliveries(
                            &impl_id,
                            ImplDeliveryKind::IdleWithoutUpdate,
                        );
                        if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                            let (resolved_model, resolved_effort) = self
                                .resolve_impl_model_and_effort(
                                    update.ws_idx,
                                    update.pane_id,
                                    &snapshot,
                                );
                            let message = format_impl_status_message(
                                &snapshot,
                                ImplDeliveryKind::Finished,
                                resolved_model.as_deref(),
                                resolved_effort.as_deref(),
                                Some(&snapshot.report_path),
                            );
                            self.deliver_or_queue_impl_notification(
                                snapshot.impl_id,
                                ImplDeliveryKind::Finished,
                                parent_pane_id,
                                message,
                                0,
                            );
                        }
                    }
                } else {
                    let finished_turn_without_update = matches!(
                        update.previous_state,
                        AgentState::Working | AgentState::Blocked
                    ) && !update.suppress_completion
                        && !notified_idle_without_update
                        && !notified_question
                        && !notified_finished;
                    if finished_turn_without_update {
                        let snapshot = {
                            let entry = self
                                .pending_implementations
                                .get_mut(&update.pane_id)
                                .expect("pending implementation was just checked");
                            entry.notified_idle_without_update = true;
                            entry.clone()
                        };
                        if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                            let (resolved_model, resolved_effort) = self
                                .resolve_impl_model_and_effort(
                                    update.ws_idx,
                                    update.pane_id,
                                    &snapshot,
                                );
                            let message = format_impl_status_message(
                                &snapshot,
                                ImplDeliveryKind::IdleWithoutUpdate,
                                resolved_model.as_deref(),
                                resolved_effort.as_deref(),
                                Some(&snapshot.report_path),
                            );
                            self.deliver_or_queue_impl_notification(
                                snapshot.impl_id,
                                ImplDeliveryKind::IdleWithoutUpdate,
                                parent_pane_id,
                                message,
                                0,
                            );
                        }
                    }
                }
            } else if update.state == AgentState::Blocked {
                if let Some(entry) = self.pending_implementations.get_mut(&update.pane_id) {
                    entry.notified_idle_without_update = false;
                }
                self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::IdleWithoutUpdate);
                if !notified_blocked {
                    let snapshot = {
                        let entry = self
                            .pending_implementations
                            .get_mut(&update.pane_id)
                            .expect("pending implementation was just checked");
                        entry.notified_blocked = true;
                        entry.clone()
                    };
                    if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                        let (resolved_model, resolved_effort) = self.resolve_impl_model_and_effort(
                            update.ws_idx,
                            update.pane_id,
                            &snapshot,
                        );
                        let message = format_impl_status_message(
                            &snapshot,
                            ImplDeliveryKind::Blocked,
                            resolved_model.as_deref(),
                            resolved_effort.as_deref(),
                            None,
                        );
                        self.deliver_or_queue_impl_notification(
                            snapshot.impl_id,
                            ImplDeliveryKind::Blocked,
                            parent_pane_id,
                            message,
                            0,
                        );
                    }
                }
            } else {
                if let Some(entry) = self.pending_implementations.get_mut(&update.pane_id) {
                    entry.notified_blocked = false;
                    if update.state == AgentState::Working {
                        entry.notified_idle_without_update = false;
                    }
                }
                self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::Blocked);
                if update.state == AgentState::Working {
                    self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::IdleWithoutUpdate);
                }
            }
        }

        if update.agent_released {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.deferred_impl_deliveries
                    .retain(|item| item.parent_pane_id != public_pane_id);
            }
        } else if update.state == AgentState::Idle {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.flush_deferred_impl_deliveries(&public_pane_id);
            }
        }
    }

    pub(crate) fn prune_closed_impl_state(&mut self) {
        let closed_impls: Vec<_> = self
            .pending_implementations
            .keys()
            .copied()
            .filter(|pane_id| self.find_pane(*pane_id).is_none())
            .collect();

        for impl_pane in closed_impls {
            let Some(pending) = self.pending_implementations.remove(&impl_pane) else {
                continue;
            };
            if pending.notified_finished {
                continue;
            }
            let Some(parent_pane_id) = pending.parent_pane_id.clone() else {
                continue;
            };
            let (kind, artifact_path) = classify_terminal_exit_files(&pending, true);
            let message = format_impl_status_message(
                &pending,
                kind,
                pending.requested_model.as_deref(),
                pending.requested_effort.as_deref(),
                artifact_path,
            );
            self.deliver_or_queue_impl_notification(
                pending.impl_id,
                kind,
                parent_pane_id,
                message,
                0,
            );
        }

        let live_deliveries = std::mem::take(&mut self.deferred_impl_deliveries);
        self.deferred_impl_deliveries = live_deliveries
            .into_iter()
            .filter(|item| self.parse_pane_id(&item.parent_pane_id).is_some())
            .collect();
        let retry_parents = std::mem::take(&mut self.pending_impl_retry_parents);
        self.pending_impl_retry_parents = retry_parents
            .into_iter()
            .filter(|pane_id| self.parse_pane_id(pane_id).is_some())
            .collect();
    }

    pub(crate) fn handle_impl_delivery_retry(&mut self, parent_pane_id: &str) {
        self.pending_impl_retry_parents.remove(parent_pane_id);
        self.flush_deferred_impl_deliveries(parent_pane_id);
    }

    fn evict_stale_impl_deliveries(&mut self, impl_id: &str, kind: ImplDeliveryKind) {
        self.deferred_impl_deliveries
            .retain(|item| !(item.impl_id == impl_id && item.kind == kind));
    }

    fn schedule_impl_delivery_retry(&mut self, parent_pane_id: String) {
        if !self
            .pending_impl_retry_parents
            .insert(parent_pane_id.clone())
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.pending_impl_retry_parents.remove(&parent_pane_id);
            return;
        };
        let event_tx = self.event_tx.clone();
        handle.spawn(async move {
            tokio::time::sleep(IMPL_DELIVERY_RETRY_DELAY).await;
            let _ = event_tx
                .send(AppEvent::RetryImplDelivery { parent_pane_id })
                .await;
        });
    }

    fn resolve_impl_model_and_effort(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        pending: &PendingImplementation,
    ) -> (Option<String>, Option<String>) {
        use crate::api::implement::{IMPL_EFFORT, IMPL_MODEL};

        let tokens = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .and_then(|tid| self.state.terminals.get(tid))
            .map(|terminal| terminal.metadata_tokens.values());
        let model = tokens
            .as_ref()
            .and_then(|map| map.get("model").or_else(|| map.get(IMPL_MODEL)))
            .cloned()
            .or_else(|| pending.requested_model.clone());
        let effort = tokens
            .as_ref()
            .and_then(|map| map.get("effort").or_else(|| map.get(IMPL_EFFORT)))
            .cloned()
            .or_else(|| pending.requested_effort.clone());
        (model, effort)
    }

    fn find_tab_for_sole_impl_pane(
        &self,
        pane_id: crate::layout::PaneId,
    ) -> Option<(usize, usize)> {
        for (ws_idx, ws) in self.state.workspaces.iter().enumerate() {
            for (tab_idx, tab) in ws.tabs.iter().enumerate() {
                let panes = tab.layout.pane_ids();
                if panes.len() == 1 && panes[0] == pane_id {
                    return Some((ws_idx, tab_idx));
                }
            }
        }
        None
    }

    fn deliver_or_queue_impl_notification(
        &mut self,
        impl_id: String,
        kind: ImplDeliveryKind,
        parent_pane_id: String,
        message: String,
        retries: u8,
    ) -> bool {
        if kind.is_terminal() {
            self.deferred_impl_deliveries
                .retain(|item| item.impl_id != impl_id || item.kind.is_terminal());
        }
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&parent_pane_id) else {
            return false;
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            return false;
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return false;
        };
        if matches!(terminal.state, AgentState::Blocked | AgentState::Working)
            || terminal.managed_agent_launch_pending()
        {
            self.deferred_impl_deliveries.push(PendingImplDelivery {
                impl_id,
                kind,
                parent_pane_id,
                message,
                retries,
            });
            return true;
        }
        let Some(expected_agent) = terminal.effective_known_agent() else {
            return false;
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return false;
        };
        if !super::super::agents::runtime_hosts_agent(runtime, expected_agent) {
            return false;
        }
        match super::agents::queue_agent_prompt_submission(
            runtime,
            Some(expected_agent),
            &message,
            None,
        ) {
            Ok(_) => true,
            Err(super::agents::PromptSubmissionError::QueueFull(_))
                if retries < MAX_DELIVERY_RETRIES =>
            {
                let retry_parent = parent_pane_id.clone();
                self.deferred_impl_deliveries.push(PendingImplDelivery {
                    impl_id,
                    kind,
                    parent_pane_id,
                    message,
                    retries: retries + 1,
                });
                self.schedule_impl_delivery_retry(retry_parent);
                true
            }
            Err(err) => {
                tracing::warn!(
                    parent_pane_id = %parent_pane_id,
                    err = %err.into_message(),
                    "failed to deliver implementer handoff notification"
                );
                false
            }
        }
    }

    pub(crate) fn flush_deferred_impl_deliveries(&mut self, parent_pane_id: &str) {
        if !self
            .deferred_impl_deliveries
            .iter()
            .any(|item| item.parent_pane_id == parent_pane_id)
        {
            return;
        }
        let Some((ws_idx, pane_id)) = self.parse_pane_id(parent_pane_id) else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        if matches!(terminal.state, AgentState::Blocked | AgentState::Working)
            || terminal.managed_agent_launch_pending()
        {
            return;
        }
        let Some(expected_agent) = terminal.effective_known_agent() else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        if !super::super::agents::runtime_hosts_agent(runtime, expected_agent) {
            return;
        }

        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for item in std::mem::take(&mut self.deferred_impl_deliveries) {
            if item.parent_pane_id == parent_pane_id {
                ready.push(item);
            } else {
                remaining.push(item);
            }
        }
        self.deferred_impl_deliveries = remaining;
        if ready.is_empty() {
            return;
        }
        let combined = ready
            .iter()
            .map(|item| item.message.as_str())
            .collect::<Vec<_>>()
            .join(" ; ");
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return;
        };
        match super::agents::queue_agent_prompt_submission(
            runtime,
            Some(expected_agent),
            &combined,
            None,
        ) {
            Ok(_) => {}
            Err(super::agents::PromptSubmissionError::QueueFull(_)) => {
                let mut requeued = false;
                for mut item in ready {
                    if item.retries < MAX_DELIVERY_RETRIES {
                        item.retries += 1;
                        self.deferred_impl_deliveries.push(item);
                        requeued = true;
                    }
                }
                if requeued {
                    self.schedule_impl_delivery_retry(parent_pane_id.to_owned());
                }
            }
            Err(err) => {
                tracing::warn!(
                    parent_pane_id = %parent_pane_id,
                    err = %err.into_message(),
                    "failed to deliver queued implementer notifications"
                );
            }
        }
    }
}

fn classify_terminal_exit_files(
    pending: &PendingImplementation,
    closed: bool,
) -> (ImplDeliveryKind, Option<&Path>) {
    match inspect_slot_file(&pending.report_path) {
        SlotFileState::HasText | SlotFileState::Inconclusive => (
            if closed {
                ImplDeliveryKind::ClosedWithPartialReport
            } else {
                ImplDeliveryKind::ExitedWithPartialReport
            },
            Some(pending.report_path.as_path()),
        ),
        SlotFileState::Empty => match inspect_slot_file(&pending.question_path) {
            SlotFileState::HasText | SlotFileState::Inconclusive => (
                if closed {
                    ImplDeliveryKind::ClosedWithQuestion
                } else {
                    ImplDeliveryKind::ExitedWithQuestion
                },
                Some(pending.question_path.as_path()),
            ),
            SlotFileState::Empty => {
                remove_empty_placeholder(&pending.report_path);
                remove_empty_placeholder(&pending.question_path);
                (
                    if closed {
                        ImplDeliveryKind::ClosedWithoutReport
                    } else {
                        ImplDeliveryKind::ExitedWithoutReport
                    },
                    None,
                )
            }
        },
    }
}

fn impl_files_dir() -> PathBuf {
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/herdr-impl-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("herdr-impl")
    }
}

#[cfg(unix)]
fn validate_impl_files_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "implement handoff path must be a real directory",
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "implement handoff directory is owned by another user",
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_impl_files_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        match std::fs::symlink_metadata(dir) {
            Ok(_) => validate_impl_files_dir(dir),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(dir)?;
                validate_impl_files_dir(dir)
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn max_existing_impl_seq(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_str()?;
            let rest = name.strip_prefix("impl-")?;
            let digits = rest.split('-').next()?;
            let parsed = digits.parse::<u64>().ok()?;
            (parsed < u64::MAX).then_some(parsed)
        })
        .max()
        .unwrap_or(0)
}

fn allocate_impl_files(
    dir: &Path,
    next_seq: &mut u64,
    plan_content: &str,
) -> std::io::Result<AllocatedImplFiles> {
    ensure_impl_files_dir(dir)?;
    let mut seq = (*next_seq).max(1);
    if seq == 1 {
        seq = max_existing_impl_seq(dir).saturating_add(1).max(1);
    }
    let mut wrapped = false;
    loop {
        let impl_id = format!("impl-{seq}");
        let plan_path = dir.join(format!("{impl_id}-plan.md"));
        let question_path = dir.join(format!("{impl_id}-question.md"));
        let report_path = dir.join(format!("{impl_id}-report.md"));

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&plan_path)
        {
            Ok(mut plan_file) => {
                if let Err(err) = plan_file.write_all(plan_content.as_bytes()) {
                    let _ = std::fs::remove_file(&plan_path);
                    return Err(err);
                }
                if let Err(err) = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&question_path)
                {
                    let _ = std::fs::remove_file(&plan_path);
                    if err.kind() == ErrorKind::AlreadyExists {
                        if let Some(next) = seq.checked_add(1) {
                            seq = next;
                            continue;
                        }
                    }
                    return Err(err);
                }
                if let Err(err) = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&report_path)
                {
                    let _ = std::fs::remove_file(&plan_path);
                    let _ = std::fs::remove_file(&question_path);
                    if err.kind() == ErrorKind::AlreadyExists {
                        if let Some(next) = seq.checked_add(1) {
                            seq = next;
                            continue;
                        }
                    }
                    return Err(err);
                }
                *next_seq = seq.saturating_add(1);
                return Ok(AllocatedImplFiles {
                    impl_id,
                    plan_path,
                    question_path,
                    report_path,
                });
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if let Some(next) = seq.checked_add(1) {
                    seq = next;
                } else if !wrapped {
                    wrapped = true;
                    seq = 1;
                } else {
                    return Err(std::io::Error::other(
                        "exhausted implement handoff sequence numbers",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn cleanup_allocated_files(allocated: &AllocatedImplFiles) {
    let _ = std::fs::remove_file(&allocated.plan_path);
    let _ = std::fs::remove_file(&allocated.question_path);
    let _ = std::fs::remove_file(&allocated.report_path);
}

fn default_impl_branch(impl_id: &str) -> String {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);
    let slug = crate::worktree::generated_branch_slug(seed);
    let suffix = slug.strip_prefix("worktree/").unwrap_or(&slug);
    format!("impl/{impl_id}-{suffix}")
}

fn choose_impl_worktree_path(
    worktree_root: &Path,
    repo_name: &str,
    branch: &str,
    impl_id: &str,
) -> Result<PathBuf, String> {
    let primary = crate::worktree::default_checkout_path(worktree_root, repo_name, branch);
    if !primary.exists() {
        return Ok(primary);
    }
    let fallback = crate::worktree::default_checkout_path(
        worktree_root,
        repo_name,
        &format!("{branch}-{impl_id}"),
    );
    if !fallback.exists() {
        return Ok(fallback);
    }
    Err(format!(
        "worktree path {} already exists",
        primary.display()
    ))
}

fn rollback_impl_worktree(repo_root: &Path, worktree_path: &Path, branch: &str) {
    let remove_cmd =
        crate::worktree::build_worktree_remove_command(repo_root, worktree_path, true, false);
    if let Err(err) = crate::worktree::run_worktree_command(&remove_cmd) {
        tracing::warn!(
            path = %worktree_path.display(),
            err = %err,
            "failed to roll back implementer worktree after launch failure"
        );
    }
    let output = crate::noninteractive_process::command("git")
        .args([
            "-C",
            &repo_root.display().to_string(),
            "branch",
            "-D",
            branch,
        ])
        .output();
    if let Err(err) = output {
        tracing::warn!(
            branch = %branch,
            err = %err,
            "failed to remove implementer branch after launch failure"
        );
    }
}

fn archive_and_clear_slot(path: &Path, round: u64) -> std::io::Result<()> {
    if inspect_slot_file(path) != SlotFileState::Empty {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("slot");
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("md");
        if let Some(parent) = path.parent() {
            let archive_path = parent.join(format!("{stem}-r{round}.{ext}"));
            let _ = std::fs::copy(path, archive_path);
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let _ = options.open(path)?;
    Ok(())
}

fn open_regular_slot_file(path: &Path) -> Option<(std::fs::File, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.file_type().is_file() || opened_meta.len() == 0 {
        return None;
    }
    Some((file, opened_meta.len()))
}

fn inspect_slot_file(path: &Path) -> SlotFileState {
    let Some((mut file, file_len)) = open_regular_slot_file(path) else {
        return SlotFileState::Empty;
    };
    let mut chunk = [0u8; REPORT_READ_CHUNK_BYTES];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;
    let mut total_read = 0u64;
    let mut saw_non_whitespace = false;
    let mut reached_eof = false;

    while total_read < MAX_REPORT_SCAN_BYTES {
        let remaining = (MAX_REPORT_SCAN_BYTES - total_read) as usize;
        let to_read = remaining.min(chunk.len() - carry_len);
        if carry_len > 0 {
            chunk[..carry_len].copy_from_slice(&carry[..carry_len]);
        }
        let n = match file.read(&mut chunk[carry_len..carry_len + to_read]) {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return SlotFileState::Empty,
        };
        total_read += n as u64;
        let len = carry_len + n;
        let slice = &chunk[..len];
        match std::str::from_utf8(slice) {
            Ok(text) => {
                if !saw_non_whitespace && !text.trim().is_empty() {
                    saw_non_whitespace = true;
                }
                carry_len = 0;
            }
            Err(err) => {
                if err.error_len().is_some() {
                    return SlotFileState::Empty;
                }
                let valid_len = err.valid_up_to();
                if !saw_non_whitespace {
                    if let Ok(text) = std::str::from_utf8(&slice[..valid_len]) {
                        if !text.trim().is_empty() {
                            saw_non_whitespace = true;
                        }
                    }
                }
                let tail = &slice[valid_len..];
                if tail.len() > carry.len() {
                    return SlotFileState::Empty;
                }
                carry[..tail.len()].copy_from_slice(tail);
                carry_len = tail.len();
            }
        }
    }

    if reached_eof {
        if carry_len > 0 || !saw_non_whitespace {
            SlotFileState::Empty
        } else {
            SlotFileState::HasText
        }
    } else if saw_non_whitespace {
        SlotFileState::HasText
    } else if file_len > total_read {
        SlotFileState::Inconclusive
    } else {
        SlotFileState::Empty
    }
}

fn remove_empty_placeholder(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_file() && meta.len() == 0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn format_impl_status_message(
    pending: &PendingImplementation,
    kind: ImplDeliveryKind,
    model: Option<&str>,
    effort: Option<&str>,
    artifact_path: Option<&Path>,
) -> String {
    let mut agent = pending.harness_label.clone();
    let mut detail = Vec::new();
    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        detail.push(model);
    }
    if let Some(effort) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        detail.push(effort);
    }
    if !detail.is_empty() {
        agent.push_str(" / ");
        agent.push_str(&detail.join(" "));
    }
    let status = match kind {
        ImplDeliveryKind::NeedsDecision => "needs decision",
        ImplDeliveryKind::Finished => "finished",
        ImplDeliveryKind::Blocked => "blocked",
        ImplDeliveryKind::IdleWithoutUpdate => "idle without update",
        ImplDeliveryKind::ExitedWithPartialReport => "exited with partial report",
        ImplDeliveryKind::ExitedWithQuestion => "exited with question",
        ImplDeliveryKind::ExitedWithoutReport => "exited without report",
        ImplDeliveryKind::ClosedWithPartialReport => "closed with partial report",
        ImplDeliveryKind::ClosedWithQuestion => "closed with question",
        ImplDeliveryKind::ClosedWithoutReport => "closed without report",
    };
    let summary = format!(
        "{agent} · branch {} · {} · pane {}",
        pending.branch,
        pending.worktree_path.display(),
        pending.impl_pane_id
    );
    match artifact_path {
        Some(path) => format!(
            "[{}] {status} ({summary}): {}",
            pending.impl_id,
            path.display()
        ),
        None => format!("[{}] {status} ({summary})", pending.impl_id),
    }
}

fn single_line(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

fn validate_implement_params(params: &AgentHandoffImplementParams) -> Result<(), &'static str> {
    if params.plan.trim().is_empty() {
        return Err("plan must not be empty");
    }
    if params.plan.len() > MAX_PLAN_BYTES {
        return Err("plan exceeds maximum size (512 KiB)");
    }
    if !single_line(&params.repo_root)
        || [&params.model, &params.effort, &params.env]
            .into_iter()
            .flatten()
            .any(|value| !single_line(value))
    {
        return Err("repo_root, model, effort, and environment must each be a nonempty single line when supplied");
    }
    if let Some(branch) = params.branch.as_deref() {
        let trimmed = branch.trim();
        if !single_line(branch)
            || trimmed.starts_with('-')
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err("branch must be a valid single-line branch name not starting with '-'");
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "main" || lower == "master" {
            return Err("implementer branch must not be main or master");
        }
    }
    if let Some(base) = params.base.as_deref() {
        let trimmed = base.trim();
        if !single_line(base)
            || trimmed.starts_with('-')
            || trimmed.chars().any(char::is_whitespace)
        {
            return Err("base must be a valid single-line ref not starting with '-'");
        }
    }
    Ok(())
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

fn implement_launch(
    kind: Agent,
    params: &AgentHandoffImplementParams,
    files: &AllocatedImplFiles,
    worktree_path: &Path,
    branch: &str,
) -> Result<(String, Vec<String>), &'static str> {
    validate_implement_params(params)?;

    let skill = match kind {
        Agent::Codex => "$nstack:implement",
        Agent::Claude | Agent::Antigravity => "/nstack:implement",
        _ => return Err("no native nstack implement integration for this harness"),
    };
    let mut prompt = format!(
        "{skill}\n\n**Impl ID:** `{}`\n**Worktree:** `{}` (branch `{branch}`)\n**Plan file:** `{}`\n**Question file:** `{}`\n**Report file:** `{}`\n",
        files.impl_id,
        worktree_path.display(),
        files.plan_path.display(),
        files.question_path.display(),
        files.report_path.display()
    );
    if let Some(env) = params.env.as_deref().map(str::trim) {
        prompt.push_str(&format!("**Env:** {env}\n"));
    }

    let impl_dir = files.plan_path.parent().and_then(|path| path.to_str());
    let worktree_str = worktree_path.to_string_lossy().into_owned();
    let mut argv = vec![crate::detect::agent_label(kind).into()];
    match kind {
        Agent::Codex => {
            argv.push("--dangerously-bypass-approvals-and-sandbox".into());
            argv.push("--dangerously-bypass-hook-trust".into());
        }
        Agent::Claude => {
            argv.push("--dangerously-skip-permissions".into());
            argv.extend([
                "--settings".into(),
                "{\"skipDangerousModePermissionPrompt\":true}".into(),
            ]);
            if let Some(dir) = impl_dir {
                argv.extend(["--add-dir".into(), dir.into()]);
            }
        }
        Agent::Antigravity => {
            argv.push("--dangerously-skip-permissions".into());
            argv.extend(["--add-dir".into(), worktree_str]);
            if let Some(dir) = impl_dir {
                argv.extend(["--add-dir".into(), dir.into()]);
            }
        }
        _ => {}
    }
    if let Some(model) = params.model.as_deref().map(str::trim) {
        argv.push(format!("--model={model}"));
    }
    if let Some(effort) = params.effort.as_deref().map(str::trim) {
        if kind == Agent::Codex {
            argv.extend([
                "-c".into(),
                format!("model_reasoning_effort={}", toml_basic_string(effort)),
            ]);
        } else {
            argv.push(format!("--effort={effort}"));
        }
    }
    if kind == Agent::Antigravity {
        argv.push(format!("--prompt-interactive={prompt}"));
    } else {
        argv.push("--".into());
        argv.push(prompt);
    }
    Ok((format!("Impl · {branch}"), argv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Mode;
    use crate::config::Config;
    use crate::workspace::Workspace;

    fn unique_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "herdr-impl-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn empty_presentation() -> crate::terminal::EffectivePresentation {
        crate::terminal::EffectivePresentation {
            title: None,
            display_agent: None,
            state_labels: std::collections::HashMap::new(),
        }
    }

    fn make_update(
        pane_id: crate::layout::PaneId,
        previous_state: AgentState,
        state: AgentState,
        agent_released: bool,
    ) -> PaneStateUpdate {
        PaneStateUpdate {
            pane_id,
            ws_idx: 0,
            previous_agent_label: Some("codex".into()),
            previous_known_agent: Some(Agent::Codex),
            previous_state,
            previous_seen: false,
            previous_presentation: empty_presentation(),
            agent_label: Some("codex".into()),
            known_agent: Some(Agent::Codex),
            state,
            seen: false,
            presentation: empty_presentation(),
            agent_name_changed: false,
            agent_released,
            agent_release_status: None,
            program_status_cleared: false,
            suppress_completion: false,
        }
    }

    fn test_app_with_parent_runtime() -> (
        App,
        crate::layout::PaneId,
        String,
        crate::terminal::TerminalId,
        tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("repo")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;

        let parent_pane = app.state.workspaces[0].tabs[0].root_pane;
        let parent_public_id = app.public_pane_id(0, parent_pane).unwrap();
        let parent_tid = app.state.workspaces[0]
            .terminal_id(parent_pane)
            .unwrap()
            .clone();
        {
            let parent_terminal = app.state.terminals.get_mut(&parent_tid).unwrap();
            parent_terminal.detected_agent = Some(Agent::Codex);
            parent_terminal.state = AgentState::Idle;
        }
        let (runtime, rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(parent_tid.clone(), runtime);
        (app, parent_pane, parent_public_id, parent_tid, rx)
    }

    async fn recv_submitted(rx: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>) -> String {
        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for prompt text")
            .expect("channel closed before prompt text");
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for Enter")
            .expect("channel closed before Enter");
        assert_eq!(second.as_ref(), b"\r");
        String::from_utf8(first.to_vec()).unwrap()
    }

    fn make_pending(
        impl_id: &str,
        parent_pane_id: Option<String>,
        impl_pane_id: &str,
        files: &AllocatedImplFiles,
    ) -> PendingImplementation {
        PendingImplementation {
            impl_id: impl_id.into(),
            parent_pane_id,
            impl_pane_id: impl_pane_id.into(),
            harness_label: "codex".into(),
            requested_model: Some("gpt-5.4".into()),
            requested_effort: Some("high".into()),
            worktree_path: PathBuf::from("/tmp/wt/feat-demo"),
            branch: "feat/demo".into(),
            question_path: files.question_path.clone(),
            report_path: files.report_path.clone(),
            reply_round: 0,
            notified_question: false,
            notified_finished: false,
            notified_blocked: false,
            notified_idle_without_update: false,
        }
    }

    #[test]
    fn validate_params_rejects_main_master_dash_and_empty_plan() {
        let base_params = || AgentHandoffImplementParams {
            parent_pane_id: None,
            workspace_id: "w1".into(),
            repo_root: "/tmp/repo".into(),
            kind: "codex".into(),
            plan: "# Plan\nDo the work.".into(),
            branch: Some("feat/demo".into()),
            base: Some("main".into()),
            model: Some("gpt-5.4".into()),
            effort: Some("high".into()),
            env: None,
        };
        assert!(validate_implement_params(&base_params()).is_ok());

        for bad_branch in ["main", "master", "MAIN", "-bad", "has space", ""] {
            let mut p = base_params();
            p.branch = Some(bad_branch.into());
            assert!(
                validate_implement_params(&p).is_err(),
                "expected branch {bad_branch:?} to be rejected"
            );
        }

        let mut p = base_params();
        p.plan = "   \n  ".into();
        assert!(validate_implement_params(&p).is_err());

        let mut p = base_params();
        p.base = Some("--bad".into());
        assert!(validate_implement_params(&p).is_err());
    }

    #[test]
    fn implement_launch_builds_harness_specific_argv() {
        let dir = unique_temp_dir("argv");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let wt = PathBuf::from("/tmp/wt/feat-cache");

        for (kind, expected_skill) in [
            (Agent::Codex, "$nstack:implement"),
            (Agent::Claude, "/nstack:implement"),
            (Agent::Antigravity, "/nstack:implement"),
        ] {
            let params = AgentHandoffImplementParams {
                parent_pane_id: None,
                workspace_id: "w1".into(),
                repo_root: "/tmp/repo".into(),
                kind: crate::detect::agent_label(kind).into(),
                plan: "# Plan".into(),
                branch: Some("feat/cache".into()),
                base: None,
                model: Some("opus".into()),
                effort: Some("high".into()),
                env: Some("uv run".into()),
            };
            let (label, argv) = implement_launch(kind, &params, &files, &wt, "feat/cache").unwrap();
            assert_eq!(label, "Impl · feat/cache");
            let joined = argv.join(" ");
            assert!(joined.contains(expected_skill));
            assert!(joined.contains(&files.plan_path.display().to_string()));
            assert!(joined.contains(&files.question_path.display().to_string()));
            assert!(joined.contains(&files.report_path.display().to_string()));
            assert!(joined.contains("uv run"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn full_lifecycle_question_reply_finish_followup_and_close() {
        let dir = unique_temp_dir("lifecycle");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan\nImplement X").unwrap();

        let (mut app, _parent_pane, parent_public_id, _parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · feat/demo"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_tid = app.state.workspaces[0]
            .terminal_id(impl_pane)
            .unwrap()
            .clone();
        {
            let t = app.state.terminals.get_mut(&impl_tid).unwrap();
            t.detected_agent = Some(Agent::Codex);
            t.state = AgentState::Idle;
        }
        let (impl_rt, mut impl_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(impl_tid.clone(), impl_rt);
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();

        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id.clone()),
                &impl_public_id,
                &files,
            ),
        );

        // 1. Implementer writes a mid-flight question and goes Idle.
        std::fs::write(&files.question_path, "## Issue\nOption A or B?").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let msg = recv_submitted(&mut parent_rx).await;
        assert!(msg.contains("[impl-1] needs decision"));
        assert!(msg.contains(&files.question_path.display().to_string()));
        assert_eq!(app.state.workspaces[0].tabs.len(), 2);

        // Duplicate Idle does not spam.
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Idle,
            AgentState::Idle,
            false,
        ));
        assert!(parent_rx.try_recv().is_err());

        // 2. Launcher sends reply -> archives question, clears active slot, submits to implementer.
        let reply_json = app.handle_agent_handoff_implement_reply(
            "req_reply_1".into(),
            AgentHandoffImplementReplyParams {
                impl_id: files.impl_id.clone(),
                text: "Use option B.".into(),
            },
        );
        assert!(reply_json.contains("\"type\":\"ok\""), "{reply_json}");
        let sent_to_impl = recv_submitted(&mut impl_rx).await;
        assert_eq!(sent_to_impl, "Use option B.");
        assert_eq!(
            inspect_slot_file(&files.question_path),
            SlotFileState::Empty
        );
        assert!(dir.join("impl-1-question-r1.md").is_file());

        // 3. Implementer finishes, writes report.md, goes Idle -> notifies finished & stays open!
        std::fs::write(&files.report_path, "## Summary\nCommitted abc123.").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let finished_msg = recv_submitted(&mut parent_rx).await;
        assert!(finished_msg.contains("[impl-1] finished"));
        assert!(finished_msg.contains(&files.report_path.display().to_string()));
        assert_eq!(app.state.workspaces[0].tabs.len(), 2);
        assert!(app.pending_implementations.contains_key(&impl_pane));

        // 4. Launcher sends a post-finish follow-up tweak via reply -> archives report, resets state.
        let followup_json = app.handle_agent_handoff_implement_reply(
            "req_reply_2".into(),
            AgentHandoffImplementReplyParams {
                impl_id: files.impl_id.clone(),
                text: "Also add a unit test for edge case Y.".into(),
            },
        );
        assert!(followup_json.contains("\"type\":\"ok\""), "{followup_json}");
        let sent_followup = recv_submitted(&mut impl_rx).await;
        assert_eq!(sent_followup, "Also add a unit test for edge case Y.");
        assert_eq!(inspect_slot_file(&files.report_path), SlotFileState::Empty);
        assert!(dir.join("impl-1-report-r2.md").is_file());

        // 5. Implementer writes updated report -> notifies finished again.
        std::fs::write(&files.report_path, "## Summary\nAdded test for Y.").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let finished_msg2 = recv_submitted(&mut parent_rx).await;
        assert!(finished_msg2.contains("[impl-1] finished"));

        // 6. Launcher closes the implementer tab cleanly -> no spurious closed alert!
        let close_json = app.handle_agent_handoff_implement_close(
            "req_close".into(),
            AgentHandoffImplementCloseParams {
                impl_id: files.impl_id.clone(),
            },
        );
        assert!(close_json.contains("\"type\":\"ok\""), "{close_json}");
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
        assert!(!app.pending_implementations.contains_key(&impl_pane));
        assert!(parent_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reply_rejects_when_working_or_blocked_and_question_beats_report() {
        let dir = unique_temp_dir("guards");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, _parent_pane, parent_public_id, _parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · feat/guard"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_tid = app.state.workspaces[0]
            .terminal_id(impl_pane)
            .unwrap()
            .clone();
        let (impl_rt, _impl_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(impl_tid.clone(), impl_rt);
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();

        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id.clone()),
                &impl_public_id,
                &files,
            ),
        );

        // Busy while working.
        {
            let t = app.state.terminals.get_mut(&impl_tid).unwrap();
            t.detected_agent = Some(Agent::Codex);
            t.state = AgentState::Working;
        }
        let working_resp = app.handle_agent_handoff_implement_reply(
            "r1".into(),
            AgentHandoffImplementReplyParams {
                impl_id: files.impl_id.clone(),
                text: "wait".into(),
            },
        );
        assert!(
            working_resp.contains("\"code\":\"impl_busy\""),
            "{working_resp}"
        );

        // Blocked rejects with agent_blocked.
        app.state.terminals.get_mut(&impl_tid).unwrap().state = AgentState::Blocked;
        let blocked_resp = app.handle_agent_handoff_implement_reply(
            "r2".into(),
            AgentHandoffImplementReplyParams {
                impl_id: files.impl_id.clone(),
                text: "wait".into(),
            },
        );
        assert!(
            blocked_resp.contains("\"code\":\"agent_blocked\""),
            "{blocked_resp}"
        );

        // If both question.md and report.md have text, question wins so it is never swallowed.
        std::fs::write(&files.question_path, "Need call on X").unwrap();
        std::fs::write(&files.report_path, "Partial draft").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let delivered = recv_submitted(&mut parent_rx).await;
        assert!(delivered.contains("needs decision"), "{delivered}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_tab_close_after_finish_is_silent_and_before_finish_alerts_parent() {
        let dir = unique_temp_dir("close-modes");
        let mut next_seq = 1;
        let f1 = allocate_impl_files(&dir, &mut next_seq, "# Plan 1").unwrap();
        let f2 = allocate_impl_files(&dir, &mut next_seq, "# Plan 2").unwrap();
        let (mut app, _parent_pane, parent_public_id, parent_tid, _parent_rx) =
            test_app_with_parent_runtime();
        // Keep parent Working so notifications queue into deferred_impl_deliveries.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;

        let tab1 = app.state.workspaces[0].test_add_tab(Some("Impl · one"));
        let tab2 = app.state.workspaces[0].test_add_tab(Some("Impl · two"));
        app.state.ensure_test_terminals();
        let p1 = app.state.workspaces[0].tabs[tab1].root_pane;
        let p2 = app.state.workspaces[0].tabs[tab2].root_pane;

        let mut done_entry = make_pending(&f1.impl_id, Some(parent_public_id.clone()), "p1", &f1);
        done_entry.notified_finished = true;
        app.pending_implementations.insert(p1, done_entry);

        let unfinished_entry = make_pending(&f2.impl_id, Some(parent_public_id), "p2", &f2);
        app.pending_implementations.insert(p2, unfinished_entry);

        // Close both tabs manually (without handoff-implement close).
        app.state.workspaces[0].close_tab(tab2);
        app.state.workspaces[0].close_tab(tab1);
        app.prune_closed_impl_state();

        // Only the unfinished implementer should alert the parent.
        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        assert_eq!(app.deferred_impl_deliveries[0].impl_id, f2.impl_id);
        assert_eq!(
            app.deferred_impl_deliveries[0].kind,
            ImplDeliveryKind::ClosedWithoutReport
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_provisions_isolated_git_worktree_and_branch() {
        let dir = unique_temp_dir("git-wt");
        let repo = dir.join("repo");
        let wt_root = dir.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();

        let git = |args: &[&str]| {
            let out = crate::noninteractive_process::command("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-m", "init"]);

        let info = crate::workspace::git_worktree_info(&repo).unwrap();
        let space = crate::workspace::git_space_metadata(&repo).unwrap();
        let wt_path =
            choose_impl_worktree_path(&wt_root, &space.repo_name, "feat/impl-test", "impl-1")
                .unwrap();
        std::fs::create_dir_all(wt_path.parent().unwrap()).unwrap();
        let cmd = crate::worktree::build_worktree_add_new_branch_command(
            &info.repo_root,
            &wt_path,
            "feat/impl-test",
            "HEAD",
            false,
        );
        crate::worktree::run_worktree_command(&cmd).unwrap();
        assert!(wt_path.join("README.md").is_file());
        assert_eq!(
            crate::workspace::git_branch(&wt_path).as_deref(),
            Some("feat/impl-test")
        );
        // Rollback removes both the worktree and branch cleanly.
        rollback_impl_worktree(&info.repo_root, &wt_path, "feat/impl-test");
        assert!(!wt_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deferred_deliveries_flush_on_parent_idle_and_retry_coalesces() {
        let dir = unique_temp_dir("deferred");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;

        let tab1 = app.state.workspaces[0].test_add_tab(Some("Impl · deferred"));
        app.state.ensure_test_terminals();
        let p1 = app.state.workspaces[0].tabs[tab1].root_pane;
        app.pending_implementations.insert(
            p1,
            make_pending(&files.impl_id, Some(parent_public_id.clone()), "p2", &files),
        );

        // Idle without update queues while parent is Working.
        app.handle_impl_pane_state_update(&make_update(
            p1,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        assert_eq!(
            app.deferred_impl_deliveries[0].kind,
            ImplDeliveryKind::IdleWithoutUpdate
        );

        // Returning to Working evicts stale IdleWithoutUpdate.
        app.handle_impl_pane_state_update(&make_update(
            p1,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        assert!(app.deferred_impl_deliveries.is_empty());

        // Early process exit before finish queues ExitedWithoutReport.
        app.handle_impl_pane_process_exit(p1);
        assert!(!app.pending_implementations.contains_key(&p1));
        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        assert_eq!(
            app.deferred_impl_deliveries[0].kind,
            ImplDeliveryKind::ExitedWithoutReport
        );

        // Parent becomes Idle -> flushes queued delivery.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        app.handle_impl_pane_state_update(&make_update(
            parent_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let delivered = recv_submitted(&mut parent_rx).await;
        assert!(delivered.contains("exited without report"), "{delivered}");
        assert!(app.deferred_impl_deliveries.is_empty());

        // Scheduled retry coalesces per parent.
        app.deferred_impl_deliveries.push(PendingImplDelivery {
            impl_id: "impl-9".into(),
            kind: ImplDeliveryKind::NeedsDecision,
            parent_pane_id: parent_public_id.clone(),
            message:
                "[impl-9] needs decision (codex · branch feat/x · /tmp/wt · pane w1:p9): /tmp/q.md"
                    .into(),
            retries: 1,
        });
        app.schedule_impl_delivery_retry(parent_public_id.clone());
        app.schedule_impl_delivery_retry(parent_public_id.clone());
        assert_eq!(app.pending_impl_retry_parents.len(), 1);

        let event = tokio::time::timeout(Duration::from_secs(2), app.event_rx.recv())
            .await
            .expect("retry event should fire")
            .expect("retry event should be present");
        app.handle_internal_event_with_pane_updates(event);
        assert!(app.pending_impl_retry_parents.is_empty());
        assert!(app.deferred_impl_deliveries.is_empty());
        let retry_delivered = recv_submitted(&mut parent_rx).await;
        assert!(retry_delivered.contains("[impl-9] needs decision"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
