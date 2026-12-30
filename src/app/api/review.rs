use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::api::schema::{AgentHandoffReviewParams, ReviewTarget};
use crate::app::actions::PaneStateUpdate;
use crate::app::App;
use crate::detect::{Agent, AgentState};
use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};

use super::responses::encode_error;

const REPORT_READ_CHUNK_BYTES: usize = 8 * 1024;
const MAX_REPORT_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_DELIVERY_RETRIES: u8 = 3;
const REVIEW_DELIVERY_RETRY_DELAY: Duration = Duration::from_millis(250);
const REVIEW_RECHECK_DELAY: Duration = Duration::from_secs(1);

// Pin the caller when the review starts. A pane may return to a shell or
// host another conversation (even with the same harness) before it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewParent {
    pane_id: String,
    terminal_id: TerminalId,
    agent: Agent,
    pid: Option<u32>,
    session: Option<crate::agent_resume::AgentSessionRef>,
}

fn parent_process(_terminal: &TerminalState, runtime: &TerminalRuntime) -> Option<(Agent, u32)> {
    #[cfg(test)]
    if runtime.child_pid().is_none() {
        return _terminal.effective_known_agent().map(|agent| (agent, 0));
    }
    super::super::agents::live_runtime_agent(runtime)
}

fn confirmed_review_prompt(
    detection: crate::detect::AgentDetection,
    previous: u64,
    current: u64,
) -> bool {
    previous == current
        && current.is_multiple_of(2)
        && detection.state == AgentState::Idle
        && detection.visible_idle
        && !detection.skip_state_update
        && !detection.visible_blocker
        && !detection.visible_working
}

