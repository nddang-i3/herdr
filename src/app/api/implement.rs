use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::api::schema::{
    AgentHandoffImplementCloseParams, AgentHandoffImplementParams,
    AgentHandoffImplementReplyParams, ImplementTarget, ImplementTask, Method, Request,
    ResponseResult,
};
use crate::app::actions::PaneStateUpdate;
use crate::app::App;
use crate::detect::{Agent, AgentState};
use crate::events::AppEvent;

use super::responses::{encode_error, encode_success};

mod bet;
mod git_trust;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum ImplMode {
    #[default]
    Git,
    Bet {
        name: String,
    },
    Direct,
}

impl ImplMode {
    fn label(&self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Bet { .. } => "bet",
            Self::Direct => "direct",
        }
    }
}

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
    pub(crate) mode: ImplMode,
    pub(crate) worktree_path: PathBuf,
    pub(crate) branch: String,
    pub(crate) plan_path: PathBuf,
    pub(crate) question_path: PathBuf,
    pub(crate) report_path: PathBuf,
    pub(crate) reply_round: u64,
    pub(crate) notified_finished: bool,
    pub(crate) notified_blocked: bool,
    pub(crate) notified_idle_without_update: bool,
    pub(crate) last_notified_question_hash: Option<[u8; 32]>,
    pub(crate) last_notified_report_hash: Option<[u8; 32]>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ImplementationSnapshot {
    #[serde(default)]
    active: Vec<HandoffImplementationState>,
    #[serde(default)]
    deliveries: Vec<PendingImplDelivery>,
}

impl ImplementationSnapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.deliveries.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HandoffImplementationState {
    pub pane_raw_id: u32,
    pub impl_id: String,
    pub parent_pane_id: Option<String>,
    pub impl_pane_id: String,
    pub harness_label: String,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
    #[serde(default)]
    pub mode: ImplMode,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub plan_path: PathBuf,
    pub question_path: PathBuf,
    pub report_path: PathBuf,
    pub reply_round: u64,
    pub notified_finished: bool,
    pub notified_blocked: bool,
    pub notified_idle_without_update: bool,
    pub last_notified_question_hash: Option<[u8; 32]>,
    pub last_notified_report_hash: Option<[u8; 32]>,
}

#[derive(Debug)]
struct GitReservation {
    repo_key: String,
    source_repo_root: PathBuf,
    checkout_key: PathBuf,
}

#[derive(Debug)]
pub(crate) struct ImplWorktreeReadyEvent {
    pub(crate) request_id: String,
    params: ImplementTask,
    kind: Agent,
    git: Option<GitReservation>,
    pub(crate) mode: ImplMode,
    pub(crate) worktree_path: PathBuf,
    pub(crate) branch: String,
    pub(crate) allocated: AllocatedImplFiles,
    pub(crate) result: Result<(), String>,
    pub(crate) respond_to: std::sync::mpsc::Sender<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    HasText([u8; 32]),
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingImplDelivery {
    pub(crate) impl_id: String,
    pub(crate) kind: ImplDeliveryKind,
    pub(crate) parent_pane_id: String,
    pub(crate) message: String,
    pub(crate) retries: u8,
}

#[derive(Debug, Clone)]
pub(crate) struct AllocatedImplFiles {
    pub(crate) impl_id: String,
    pub(crate) plan_path: PathBuf,
    pub(crate) question_path: PathBuf,
    pub(crate) report_path: PathBuf,
}

impl App {
    pub(crate) fn handle_deferred_implement_api_request(
        &mut self,
        request: Request,
        respond_to: std::sync::mpsc::Sender<String>,
    ) -> bool {
        let id = request.id;
        let (task, validation) = match &request.method {
            Method::AgentHandoffImplement(p) => (&p.task, validate_implement_params(p)),
            Method::AgentHandoffImplementAt(p) => (&p.task, validate_task(&p.task)),
            _ => return false,
        };
        if let Err(message) = validation {
            let _ = respond_to.send(encode_error(id, "invalid_implement_packet", message));
            return true;
        }
        let kind = match crate::api::implement::harness(&task.kind) {
            Ok(kind) => kind,
            Err(message) => {
                let _ = respond_to.send(encode_error(id, "implement_unavailable", message));
                return true;
            }
        };
        if self.parse_workspace_id(&task.workspace_id).is_none() {
            let _ = respond_to.send(encode_error(
                id,
                "workspace_not_found",
                "implement workspace not found",
            ));
            return true;
        }
        let files_dir = impl_files_dir();
        let allocated = match allocate_impl_files(&files_dir, &mut self.next_impl_seq, &task.plan) {
            Ok(allocated) => allocated,
            Err(err) => {
                let _ = respond_to.send(encode_error(
                    id,
                    "implement_launch_failed",
                    format!("could not allocate implementer handoff files: {err}"),
                ));
                return true;
            }
        };

        let params = match request.method {
            Method::AgentHandoffImplement(p) => p,
            Method::AgentHandoffImplementAt(p) => {
                let (mode, worktree_path) = match p.target {
                    ImplementTarget::Direct { cwd } => {
                        let path = PathBuf::from(&cwd);
                        if !single_line(&cwd) || !path.is_absolute() || !path.is_dir() {
                            cleanup_allocated_files(&allocated);
                            let _ = respond_to.send(encode_error(
                                id,
                                "invalid_implement_cwd",
                                "direct mode requires an existing absolute directory",
                            ));
                            return true;
                        }
                        (ImplMode::Direct, path)
                    }
                    ImplementTarget::Bet => (
                        ImplMode::Bet {
                            name: bet::fresh_name(&allocated.impl_id),
                        },
                        PathBuf::new(),
                    ),
                };
                let ready = ImplWorktreeReadyEvent {
                    request_id: id,
                    params: p.task,
                    kind,
                    git: None,
                    mode,
                    worktree_path,
                    branch: String::new(),
                    allocated,
                    result: Ok(()),
                    respond_to,
                };
                if ready.mode == ImplMode::Direct {
                    self.finish_agent_handoff_implement(ready);
                } else {
                    bet::start(ready, self.event_tx.clone());
                }
                return true;
            }
            _ => unreachable!(),
        };
        let repo_dir = PathBuf::from(&params.repo_root);
        if !repo_dir.is_absolute() || !repo_dir.is_dir() {
            let _ = respond_to.send(encode_error(
                id,
                "invalid_implement_repo",
                "repo_root must be an absolute path to an existing Git repository on the server",
            ));
            cleanup_allocated_files(&allocated);
            return true;
        }
        let Some(info) = crate::workspace::git_worktree_info(&repo_dir).filter(|i| !i.is_bare)
        else {
            let _ = respond_to.send(encode_error(
                id,
                "invalid_implement_repo",
                "repo_root must point to a non-bare Git repository or worktree",
            ));
            cleanup_allocated_files(&allocated);
            return true;
        };
        let Some(space) = crate::workspace::git_space_metadata(&repo_dir) else {
            let _ = respond_to.send(encode_error(
                id,
                "invalid_implement_repo",
                "could not resolve Git repository metadata for repo_root",
            ));
            cleanup_allocated_files(&allocated);
            return true;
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

        let branch_key = (space.key.clone(), branch.clone());
        if self.pending_impl_branches.contains(&branch_key) {
            cleanup_allocated_files(&allocated);
            let _ = respond_to.send(encode_error(
                id,
                "implement_worktree_failed",
                format!("implementer worktree creation for branch {branch} is already in progress"),
            ));
            return true;
        }

        let worktree_path = match choose_impl_worktree_path(
            &self.state.worktree_directory,
            &space.repo_name,
            &branch,
            &allocated.impl_id,
            &self.pending_impl_worktree_paths,
        ) {
            Ok(path) => path,
            Err(message) => {
                cleanup_allocated_files(&allocated);
                let _ = respond_to.send(encode_error(id, "implement_worktree_failed", message));
                return true;
            }
        };
        let checkout_key = crate::worktree::canonical_or_original(&worktree_path);
        if self
            .pending_api_worktree_creates
            .contains_key(&checkout_key)
            || self
                .pending_api_worktree_remove_paths
                .contains_key(&checkout_key)
        {
            cleanup_allocated_files(&allocated);
            let _ = respond_to.send(encode_error(
                id,
                "worktree_operation_in_progress",
                "worktree operation is already in progress for this checkout",
            ));
            return true;
        }

        self.pending_impl_branches.insert(branch_key);
        self.pending_impl_worktree_paths
            .insert(checkout_key.clone());

        let source_repo_root = info.repo_root;
        let event_tx = self.event_tx.clone();
        let ready = ImplWorktreeReadyEvent {
            request_id: id,
            params: params.task,
            kind,
            mode: ImplMode::Git,
            git: Some(GitReservation {
                repo_key: space.key,
                source_repo_root: source_repo_root.clone(),
                checkout_key,
            }),
            worktree_path: worktree_path.clone(),
            branch: branch.clone(),
            allocated,
            result: Ok(()),
            respond_to,
        };

        let spawned = crate::thread_spawn::spawn_named_with(
            "herdr-impl-worktree-add",
            ready,
            move |mut ready| {
                ready.result = provision_isolated_impl_worktree(
                    &source_repo_root,
                    &worktree_path,
                    &branch,
                    &base,
                )
                .and_then(|()| {
                    git_trust::after_create(&info.git_common_dir, &worktree_path).map_err(|err| {
                        rollback_impl_worktree(&source_repo_root, &worktree_path, &branch);
                        format!("could not record Claude repository trust: {err}")
                    })
                });
                let _ = event_tx.blocking_send(AppEvent::ImplWorktreeReady(Box::new(ready)));
            },
        );
        if let Err((ready, err)) = spawned {
            if let Some(git) = ready.git {
                self.pending_impl_worktree_paths.remove(&git.checkout_key);
                self.pending_impl_branches
                    .remove(&(git.repo_key, ready.branch));
            }
            cleanup_allocated_files(&ready.allocated);
            let _ = ready.respond_to.send(encode_error(
                ready.request_id,
                "implement_launch_failed",
                format!("could not start worktree creation worker: {err}"),
            ));
        }
        true
    }

    pub(crate) fn finish_agent_handoff_implement(&mut self, ready: ImplWorktreeReadyEvent) {
        let ImplWorktreeReadyEvent {
            request_id: id,
            params,
            kind,
            mode,
            git,
            worktree_path,
            branch,
            allocated,
            result,
            respond_to,
        } = ready;

        if let Some(git) = &git {
            self.pending_impl_worktree_paths.remove(&git.checkout_key);
            self.pending_impl_branches
                .remove(&(git.repo_key.clone(), branch.clone()));
        }

        if let Err(err) = result {
            cleanup_allocated_files(&allocated);
            let _ = respond_to.send(encode_error(
                id,
                "implement_worktree_failed",
                format!(
                    "could not create {} implementer worktree: {err}",
                    mode.label()
                ),
            ));
            return;
        }

        let rollback = || {
            if let Some(git) = &git {
                rollback_impl_worktree(&git.source_repo_root, &worktree_path, &branch);
            } else if let ImplMode::Bet { name } = &mode {
                bet::rollback(name.clone());
            }
        };
        let Some(ws_idx) = self.parse_workspace_id(&params.workspace_id) else {
            rollback();
            cleanup_allocated_files(&allocated);
            let _ = respond_to.send(encode_error(
                id,
                "workspace_not_found",
                "implement workspace not found",
            ));
            return;
        };

        let (label, argv) =
            match implement_launch(kind, &params, &allocated, &worktree_path, &branch, &mode) {
                Ok(launch) => launch,
                Err(message) => {
                    rollback();
                    cleanup_allocated_files(&allocated);
                    let _ = respond_to.send(encode_error(id, "invalid_implement_packet", message));
                    return;
                }
            };

        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let appearance = self.pane_host_terminal_appearance();
        let worktree_str = worktree_path.to_string_lossy().into_owned();
        let plan_str = allocated.plan_path.to_string_lossy().into_owned();
        let question_str = allocated.question_path.to_string_lossy().into_owned();
        let report_str = allocated.report_path.to_string_lossy().into_owned();

        let mut env = vec![
            ("HERDR_AGENT_ROLE".into(), "implementer".into()),
            ("HERDR_IMPL_ID".into(), allocated.impl_id.clone()),
            ("HERDR_IMPL_MODE".into(), mode.label().into()),
            ("HERDR_IMPL_CWD".into(), worktree_str.clone()),
            ("HERDR_IMPL_PLAN".into(), plan_str.clone()),
            ("HERDR_IMPL_QUESTION".into(), question_str.clone()),
            ("HERDR_IMPL_REPORT".into(), report_str.clone()),
        ];
        if mode != ImplMode::Direct {
            env.push(("HERDR_IMPL_WORKTREE".into(), worktree_str.clone()));
        }
        match &mode {
            ImplMode::Git => env.push(("HERDR_IMPL_BRANCH".into(), branch.clone())),
            ImplMode::Bet { name } => env.push(("HERDR_IMPL_BET_NAME".into(), name.clone())),
            ImplMode::Direct => {}
        }
        let created = self.state.workspaces[ws_idx].create_tab_argv_command(
            rows,
            cols,
            worktree_path.clone(),
            &argv,
            env,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            appearance,
        );

        let response = match created {
            Ok((tab_idx, mut terminal, runtime)) => {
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

                patch_implementer_tokens(
                    &mut terminal,
                    &allocated.impl_id,
                    parent.as_deref(),
                    &mode,
                    &worktree_str,
                    &branch,
                    &plan_str,
                    &question_str,
                    &report_str,
                    trimmed_model.as_deref(),
                    trimmed_effort.as_deref(),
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
                        mode,
                        worktree_path,
                        branch,
                        plan_path: allocated.plan_path,
                        question_path: allocated.question_path,
                        report_path: allocated.report_path,
                        reply_round: 0,
                        notified_finished: false,
                        notified_blocked: false,
                        notified_idle_without_update: false,
                        last_notified_question_hash: None,
                        last_notified_report_hash: None,
                    },
                );
                self.finish_api_tab_create(id, ws_idx, tab_idx)
            }
            Err(err) => {
                rollback();
                cleanup_allocated_files(&allocated);
                encode_error(
                    id,
                    "implement_launch_failed",
                    format!("could not launch native implementer {}: {err}", argv[0]),
                )
            }
        };
        let _ = respond_to.send(response);
    }

