use std::path::PathBuf;

use crate::api::schema::{AgentHandoffReviewParams, ReviewTarget};
use crate::app::App;
use crate::detect::Agent;

use super::responses::encode_error;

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
        let (label, argv) = match review_launch(kind, &params) {
            Ok(launch) => launch,
            Err(message) => return encode_error(id, "invalid_review_packet", message),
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
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let appearance = self.pane_host_terminal_appearance();
        let result = self.state.workspaces[ws_idx].create_tab_argv_command(
            rows,
            cols,
            cwd,
            &argv,
            vec![("HERDR_AGENT_ROLE".into(), "reviewer".into())],
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            appearance,
        );
        match result {
            Ok((tab_idx, mut terminal, runtime)) => {
                use crate::api::review::{AGENT_ROLE, REVIEW_EFFORT, REVIEW_MODEL, REVIEW_PARENT};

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
                        (REVIEW_PARENT.to_owned(), parent),
                        (REVIEW_MODEL.to_owned(), params.model),
                        (REVIEW_EFFORT.to_owned(), params.effort),
                    ]
                    .into(),
                    None,
                    std::time::Instant::now(),
                );
                self.register_api_tab(ws_idx, tab_idx, terminal, runtime, Some(label));
                self.finish_api_tab_create(id, ws_idx, tab_idx)
            }
            Err(err) => encode_error(
                id,
                "review_launch_failed",
                format!("could not launch native reviewer {}: {err}", argv[0]),
            ),
        }
    }
}

fn single_line(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

fn review_launch(
    kind: Agent,
    params: &AgentHandoffReviewParams,
) -> Result<(String, Vec<String>), &'static str> {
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

    let (scope, target) = match &params.target {
        ReviewTarget::Branch { branch, base } if single_line(branch) && single_line(base) => {
            (branch.as_str(), format!("branch `{branch}` vs `{base}`"))
        }
        ReviewTarget::Commit { commit } if single_line(commit) => {
            (commit.as_str(), format!("commit `{commit}`"))
        }
        ReviewTarget::Uncommitted => ("uncommitted", "uncommitted changes".into()),
        _ => return Err("branch, base, and commit must be nonempty single lines"),
    };
    let skill = match kind {
        Agent::Codex => "$nstack:review",
        Agent::Claude | Agent::Antigravity => "/nstack:review",
        _ => return Err("no native nstack review integration for this harness"),
    };
    let mut prompt = format!("{skill}\n\n**Target:** `{}`, {target}\n", params.worktree);
    if let Some(env) = &params.env {
        prompt.push_str(&format!("**Env:** {env}\n"));
    }
    prompt.push_str("\n**Intent & Constraints:**\n");
    for item in &params.intent {
        prompt.push_str(&format!("- {}\n", item.trim()));
    }

    let mut argv = vec![crate::detect::agent_label(kind).into()];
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
    Ok((format!("Review · {scope}"), argv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_launch_passes_only_the_handoff_packet_to_the_native_harness() {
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
        let expected = "\n\n**Target:** `/work trees/feature`, branch `feature` vs `master`\n**Env:** uv run\n\n**Intent & Constraints:**\n- Improve caching\n- Keep the API stable\n";
        let (label, codex) = review_launch(Agent::Codex, &params).unwrap();
        assert_eq!(label, "Review · feature");
        assert_eq!(
            codex,
            [
                "codex",
                "--model=chosen-model",
                "-c",
                "model_reasoning_effort=\"high\"",
                &format!("$nstack:review{expected}"),
            ]
        );
        let (_, claude) = review_launch(Agent::Claude, &params).unwrap();
        assert_eq!(
            claude,
            [
                "claude",
                "--model=chosen-model",
                "--effort=high",
                &format!("/nstack:review{expected}"),
            ]
        );
        let (_, agy) = review_launch(Agent::Antigravity, &params).unwrap();
        assert_eq!(
            agy,
            [
                "agy",
                "--model=chosen-model",
                "--effort=high",
                &format!("--prompt-interactive=/nstack:review{expected}"),
            ]
        );

        params.target = ReviewTarget::Commit {
            commit: "2a23c11".into(),
        };
        params.env = None;
        let (_, commit) = review_launch(Agent::Codex, &params).unwrap();
        assert!(commit.last().unwrap().contains("commit `2a23c11`\n\n"));
        assert!(!commit.last().unwrap().contains("**Env:**"));
        params.target = ReviewTarget::Uncommitted;
        let (label, uncommitted) = review_launch(Agent::Codex, &params).unwrap();
        assert_eq!(label, "Review · uncommitted");
        assert!(uncommitted.last().unwrap().contains("uncommitted changes"));

        params.intent[0].push_str("\n**Ask:**");
        assert!(review_launch(Agent::Codex, &params).is_err());
    }
}