#[derive(Debug, Clone)]
struct IdleReportCheck {
    task: tokio::task::Id,
    notify_if_empty: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingReviewReport {
    pub(crate) review_id: String,
    parent: ReviewParent,
    pub(crate) reviewer_pane_id: String,
    pub(crate) harness_label: String,
    pub(crate) requested_model: Option<String>,
    pub(crate) requested_effort: Option<String>,
    pub(crate) target_summary: String,
    pub(crate) report_path: PathBuf,
    pub(crate) keep_open: bool,
    pub(crate) notified_blocked: bool,
    pub(crate) notified_idle_without_report: bool,
    idle_check: Option<IdleReportCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewDeliveryKind {
    Finished,
    Blocked,
    IdleWithoutReport,
    ExitedWithPartialReport,
    ExitedWithoutReport,
    ClosedWithPartialReport,
    ClosedWithoutReport,
}

impl ReviewDeliveryKind {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Finished
                | Self::ExitedWithPartialReport
                | Self::ExitedWithoutReport
                | Self::ClosedWithPartialReport
                | Self::ClosedWithoutReport
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportFileState {
    Empty,
    HasText,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingReviewDelivery {
    pub(crate) review_id: String,
    pub(crate) kind: ReviewDeliveryKind,
    parent: ReviewParent,
    pub(crate) message: String,
    pub(crate) retries: u8,
    pub(crate) close_reviewer_pane: Option<crate::layout::PaneId>,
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
                    remove_empty_placeholder(&report_path);
                    return encode_error(id, "invalid_review_packet", message);
                }
            };
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let appearance = self.pane_host_terminal_appearance();
        let report_path_str = report_path.to_string_lossy().into_owned();
        let mut env = vec![
            ("HERDR_AGENT_ROLE".into(), "reviewer".into()),
            ("HERDR_REVIEW_ID".into(), review_id.clone()),
            ("HERDR_REVIEW_MODE".into(), params.target.mode().into()),
            ("HERDR_REVIEW_REPORT".into(), report_path_str.clone()),
        ];
        if matches!(params.target, ReviewTarget::Bet { .. }) {
            // The reviewer's own p4 commands must resolve the same client as the probes.
            crate::platform::set_default_plugin_pane_pwd(&mut env, &cwd);
        }
        let result = self.state.workspaces[ws_idx].create_tab_argv_command(
            rows,
            cols,
            cwd,
            &argv,
            env,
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
                        (
                            "herdr_review_mode".into(),
                            Some(params.target.mode().into()),
                        ),
                        ("herdr_review_cwd".into(), Some(params.worktree.clone())),
                        ("herdr_review_target".into(), Some(target_summary.clone())),
                        (REVIEW_REPORT.to_owned(), Some(report_path_str)),
                        (REVIEW_PARENT.to_owned(), parent.clone()),
                        (REVIEW_MODEL.to_owned(), trimmed_model.clone()),
                        (REVIEW_EFFORT.to_owned(), trimmed_effort.clone()),
                    ]
                    .into(),
                    None,
                    std::time::Instant::now(),
                );
                self.register_api_tab(ws_idx, tab_idx, terminal, runtime, Some(label));
                if let Some(parent) = parent.and_then(|id| self.review_parent(&id)) {
                    let reviewer_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
                    let reviewer_pane_id = self
                        .public_pane_id(ws_idx, reviewer_pane)
                        .unwrap_or_else(|| format!("p{}", reviewer_pane.raw()));
                    self.pending_review_reports.insert(
                        reviewer_pane,
                        PendingReviewReport {
                            review_id,
                            parent,
                            reviewer_pane_id,
                            harness_label: crate::detect::agent_label(kind).into(),
                            requested_model: trimmed_model,
                            requested_effort: trimmed_effort,
                            target_summary,
                            report_path,
                            keep_open: params.keep_open,
                            notified_blocked: false,
                            notified_idle_without_report: false,
                            idle_check: None,
                        },
                    );
                }
                self.finish_api_tab_create(id, ws_idx, tab_idx)
            }
            Err(err) => {
                remove_empty_placeholder(&report_path);
                encode_error(
                    id,
                    "review_launch_failed",
                    format!("could not launch native reviewer {}: {err}", argv[0]),
                )
            }
        }
    }

    pub(crate) fn handle_review_pane_process_exit(&mut self, pane_id: crate::layout::PaneId) {
        let Some(pending) = self.pending_review_reports.remove(&pane_id) else {
            return;
        };
        let (resolved_model, resolved_effort) = match self.find_pane(pane_id) {
            Some((ws_idx, _)) => self.resolve_review_model_and_effort(ws_idx, pane_id, &pending),
            None => (
                pending.requested_model.clone(),
                pending.requested_effort.clone(),
            ),
        };
        let (kind, report_path) = match inspect_report_file(&pending.report_path) {
            ReportFileState::HasText | ReportFileState::Inconclusive => (
                ReviewDeliveryKind::ExitedWithPartialReport,
                Some(pending.report_path.as_path()),
            ),
            ReportFileState::Empty => {
                remove_empty_placeholder(&pending.report_path);
                (ReviewDeliveryKind::ExitedWithoutReport, None)
            }
        };
        let message = format_review_status_message(
            &pending.review_id,
            kind,
            &pending.harness_label,
            resolved_model.as_deref(),
            resolved_effort.as_deref(),
            &pending.target_summary,
            &pending.reviewer_pane_id,
            report_path,
        );
        self.deliver_or_queue_review_notification(
            pending.review_id,
            kind,
            pending.parent,
            message,
            None,
        );
    }

    fn finish_review_report(&mut self, ws_idx: usize, pane_id: PaneId, agent_exited: bool) {
        let pending = self
            .pending_review_reports
            .remove(&pane_id)
            .expect("pending review report was just checked");
        let (resolved_model, resolved_effort) =
            self.resolve_review_model_and_effort(ws_idx, pane_id, &pending);
        let message = format_review_status_message(
            &pending.review_id,
            ReviewDeliveryKind::Finished,
            &pending.harness_label,
            resolved_model.as_deref(),
            resolved_effort.as_deref(),
            &pending.target_summary,
            &pending.reviewer_pane_id,
            Some(&pending.report_path),
        );
        let close_reviewer_pane = (!agent_exited && !pending.keep_open).then_some(pane_id);
        self.deliver_or_queue_review_notification(
            pending.review_id,
            ReviewDeliveryKind::Finished,
            pending.parent,
            message,
            close_reviewer_pane,
        );
    }

    fn notify_idle_without_report(&mut self, ws_idx: usize, pane_id: PaneId) {
        let pending_snapshot = {
            let entry = self
                .pending_review_reports
                .get_mut(&pane_id)
                .expect("pending review report was just checked");
            entry.notified_idle_without_report = true;
            entry.clone()
        };
        let (resolved_model, resolved_effort) =
            self.resolve_review_model_and_effort(ws_idx, pane_id, &pending_snapshot);
        let message = format_review_status_message(
            &pending_snapshot.review_id,
            ReviewDeliveryKind::IdleWithoutReport,
            &pending_snapshot.harness_label,
            resolved_model.as_deref(),
            resolved_effort.as_deref(),
            &pending_snapshot.target_summary,
            &pending_snapshot.reviewer_pane_id,
            Some(&pending_snapshot.report_path),
        );
        self.deliver_or_queue_review_notification(
            pending_snapshot.review_id,
            ReviewDeliveryKind::IdleWithoutReport,
            pending_snapshot.parent,
            message,
            None,
        );
    }

    fn idle_reviewer(&self, pane_id: PaneId) -> Option<usize> {
        let pending = self.pending_review_reports.get(&pane_id)?;
        let (ws_idx, _) = self.find_pane(pane_id)?;
        let tid = self.state.workspaces[ws_idx].terminal_id(pane_id)?;
        let terminal = self.state.terminals.get(tid)?;
        (terminal.state == AgentState::Idle
            && terminal.effective_known_agent()?
                == crate::detect::parse_agent_label(&pending.harness_label)?
            && !terminal.managed_agent_launch_pending())
        .then_some(ws_idx)
    }

    // At most one scan outstanding per idle reviewer. Keep file I/O off the
    // event loop and never scan all panes on a render or detection tick.
    fn schedule_review_report_check(&mut self, pane_id: PaneId, notify: bool) -> bool {
        if self.idle_reviewer(pane_id).is_none() {
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let Some(pending) = self.pending_review_reports.get_mut(&pane_id) else {
            return false;
        };
        if let Some(check) = &mut pending.idle_check {
            check.notify_if_empty |= notify;
            return true;
        }
        let path = pending.report_path.clone();
        let tx = self.event_tx.clone();
        let task = handle.spawn(async move {
            tokio::time::sleep(REVIEW_RECHECK_DELAY).await;
            let has_text = tokio::task::spawn_blocking(move || {
                inspect_report_file(&path) == ReportFileState::HasText
            })
            .await
            .unwrap_or(false);
            let _ = tx
                .send(AppEvent::ReviewReportChecked {
                    pane_id,
                    task: tokio::task::id(),
                    has_text,
                })
                .await;
        });
        pending.idle_check = Some(IdleReportCheck {
            task: task.id(),
            notify_if_empty: notify,
        });
        true
    }

    pub(crate) fn handle_review_report_check(
        &mut self,
        pane_id: PaneId,
        task: tokio::task::Id,
        has_text: bool,
    ) {
        let Some(pending) = self.pending_review_reports.get_mut(&pane_id) else {
            return;
        };
        // A scan from a previous idle period may have seen a draft.
        let Some(check) = pending.idle_check.take_if(|check| check.task == task) else {
            return;
        };
        let Some(ws_idx) = self.idle_reviewer(pane_id) else {
            return;
        };
        if has_text {
            self.finish_review_report(ws_idx, pane_id, false);
        } else {
            if check.notify_if_empty {
                self.notify_idle_without_report(ws_idx, pane_id);
            }
            self.schedule_review_report_check(pane_id, false);
        }
    }

    pub(crate) fn handle_review_pane_state_update(&mut self, update: &PaneStateUpdate) {
        // Reviewers clear their reported status between screens, for example after a
        // trust prompt, and keep running. `PaneDied` reports a real exit.
        let agent_exited = update.agent_released && !update.program_status_cleared;
        if let Some(pending) = self.pending_review_reports.get(&update.pane_id) {
            let review_id = pending.review_id.clone();
            let notified_blocked = pending.notified_blocked;
            let notified_idle_without_report = pending.notified_idle_without_report;

            if update.state == AgentState::Idle || agent_exited {
                let report_state = inspect_report_file(&pending.report_path);
                if report_state == ReportFileState::HasText {
                    self.finish_review_report(update.ws_idx, update.pane_id, agent_exited);
                } else if agent_exited {
                    let pending = self
                        .pending_review_reports
                        .remove(&update.pane_id)
                        .expect("pending review report was just checked");
                    let (kind, report_path) = if report_state == ReportFileState::Inconclusive {
                        (
                            ReviewDeliveryKind::ExitedWithPartialReport,
                            Some(pending.report_path.as_path()),
                        )
                    } else {
                        remove_empty_placeholder(&pending.report_path);
                        (ReviewDeliveryKind::ExitedWithoutReport, None)
                    };
                    let (resolved_model, resolved_effort) = self.resolve_review_model_and_effort(
                        update.ws_idx,
                        update.pane_id,
                        &pending,
                    );
                    let message = format_review_status_message(
                        &pending.review_id,
                        kind,
                        &pending.harness_label,
                        resolved_model.as_deref(),
                        resolved_effort.as_deref(),
                        &pending.target_summary,
                        &pending.reviewer_pane_id,
                        report_path,
                    );
                    self.deliver_or_queue_review_notification(
                        pending.review_id,
                        kind,
                        pending.parent,
                        message,
                        None,
                    );
                } else {
                    if let Some(entry) = self.pending_review_reports.get_mut(&update.pane_id) {
                        entry.notified_blocked = false;
                    }
                    self.evict_stale_review_deliveries(&review_id, ReviewDeliveryKind::Blocked);

                    let finished_turn_without_report = matches!(
                        update.previous_state,
                        AgentState::Working | AgentState::Blocked
                    ) && !update.suppress_completion
                        && !notified_idle_without_report;
                    // Give a late write one check before notifying the author
                    // that a turn ended without a report.
                    if !self
                        .schedule_review_report_check(update.pane_id, finished_turn_without_report)
                        && finished_turn_without_report
                    {
                        self.notify_idle_without_report(update.ws_idx, update.pane_id);
                    }
                }
            } else if update.state == AgentState::Blocked {
                if let Some(entry) = self.pending_review_reports.get_mut(&update.pane_id) {
                    entry.idle_check = None;
                    entry.notified_idle_without_report = false;
                }
                self.evict_stale_review_deliveries(
                    &review_id,
                    ReviewDeliveryKind::IdleWithoutReport,
                );
                if !notified_blocked {
                    let pending_snapshot = {
                        let entry = self
                            .pending_review_reports
                            .get_mut(&update.pane_id)
                            .expect("pending review report was just checked");
                        entry.notified_blocked = true;
                        entry.clone()
                    };
                    let (resolved_model, resolved_effort) = self.resolve_review_model_and_effort(
                        update.ws_idx,
                        update.pane_id,
                        &pending_snapshot,
                    );
                    let message = format_review_status_message(
                        &pending_snapshot.review_id,
                        ReviewDeliveryKind::Blocked,
                        &pending_snapshot.harness_label,
                        resolved_model.as_deref(),
                        resolved_effort.as_deref(),
                        &pending_snapshot.target_summary,
                        &pending_snapshot.reviewer_pane_id,
                        None,
                    );
                    self.deliver_or_queue_review_notification(
                        pending_snapshot.review_id,
                        ReviewDeliveryKind::Blocked,
                        pending_snapshot.parent,
                        message,
                        None,
                    );
                }
            } else {
                if let Some(entry) = self.pending_review_reports.get_mut(&update.pane_id) {
                    entry.notified_blocked = false;
                    entry.idle_check = None;
                    if update.state == AgentState::Working {
                        entry.notified_idle_without_report = false;
                    }
                }
                self.evict_stale_review_deliveries(&review_id, ReviewDeliveryKind::Blocked);
                if update.state == AgentState::Working {
                    self.evict_stale_review_deliveries(
                        &review_id,
                        ReviewDeliveryKind::IdleWithoutReport,
                    );
                }
            }
        }

        // An author's cleared status may mean it quit back to its shell, so drop its
        // queue rather than prompt whichever agent starts there next.
        if update.agent_released {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.deferred_review_deliveries
                    .retain(|item| item.parent.pane_id != public_pane_id);
                self.pending_review_reports
                    .retain(|_, report| report.parent.pane_id != public_pane_id);
            }
        } else if update.state == AgentState::Idle {
            if let Some(public_pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) {
                self.flush_deferred_review_deliveries(&public_pane_id, None);
            }
        }
    }

    pub(crate) fn prune_closed_review_state(&mut self) {
        let closed_reviewers: Vec<_> = self
            .pending_review_reports
            .keys()
            .copied()
            .filter(|pane_id| self.find_pane(*pane_id).is_none())
            .collect();

        for reviewer_pane in closed_reviewers {
            let Some(pending) = self.pending_review_reports.remove(&reviewer_pane) else {
                continue;
            };
            let (kind, report_path) = match inspect_report_file(&pending.report_path) {
                ReportFileState::HasText | ReportFileState::Inconclusive => (
                    ReviewDeliveryKind::ClosedWithPartialReport,
                    Some(pending.report_path.as_path()),
                ),
                ReportFileState::Empty => {
                    remove_empty_placeholder(&pending.report_path);
                    (ReviewDeliveryKind::ClosedWithoutReport, None)
                }
            };
            let message = format_review_status_message(
                &pending.review_id,
                kind,
                &pending.harness_label,
                pending.requested_model.as_deref(),
                pending.requested_effort.as_deref(),
                &pending.target_summary,
                &pending.reviewer_pane_id,
                report_path,
            );
            self.deliver_or_queue_review_notification(
                pending.review_id,
                kind,
                pending.parent,
                message,
                None,
            );
        }

        let live_deliveries = std::mem::take(&mut self.deferred_review_deliveries);
        self.deferred_review_deliveries = live_deliveries
            .into_iter()
            .filter(|item| self.parse_pane_id(&item.parent.pane_id).is_some())
            .collect();
        let retry_parents = std::mem::take(&mut self.pending_review_retry_parents);
        self.pending_review_retry_parents = retry_parents
            .into_iter()
            .filter(|pane_id| self.parse_pane_id(pane_id).is_some())
            .collect();
    }

    pub(crate) fn handle_review_delivery_retry(
        &mut self,
        parent_pane_id: &str,
        agy_revision: Option<u64>,
    ) {
        self.pending_review_retry_parents.remove(parent_pane_id);
        self.flush_deferred_review_deliveries(parent_pane_id, agy_revision);
    }

    fn evict_stale_review_deliveries(&mut self, review_id: &str, kind: ReviewDeliveryKind) {
        self.deferred_review_deliveries
            .retain(|item| !(item.review_id == review_id && item.kind == kind));
    }

    fn schedule_review_delivery_retry(
        &mut self,
        parent_pane_id: String,
        delay: Duration,
        agy_revision: Option<u64>,
    ) {
        if !self
            .pending_review_retry_parents
            .insert(parent_pane_id.clone())
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.pending_review_retry_parents.remove(&parent_pane_id);
            return;
        };
        let event_tx = self.event_tx.clone();
        handle.spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx
                .send(AppEvent::RetryReviewDelivery {
                    parent_pane_id,
                    agy_revision,
                })
                .await;
        });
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

    pub(crate) fn close_completed_reviewer_tab(&mut self, reviewer_pane: crate::layout::PaneId) {
        let Some((ws_idx, tab_idx)) = self.find_tab_for_sole_pane(reviewer_pane) else {
            return;
        };
        let Some(ws) = self.state.workspaces.get(ws_idx) else {
            return;
        };
        if ws.tabs.len() <= 1 {
            return;
        }
        let Some(tab_id) = self.public_tab_id(ws_idx, tab_idx) else {
            return;
        };
        let workspace_id = self.public_workspace_id(ws_idx);
        let terminal_ids = self.state.terminal_ids_for_tab(ws_idx, tab_idx);
        let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
            return;
        };
        if !ws.close_tab(tab_idx) {
            return;
        }
        self.state.remove_plugin_pane_records([reviewer_pane]);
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
    }

    fn find_tab_for_sole_pane(&self, pane_id: crate::layout::PaneId) -> Option<(usize, usize)> {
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

    fn spawn_reviewer_close_on_submission_ack(
        &self,
        completion: std::sync::mpsc::Receiver<std::io::Result<()>>,
        reviewer_panes: Vec<crate::layout::PaneId>,
    ) {
        if reviewer_panes.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        handle.spawn_blocking(move || {
            if matches!(completion.recv(), Ok(Ok(()))) {
                for pane_id in reviewer_panes {
                    let _ = event_tx.blocking_send(AppEvent::CloseCompletedReviewerTab { pane_id });
                }
            } else {
                tracing::warn!(
                    ?reviewer_panes,
                    "review submission not acknowledged, leaving reviewers open"
                );
            }
        });
    }

    fn review_parent(&self, id: &str) -> Option<ReviewParent> {
        let (ws, pane) = self.parse_pane_id(id)?;
        let terminal_id = self.state.workspaces[ws].terminal_id(pane)?;
        let terminal = self.state.terminals.get(terminal_id)?;
        let process = self
            .lookup_runtime_sender(ws, pane)
            .and_then(|runtime| parent_process(terminal, runtime));
        let agent = terminal
            .effective_known_agent()
            .or_else(|| process.map(|(agent, _)| agent))?;
        let pid = process
            .filter(|(live, _)| *live == agent)
            .map(|(_, pid)| pid);
        let session = terminal
            .persisted_agent_session
            .as_ref()
            .filter(|s| crate::detect::parse_agent_label(&s.agent) == Some(agent))
            .map(|s| s.session_ref.clone());
        if pid.is_none() && session.is_none() {
            tracing::warn!(
                parent_pane_id = id,
                "cannot identify review author, leaving reviewer open"
            );
            return None;
        }
        Some(ReviewParent {
            pane_id: id.to_owned(),
            terminal_id: terminal_id.clone(),
            agent,
            pid,
            session,
        })
    }

    fn deliver_or_queue_review_notification(
        &mut self,
        review_id: String,
        kind: ReviewDeliveryKind,
        parent: ReviewParent,
        message: String,
        close_reviewer_pane: Option<PaneId>,
    ) {
        if kind.is_terminal() {
            self.deferred_review_deliveries
                .retain(|item| item.review_id != review_id || item.kind.is_terminal());
        }
        let id = parent.pane_id.clone();
        self.deferred_review_deliveries.push(PendingReviewDelivery {
            review_id,
            kind,
            parent,
            message,
            retries: 0,
            close_reviewer_pane,
        });
        self.flush_deferred_review_deliveries(&id, None);
    }

    fn flush_deferred_review_deliveries(&mut self, id: &str, agy_revision: Option<u64>) {
        if !self
            .deferred_review_deliveries
            .iter()
            .any(|item| item.parent.pane_id == id)
        {
            return;
        }
        let Some((ws, pane)) = self.parse_pane_id(id) else {
            self.deferred_review_deliveries
                .retain(|item| item.parent.pane_id != id);
            return;
        };
        let Some(terminal) = self.state.workspaces[ws]
            .terminal_id(pane)
            .and_then(|tid| self.state.terminals.get(tid))
        else {
            self.deferred_review_deliveries
                .retain(|item| item.parent.pane_id != id);
            return;
        };
        let agent = terminal.effective_known_agent();
        let session = terminal
            .persisted_agent_session
            .as_ref()
            .map(|s| &s.session_ref);
        self.deferred_review_deliveries.retain(|item| {
            let parent = &item.parent;
            parent.pane_id != id
                || (parent.terminal_id == terminal.id
                    && agent.is_none_or(|agent| agent == parent.agent)
                    && parent
                        .session
                        .as_ref()
                        .zip(session)
                        .is_none_or(|(old, current)| old == current))
        });
        if !self
            .deferred_review_deliveries
            .iter()
            .any(|item| item.parent.pane_id == id)
        {
            return;
        }

        // Agy can leave OSC 7501 at Working or Blocked after drawing a
        // fresh idle prompt. A timer alone never authorizes input. Require
        // the same quiescent PTY revision across a full readiness interval,
        // visible idle evidence, and the usual live process/session checks.
        let runtime = self
            .state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws, pane);
        let candidate = if agent == Some(Agent::Antigravity)
            && matches!(terminal.state, AgentState::Working | AgentState::Blocked)
            && terminal.hook_authority.is_none()
            && !terminal.managed_agent_launch_pending()
        {
            runtime
                .map(TerminalRuntime::content_seq)
                .filter(|seq| seq.is_multiple_of(2))
        } else {
            None
        };
        let target = agent
            .filter(|_| !terminal.managed_agent_launch_pending())
            .and_then(|expected| {
                let runtime = runtime?;
                if terminal.state != AgentState::Idle {
                    let revision = candidate.filter(|_| candidate == agy_revision)?;
                    if runtime.synchronized_output_active() {
                        return None;
                    }
                    let detection = crate::detect::detect_agent_with_osc(
                        Some(expected),
                        &runtime.detection_text(),
                        &runtime.agent_osc_title(),
                        &runtime.agent_osc_progress(),
                    );
                    if !confirmed_review_prompt(detection, revision, runtime.content_seq()) {
                        return None;
                    }
                }
                if !super::handoff_prompt::ready(runtime, expected) {
                    return None;
                }
                let (live, pid) = parent_process(terminal, runtime)?;
                (live == expected).then_some((runtime, live, pid))
            });
        let Some((runtime, live, pid)) = target else {
            self.schedule_review_delivery_retry(id.to_owned(), REVIEW_RECHECK_DELAY, candidate);
            return;
        };
        // Missing session evidence is distinct from a confirmed change.
        // Leave those items queued until the session is known again.
        let mut ready: Vec<_> = self
            .deferred_review_deliveries
            .extract_if(.., |item| {
                item.parent.pane_id == id && (session.is_some() || item.parent.session.is_none())
            })
            .collect();
        ready.retain(|item| item.parent.pid.is_none_or(|expected| expected == pid));
        if !ready.is_empty() {
            let combined = ready
                .iter()
                .map(|item| item.message.as_str())
                .collect::<Vec<_>>()
                .join(" ; ");
            match super::agents::queue_agent_prompt_submission(runtime, Some(live), &combined, None)
            {
                Ok(completion) => {
                    let close_panes = ready
                        .into_iter()
                        .filter_map(|item| item.close_reviewer_pane)
                        .collect();
                    self.spawn_reviewer_close_on_submission_ack(completion, close_panes);
                }
                Err(err) => {
                    // These errors precede submission. Never replay an ambiguous
                    // failure after a write, which could duplicate the prompt.
                    let reason = err.into_message();
                    ready.retain_mut(|item| {
                        if item.retries >= MAX_DELIVERY_RETRIES {
                            tracing::warn!(
                                parent_pane_id = id,
                                review_id = %item.review_id,
                                %reason,
                                "review submission retries exhausted, leaving reviewer open"
                            );
                            return false;
                        }
                        item.retries += 1;
                        true
                    });
                    if !ready.is_empty() {
                        self.deferred_review_deliveries.extend(ready);
                        self.schedule_review_delivery_retry(
                            id.to_owned(),
                            REVIEW_DELIVERY_RETRY_DELAY,
                            None,
                        );
                        return;
                    }
                }
            }
        }
        if self
            .deferred_review_deliveries
            .iter()
            .any(|item| item.parent.pane_id == id)
        {
            self.schedule_review_delivery_retry(id.to_owned(), REVIEW_RECHECK_DELAY, None);
        }
    }
}