    pub(crate) fn capture_implementations(&self) -> ImplementationSnapshot {
        // Public IDs can change when a pane moves between workspaces.
        let canonical = |id: &str| {
            self.parse_pane_id(id)
                .and_then(|(ws, pane)| self.public_pane_id(ws, pane))
        };
        let mut active = self.capture_handoff_implementations();
        for entry in &mut active {
            entry.parent_pane_id = entry.parent_pane_id.as_deref().and_then(canonical);
        }
        active.sort_by_key(|entry| entry.pane_raw_id);
        let deliveries = self
            .deferred_impl_deliveries
            .iter()
            .filter_map(|delivery| {
                Some(PendingImplDelivery {
                    parent_pane_id: canonical(&delivery.parent_pane_id)?,
                    ..delivery.clone()
                })
            })
            .collect();
        ImplementationSnapshot { active, deliveries }
    }

    pub(crate) fn restore_implementations(&mut self, snapshot: ImplementationSnapshot) {
        // Fresh servers reuse raw numbers. Only the saved workspace-qualified
        // public IDs can safely identify the child and its parent here.
        for mut saved in snapshot.active {
            let Some((ws_idx, pane)) = self.parse_current_public_pane_id(&saved.impl_pane_id)
            else {
                continue;
            };
            saved.parent_pane_id = saved.parent_pane_id.filter(|id| {
                self.parse_current_public_pane_id(id)
                    .is_some_and(|(_, parent)| parent != pane)
            });
            self.restore_implementation(saved, ws_idx, pane);
        }
        self.restore_handoff_impl_deliveries(snapshot.deliveries);
    }

    pub(crate) fn capture_handoff_implementations(&self) -> Vec<HandoffImplementationState> {
        self.pending_implementations
            .iter()
            .map(|(pane_id, entry)| HandoffImplementationState {
                pane_raw_id: pane_id.raw(),
                impl_id: entry.impl_id.clone(),
                parent_pane_id: entry.parent_pane_id.clone(),
                impl_pane_id: self
                    .find_pane(*pane_id)
                    .and_then(|(ws, _)| self.public_pane_id(ws, *pane_id))
                    .unwrap_or_else(|| entry.impl_pane_id.clone()),
                harness_label: entry.harness_label.clone(),
                requested_model: entry.requested_model.clone(),
                requested_effort: entry.requested_effort.clone(),
                mode: entry.mode.clone(),
                worktree_path: entry.worktree_path.clone(),
                branch: entry.branch.clone(),
                plan_path: entry.plan_path.clone(),
                question_path: entry.question_path.clone(),
                report_path: entry.report_path.clone(),
                reply_round: entry.reply_round,
                notified_finished: entry.notified_finished,
                notified_blocked: entry.notified_blocked,
                notified_idle_without_update: entry.notified_idle_without_update,
                last_notified_question_hash: entry.last_notified_question_hash,
                last_notified_report_hash: entry.last_notified_report_hash,
            })
            .collect()
    }

    #[cfg(unix)]
    pub(crate) fn restore_handoff_implementations(
        &mut self,
        entries: Vec<HandoffImplementationState>,
    ) {
        for saved in entries {
            let restored_pane = self
                .state
                .pane_id_aliases
                .get(&saved.pane_raw_id)
                .copied()
                .filter(|pane| self.find_pane(*pane).is_some())
                .or_else(|| {
                    self.state
                        .workspaces
                        .iter()
                        .flat_map(|ws| ws.tabs.iter())
                        .flat_map(|tab| tab.layout.pane_ids())
                        .find(|pane| pane.raw() == saved.pane_raw_id)
                })
                .or_else(|| {
                    self.parse_pane_id(&saved.impl_pane_id)
                        .map(|(_, pane)| pane)
                });
            let Some(pane_id) = restored_pane else {
                continue;
            };
            let Some((ws_idx, _)) = self.find_pane(pane_id) else {
                continue;
            };
            self.restore_implementation(saved, ws_idx, pane_id);
        }
    }

    fn restore_implementation(
        &mut self,
        saved: HandoffImplementationState,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) {
        let impl_pane_id = self
            .public_pane_id(ws_idx, pane_id)
            .unwrap_or(saved.impl_pane_id);
        let worktree_str = saved.worktree_path.to_string_lossy().into_owned();
        let plan_str = saved.plan_path.to_string_lossy().into_owned();
        let question_str = saved.question_path.to_string_lossy().into_owned();
        let report_str = saved.report_path.to_string_lossy().into_owned();

        if let Some(tid) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        {
            if let Some(terminal) = self.state.terminals.get_mut(&tid) {
                patch_implementer_tokens(
                    terminal,
                    &saved.impl_id,
                    saved.parent_pane_id.as_deref(),
                    &saved.mode,
                    &worktree_str,
                    &saved.branch,
                    &plan_str,
                    &question_str,
                    &report_str,
                    saved.requested_model.as_deref(),
                    saved.requested_effort.as_deref(),
                );
            }
        }

        if let Some(seq) = saved
            .impl_id
            .strip_prefix("impl-")
            .and_then(|digits| digits.parse::<u64>().ok())
        {
            self.next_impl_seq = self.next_impl_seq.max(seq.saturating_add(1));
        }

        self.pending_implementations.insert(
            pane_id,
            PendingImplementation {
                impl_id: saved.impl_id,
                parent_pane_id: saved.parent_pane_id,
                impl_pane_id,
                harness_label: saved.harness_label,
                requested_model: saved.requested_model,
                requested_effort: saved.requested_effort,
                mode: saved.mode,
                worktree_path: saved.worktree_path,
                branch: saved.branch,
                plan_path: saved.plan_path,
                question_path: saved.question_path,
                report_path: saved.report_path,
                reply_round: saved.reply_round,
                notified_finished: saved.notified_finished,
                notified_blocked: saved.notified_blocked,
                notified_idle_without_update: saved.notified_idle_without_update,
                last_notified_question_hash: saved.last_notified_question_hash,
                last_notified_report_hash: saved.last_notified_report_hash,
            },
        );
    }

    #[cfg(unix)]
    pub(crate) fn capture_handoff_impl_deliveries(&self) -> Vec<PendingImplDelivery> {
        self.deferred_impl_deliveries.clone()
    }

    pub(crate) fn restore_handoff_impl_deliveries(&mut self, deliveries: Vec<PendingImplDelivery>) {
        for mut item in deliveries {
            if self.parse_pane_id(&item.parent_pane_id).is_some() {
                item.retries = 0;
                self.schedule_impl_delivery_retry(
                    item.parent_pane_id.clone(),
                    IMPL_DELIVERY_RETRY_DELAY,
                    None,
                );
                self.deferred_impl_deliveries.push(item);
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
            self.state.mark_session_dirty();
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
            entry.notified_finished = false;
            entry.notified_blocked = false;
            entry.notified_idle_without_update = false;
            entry.last_notified_question_hash = None;
            entry.last_notified_report_hash = None;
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
            if self.find_pane(pane_id).is_some() {
                // Tab is split; keep tracking intact so reply, callbacks, and retry still work.
                return encode_error(
                    id,
                    "impl_close_failed",
                    format!("implementer tab for {impl_id} has multiple panes; close the extra pane first"),
                );
            }
            self.pending_implementations.remove(&pane_id);
            self.deferred_impl_deliveries
                .retain(|item| item.impl_id != impl_id);
            return encode_error(
                id,
                "impl_not_found",
                format!("implementer pane for {impl_id} no longer exists"),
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
        let Some(tab_id) = self.public_tab_id(ws_idx, tab_idx) else {
            return encode_error(
                id,
                "impl_close_failed",
                "could not resolve implementer tab id",
            );
        };
        let workspace_id = self.public_workspace_id(ws_idx);
        let terminal_ids = self.state.terminal_ids_for_tab(ws_idx, tab_idx);

        // Remove tracking BEFORE closing the tab so shutdown_detached_terminal_runtimes
        // does not treat this intentional close as an unexpected tab closure.
        let removed_entry = self.pending_implementations.remove(&pane_id);
        let Some(ws) = self.state.workspaces.get_mut(ws_idx) else {
            if let Some(entry) = removed_entry {
                self.pending_implementations.insert(pane_id, entry);
            }
            return encode_error(id, "workspace_not_found", "implement workspace not found");
        };
        if !ws.close_tab(tab_idx) {
            if let Some(entry) = removed_entry {
                self.pending_implementations.insert(pane_id, entry);
            }
            return encode_error(id, "impl_close_failed", "could not close implementer tab");
        }
        self.deferred_impl_deliveries
            .retain(|item| item.impl_id != impl_id);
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
        self.deliver_or_queue_impl_notification(pending.impl_id, kind, parent_pane_id, message);
    }

    pub(crate) fn handle_impl_pane_state_update(&mut self, update: &PaneStateUpdate) {
        // Implementers clear their reported status between screens (for example after a
        // trust prompt) and keep running. `PaneDied` reports a real exit.
        let agent_exited = update.agent_released && !update.program_status_cleared;
        if let Some(pending) = self.pending_implementations.get(&update.pane_id) {
            self.state.mark_session_dirty();
            let impl_id = pending.impl_id.clone();
            let notified_finished = pending.notified_finished;
            let notified_blocked = pending.notified_blocked;
            let notified_idle_without_update = pending.notified_idle_without_update;
            let last_question_hash = pending.last_notified_question_hash;
            let last_report_hash = pending.last_notified_report_hash;

            if agent_exited {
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
                        );
                    }
                }
            } else if update.state == AgentState::Idle {
                let question_state = inspect_slot_file(&pending.question_path);
                let report_state = inspect_slot_file(&pending.report_path);
                if let Some(entry) = self.pending_implementations.get_mut(&update.pane_id) {
                    entry.notified_blocked = false;
                    if matches!(question_state, SlotFileState::Empty) {
                        entry.last_notified_question_hash = None;
                    }
                }
                self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::Blocked);

                let fresh_question = match question_state {
                    SlotFileState::HasText(hash) if Some(hash) != last_question_hash => Some(hash),
                    _ => None,
                };
                let fresh_report = match report_state {
                    SlotFileState::HasText(hash) if Some(hash) != last_report_hash => Some(hash),
                    _ => None,
                };

                if let Some(hash) = fresh_question {
                    let snapshot = {
                        let entry = self
                            .pending_implementations
                            .get_mut(&update.pane_id)
                            .expect("pending implementation was just checked");
                        entry.last_notified_question_hash = Some(hash);
                        entry.notified_idle_without_update = false;
                        entry.clone()
                    };
                    self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::IdleWithoutUpdate);
                    if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                        let (resolved_model, resolved_effort) = self.resolve_impl_model_and_effort(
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
                        );
                    }
                } else if let Some(hash) = fresh_report {
                    let snapshot = {
                        let entry = self
                            .pending_implementations
                            .get_mut(&update.pane_id)
                            .expect("pending implementation was just checked");
                        entry.last_notified_report_hash = Some(hash);
                        entry.notified_finished = true;
                        entry.notified_idle_without_update = false;
                        entry.clone()
                    };
                    self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::IdleWithoutUpdate);
                    if let Some(parent_pane_id) = snapshot.parent_pane_id.clone() {
                        let (resolved_model, resolved_effort) = self.resolve_impl_model_and_effort(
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
                        );
                    }
                } else if matches!(question_state, SlotFileState::Empty)
                    && matches!(report_state, SlotFileState::Empty)
                {
                    let finished_turn_without_update = matches!(
                        update.previous_state,
                        AgentState::Working | AgentState::Blocked
                    ) && !update.suppress_completion
                        && !notified_idle_without_update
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
                    self.evict_stale_impl_deliveries(&impl_id, ImplDeliveryKind::NeedsDecision);
                }
            }
        }

        if update.agent_released {
            let target_pane = update.pane_id;
            let live = std::mem::take(&mut self.deferred_impl_deliveries);
            self.deferred_impl_deliveries = live
                .into_iter()
                .filter(|item| {
                    self.parse_pane_id(&item.parent_pane_id)
                        .is_none_or(|(_, pane)| pane != target_pane)
                })
                .collect();
        } else if update.state == AgentState::Idle {
            self.flush_deferred_impl_deliveries_for_pane(update.ws_idx, update.pane_id, None);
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
            self.deliver_or_queue_impl_notification(pending.impl_id, kind, parent_pane_id, message);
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

    pub(crate) fn handle_impl_delivery_retry(
        &mut self,
        parent_pane_id: &str,
        agy_revision: Option<u64>,
    ) {
        self.pending_impl_retry_parents.remove(parent_pane_id);
        self.flush_deferred_impl_deliveries(parent_pane_id, agy_revision);
    }

    fn evict_stale_impl_deliveries(&mut self, impl_id: &str, kind: ImplDeliveryKind) {
        self.deferred_impl_deliveries
            .retain(|item| !(item.impl_id == impl_id && item.kind == kind));
    }

    fn schedule_impl_delivery_retry(
        &mut self,
        parent_pane_id: String,
        delay: Duration,
        agy_revision: Option<u64>,
    ) {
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
            tokio::time::sleep(delay).await;
            let _ = event_tx
                .send(AppEvent::RetryImplDelivery {
                    parent_pane_id,
                    agy_revision,
                })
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
    ) {
        if kind.is_terminal() {
            self.deferred_impl_deliveries
                .retain(|item| item.impl_id != impl_id || item.kind.is_terminal());
        }
        tracing::info!(%impl_id, %parent_pane_id, ?kind, "queued implementer notification");
        self.state.mark_session_dirty();
        self.deferred_impl_deliveries.push(PendingImplDelivery {
            impl_id,
            kind,
            parent_pane_id: parent_pane_id.clone(),
            message,
            retries: 0,
        });
        self.flush_deferred_impl_deliveries(&parent_pane_id, None);
    }

    fn flush_deferred_impl_deliveries(&mut self, parent_pane_id: &str, agy_revision: Option<u64>) {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(parent_pane_id) else {
            self.deferred_impl_deliveries
                .retain(|item| item.parent_pane_id != parent_pane_id);
            return;
        };
        self.flush_deferred_impl_deliveries_for_pane(ws_idx, pane_id, agy_revision);
    }

    fn flush_deferred_impl_deliveries_for_pane(
        &mut self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        agy_revision: Option<u64>,
    ) {
        let has_matching = self.deferred_impl_deliveries.iter().any(|item| {
            self.parse_pane_id(&item.parent_pane_id)
                .is_some_and(|(_, resolved)| resolved == pane_id)
        });
        if !has_matching {
            return;
        }
        let drop_matching = |app: &mut Self| {
            app.state.mark_session_dirty();
            let live = std::mem::take(&mut app.deferred_impl_deliveries);
            app.deferred_impl_deliveries = live
                .into_iter()
                .filter(|item| {
                    app.parse_pane_id(&item.parent_pane_id)
                        .is_none_or(|(_, resolved)| resolved != pane_id)
                })
                .collect();
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .cloned()
        else {
            drop_matching(self);
            return;
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            drop_matching(self);
            return;
        };
        let Some(current_public_id) = self.public_pane_id(ws_idx, pane_id) else {
            drop_matching(self);
            return;
        };
        // Cold restore labels the parent before spawning its PTY. A retry
        // during that interval must not discard the saved completion.
        if terminal.pending_agent_resume_plan.is_some() {
            self.schedule_impl_delivery_retry(current_public_id, IMPL_DELIVERY_RETRY_DELAY, None);
            return;
        }
        let Some(expected_agent) = terminal.effective_known_agent() else {
            if terminal.managed_agent_launch_pending()
                || matches!(terminal.state, AgentState::Working | AgentState::Blocked)
            {
                self.schedule_impl_delivery_retry(
                    current_public_id,
                    super::handoff_prompt::RECHECK_DELAY,
                    None,
                );
            } else {
                drop_matching(self);
            }
            return;
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            drop_matching(self);
            return;
        };
        // No state event is guaranteed after a draft clears or a foreground
        // turn ends while a background task is running. Keep one timer per
        // parent and reserve the retry budget for rejected writes.
        if let super::handoff_prompt::Readiness::Wait(revision) =
            super::handoff_prompt::check(terminal, runtime, expected_agent, agy_revision)
        {
            self.schedule_impl_delivery_retry(
                current_public_id,
                super::handoff_prompt::RECHECK_DELAY,
                revision,
            );
            return;
        }
        if !super::super::agents::runtime_hosts_agent(runtime, expected_agent) {
            self.schedule_impl_delivery_retry(
                current_public_id,
                super::handoff_prompt::RECHECK_DELAY,
                None,
            );
            return;
        }

        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for item in std::mem::take(&mut self.deferred_impl_deliveries) {
            if self
                .parse_pane_id(&item.parent_pane_id)
                .is_some_and(|(_, resolved)| resolved == pane_id)
            {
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
        let result = super::agents::queue_agent_prompt_submission(
            runtime,
            Some(expected_agent),
            &combined,
            None,
        );
        self.state.mark_session_dirty();
        match result {
            Ok(_) => {
                for item in ready {
                    tracing::info!(impl_id = %item.impl_id, parent_pane_id = %current_public_id,
                        kind = ?item.kind, "parent PTY accepted implementer notification for submission");
                }
            }
            Err(super::agents::PromptSubmissionError::QueueFull(_)) => {
                let mut requeued = false;
                for mut item in ready {
                    if item.retries < MAX_DELIVERY_RETRIES {
                        item.retries += 1;
                        self.deferred_impl_deliveries.push(item);
                        requeued = true;
                    } else {
                        tracing::warn!(impl_id = %item.impl_id, parent_pane_id = %current_public_id,
                            kind = ?item.kind, "implementer notification retries exhausted");
                    }
                }
                if requeued {
                    self.schedule_impl_delivery_retry(
                        current_public_id,
                        IMPL_DELIVERY_RETRY_DELAY,
                        None,
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    parent_pane_id = %current_public_id,
                    err = %err.into_message(),
                    "failed to deliver queued implementer notifications"
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // Keeps token patching single-sourced across launch and handoff restore.
fn patch_implementer_tokens(
    terminal: &mut crate::terminal::TerminalState,
    impl_id: &str,
    parent: Option<&str>,
    mode: &ImplMode,
    worktree_str: &str,
    branch: &str,
    plan_str: &str,
    question_str: &str,
    report_str: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    use crate::api::implement::{
        IMPL_BRANCH, IMPL_EFFORT, IMPL_ID, IMPL_MODEL, IMPL_PARENT, IMPL_PLAN, IMPL_QUESTION,
        IMPL_REPORT, IMPL_WORKTREE,
    };
    use crate::api::review::AGENT_ROLE;

    terminal.metadata_tokens.patch(
        [
            (AGENT_ROLE.to_owned(), Some("implementer".into())),
            (IMPL_ID.to_owned(), Some(impl_id.to_owned())),
            (IMPL_PARENT.to_owned(), parent.map(ToOwned::to_owned)),
            ("herdr_impl_mode".into(), Some(mode.label().into())),
            ("herdr_impl_cwd".into(), Some(worktree_str.into())),
            (
                "herdr_impl_bet_name".into(),
                match mode {
                    ImplMode::Bet { name } => Some(name.clone()),
                    _ => None,
                },
            ),
            (
                IMPL_WORKTREE.to_owned(),
                (*mode != ImplMode::Direct).then(|| worktree_str.to_owned()),
            ),
            (
                IMPL_BRANCH.to_owned(),
                (*mode == ImplMode::Git).then(|| branch.to_owned()),
            ),
            (IMPL_PLAN.to_owned(), Some(plan_str.to_owned())),
            (IMPL_QUESTION.to_owned(), Some(question_str.to_owned())),
            (IMPL_REPORT.to_owned(), Some(report_str.to_owned())),
            (IMPL_MODEL.to_owned(), model.map(ToOwned::to_owned)),
            (IMPL_EFFORT.to_owned(), effort.map(ToOwned::to_owned)),
        ]
        .into(),
        None,
        std::time::Instant::now(),
    );
}

fn provision_isolated_impl_worktree(
    source_repo_root: &Path,
    worktree_path: &Path,
    branch: &str,
    base: &str,
) -> Result<(), String> {
    // Reject pre-existing branches before invoking git so rollback on a partial
    // failure (e.g. a failing post-checkout hook) can never delete a user branch.
    if crate::worktree::local_branch_exists(source_repo_root, branch, false)? {
        return Err(format!("a branch named '{branch}' already exists"));
    }
    if let Some(parent_dir) = worktree_path.parent() {
        std::fs::create_dir_all(parent_dir).map_err(|err| {
            format!(
                "could not create worktree parent directory {}: {err}",
                parent_dir.display()
            )
        })?;
    }
    let add_cmd = crate::worktree::build_worktree_add_new_branch_command(
        source_repo_root,
        worktree_path,
        branch,
        base,
        false,
    );
    if let Err(err) = crate::worktree::run_worktree_command(&add_cmd) {
        // Git may have created the branch and checkout before a hook exited non-zero.
        // Because we confirmed the branch did not exist beforehand, clean up what we created.
        if worktree_path.exists() {
            let remove_cmd = crate::worktree::build_worktree_remove_command(
                source_repo_root,
                worktree_path,
                true,
                false,
            );
            let _ = crate::worktree::run_worktree_remove_command_with_recovery(
                &remove_cmd,
                source_repo_root,
                worktree_path,
                true,
                false,
            );
        }
        if crate::worktree::local_branch_exists(source_repo_root, branch, false).unwrap_or(false) {
            let _ = crate::noninteractive_process::command("git")
                .args([
                    "-C",
                    &source_repo_root.display().to_string(),
                    "branch",
                    "-D",
                    branch,
                ])
                .output();
        }
        return Err(err);
    }
    Ok(())
}

fn classify_terminal_exit_files(
    pending: &PendingImplementation,
    closed: bool,
) -> (ImplDeliveryKind, Option<&Path>) {
    match inspect_slot_file(&pending.report_path) {
        SlotFileState::HasText(_) | SlotFileState::Inconclusive => (
            if closed {
                ImplDeliveryKind::ClosedWithPartialReport
            } else {
                ImplDeliveryKind::ExitedWithPartialReport
            },
            Some(pending.report_path.as_path()),
        ),
        SlotFileState::Empty => match inspect_slot_file(&pending.question_path) {
            SlotFileState::HasText(_) | SlotFileState::Inconclusive => (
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
    reserved_paths: &std::collections::HashSet<PathBuf>,
) -> Result<PathBuf, String> {
    let is_available = |path: &Path| {
        !path.exists() && !reserved_paths.contains(&crate::worktree::canonical_or_original(path))
    };
    let primary = crate::worktree::default_checkout_path(worktree_root, repo_name, branch);
    if is_available(&primary) {
        return Ok(primary);
    }
    let fallback = crate::worktree::default_checkout_path(
        worktree_root,
        repo_name,
        &format!("{branch}-{impl_id}"),
    );
    if is_available(&fallback) {
        return Ok(fallback);
    }
    Err(format!(
        "worktree path {} already exists or is already being created",
        primary.display()
    ))
}

fn rollback_impl_worktree(repo_root: &Path, worktree_path: &Path, branch: &str) {
    let remove_cmd =
        crate::worktree::build_worktree_remove_command(repo_root, worktree_path, true, false);
    if let Err(err) = crate::worktree::run_worktree_remove_command_with_recovery(
        &remove_cmd,
        repo_root,
        worktree_path,
        true,
        false,
    ) {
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
    let mut hasher = Sha256::new();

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
        hasher.update(&chunk[carry_len..carry_len + n]);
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
            SlotFileState::HasText(hasher.finalize().into())
        }
    } else if saw_non_whitespace {
        // Include total length so changes past MAX_REPORT_SCAN_BYTES also alter the digest.
        hasher.update(file_len.to_le_bytes());
        SlotFileState::HasText(hasher.finalize().into())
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
    let location = match &pending.mode {
        ImplMode::Git => format!("branch {}", pending.branch),
        ImplMode::Bet { name } => format!("BET {name}"),
        ImplMode::Direct => "direct".to_string(),
    };
    let summary = format!(
        "{agent} · {location} · {} · pane {}",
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

fn validate_task(params: &ImplementTask) -> Result<(), &'static str> {
    if params.plan.trim().is_empty() {
        return Err("plan must not be empty");
    }
    if params.plan.len() > MAX_PLAN_BYTES {
        return Err("plan exceeds maximum size (512 KiB)");
    }
    if [&params.model, &params.effort, &params.env]
        .into_iter()
        .flatten()
        .any(|value| !single_line(value))
    {
        return Err(
            "model, effort, and environment must each be a nonempty single line when supplied",
        );
    }
    Ok(())
}

fn validate_implement_params(params: &AgentHandoffImplementParams) -> Result<(), &'static str> {
    validate_task(&params.task)?;
    if !single_line(&params.repo_root) {
        return Err("repo_root must be a nonempty single line");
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
    params: &ImplementTask,
    files: &AllocatedImplFiles,
    worktree_path: &Path,
    branch: &str,
    mode: &ImplMode,
) -> Result<(String, Vec<String>), &'static str> {
    validate_task(params)?;

    let skill = match kind {
        Agent::Codex => "$nstack:implement",
        Agent::Claude | Agent::Antigravity => "/nstack:implement",
        _ => return Err("no native nstack implement integration for this harness"),
    };
    let path = worktree_path.display();
    let (location, label) = match mode {
        ImplMode::Git => (
            format!("**Worktree:** `{path}` (branch `{branch}`)"),
            format!("Impl · {branch}"),
        ),
        ImplMode::Bet { name } => (
            format!(
                "**Mode:** bet\n**BET worktree:** `{name}`\n**Project directory:** `{path}`\n\
                 Use bet tooling. Never edit the shared base or run p4 submit."
            ),
            format!("Impl · BET · {}", files.impl_id),
        ),
        ImplMode::Direct => (
            format!(
                "**Mode:** direct\n**Working directory:** `{path}`\n\
                 No worktree was created. Follow the brief and preserve repository isolation rules."
            ),
            format!("Impl · Direct · {}", files.impl_id),
        ),
    };
    let mut prompt = format!(
        "{skill}\n\n**Impl ID:** `{}`\n{location}\n**Plan file:** `{}`\n**Question file:** `{}`\n**Report file:** `{}`\n",
        files.impl_id,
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
            // Bypassed permissions already allow reading the plan and writing the
            // question/report files. Passing their directory with `--add-dir` makes
            // Claude stop at an interactive folder-trust dialog in the background tab.
            argv.push("--dangerously-skip-permissions".into());
            argv.extend([
                "--settings".into(),
                "{\"skipDangerousModePermissionPrompt\":true}".into(),
            ]);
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
    Ok((label, argv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Mode;
    use crate::config::Config;
    use crate::workspace::Workspace;

    pub(super) fn unique_temp_dir(label: &str) -> PathBuf {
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
        runtime.test_process_pty_bytes("› \x1b[2mAsk a question\x1b[0m".as_bytes());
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
            mode: ImplMode::Git,
            worktree_path: PathBuf::from("/tmp/wt/feat-demo"),
            branch: "feat/demo".into(),
            plan_path: files.plan_path.clone(),
            question_path: files.question_path.clone(),
            report_path: files.report_path.clone(),
            reply_round: 0,
            notified_finished: false,
            notified_blocked: false,
            notified_idle_without_update: false,
            last_notified_question_hash: None,
            last_notified_report_hash: None,
        }
    }

    pub(super) fn init_test_repo(repo: &Path) {
        std::fs::create_dir_all(repo).unwrap();
        let git = |args: &[&str]| {
            let out = crate::noninteractive_process::command("git")
                .current_dir(repo)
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
    }

    #[test]
    fn validate_params_rejects_main_master_dash_and_empty_plan() {
        let base_params = || AgentHandoffImplementParams {
            repo_root: "/tmp/repo".into(),
            branch: Some("feat/demo".into()),
            base: Some("main".into()),
            task: ImplementTask {
                parent_pane_id: None,
                workspace_id: "w1".into(),
                kind: "codex".into(),
                plan: "# Plan\nDo the work.".into(),
                model: Some("gpt-5.4".into()),
                effort: Some("high".into()),
                env: None,
            },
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
        p.task.plan = "   \n  ".into();
        assert!(validate_implement_params(&p).is_err());

        let mut p = base_params();
        p.base = Some("--bad".into());
        assert!(validate_implement_params(&p).is_err());
    }

    #[test]
    fn implement_launch_builds_exact_harness_specific_argv() {
        let dir = unique_temp_dir("argv");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let wt = PathBuf::from("/tmp/wt/feat-cache");
        let expected_prompt = |skill: &str| {
            format!(
                "{skill}\n\n**Impl ID:** `impl-1`\n**Worktree:** `/tmp/wt/feat-cache` (branch `feat/cache`)\n**Plan file:** `{}`\n**Question file:** `{}`\n**Report file:** `{}`\n**Env:** uv run\n",
                files.plan_path.display(),
                files.question_path.display(),
                files.report_path.display(),
            )
        };
        let make_params = |kind: Agent| AgentHandoffImplementParams {
            repo_root: "/tmp/repo".into(),
            branch: Some("feat/cache".into()),
            base: None,
            task: ImplementTask {
                parent_pane_id: None,
                workspace_id: "w1".into(),
                kind: crate::detect::agent_label(kind).into(),
                plan: "# Plan".into(),
                model: Some("opus".into()),
                effort: Some("high".into()),
                env: Some("uv run".into()),
            },
        };

        let (label, codex_argv) = implement_launch(
            Agent::Codex,
            &make_params(Agent::Codex).task,
            &files,
            &wt,
            "feat/cache",
            &ImplMode::Git,
        )
        .unwrap();
        assert_eq!(label, "Impl · feat/cache");
        assert_eq!(
            codex_argv,
            vec![
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "--model=opus",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--",
                &expected_prompt("$nstack:implement"),
            ]
        );

        let (_, claude_argv) = implement_launch(
            Agent::Claude,
            &make_params(Agent::Claude).task,
            &files,
            &wt,
            "feat/cache",
            &ImplMode::Git,
        )
        .unwrap();
        // Claude must NOT receive --add-dir so it never pauses on a background trust prompt.
        assert_eq!(
            claude_argv,
            vec![
                "claude",
                "--dangerously-skip-permissions",
                "--settings",
                "{\"skipDangerousModePermissionPrompt\":true}",
                "--model=opus",
                "--effort=high",
                "--",
                &expected_prompt("/nstack:implement"),
            ]
        );

        let (_, agy_argv) = implement_launch(
            Agent::Antigravity,
            &make_params(Agent::Antigravity).task,
            &files,
            &wt,
            "feat/cache",
            &ImplMode::Git,
        )
        .unwrap();
        assert_eq!(
            agy_argv,
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/tmp/wt/feat-cache",
                "--add-dir",
                dir.to_str().unwrap(),
                "--model=opus",
                "--effort=high",
                &format!(
                    "--prompt-interactive={}",
                    expected_prompt("/nstack:implement")
                ),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn full_lifecycle_question_reply_finish_followup_and_close() {
        for mode in [
            ImplMode::Git,
            ImplMode::Bet {
                name: "test-bet".into(),
            },
            ImplMode::Direct,
        ] {
            exercise_impl_lifecycle(mode).await;
        }
    }

    async fn exercise_impl_lifecycle(mode: ImplMode) {
        let dir = unique_temp_dir("lifecycle");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan\nImplement X").unwrap();

        let (mut app, _parent_pane, parent_public_id, parent_tid, mut parent_rx) =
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

        let pending = app.pending_implementations.get_mut(&impl_pane).unwrap();
        pending.mode = mode.clone();
        if mode != ImplMode::Git {
            pending.branch.clear();
        }

        // 1. Implementer writes a mid-flight question and goes Idle.
        std::fs::write(&files.question_path, "## Issue\nOption A or B?").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let msg = recv_submitted(&mut parent_rx).await;
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;
        assert!(msg.contains("[impl-1] needs decision"));
        assert_eq!(msg.contains("branch "), mode == ImplMode::Git);
        assert_eq!(
            msg.contains("BET test-bet"),
            matches!(mode, ImplMode::Bet { .. })
        );
        assert_eq!(msg.contains("· direct ·"), mode == ImplMode::Direct);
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
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;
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
    async fn program_status_cleared_does_not_drop_implementer_tracking() {
        let dir = unique_temp_dir("status-cleared");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, _parent_pane, parent_public_id, _parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · status"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_tid = app.state.workspaces[0]
            .terminal_id(impl_pane)
            .unwrap()
            .clone();
        {
            let t = app.state.terminals.get_mut(&impl_tid).unwrap();
            t.detected_agent = Some(Agent::Claude);
            t.state = AgentState::Idle;
        }
        let (impl_rt, _impl_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(impl_tid, impl_rt);
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id),
                &impl_public_id,
                &files,
            ),
        );

        let mut cleared = make_update(impl_pane, AgentState::Blocked, AgentState::Unknown, true);
        cleared.program_status_cleared = true;
        app.handle_impl_pane_state_update(&cleared);

        // Must stay tracked, keep placeholder files, and send no false exit notification.
        assert!(app.pending_implementations.contains_key(&impl_pane));
        assert!(files.report_path.exists());
        assert!(parent_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn direct_tab_answer_still_delivers_new_question_and_final_report() {
        let dir = unique_temp_dir("direct-tab");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, _parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · direct"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id),
                &impl_public_id,
                &files,
            ),
        );

        // 1. Question 1 notified.
        std::fs::write(&files.question_path, "Question 1: A or B?").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let q1 = recv_submitted(&mut parent_rx).await;
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;
        assert!(q1.contains("needs decision"), "{q1}");

        // 2. User answers directly in the implementer tab (question.md NOT cleared),
        //    implementer asks a second question by overwriting question.md.
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        std::fs::write(&files.question_path, "Question 2: C or D?").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let q2 = recv_submitted(&mut parent_rx).await;
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;
        assert!(q2.contains("needs decision"), "{q2}");

        // 3. User answers directly in the tab again (question.md STILL has Question 2),
        //    implementer finishes and writes report.md -> finished MUST be delivered!
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        std::fs::write(&files.report_path, "## Summary\nAll done.").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let finished = recv_submitted(&mut parent_rx).await;
        assert!(finished.contains("finished"), "{finished}");
        assert!(app.pending_implementations[&impl_pane].notified_finished);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn close_keeps_tracking_when_tab_is_split_until_extra_pane_is_closed() {
        let dir = unique_temp_dir("split-close");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, _parent_pane, parent_public_id, _parent_tid, _parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · split"));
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
        app.terminal_runtimes.insert(impl_tid, impl_rt);
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id),
                &impl_public_id,
                &files,
            ),
        );

        // Split the implementer tab.
        app.state.workspaces[0].active_tab = impl_tab;
        let extra_pane = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();

        // Close fails cleanly AND preserves tracking so reply and retry still work.
        let failed_close = app.handle_agent_handoff_implement_close(
            "c1".into(),
            AgentHandoffImplementCloseParams {
                impl_id: files.impl_id.clone(),
            },
        );
        assert!(
            failed_close.contains("\"code\":\"impl_close_failed\""),
            "{failed_close}"
        );
        assert!(app.pending_implementations.contains_key(&impl_pane));

        let reply = app.handle_agent_handoff_implement_reply(
            "r1".into(),
            AgentHandoffImplementReplyParams {
                impl_id: files.impl_id.clone(),
                text: "still tracked".into(),
            },
        );
        assert!(reply.contains("\"type\":\"ok\""), "{reply}");
        assert_eq!(recv_submitted(&mut impl_rx).await, "still tracked");

        // Close the extra pane (returns false since the workspace still has panes), then retry close -> succeeds!
        assert!(!app.state.workspaces[0].close_pane(extra_pane));
        let ok_close = app.handle_agent_handoff_implement_close(
            "c2".into(),
            AgentHandoffImplementCloseParams {
                impl_id: files.impl_id.clone(),
            },
        );
        assert!(ok_close.contains("\"type\":\"ok\""), "{ok_close}");
        assert!(!app.pending_implementations.contains_key(&impl_pane));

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

        app.state.workspaces[0].close_tab(tab2);
        app.state.workspaces[0].close_tab(tab1);
        app.prune_closed_impl_state();

        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        assert_eq!(app.deferred_impl_deliveries[0].impl_id, f2.impl_id);
        assert_eq!(
            app.deferred_impl_deliveries[0].kind,
            ImplDeliveryKind::ClosedWithoutReport
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provision_worktree_rolls_back_on_hook_failure_and_preserves_existing_branch() {
        let dir = unique_temp_dir("git-wt");
        let repo = dir.join("repo");
        let wt_root = dir.join("worktrees");
        init_test_repo(&repo);

        // Create a pre-existing branch that must NOT be deleted when a duplicate launch fails.
        let out = crate::noninteractive_process::command("git")
            .current_dir(&repo)
            .args(["branch", "feat/preexisting"])
            .output()
            .unwrap();
        assert!(out.status.success());

        let info = crate::workspace::git_worktree_info(&repo).unwrap();
        let space = crate::workspace::git_space_metadata(&repo).unwrap();
        let empty_reserved = std::collections::HashSet::new();
        let existing_wt = choose_impl_worktree_path(
            &wt_root,
            &space.repo_name,
            "feat/preexisting",
            "impl-1",
            &empty_reserved,
        )
        .unwrap();
        let err = provision_isolated_impl_worktree(
            &info.repo_root,
            &existing_wt,
            "feat/preexisting",
            "HEAD",
        )
        .unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert!(
            crate::worktree::local_branch_exists(&info.repo_root, "feat/preexisting", false)
                .unwrap()
        );

        // Failing post-checkout hook leaves git returning non-zero after creating checkout+branch:
        // provision_isolated_impl_worktree must roll back both so a subsequent retry succeeds.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hook = repo.join(".git/hooks/post-checkout");
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

            let hook_wt = choose_impl_worktree_path(
                &wt_root,
                &space.repo_name,
                "feat/hook-fail",
                "impl-2",
                &empty_reserved,
            )
            .unwrap();
            assert!(provision_isolated_impl_worktree(
                &info.repo_root,
                &hook_wt,
                "feat/hook-fail",
                "HEAD",
            )
            .is_err());
            assert!(!hook_wt.exists());
            assert!(!crate::worktree::local_branch_exists(
                &info.repo_root,
                "feat/hook-fail",
                false
            )
            .unwrap());

            // Remove the failing hook and confirm the same branch succeeds cleanly.
            std::fs::remove_file(&hook).unwrap();
            provision_isolated_impl_worktree(&info.repo_root, &hook_wt, "feat/hook-fail", "HEAD")
                .unwrap();
            assert!(hook_wt.join("README.md").is_file());
            assert_eq!(
                crate::workspace::git_branch(&hook_wt).as_deref(),
                Some("feat/hook-fail")
            );
            rollback_impl_worktree(&info.repo_root, &hook_wt, "feat/hook-fail");
            assert!(!hook_wt.exists());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deferred_launch_runs_worktree_creation_off_app_loop() {
        let dir = unique_temp_dir("deferred-launch");
        let repo = dir.join("repo");
        let wt_root = dir.join("worktrees");
        init_test_repo(&repo);

        let (mut app, _parent_pane, parent_public_id, _parent_tid, _parent_rx) =
            test_app_with_parent_runtime();
        app.state.worktree_directory = wt_root.clone();
        let workspace_id = app.public_workspace_id(0);
        let (respond_tx, respond_rx) = std::sync::mpsc::channel();

        let request = Request {
            id: "req_impl_launch".into(),
            method: crate::api::schema::Method::AgentHandoffImplement(
                AgentHandoffImplementParams {
                    repo_root: repo.to_string_lossy().into_owned(),
                    branch: Some("feat/deferred-wt".into()),
                    base: Some("HEAD".into()),
                    task: ImplementTask {
                        parent_pane_id: Some(parent_public_id),
                        workspace_id,
                        kind: "codex".into(),
                        plan: "# Plan\nShip feature.".into(),
                        model: None,
                        effort: None,
                        env: None,
                    },
                },
            ),
        };

        assert!(app.handle_deferred_implement_api_request(request, respond_tx));
        // Background thread sends ImplWorktreeReady event.
        let event = tokio::time::timeout(Duration::from_secs(5), app.event_rx.recv())
            .await
            .expect("timed out waiting for ImplWorktreeReady")
            .expect("event channel closed");
        let AppEvent::ImplWorktreeReady(ready) = event else {
            panic!("expected ImplWorktreeReady, got {event:?}");
        };
        assert!(ready.result.is_ok(), "{:?}", ready.result);
        assert!(ready.worktree_path.starts_with(&wt_root));
        assert_eq!(ready.branch, "feat/deferred-wt");
        assert!(ready.worktree_path.join("README.md").is_file());

        // Clean up the worktree and allocated files without spawning a real codex process.
        rollback_impl_worktree(
            &ready.git.as_ref().unwrap().source_repo_root,
            &ready.worktree_path,
            &ready.branch,
        );
        cleanup_allocated_files(&ready.allocated);
        let _ = respond_rx;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_implementations_survive_live_server_handoff() {
        for mode in [
            ImplMode::Git,
            ImplMode::Bet {
                name: "test-bet".into(),
            },
            ImplMode::Direct,
        ] {
            exercise_impl_restore(mode, false).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_restores_callbacks_and_tokens_by_public_pane_id() {
        for mode in [
            ImplMode::Git,
            ImplMode::Bet {
                name: "test-bet".into(),
            },
            ImplMode::Direct,
        ] {
            exercise_impl_restore(mode, true).await;
        }
    }

    #[cfg(unix)]
    async fn exercise_impl_restore(mode: ImplMode, cold: bool) {
        let dir = unique_temp_dir("live-handoff");
        let mut next_seq = 5;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut old_app, _parent_pane, parent_public_id, _parent_tid, _parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = old_app.state.workspaces[0].test_add_tab(Some("Impl · feat/demo"));
        old_app.state.ensure_test_terminals();
        let old_pane = old_app.state.workspaces[0].tabs[impl_tab].root_pane;
        let old_public_id = old_app.public_pane_id(0, old_pane).unwrap();
        old_app.pending_implementations.insert(
            old_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id.clone()),
                &old_public_id,
                &files,
            ),
        );

        let pending = old_app.pending_implementations.get_mut(&old_pane).unwrap();
        pending.mode = mode.clone();
        if mode != ImplMode::Git {
            pending.branch.clear();
        }
        let mut json = serde_json::to_value(old_app.capture_handoff_implementations()).unwrap();
        if mode == ImplMode::Git {
            // Servers predating the new modes did not write this field.
            json[0].as_object_mut().unwrap().remove("mode");
        }
        let decoded: Vec<HandoffImplementationState> = serde_json::from_value(json).unwrap();
        assert_eq!(decoded[0].mode, mode);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].impl_id, "impl-5");

        // Restore into a new App with the preserved workspace ID (as restore_handoff does)
        // and a remapped pane ID via pane_id_aliases.
        let (mut new_app, new_parent, _new_parent_pub, _new_parent_tid, mut new_parent_rx) =
            test_app_with_parent_runtime();
        new_app.state.workspaces[0].id = old_app.state.workspaces[0].id.clone();
        let new_tab = new_app.state.workspaces[0].test_add_tab(Some("Impl · feat/demo"));
        new_app.state.ensure_test_terminals();
        let new_pane = new_app.state.workspaces[0].tabs[new_tab].root_pane;
        if cold {
            let mut snapshot = crate::persist::capture(
                &old_app.state.workspaces,
                &old_app.state.terminals,
                &old_app.terminal_runtimes,
                Some(0),
                0,
            );
            snapshot.implementations = old_app.capture_implementations();
            // Even a raw ID collision must not attach the child to the parent.
            snapshot.implementations.active[0].pane_raw_id = new_parent.raw();
            let mut missing = snapshot.implementations.active[0].clone();
            missing.impl_pane_id = "wUnknown:p1".into();
            missing.impl_id = "impl-99".into();
            snapshot.implementations.active.push(missing);
            let json = serde_json::to_string(&snapshot).unwrap();
            let restored = crate::persist::parse_snapshot(&json).unwrap();
            new_app.restore_implementations(restored.implementations);
            assert_eq!(new_app.pending_implementations.len(), 1);
            assert_eq!(new_app.next_impl_seq, 6);
        } else {
            new_app
                .state
                .pane_id_aliases
                .insert(decoded[0].pane_raw_id, new_pane);
            new_app.restore_handoff_implementations(decoded);
        }
        assert!(new_app.pending_implementations.contains_key(&new_pane));
        assert!(new_app.next_impl_seq >= 6);

        // Metadata tokens are restored onto the terminal for sidebar grouping.
        let new_tid = new_app.state.workspaces[0]
            .terminal_id(new_pane)
            .unwrap()
            .clone();
        let tokens = new_app.state.terminals[&new_tid].metadata_tokens.values();
        assert_eq!(
            tokens
                .get(crate::api::review::AGENT_ROLE)
                .map(String::as_str),
            Some("implementer")
        );
        assert_eq!(
            tokens
                .get(crate::api::implement::IMPL_ID)
                .map(String::as_str),
            Some("impl-5")
        );

        assert_eq!(tokens["herdr_impl_mode"], mode.label());
        assert_eq!(tokens["herdr_impl_parent"], parent_public_id);
        assert_eq!(tokens["herdr_impl_cwd"], "/tmp/wt/feat-demo");
        assert_eq!(
            tokens.contains_key("herdr_impl_branch"),
            mode == ImplMode::Git
        );
        assert_eq!(
            tokens.contains_key("herdr_impl_worktree"),
            mode != ImplMode::Direct
        );
        assert_eq!(
            tokens.contains_key("herdr_impl_bet_name"),
            matches!(mode, ImplMode::Bet { .. })
        );

        // Finish callback still fires to parent after handoff!
        std::fs::write(&files.report_path, "## Summary\nRestored ok.").unwrap();
        new_app.handle_impl_pane_state_update(&make_update(
            new_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let delivered = recv_submitted(&mut new_parent_rx).await;
        assert!(delivered.contains("[impl-5] finished"), "{delivered}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn busy_parent_batches_completions_without_an_idle_event() {
        let (mut app, _, public, tid, mut rx) = test_app_with_parent_runtime();
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Working;
        for id in ["impl-27", "impl-28"] {
            app.deliver_or_queue_impl_notification(
                id.into(),
                ImplDeliveryKind::Finished,
                public.clone(),
                format!("[{id}] finished"),
            );
        }
        assert_eq!(app.pending_impl_retry_parents.len(), 1);
        assert_eq!(app.deferred_impl_deliveries.len(), 2);
        assert!(rx.try_recv().is_err());
        // A timer alone cannot authorize submission or consume a write retry.
        for _ in 0..=MAX_DELIVERY_RETRIES {
            app.flush_deferred_impl_deliveries(&public, None);
            assert_eq!(app.pending_impl_retry_parents.len(), 1);
            assert_eq!(app.deferred_impl_deliveries.len(), 2);
            assert!(app
                .deferred_impl_deliveries
                .iter()
                .all(|item| item.retries == 0));
        }
        // No parent update is dispatched. The scheduled retry must drain the queue.
        app.state.terminals.get_mut(&tid).unwrap().state = AgentState::Idle;
        let event = tokio::time::timeout(Duration::from_secs(2), app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        app.handle_internal_event_with_pane_updates(event);
        assert_eq!(
            recv_submitted(&mut rx).await,
            "[impl-27] finished ; [impl-28] finished"
        );
        assert!(app.deferred_impl_deliveries.is_empty());
        assert!(app.pending_impl_retry_parents.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn implementer_callback_waits_for_parent_draft_on_first_attempt_and_retry() {
        let (mut app, _, public, tid, mut rx) = test_app_with_parent_runtime();
        let runtime = app.terminal_runtimes.get(&tid).unwrap();
        runtime.test_process_pty_bytes("\x1b[H\x1b[2J› unfinished".as_bytes());
        app.deliver_or_queue_impl_notification(
            "impl-1".into(),
            ImplDeliveryKind::Finished,
            public.clone(),
            "[impl-1] finished".into(),
        );
        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        for _ in 0..=MAX_DELIVERY_RETRIES {
            app.flush_deferred_impl_deliveries(&public, None);
            assert_eq!(app.deferred_impl_deliveries[0].retries, 0);
            assert!(app.pending_impl_retry_parents.contains(&public));
        }
        assert!(rx.try_recv().is_err());
        app.terminal_runtimes
            .get(&tid)
            .unwrap()
            .test_process_pty_bytes(b"\x1b[1;3H\x1b[K\x1b[2m\x1b[38;2;224;224;224m\x1b[48;2;58;58;58mAsk Codex to do anything\x1b[0m");
        let event = tokio::time::timeout(Duration::from_secs(2), app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        app.handle_internal_event_with_pane_updates(event);
        assert_eq!(recv_submitted(&mut rx).await, "[impl-1] finished");
        assert!(app.deferred_impl_deliveries.is_empty());
        assert!(rx.try_recv().is_err());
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
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;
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
        app.schedule_impl_delivery_retry(parent_public_id.clone(), IMPL_DELIVERY_RETRY_DELAY, None);
        app.schedule_impl_delivery_retry(parent_public_id.clone(), IMPL_DELIVERY_RETRY_DELAY, None);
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

    #[tokio::test]
    async fn stalled_turn_after_direct_tab_answer_delivers_idle_without_update() {
        let dir = unique_temp_dir("direct-stall");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, _parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · direct-stall"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_public_id = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(parent_public_id),
                &impl_public_id,
                &files,
            ),
        );

        // 1. Question delivered.
        std::fs::write(&files.question_path, "Need decision on A/B").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(recv_submitted(&mut parent_rx)
            .await
            .contains("needs decision"));
        super::super::handoff_prompt::redraw_parent(&app, &parent_tid).await;

        // 2. User answers directly in tab; implementer truncates question.md and stalls without report.
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        std::fs::write(&files.question_path, "").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let delivered = recv_submitted(&mut parent_rx).await;
        assert!(delivered.contains("idle without update"), "{delivered}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_deliveries_survive_live_server_handoff() {
        exercise_queued_restore(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queued_completion_waits_for_parent_resume_after_restart() {
        exercise_queued_restore(true).await;
    }

    #[cfg(unix)]
    async fn exercise_queued_restore(cold: bool) {
        let dir = unique_temp_dir("handoff-queued");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut old_app, _old_parent, old_parent_pub, old_parent_tid, _old_rx) =
            test_app_with_parent_runtime();
        old_app
            .state
            .terminals
            .get_mut(&old_parent_tid)
            .unwrap()
            .state = AgentState::Working;

        let impl_tab = old_app.state.workspaces[0].test_add_tab(Some("Impl · queued"));
        old_app.state.ensure_test_terminals();
        let old_pane = old_app.state.workspaces[0].tabs[impl_tab].root_pane;
        let old_impl_pub = old_app.public_pane_id(0, old_pane).unwrap();
        old_app.pending_implementations.insert(
            old_pane,
            make_pending(&files.impl_id, Some(old_parent_pub), &old_impl_pub, &files),
        );

        // Implementer finishes while parent is Working -> notification queued in deferred_impl_deliveries.
        std::fs::write(&files.report_path, "## Summary\nDone.").unwrap();
        old_app.handle_impl_pane_state_update(&make_update(
            old_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(old_app.deferred_impl_deliveries.len(), 1);

        let captured_impls = old_app.capture_handoff_implementations();
        let captured_deliveries = old_app.capture_handoff_impl_deliveries();
        let deliveries_json = serde_json::to_string(&captured_deliveries).unwrap();
        let decoded_deliveries: Vec<PendingImplDelivery> =
            serde_json::from_str(&deliveries_json).unwrap();

        let (mut new_app, new_parent, _new_parent_pub, new_parent_tid, mut new_parent_rx) =
            test_app_with_parent_runtime();
        new_app.state.workspaces[0].id = old_app.state.workspaces[0].id.clone();
        new_app
            .state
            .terminals
            .get_mut(&new_parent_tid)
            .unwrap()
            .state = AgentState::Working;
        let new_tab = new_app.state.workspaces[0].test_add_tab(Some("Impl · queued"));
        new_app.state.ensure_test_terminals();
        let new_pane = new_app.state.workspaces[0].tabs[new_tab].root_pane;
        new_app
            .state
            .pane_id_aliases
            .insert(captured_impls[0].pane_raw_id, new_pane);

        if cold {
            let json = serde_json::to_string(&old_app.capture_implementations()).unwrap();
            new_app.restore_implementations(serde_json::from_str(&json).unwrap());
            let terminal = new_app.state.terminals.get_mut(&new_parent_tid).unwrap();
            terminal.state = AgentState::Idle;
            terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: vec!["codex".into(), "resume".into()],
                dedupe_key: "parent".into(),
            });
            new_app.flush_deferred_impl_deliveries_for_pane(0, new_parent, None);
            assert!(new_parent_rx.try_recv().is_err());
            new_app
                .state
                .terminals
                .get_mut(&new_parent_tid)
                .unwrap()
                .pending_agent_resume_plan = None;
        } else {
            new_app.restore_handoff_implementations(captured_impls);
            new_app.restore_handoff_impl_deliveries(decoded_deliveries);
        }
        assert_eq!(new_app.deferred_impl_deliveries.len(), 1);

        // Parent becomes Idle after handoff -> queued finished callback is delivered!
        new_app
            .state
            .terminals
            .get_mut(&new_parent_tid)
            .unwrap()
            .state = AgentState::Idle;
        new_app.handle_impl_pane_state_update(&make_update(
            new_parent,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        let delivered = recv_submitted(&mut new_parent_rx).await;
        assert!(delivered.contains("[impl-1] finished"), "{delivered}");
        assert!(new_app.deferred_impl_deliveries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_launches_reserve_branches_and_colliding_worktree_paths() {
        let dir = unique_temp_dir("concurrent-wt");
        let repo = dir.join("repo");
        let wt_root = dir.join("worktrees");
        init_test_repo(&repo);

        let (mut app, _parent_pane, parent_public_id, _parent_tid, _parent_rx) =
            test_app_with_parent_runtime();
        app.state.worktree_directory = wt_root.clone();
        let workspace_id = app.public_workspace_id(0);

        let make_req = |id: &str, branch: &str| Request {
            id: id.into(),
            method: crate::api::schema::Method::AgentHandoffImplement(
                AgentHandoffImplementParams {
                    repo_root: repo.to_string_lossy().into_owned(),
                    branch: Some(branch.into()),
                    base: Some("HEAD".into()),
                    task: ImplementTask {
                        parent_pane_id: Some(parent_public_id.clone()),
                        workspace_id: workspace_id.clone(),
                        kind: "codex".into(),
                        plan: "# Plan\nShip feature.".into(),
                        model: None,
                        effort: None,
                        env: None,
                    },
                },
            ),
        };

        // 1. Overlapping same-branch launches: second is rejected immediately without
        //    touching or deleting the first launch's worktree.
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        assert!(app.handle_deferred_implement_api_request(make_req("r1", "feat/same"), tx1));
        assert!(app.handle_deferred_implement_api_request(make_req("r2", "feat/same"), tx2));
        let dup_resp = rx2.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(dup_resp.contains("already in progress"), "{dup_resp}");

        let ev1 = tokio::time::timeout(Duration::from_secs(5), app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let AppEvent::ImplWorktreeReady(r1) = ev1 else {
            panic!("expected ImplWorktreeReady");
        };
        assert!(r1.result.is_ok(), "{:?}", r1.result);
        assert!(r1.worktree_path.join("README.md").is_file());
        app.pending_impl_worktree_paths
            .remove(&r1.git.as_ref().unwrap().checkout_key);
        app.pending_impl_branches
            .remove(&(r1.git.as_ref().unwrap().repo_key.clone(), r1.branch.clone()));

        // 2. Overlapping distinct branches with colliding slug (`feat/a-b` and `feat/a/b`):
        //    reservation assigns distinct checkout paths and BOTH succeed cleanly.
        let (tx3, _rx3) = std::sync::mpsc::channel();
        let (tx4, _rx4) = std::sync::mpsc::channel();
        assert!(app.handle_deferred_implement_api_request(make_req("r3", "feat/a-b"), tx3));
        assert!(app.handle_deferred_implement_api_request(make_req("r4", "feat/a/b"), tx4));

        let mut results = Vec::new();
        for _ in 0..2 {
            let ev = tokio::time::timeout(Duration::from_secs(5), app.event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let AppEvent::ImplWorktreeReady(ready) = ev else {
                panic!("expected ImplWorktreeReady");
            };
            results.push(ready);
        }
        assert_ne!(results[0].worktree_path, results[1].worktree_path);
        for ready in &results {
            assert!(ready.result.is_ok(), "{:?}", ready.result);
            assert!(ready.worktree_path.join("README.md").is_file());
            rollback_impl_worktree(
                &ready.git.as_ref().unwrap().source_repo_root,
                &ready.worktree_path,
                &ready.branch,
            );
            cleanup_allocated_files(&ready.allocated);
        }

        rollback_impl_worktree(
            &r1.git.as_ref().unwrap().source_repo_root,
            &r1.worktree_path,
            &r1.branch,
        );
        cleanup_allocated_files(&r1.allocated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn worktree_create_honors_pending_impl_reservation_and_needs_decision_evicts_on_working()
    {
        let dir = unique_temp_dir("wt-race-and-evict");
        let repo = dir.join("repo");
        let wt_root = dir.join("worktrees");
        init_test_repo(&repo);

        let (mut app, parent_pane, parent_public_id, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();
        app.state.worktree_directory = wt_root.clone();
        let workspace_id = app.public_workspace_id(0);

        // 1. Implementer launch reserves branch & checkout; concurrent worktree.create is rejected.
        let (tx_impl, _rx_impl) = std::sync::mpsc::channel();
        let impl_req = Request {
            id: "r_impl".into(),
            method: crate::api::schema::Method::AgentHandoffImplement(
                AgentHandoffImplementParams {
                    repo_root: repo.to_string_lossy().into_owned(),
                    branch: Some("feat/race-branch".into()),
                    base: Some("HEAD".into()),
                    task: ImplementTask {
                        parent_pane_id: Some(parent_public_id.clone()),
                        workspace_id: workspace_id.clone(),
                        kind: "codex".into(),
                        plan: "# Plan".into(),
                        model: None,
                        effort: None,
                        env: None,
                    },
                },
            ),
        };
        assert!(app.handle_deferred_implement_api_request(impl_req, tx_impl));

        let (tx_wt, rx_wt) = std::sync::mpsc::channel();
        let wt_req = Request {
            id: "r_wt".into(),
            method: crate::api::schema::Method::WorktreeCreate(
                crate::api::schema::WorktreeCreateParams {
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    branch: Some("feat/race-branch".into()),
                    base: Some("HEAD".into()),
                    ..Default::default()
                },
            ),
        };
        assert!(app.handle_deferred_worktree_api_request(wt_req, tx_wt, false));
        let wt_resp = rx_wt.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            wt_resp.contains("\"code\":\"worktree_operation_in_progress\""),
            "{wt_resp}"
        );

        let ev = tokio::time::timeout(Duration::from_secs(5), app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let AppEvent::ImplWorktreeReady(ready) = ev else {
            panic!("expected ImplWorktreeReady");
        };
        assert!(ready.result.is_ok(), "{:?}", ready.result);
        assert!(ready.worktree_path.join("README.md").is_file());
        rollback_impl_worktree(
            &ready.git.as_ref().unwrap().source_repo_root,
            &ready.worktree_path,
            &ready.branch,
        );
        cleanup_allocated_files(&ready.allocated);

        // 2. Queued NeedsDecision is evicted when implementer returns to Working.
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;
        let tab = app.state.workspaces[0].test_add_tab(Some("Impl · evict"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[tab].root_pane;
        let impl_pub = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(&files.impl_id, Some(parent_public_id), &impl_pub, &files),
        );

        std::fs::write(&files.question_path, "Option A or B?").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_impl_deliveries.len(), 1);
        assert_eq!(
            app.deferred_impl_deliveries[0].kind,
            ImplDeliveryKind::NeedsDecision
        );

        // Implementer resumes Working -> stale NeedsDecision is evicted.
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Idle,
            AgentState::Working,
            false,
        ));
        assert!(app.deferred_impl_deliveries.is_empty());

        // Parent becomes Idle -> nothing stale delivered.
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        app.handle_impl_pane_state_update(&make_update(
            parent_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert!(parent_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn flush_delivers_queued_callback_after_launcher_pane_moves_workspaces() {
        let dir = unique_temp_dir("moved-parent");
        let mut next_seq = 1;
        let files = allocate_impl_files(&dir, &mut next_seq, "# Plan").unwrap();
        let (mut app, parent_pane, old_parent_pub, parent_tid, mut parent_rx) =
            test_app_with_parent_runtime();
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Working;

        let impl_tab = app.state.workspaces[0].test_add_tab(Some("Impl · move"));
        app.state.ensure_test_terminals();
        let impl_pane = app.state.workspaces[0].tabs[impl_tab].root_pane;
        let impl_pub = app.public_pane_id(0, impl_pane).unwrap();
        app.pending_implementations.insert(
            impl_pane,
            make_pending(
                &files.impl_id,
                Some(old_parent_pub.clone()),
                &impl_pub,
                &files,
            ),
        );

        // Move the launcher pane to a brand-new workspace while Working (changes its public ID).
        let move_resp = app.handle_pane_move(
            "move_1".into(),
            crate::api::schema::PaneMoveParams {
                pane_id: old_parent_pub.clone(),
                destination: crate::api::schema::PaneMoveDestination::NewWorkspace {
                    label: Some("moved".into()),
                    tab_label: None,
                },
                focus: false,
            },
        );
        assert!(move_resp.contains("\"type\":\"pane_move\""), "{move_resp}");
        let (new_ws_idx, moved_pane) = app.parse_pane_id(&old_parent_pub).unwrap();
        assert_eq!(moved_pane, parent_pane);
        assert_ne!(new_ws_idx, 0);
        let new_parent_pub = app.public_pane_id(new_ws_idx, parent_pane).unwrap();
        assert_ne!(new_parent_pub, old_parent_pub);

        // Implementer finishes while moved launcher is still Working -> queued under old_parent_pub.
        std::fs::write(&files.report_path, "## Summary\nDone after move.").unwrap();
        app.handle_impl_pane_state_update(&make_update(
            impl_pane,
            AgentState::Working,
            AgentState::Idle,
            false,
        ));
        assert_eq!(app.deferred_impl_deliveries.len(), 1);

        // Moved launcher becomes Idle in new_ws_idx -> callback flushes via resolved PaneId!
        app.state.terminals.get_mut(&parent_tid).unwrap().state = AgentState::Idle;
        let mut parent_idle =
            make_update(parent_pane, AgentState::Working, AgentState::Idle, false);
        parent_idle.ws_idx = new_ws_idx;
        app.handle_impl_pane_state_update(&parent_idle);

        let delivered = recv_submitted(&mut parent_rx).await;
        assert!(delivered.contains("[impl-1] finished"), "{delivered}");
        assert!(app.deferred_impl_deliveries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