fn review_reports_dir() -> PathBuf {
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/herdr-reviews-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("herdr-reviews")
    }
}

#[cfg(unix)]
fn validate_review_reports_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "review reports path must be a real directory",
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "review reports directory is owned by another user",
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_review_reports_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        match std::fs::symlink_metadata(dir) {
            Ok(_) => validate_review_reports_dir(dir),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(dir)?;
                validate_review_reports_dir(dir)
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn max_existing_review_seq(dir: &Path) -> u64 {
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
            let number = name.strip_prefix("review-")?.strip_suffix(".md")?;
            let parsed = number.parse::<u64>().ok()?;
            (parsed < u64::MAX).then_some(parsed)
        })
        .max()
        .unwrap_or(0)
}

fn allocate_review_report(dir: &Path, next_seq: &mut u64) -> std::io::Result<(String, PathBuf)> {
    ensure_review_reports_dir(dir)?;
    let mut seq = (*next_seq).max(1);
    if seq == 1 {
        seq = max_existing_review_seq(dir).saturating_add(1).max(1);
    }
    let mut wrapped = false;
    loop {
        let review_id = format!("review-{seq}");
        let path = dir.join(format!("{review_id}.md"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {
                *next_seq = seq.saturating_add(1);
                return Ok((review_id, path));
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if let Some(next) = seq.checked_add(1) {
                    seq = next;
                } else if !wrapped {
                    wrapped = true;
                    seq = 1;
                } else {
                    return Err(std::io::Error::other(
                        "exhausted review report sequence numbers",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn open_regular_report_file(path: &Path) -> Option<(std::fs::File, u64)> {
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

fn inspect_report_file(path: &Path) -> ReportFileState {
    let Some((mut file, file_len)) = open_regular_report_file(path) else {
        return ReportFileState::Empty;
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
            Err(_) => return ReportFileState::Empty,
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
                    return ReportFileState::Empty;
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
                    return ReportFileState::Empty;
                }
                carry[..tail.len()].copy_from_slice(tail);
                carry_len = tail.len();
            }
        }
    }

    if reached_eof {
        if carry_len > 0 || !saw_non_whitespace {
            ReportFileState::Empty
        } else {
            ReportFileState::HasText
        }
    } else if saw_non_whitespace {
        ReportFileState::HasText
    } else if file_len > total_read {
        ReportFileState::Inconclusive
    } else {
        ReportFileState::Empty
    }
}

fn remove_empty_placeholder(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_file() && meta.len() == 0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn format_review_status_message(
    review_id: &str,
    kind: ReviewDeliveryKind,
    harness: &str,
    model: Option<&str>,
    effort: Option<&str>,
    target_summary: &str,
    reviewer_pane_id: &str,
    report_path: Option<&Path>,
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
    let status = match kind {
        ReviewDeliveryKind::Finished => "finished",
        ReviewDeliveryKind::Blocked => "blocked",
        ReviewDeliveryKind::IdleWithoutReport => "idle without report",
        ReviewDeliveryKind::ExitedWithPartialReport => "exited with partial report",
        ReviewDeliveryKind::ExitedWithoutReport => "exited without report",
        ReviewDeliveryKind::ClosedWithPartialReport => "closed with partial report",
        ReviewDeliveryKind::ClosedWithoutReport => "closed without report",
    };
    match report_path {
        Some(path) => format!(
            "[{review_id}] {status} ({reviewer} · {target_summary} · pane {reviewer_pane_id}): {}",
            path.display()
        ),
        None => format!(
            "[{review_id}] {status} ({reviewer} · {target_summary} · pane {reviewer_pane_id})"
        ),
    }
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
        ReviewTarget::Bet {
            cl: None,
            shelved: true,
        } => Err("shelved review requires a changelist"),
        ReviewTarget::Direct { scope: Some(scope) } if !single_line(scope) => {
            Err("review scope must be a nonempty single line")
        }
        ReviewTarget::Uncommitted | ReviewTarget::Bet { .. } | ReviewTarget::Direct { .. } => {
            Ok(())
        }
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
        ReviewTarget::Bet { cl, shelved } => {
            let name = Path::new(&params.worktree)
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .ok_or("missing BET worktree name")?;
            let change = match cl {
                Some(n) if *shelved => format!("shelved CL {n}"),
                Some(n) => format!("CL {n}"),
                None => "all opened files".to_string(),
            };
            (
                "BET",
                format!("BET Perforce worktree `{name}`, {change} only"),
                format!("BET {name} · {change}"),
            )
        }
        ReviewTarget::Direct { scope } => (
            "direct",
            format!(
                "direct review of {}",
                scope
                    .as_deref()
                    .unwrap_or("the artifacts specified in the intent")
            ),
            format!("direct · {}", params.worktree),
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
    match &params.target {
        ReviewTarget::Bet { .. } => prompt.push_str(
            "**Mode:** bet\nInspect only the specified Perforce target in place. \
             Never sync, edit, shelve, land, submit or remove work.\n",
        ),
        ReviewTarget::Direct { .. } => prompt.push_str(
            "**Mode:** direct\nUse read-only checks on the stated local or remote scope. \
             No Git diff is assumed.\n",
        ),
        _ => {}
    }
    if let Some(env) = params.env.as_deref().map(str::trim) {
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
        }
        Agent::Claude => {
            // Bypassed permissions already allow writing the report. Passing its
            // directory with `--add-dir` makes Claude ask to trust it every time.
            argv.push("--dangerously-skip-permissions".into());
            argv.extend([
                "--settings".into(),
                "{\"skipDangerousModePermissionPrompt\":true}".into(),
            ]);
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
        // Terminate option parsing so no flag can swallow the positional prompt.
        argv.push("--".into());
        argv.push(prompt);
    }
    let label = match &params.target {
        ReviewTarget::Bet { cl: Some(n), .. } => format!("Review · BET CL {n}"),
        ReviewTarget::Bet { .. } | ReviewTarget::Direct { .. } => {
            format!("Review · {scope} · {review_id}")
        }
        _ => format!("Review · {scope}"),
    };
    Ok((label, target_plain, argv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Mode;
    use crate::config::Config;
    use crate::workspace::Workspace;

    fn unique_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "herdr-review-{label}-{}-{}",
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
        app.state.workspaces = vec![Workspace::test_new("review-test")];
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
            parent_terminal.detected_agent = Some(Agent::Antigravity);
            parent_terminal.state = AgentState::Idle;
        }
        let (runtime, parent_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80,
                24,
                0,
                "─────\r\n> \r\n─────".as_bytes(),
                16,
            );
        app.terminal_runtimes.insert(parent_tid.clone(), runtime);
        (app, parent_pane, parent_public_id, parent_tid, parent_rx)
    }

    async fn recv_submitted(rx: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>) -> String {
        let text = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("submission text should arrive before timeout")
            .expect("submission text should reach parent runtime");
        let enter = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("submission enter should arrive before timeout")
            .expect("submission enter should reach parent runtime");
        assert_eq!(enter, bytes::Bytes::from_static(b"\r"));
        String::from_utf8(text.to_vec()).unwrap()
    }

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
            model: Some("  chosen-model  ".into()),
            effort: Some(" high ".into()),
            env: Some(" uv run ".into()),
            intent: vec!["Improve caching".into(), "Keep the API stable".into()],
            keep_open: false,
        };
        let report_path = Path::new("/tmp/herdr-reviews-501/review-1.md");
        let expected = "\n\n**Review ID:** `review-1`\n**Target:** `/work trees/feature`, branch `feature` vs `master`\n**Report file:** `/tmp/herdr-reviews-501/review-1.md`\n**Env:** uv run\n\n**Intent & Constraints:**\n- Improve caching\n- Keep the API stable\n";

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
                "--model=chosen-model",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--",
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
                "--model=chosen-model",
                "--effort=high",
                "--",
                &format!("/nstack:review{expected}"),
            ]
        );

        // When model and effort are omitted, `--` still separates the flags from the prompt.
        let mut bare_claude = params.clone();
        bare_claude.model = None;
        bare_claude.effort = None;
        let (_, _, claude_default) =
            review_launch(Agent::Claude, &bare_claude, "review-1", report_path).unwrap();
        assert_eq!(
            claude_default[claude_default.len() - 3..claude_default.len() - 1],
            ["{\"skipDangerousModePermissionPrompt\":true}", "--"]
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
                "/tmp/herdr-reviews-501",
                "--model=chosen-model",
                "--effort=high",
                &format!("--prompt-interactive=/nstack:review{expected}"),
            ]
        );

        // Exact Git refs (including valid trailing Unicode characters like U+00A0) are preserved.
        let mut nbsp_branch = params.clone();
        nbsp_branch.target = ReviewTarget::Branch {
            branch: "feature\u{00a0}".into(),
            base: "main\u{00a0}".into(),
        };
        let (_, target_plain, argv) =
            review_launch(Agent::Codex, &nbsp_branch, "review-1", report_path).unwrap();
        assert_eq!(target_plain, "branch feature\u{00a0} vs main\u{00a0}");
        assert!(argv
            .last()
            .unwrap()
            .contains("branch `feature\u{00a0}` vs `main\u{00a0}`"));

        params.target = ReviewTarget::Commit {
            commit: "2a23c11".into(),
        };
        params.env = None;
        let (_, target_plain, commit) =
            review_launch(Agent::Codex, &params, "review-2", report_path).unwrap();
        assert_eq!(target_plain, "commit 2a23c11");
        assert!(commit
            .last()
            .unwrap()
            .contains("commit `2a23c11`\n**Report file:**"));
        assert!(!commit.last().unwrap().contains("**Env:**"));

        params.target = ReviewTarget::Uncommitted;
        let (label, target_plain, uncommitted) =
            review_launch(Agent::Codex, &params, "review-3", report_path).unwrap();
        assert_eq!(label, "Review · uncommitted");
        assert_eq!(target_plain, "uncommitted changes");
        assert!(uncommitted.last().unwrap().contains("uncommitted changes"));

        params.worktree = "/data/bet/worktrees/feature/BET".into();
        for (cl, shelved, expected) in [
            (None, false, "all opened files"),
            (std::num::NonZeroU32::new(4321), false, "CL 4321"),
            (std::num::NonZeroU32::new(4321), true, "shelved CL 4321"),
        ] {
            params.target = ReviewTarget::Bet { cl, shelved };
            let (_, summary, argv) =
                review_launch(Agent::Claude, &params, "review-4", report_path).unwrap();
            assert_eq!(summary, format!("BET feature · {expected}"));
            let prompt = argv.last().unwrap();
            assert!(prompt.contains("**Mode:** bet"));
            assert!(prompt.contains(&format!("worktree `feature`, {expected} only")));
            assert!(prompt.contains("**Report file:**"));
        }
        params.target = ReviewTarget::Bet {
            cl: None,
            shelved: true,
        };
        assert!(validate_review_params(&params).is_err());
        params.target = ReviewTarget::Direct {
            scope: Some("worker config on host B".into()),
        };
        let (_, summary, argv) =
            review_launch(Agent::Antigravity, &params, "review-5", report_path).unwrap();
        assert!(summary.starts_with("direct · "));
        let prompt = argv.last().unwrap();
        assert!(prompt.contains("**Mode:** direct"));
        assert!(prompt.contains("worker config on host B"));
        assert!(!prompt.contains("uncommitted changes"));
        params.target = ReviewTarget::Direct {
            scope: Some("line\nline".into()),
        };
        assert!(validate_review_params(&params).is_err());
        params.target = ReviewTarget::Uncommitted;

        params.intent[0].push_str("\n**Ask:**");
        assert!(review_launch(Agent::Codex, &params, "review-4", report_path).is_err());
    }

    #[test]
    fn fuzz_validate_and_launch_adversarial_inputs() {
        let report_path = Path::new("/tmp/herdr-reviews-501/review-1.md");

        let bad_strings = [
            "",
            "   ",
            "\t",
            "line1\nline2",
            "line1\rline2",
            "nul\0byte",
            "ansi\x1b[31mred",
            "bell\x07",
        ];
        for bad in bad_strings {
            let base_params = AgentHandoffReviewParams {
                parent_pane_id: Some("w1:p1".into()),
                workspace_id: "w1".into(),
                worktree: "/tmp/wt".into(),
                target: ReviewTarget::Uncommitted,
                kind: "codex".into(),
                model: None,
                effort: None,
                env: None,
                intent: vec!["Intent one".into(), "Intent two".into()],
                keep_open: false,
            };

            let mut p = base_params.clone();
            p.worktree = bad.into();
            assert!(validate_review_params(&p).is_err(), "worktree={bad:?}");

            let mut p = base_params.clone();
            p.model = Some(bad.into());
            assert!(validate_review_params(&p).is_err(), "model={bad:?}");

            let mut p = base_params.clone();
            p.effort = Some(bad.into());
            assert!(validate_review_params(&p).is_err(), "effort={bad:?}");

            let mut p = base_params.clone();
            p.env = Some(bad.into());
            assert!(validate_review_params(&p).is_err(), "env={bad:?}");

            let mut p = base_params.clone();
            p.intent[1] = bad.into();
            assert!(validate_review_params(&p).is_err(), "intent={bad:?}");

            let mut p = base_params.clone();
            p.target = ReviewTarget::Branch {
                branch: bad.into(),
                base: "main".into(),
            };
            assert!(validate_review_params(&p).is_err(), "branch={bad:?}");

            let mut p = base_params.clone();
            p.target = ReviewTarget::Commit { commit: bad.into() };
            assert!(validate_review_params(&p).is_err(), "commit={bad:?}");
        }

        for count in 0..=7 {
            let p = AgentHandoffReviewParams {
                parent_pane_id: None,
                workspace_id: "w1".into(),
                worktree: "/tmp/wt".into(),
                target: ReviewTarget::Uncommitted,
                kind: "codex".into(),
                model: None,
                effort: None,
                env: None,
                intent: (0..count).map(|i| format!("intent {i}")).collect(),
                keep_open: false,
            };
            assert_eq!(
                validate_review_params(&p).is_ok(),
                (2..=5).contains(&count),
                "count={count}"
            );
        }

        let weird_values = [
            "/tmp/has \"quotes\" and \\backslash\\ and 'single'",
            "/tmp/$(whoami); rm -rf /; `id`",
            "/tmp/unicode-日本語-🚀-dir",
            "/tmp/.worktrees/a.b.c/d..e",
        ];
        for worktree in weird_values {
            let p = AgentHandoffReviewParams {
                parent_pane_id: Some("w1:p1".into()),
                workspace_id: "w1".into(),
                worktree: worktree.into(),
                target: ReviewTarget::Branch {
                    branch: "feat/$(echo pwned)".into(),
                    base: "origin/main".into(),
                },
                kind: "codex".into(),
                model: Some("--weird-model".into()),
                effort: Some("high\"quote".into()),
                env: Some("uv run -- 'foo bar'".into()),
                intent: vec![
                    "Fix `backticks` and $vars".into(),
                    "Keep \"quotes\" & 'apostrophes'".into(),
                ],
                keep_open: false,
            };
            for kind in [Agent::Codex, Agent::Claude, Agent::Antigravity] {
                let (label, target_plain, argv) =
                    review_launch(kind, &p, "review-99", report_path).unwrap();
                assert!(!label.contains('\n'));
                assert!(!target_plain.contains('\n'));
                assert!(argv.iter().any(|arg| arg == "--model=--weird-model"));
                if kind == Agent::Codex {
                    assert!(
                        !argv.iter().any(|arg| arg.starts_with("projects.")),
                        "codex must not pass worktree via -c projects.*: {argv:?}"
                    );
                    let effort_arg = argv
                        .iter()
                        .find(|arg| arg.starts_with("model_reasoning_effort="))
                        .expect("codex effort override present");
                    let parsed_effort: toml::Value = toml::from_str(effort_arg)
                        .unwrap_or_else(|err| panic!("invalid TOML {effort_arg}: {err}"));
                    assert_eq!(
                        parsed_effort["model_reasoning_effort"],
                        "high\"quote".into()
                    );
                }
            }
        }
    }

    #[test]
    fn allocate_and_inspect_report_files_handle_edge_cases_safely() {
        let dir = unique_temp_dir("alloc");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("review-1.md"), "existing").unwrap();
        std::fs::write(dir.join("review-500.md"), "existing").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignore me").unwrap();
        // A directory named `review-<u64::MAX>.md` must NOT exhaust sequence numbers.
        std::fs::create_dir(dir.join(format!("review-{}.md", u64::MAX))).unwrap();

        let mut next_seq = 1;
        let (id1, path1) = allocate_review_report(&dir, &mut next_seq).unwrap();
        assert_eq!(id1, "review-501");
        assert_eq!(path1, dir.join("review-501.md"));
        assert_eq!(next_seq, 502);
        assert_eq!(inspect_report_file(&path1), ReportFileState::Empty);

        // ASCII whitespace, Unicode whitespace (NBSP), and invalid UTF-8 are not finished reports.
        std::fs::write(&path1, "   \n\t  \r\n").unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::Empty);
        std::fs::write(&path1, "\u{00a0}\n").unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::Empty);
        std::fs::write(&path1, [0xffu8, 0xfe, 0x00]).unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::Empty);

        // Invalid UTF-8 in chunk 2 must be rejected consistently with invalid UTF-8 in chunk 1.
        let mut invalid_chunk2 = vec![b'a'; REPORT_READ_CHUNK_BYTES];
        invalid_chunk2.push(0xff);
        std::fs::write(&path1, &invalid_chunk2).unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::Empty);

        // Non-empty files must NEVER be deleted by remove_empty_placeholder even when inconclusive.
        remove_empty_placeholder(&path1);
        assert!(path1.exists(), "non-empty file must never be deleted");

        // Large leading whitespace (>64 KiB) followed by report text is detected and preserved.
        let mut padded = "\n".repeat(65 * 1024);
        padded.push_str("No findings.\n");
        std::fs::write(&path1, &padded).unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::HasText);

        // Multi-byte UTF-8 split right across an 8 KiB chunk boundary is handled cleanly.
        let mut split_utf8 = " ".repeat(REPORT_READ_CHUNK_BYTES - 1);
        split_utf8.push('🚀');
        std::fs::write(&path1, &split_utf8).unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::HasText);

        // Whitespace exceeding MAX_REPORT_SCAN_BYTES with unread bytes is Inconclusive (NOT HasText).
        let massive_spaces = " ".repeat(MAX_REPORT_SCAN_BYTES as usize + 1);
        std::fs::write(&path1, &massive_spaces).unwrap();
        assert_eq!(inspect_report_file(&path1), ReportFileState::Inconclusive);

        // Directory at report path must never count as content.
        assert_eq!(inspect_report_file(&dir), ReportFileState::Empty);

        // FIFO at report path must NOT block on inspect.
        #[cfg(unix)]
        {
            let fifo = dir.join("review-fifo.md");
            let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            let started = std::time::Instant::now();
            assert_eq!(inspect_report_file(&fifo), ReportFileState::Empty);
            assert!(started.elapsed() < Duration::from_millis(100));
            remove_empty_placeholder(&fifo);
            assert!(fifo.exists(), "special file must not be unlinked");
            let _ = std::fs::remove_file(&fifo);
        }

        // Regular file blocking reports dir fails cleanly.
        let blocking_file = unique_temp_dir("blocking-file");
        std::fs::write(&blocking_file, "not a dir").unwrap();
        let mut seq = 1;
        assert!(allocate_review_report(&blocking_file, &mut seq).is_err());
        let _ = std::fs::remove_file(&blocking_file);

        // Symlink at reports dir fails cleanly without modifying target permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let target = unique_temp_dir("symlink-target");
            let link = unique_temp_dir("symlink-dir");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let mut seq = 1;
            let err = allocate_review_report(&link, &mut seq).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o755,
                "symlink target permissions must not be mutated"
            );
            let _ = std::fs::remove_file(&link);
            let _ = std::fs::remove_dir_all(&target);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn completion_message_formats_all_lifecycle_states() {
        assert_eq!(
            format_review_status_message(
                "review-1",
                ReviewDeliveryKind::Finished,
                "codex",
                Some("gpt-6.2-sol"),
                Some("xhigh"),
                "branch feat/ttl-cache vs main",
                "w3:p2",
                Some(Path::new("/tmp/herdr-reviews-501/review-1.md")),
            ),
            "[review-1] finished (codex / gpt-6.2-sol xhigh · branch feat/ttl-cache vs main · pane w3:p2): /tmp/herdr-reviews-501/review-1.md"
        );
        assert_eq!(
            format_review_status_message(
                "review-2",
                ReviewDeliveryKind::Blocked,
                "claude",
                None,
                None,
                "uncommitted changes",
                "w1:p4",
                None,
            ),
            "[review-2] blocked (claude · uncommitted changes · pane w1:p4)"
        );
        assert_eq!(
            format_review_status_message(
                "review-3",
                ReviewDeliveryKind::ExitedWithoutReport,
                "agy",
                Some("neon"),
                Some("high"),
                "commit abc1234",
                "w1:p5",
                None,
            ),
            "[review-3] exited without report (agy / neon high · commit abc1234 · pane w1:p5)"
        );
    }

    #[tokio::test]
    async fn clearing_reported_status_does_not_end_a_review() {
        use crate::detect::ProgramStatus;

        let dir = unique_temp_dir("status-clear");
        let mut next_seq = 1;
        let (id, path) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (mut app, parent_pane, parent_public_id, parent_tid, _parent_rx) =
            test_app_with_parent_runtime();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;
        let reviewer = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        app.pending_review_reports.insert(
            reviewer,
            PendingReviewReport {
                review_id: id,
                parent: app.review_parent(&parent_public_id).unwrap(),
                reviewer_pane_id: "w1:p2".into(),
                harness_label: "claude".into(),
                requested_model: None,
                requested_effort: None,
                target_summary: "uncommitted changes".into(),
                report_path: path.clone(),
                keep_open: false,
                notified_blocked: false,
                notified_idle_without_report: false,
                idle_check: None,
            },
        );
        let report = |app: &mut App, pane_id, state: Option<AgentState>| {
            app.handle_internal_event(AppEvent::ProgramStatusChanged {
                pane_id,
                status: state.map(|state| ProgramStatus {
                    state,
                    agent: Some(Agent::Claude),
                }),
                observed_at: std::time::Instant::now(),
            });
        };

        // Claude Code clears its status when a trust prompt is accepted.
        report(&mut app, reviewer, Some(AgentState::Blocked));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        report(&mut app, reviewer, None);
        assert!(app.pending_review_reports.contains_key(&reviewer));
        assert!(path.exists());
        assert!(app.deferred_review_deliveries.is_empty());
        report(&mut app, reviewer, Some(AgentState::Idle));
        report(&mut app, reviewer, Some(AgentState::Working));
        assert!(app.deferred_review_deliveries.is_empty());

        std::fs::write(&path, "No findings.\n").unwrap();
        report(&mut app, reviewer, Some(AgentState::Idle));
        assert!(!app.pending_review_reports.contains_key(&reviewer));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::Finished
        );

        // An author that clears its status may have quit, so the next agent in its
        // pane must not receive this message.
        report(&mut app, parent_pane, Some(AgentState::Blocked));
        report(&mut app, parent_pane, None);
        assert!(app.deferred_review_deliveries.is_empty());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reviewer_exit_after_clearing_status_is_still_reported() {
        let dir = unique_temp_dir("clear-then-exit");
        let mut next_seq = 1;
        let (id, path) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (mut app, _parent_pane, parent_public_id, parent_tid, _parent_rx) =
            test_app_with_parent_runtime();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;
        let reviewer = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        app.pending_review_reports.insert(
            reviewer,
            PendingReviewReport {
                review_id: id,
                parent: app.review_parent(&parent_public_id).unwrap(),
                reviewer_pane_id: "w1:p2".into(),
                harness_label: "claude".into(),
                requested_model: None,
                requested_effort: None,
                target_summary: "uncommitted changes".into(),
                report_path: path.clone(),
                keep_open: false,
                notified_blocked: false,
                notified_idle_without_report: false,
                idle_check: None,
            },
        );
        for status in [Some(AgentState::Working), None] {
            app.handle_internal_event(AppEvent::ProgramStatusChanged {
                pane_id: reviewer,
                status: status.map(|state| crate::detect::ProgramStatus {
                    state,
                    agent: Some(Agent::Claude),
                }),
                observed_at: std::time::Instant::now(),
            });
        }
        assert!(app.deferred_review_deliveries.is_empty());

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: reviewer,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::ExitedWithoutReport
        );
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn review_lifecycle_handles_rearm_eviction_blocked_to_idle_early_exit_and_parallel_merge()
    {
        let dir = unique_temp_dir("lifecycle");
        let mut next_seq = 1;
        let (id1, path1) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id2, path2) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id3, path3) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id4, path4) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id5, path5) = allocate_review_report(&dir, &mut next_seq).unwrap();

        let (mut app, parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        // Start with parent Blocked so we can inspect deferral and stale-alert eviction.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Blocked;

        let r1 = crate::layout::PaneId::alloc();
        let r2 = crate::layout::PaneId::alloc();
        let r3 = crate::layout::PaneId::alloc();
        let r4 = crate::layout::PaneId::alloc();
        let r5 = crate::layout::PaneId::alloc();
        for (pane, id, path, label) in [
            (r1, id1.clone(), path1.clone(), "w1:p2"),
            (r2, id2.clone(), path2.clone(), "w1:p3"),
            (r3, id3.clone(), path3.clone(), "w1:p4"),
            (r4, id4.clone(), path4.clone(), "w1:p5"),
            (r5, id5.clone(), path5.clone(), "w1:p6"),
        ] {
            app.pending_review_reports.insert(
                pane,
                PendingReviewReport {
                    review_id: id,
                    parent: app.review_parent(&parent_public_id).unwrap(),
                    reviewer_pane_id: label.into(),
                    harness_label: "codex".into(),
                    requested_model: Some("gpt-6.2-sol".into()),
                    requested_effort: Some("xhigh".into()),
                    target_summary: "branch feat/demo vs main".into(),
                    report_path: path,
                    keep_open: false,
                    notified_blocked: false,
                    notified_idle_without_report: false,
                    idle_check: None,
                },
            );
        }

        // 1. Startup Unknown -> Idle with empty file must NOT fire any alert.
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Unknown,
            AgentState::Idle,
            false,
        ));
        assert!(app.deferred_review_deliveries.is_empty());

        // 2. r1 hits Blocked -> Working -> Blocked: first Blocked is evicted on Working,
        //    and the second distinct Blocked episode re-arms and queues a new alert!
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Working,
            AgentState::Blocked,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Blocked,
            AgentState::Working,
            false,
        ));
        assert!(app.deferred_review_deliveries.is_empty());
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Working,
            AgentState::Blocked,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::Blocked
        );

        // 3. r1 goes Blocked -> Idle without report: evicts stale Blocked and queues IdleWithoutReport.
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Blocked,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::IdleWithoutReport
        );

        // 4. r1 resumes Working -> stale IdleWithoutReport is evicted!
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        assert!(app.deferred_review_deliveries.is_empty());

        // 5. r1 writes report and finishes -> queues Finished.
        std::fs::write(&path1, "[P1] Real bug — a.py:1\n").unwrap();
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(!app.pending_review_reports.contains_key(&r1));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::Finished
        );

        // 6. r2 exits early before agent detection (PaneDied -> handle_review_pane_process_exit)
        //    -> removes 0-byte placeholder and reports ExitedWithoutReport (not ClosedWithoutReport).
        assert!(path2.exists());
        app.handle_review_pane_process_exit(r2);
        assert!(!app.pending_review_reports.contains_key(&r2));
        assert!(!path2.exists());
        assert_eq!(
            app.deferred_review_deliveries.last().unwrap().kind,
            ReviewDeliveryKind::ExitedWithoutReport
        );

        // 7. r3 writes report and exits immediately -> delivers Finished.
        std::fs::write(&path3, "No findings.\n").unwrap();
        app.handle_review_pane_state_update(&make_update(
            r3,
            AgentState::Working,
            AgentState::Idle,
            true,
        ));
        assert!(!app.pending_review_reports.contains_key(&r3));
        assert!(path3.exists());

        // 8. r4 tab is manually closed with an empty file -> ClosedWithoutReport;
        //    r5 tab is manually closed with a partial draft on disk -> ClosedWithPartialReport.
        assert!(path4.exists());
        std::fs::write(&path5, "# Draft heading\n").unwrap();
        app.prune_closed_review_state();
        assert!(!app.pending_review_reports.contains_key(&r4));
        assert!(!path4.exists());
        assert!(!app.pending_review_reports.contains_key(&r5));
        assert!(path5.exists());
        assert_eq!(app.deferred_review_deliveries.len(), 5);

        // 10. Parent becomes Idle -> all queued notifications flush as one single-line prompt.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        app.handle_review_pane_state_update(&make_update(
            parent_pane,
            AgentState::Blocked,
            AgentState::Idle,
            false,
        ));
        assert!(app.deferred_review_deliveries.is_empty());
        let delivered = recv_submitted(&mut parent_rx).await;
        assert!(!delivered.contains('\n'));
        assert!(delivered.contains("[review-1] finished"));
        assert!(delivered.contains("[review-2] exited without report"));
        assert!(delivered.contains("[review-3] finished"));
        assert!(delivered.contains("[review-4] closed without report"));
        assert!(delivered.contains("[review-5] closed with partial report"));

        // 11. Direct Idle -> Blocked transition evicts an earlier queued IdleWithoutReport alert.
        let (id6, path6) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let r6 = crate::layout::PaneId::alloc();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;
        app.pending_review_reports.insert(
            r6,
            PendingReviewReport {
                review_id: id6,
                parent: app.review_parent(&parent_public_id).unwrap(),
                reviewer_pane_id: "w1:p7".into(),
                harness_label: "codex".into(),
                requested_model: None,
                requested_effort: None,
                target_summary: "uncommitted changes".into(),
                report_path: path6,
                keep_open: false,
                notified_blocked: false,
                notified_idle_without_report: false,
                idle_check: None,
            },
        );
        app.handle_review_pane_state_update(&make_update(
            r6,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::IdleWithoutReport
        );
        app.handle_review_pane_state_update(&make_update(
            r6,
            AgentState::Idle,
            AgentState::Blocked,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].kind,
            ReviewDeliveryKind::Blocked
        );
        app.deferred_review_deliveries.clear();

        // 12. Plain shell parent (no detected agent) is never written to.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        app.state
            .terminals
            .get_mut(&parent_tid)
            .unwrap()
            .detected_agent = None;
        assert!(app.review_parent(&parent_public_id).is_none());
        assert!(parent_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scheduled_retry_event_coalesces_per_parent_and_delivers_after_queue_drains() {
        let (mut app, _parent_pane, parent_public_id, _parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        app.deferred_review_deliveries.push(PendingReviewDelivery {
            review_id: "review-7".into(),
            kind: ReviewDeliveryKind::Finished,
            parent: app.review_parent(&parent_public_id).unwrap(),
            message: "[review-7] finished (codex · uncommitted changes · pane w1:p2): /tmp/r7.md"
                .into(),
            retries: 1,
            close_reviewer_pane: None,
        });
        // Scheduling multiple retries for the same parent coalesces to a single timer.
        app.schedule_review_delivery_retry(
            parent_public_id.clone(),
            REVIEW_DELIVERY_RETRY_DELAY,
            None,
        );
        app.schedule_review_delivery_retry(
            parent_public_id.clone(),
            REVIEW_DELIVERY_RETRY_DELAY,
            None,
        );
        app.schedule_review_delivery_retry(
            parent_public_id.clone(),
            REVIEW_DELIVERY_RETRY_DELAY,
            None,
        );
        assert_eq!(app.pending_review_retry_parents.len(), 1);

        let event = tokio::time::timeout(Duration::from_secs(2), app.event_rx.recv())
            .await
            .expect("retry event should fire")
            .expect("retry event should be present");
        app.handle_internal_event_with_pane_updates(event);
        assert!(app.pending_review_retry_parents.is_empty());
        assert!(app.deferred_review_deliveries.is_empty());
        let delivered = recv_submitted(&mut parent_rx).await;
        assert_eq!(
            delivered,
            "[review-7] finished (codex · uncommitted changes · pane w1:p2): /tmp/r7.md"
        );
        // No duplicate retry events should arrive.
        assert!(
            tokio::time::timeout(Duration::from_millis(400), app.event_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn copilot_full_queue_on_focus_write_schedules_retry() {
        let (mut app, _parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();
        {
            let parent_terminal = app.state.terminals.get_mut(&parent_tid).unwrap();
            parent_terminal.detected_agent = Some(Agent::GithubCopilot);
            parent_terminal.state = AgentState::Idle;
        }
        // Replace runtime with a 1-slot channel and saturate it so focus write hits TrySendError::Full.
        let (runtime, mut tiny_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80, 24, 0, b"", 1,
            );
        runtime
            .try_send_bytes(bytes::Bytes::from_static(b"\x1b[I"))
            .unwrap();
        app.terminal_runtimes.insert(parent_tid, runtime);
        let _ = &mut parent_rx;

        app.deliver_or_queue_review_notification(
            "review-11".into(),
            ReviewDeliveryKind::Finished,
            app.review_parent(&parent_public_id).unwrap(),
            "[review-11] finished (codex · uncommitted changes · pane w1:p2): /tmp/r11.md".into(),
            None,
        );
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(app.deferred_review_deliveries[0].retries, 1);
        assert!(app.pending_review_retry_parents.contains(&parent_public_id));
        let _ = tiny_rx.try_recv();
    }

    #[tokio::test]
    async fn auto_close_waits_for_submission_ack_and_handles_inconclusive_and_early_draft_exit() {
        let dir = unique_temp_dir("auto-close");
        let mut next_seq = 1;
        let (id1, path1) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id2, path2) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id3, path3) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id4, path4) = allocate_review_report(&dir, &mut next_seq).unwrap();
        let (id5, path5) = allocate_review_report(&dir, &mut next_seq).unwrap();

        let (mut app, parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let tab1 = app.state.workspaces[0].test_add_tab(Some("Review · auto"));
        let tab2 = app.state.workspaces[0].test_add_tab(Some("Review · keep"));
        let tab3 = app.state.workspaces[0].test_add_tab(Some("Review · deferred-release"));
        let tab4 = app.state.workspaces[0].test_add_tab(Some("Review · inconclusive"));
        let tab5 = app.state.workspaces[0].test_add_tab(Some("Review · early-draft-exit"));
        app.state.ensure_test_terminals();

        let r1 = app.state.workspaces[0].tabs[tab1].root_pane;
        let r2 = app.state.workspaces[0].tabs[tab2].root_pane;
        let r3 = app.state.workspaces[0].tabs[tab3].root_pane;
        let r4 = app.state.workspaces[0].tabs[tab4].root_pane;
        let r5 = app.state.workspaces[0].tabs[tab5].root_pane;

        for (pane, id, path, keep_open, label) in [
            (r1, id1, path1.clone(), false, "w1:p2"),
            (r2, id2, path2.clone(), true, "w1:p3"),
            (r3, id3, path3.clone(), false, "w1:p4"),
            (r4, id4, path4.clone(), false, "w1:p5"),
            (r5, id5, path5.clone(), false, "w1:p6"),
        ] {
            app.pending_review_reports.insert(
                pane,
                PendingReviewReport {
                    review_id: id,
                    parent: app.review_parent(&parent_public_id).unwrap(),
                    reviewer_pane_id: label.into(),
                    harness_label: "codex".into(),
                    requested_model: Some("gpt-6.2-sol".into()),
                    requested_effort: Some("xhigh".into()),
                    target_summary: "branch feat/demo vs main".into(),
                    report_path: path,
                    keep_open,
                    notified_blocked: false,
                    notified_idle_without_report: false,
                    idle_check: None,
                },
            );
        }

        // 1. Finished reviewer with keep_open=false stays open until parent PTY acks Enter,
        //    then closes cleanly when CloseCompletedReviewerTab is handled.
        std::fs::write(&path1, "No findings.\n").unwrap();
        app.handle_review_pane_state_update(&make_update(
            r1,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(
            app.find_pane(r1).is_some(),
            "reviewer must remain open until parent PTY acknowledges submission"
        );
        let msg = recv_submitted(&mut parent_rx).await;
        assert!(msg.contains("[review-1] finished"));
        let close_ev = tokio::time::timeout(Duration::from_secs(2), app.event_rx.recv())
            .await
            .expect("close event should arrive after PTY ack")
            .expect("close event should be present");
        app.handle_internal_event_with_pane_updates(close_ev);
        assert!(
            app.find_pane(r1).is_none(),
            "reviewer tab should close after submission ack"
        );

        // 2. Finished reviewer with keep_open=true delivers notification and stays open.
        std::fs::write(&path2, "No findings.\n").unwrap();
        app.handle_review_pane_state_update(&make_update(
            r2,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let msg2 = recv_submitted(&mut parent_rx).await;
        assert!(msg2.contains("[review-2] finished"));
        assert!(
            tokio::time::timeout(Duration::from_millis(350), app.event_rx.recv())
                .await
                .is_err()
        );
        assert!(app.find_pane(r2).is_some());

        // 3. Inconclusive (>1 MiB whitespace) file must NOT mark finished or close the reviewer.
        std::fs::write(&path4, " ".repeat(MAX_REPORT_SCAN_BYTES as usize + 1)).unwrap();
        app.handle_review_pane_state_update(&make_update(
            r4,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(app.pending_review_reports.contains_key(&r4));
        assert!(app.find_pane(r4).is_some());
        let msg4 = recv_submitted(&mut parent_rx).await;
        assert!(msg4.contains("[review-4] idle without report"));

        // 4. Early undetected PaneDied with draft reports ExitedWithPartialReport (not Finished).
        std::fs::write(&path5, "# Draft\n").unwrap();
        app.handle_review_pane_process_exit(r5);
        let msg5 = recv_submitted(&mut parent_rx).await;
        assert!(msg5.contains("[review-5] exited with partial report"));
        assert!(msg5.contains(&path5.display().to_string()));

        // 5. If parent is Working when r3 finishes and then parent is released before delivery,
        //    r3's tab must remain open so the report is not silently lost.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;
        std::fs::write(&path3, "No findings.\n").unwrap();
        app.handle_review_pane_state_update(&make_update(
            r3,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(app.find_pane(r3).is_some());
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        app.handle_review_pane_state_update(&make_update(
            parent_pane,
            AgentState::Working,
            AgentState::Idle,
            true,
        ));
        assert!(app.deferred_review_deliveries.is_empty());
        assert!(
            app.find_pane(r3).is_some(),
            "reviewer tab must stay open if parent released before delivery"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_prompt_requires_an_explicit_idle_signal_and_an_unchanged_pty() {
        use crate::detect::AgentDetection;
        let idle = AgentDetection {
            state: AgentState::Idle,
            visible_idle: true,
            visible_working: false,
            visible_blocker: false,
            skip_state_update: false,
        };
        assert!(confirmed_review_prompt(idle, 2, 2));
        assert!(!confirmed_review_prompt(idle, 2, 4));
        assert!(!confirmed_review_prompt(idle, 3, 3));
        for uncertain in [
            AgentDetection {
                visible_idle: false,
                ..idle
            },
            AgentDetection {
                skip_state_update: true,
                ..idle
            },
            AgentDetection {
                visible_blocker: true,
                ..idle
            },
            AgentDetection {
                visible_working: true,
                ..idle
            },
            AgentDetection {
                state: AgentState::Blocked,
                ..idle
            },
            AgentDetection {
                state: AgentState::Working,
                ..idle
            },
        ] {
            assert!(!confirmed_review_prompt(uncertain, 2, 2));
        }
    }

    fn callback_fixture(app: &mut App, parent: &str) -> (crate::layout::PaneId, PathBuf) {
        let tab = app.state.workspaces[0].test_add_tab(Some("Review"));
        app.state.ensure_test_terminals();
        let reviewer = app.state.workspaces[0].tabs[tab].root_pane;
        let dir = unique_temp_dir(&format!("callback-{}", reviewer.raw()));
        let (review_id, path) = allocate_review_report(&dir, &mut 12).unwrap();
        let tid = app.state.workspaces[0]
            .terminal_id(reviewer)
            .unwrap()
            .clone();
        let terminal = app.state.terminals.get_mut(&tid).unwrap();
        terminal.detected_agent = Some(Agent::Codex);
        terminal.state = AgentState::Idle;
        app.pending_review_reports.insert(
            reviewer,
            PendingReviewReport {
                review_id,
                parent: app.review_parent(parent).unwrap(),
                reviewer_pane_id: app.public_pane_id(0, reviewer).unwrap(),
                harness_label: "codex".into(),
                requested_model: Some("gpt-6.2-sol".into()),
                requested_effort: Some("xhigh".into()),
                target_summary: "uncommitted changes".into(),
                report_path: path.clone(),
                keep_open: false,
                notified_blocked: false,
                notified_idle_without_report: false,
                idle_check: None,
            },
        );
        (reviewer, path)
    }

    async fn next_review_event(app: &mut App) {
        let event = tokio::time::timeout(Duration::from_secs(3), app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        app.handle_internal_event_with_pane_updates(event);
    }

    #[tokio::test]
    async fn review_callback_waits_for_parent_draft_before_submitting_and_closing() {
        let (mut app, _, public, tid, mut rx) = test_app_with_parent_runtime();
        let (reviewer, path) = callback_fixture(&mut app, &public);
        app.terminal_runtimes
            .get(&tid)
            .unwrap()
            .test_process_pty_bytes(
                "\x1b[H\x1b[2J─────\r\n> unfinished\r\n─────\r\n? for shortcuts".as_bytes(),
            );
        std::fs::write(&path, "review complete").unwrap();
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        next_review_event(&mut app).await;
        assert_eq!(app.deferred_review_deliveries[0].retries, 0);
        assert!(rx.try_recv().is_err());
        assert!(app.find_pane(reviewer).is_some());

        // Clearing the draft does not change the parent's Idle state.
        app.terminal_runtimes
            .get(&tid)
            .unwrap()
            .test_process_pty_bytes(b"\x1b[2;3H\x1b[K");
        next_review_event(&mut app).await;
        assert!(recv_submitted(&mut rx)
            .await
            .starts_with("[review-12] finished"));
        next_review_event(&mut app).await;
        assert!(app.find_pane(reviewer).is_none());
        assert!(app.deferred_review_deliveries.is_empty());
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn busy_parent_rechecks_without_a_new_turn_even_after_manual_reviewer_close() {
        let (mut app, parent, public, tid, mut rx) = test_app_with_parent_runtime();
        let (reviewer, path) = callback_fixture(&mut app, &public);
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Working;
        std::fs::write(&path, "review complete").unwrap();
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        assert_eq!(
            app.deferred_review_deliveries[0].close_reviewer_pane,
            Some(reviewer)
        );
        assert!(app.pending_review_retry_parents.contains(&public));
        assert!(app.find_pane(reviewer).is_some());
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Blocked;
        next_review_event(&mut app).await;
        assert_eq!(app.deferred_review_deliveries[0].retries, 0);
        assert!(rx.try_recv().is_err());
        assert!(app.state.workspaces[0].close_tab(1));
        app.prune_closed_review_state();
        assert_eq!(app.deferred_review_deliveries.len(), 1);
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Idle;
        next_review_event(&mut app).await;
        assert!(recv_submitted(&mut rx)
            .await
            .contains("[review-12] finished"));
        assert!(app.deferred_review_deliveries.is_empty());
        assert!(app.pending_review_retry_parents.is_empty());
        next_review_event(&mut app).await;
        assert!(app.find_pane(parent).is_some());
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn late_file_finishes_once_without_another_reviewer_event() {
        let (mut app, _, public, _, mut rx) = test_app_with_parent_runtime();
        let (reviewer, path) = callback_fixture(&mut app, &public);
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        std::fs::write(&path, "review complete").unwrap();
        next_review_event(&mut app).await;
        assert!(recv_submitted(&mut rx)
            .await
            .contains("[review-12] finished"));
        assert!(!app.pending_review_reports.contains_key(&reviewer));
        next_review_event(&mut app).await;
        assert!(app.find_pane(reviewer).is_none());
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn idle_file_watcher_rearms_but_ignores_drafts_after_work_resumes() {
        let (mut app, _, public, _, mut rx) = test_app_with_parent_runtime();
        let (reviewer, path) = callback_fixture(&mut app, &public);
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        next_review_event(&mut app).await;
        assert!(recv_submitted(&mut rx)
            .await
            .contains("idle without report"));
        let tid = app.state.workspaces[0]
            .terminal_id(reviewer)
            .unwrap()
            .clone();
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Working;
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        std::fs::write(&path, "draft").unwrap();
        next_review_event(&mut app).await;
        assert!(app.pending_review_reports[&reviewer].idle_check.is_none());
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn unknown_parent_recovers_but_replacement_session_never_gets_a_prompt() {
        for replaced in [false, true] {
            let (mut app, _, public, tid, mut rx) = test_app_with_parent_runtime();
            let session = |id| crate::agent_resume::PersistedAgentSession {
                agent: "agy".into(),
                source: "herdr:antigravity_cli".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id(id).unwrap(),
            };
            app.state
                .terminals
                .get_mut(&tid)
                .unwrap()
                .persisted_agent_session = Some(session("original"));
            let (reviewer, path) = callback_fixture(&mut app, &public);
            std::fs::write(&path, "review complete").unwrap();
            app.state.terminals.get_mut(&tid).unwrap().detected_agent = None;
            app.handle_review_pane_state_update(&make_update(
                reviewer,
                AgentState::Working,
                AgentState::Idle,
                false,
            ));
            assert_eq!(app.deferred_review_deliveries.len(), 1);
            let terminal = app.state.terminals.get_mut(&tid).unwrap();
            terminal.detected_agent = Some(Agent::Antigravity);
            if replaced {
                terminal.persisted_agent_session = Some(session("new-session"));
            }
            next_review_event(&mut app).await;
            assert!(app.deferred_review_deliveries.is_empty());
            assert!(app.pending_review_retry_parents.is_empty());
            if replaced {
                assert!(app.find_pane(reviewer).is_some());
                assert!(rx.try_recv().is_err());
            } else {
                assert!(recv_submitted(&mut rx)
                    .await
                    .contains("[review-12] finished"));
            }
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_pre_submission_is_retried_with_a_limit() {
        let (mut app, _, public, tid, rx) = test_app_with_parent_runtime();
        app.state.terminals.get_mut(&tid).unwrap().detected_agent = Some(Agent::GithubCopilot);
        let (reviewer, path) = callback_fixture(&mut app, &public);
        std::fs::write(&path, "review complete").unwrap();
        drop(rx);
        app.handle_review_pane_state_update(&make_update(
            reviewer,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        for attempt in 1..=MAX_DELIVERY_RETRIES {
            assert_eq!(app.deferred_review_deliveries[0].retries, attempt);
            next_review_event(&mut app).await;
        }
        assert!(app.deferred_review_deliveries.is_empty());
        assert!(app.pending_review_retry_parents.is_empty());
        assert!(app.find_pane(reviewer).is_some());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn missing_runtime_retries_and_a_replaced_process_is_rejected() {
        for replaced in [false, true] {
            let (mut app, _, public, tid, mut rx) = test_app_with_parent_runtime();
            let (reviewer, path) = callback_fixture(&mut app, &public);
            let runtime = app.terminal_runtimes.remove(&tid).unwrap();
            std::fs::write(&path, "review complete").unwrap();
            app.handle_review_pane_state_update(&make_update(
                reviewer,
                AgentState::Working,
                AgentState::Idle,
                false,
            ));
            assert_eq!(app.deferred_review_deliveries.len(), 1);
            if replaced {
                app.deferred_review_deliveries[0].parent.pid = Some(42);
            }
            app.terminal_runtimes.insert(tid, runtime);
            next_review_event(&mut app).await;
            assert!(app.deferred_review_deliveries.is_empty());
            if replaced {
                assert!(rx.try_recv().is_err());
                assert!(app.find_pane(reviewer).is_some());
            } else {
                assert!(recv_submitted(&mut rx)
                    .await
                    .contains("[review-12] finished"));
            }
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}
