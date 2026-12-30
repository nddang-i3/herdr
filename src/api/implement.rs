use std::path::Path;
use std::time::Duration;

use crate::detect::{agent_label, parse_agent_label, Agent};

use super::schema::{ImplementTarget, Method};

// Shared metadata on the implementer terminal, also available through agent.get.
pub(crate) const IMPL_ID: &str = "herdr_impl_id";
pub(crate) const IMPL_PARENT: &str = "herdr_impl_parent";
pub(crate) const IMPL_WORKTREE: &str = "herdr_impl_worktree";
pub(crate) const IMPL_BRANCH: &str = "herdr_impl_branch";
pub(crate) const IMPL_PLAN: &str = "herdr_impl_plan";
pub(crate) const IMPL_QUESTION: &str = "herdr_impl_question";
pub(crate) const IMPL_REPORT: &str = "herdr_impl_report";
pub(crate) const IMPL_MODEL: &str = "herdr_impl_model";
pub(crate) const IMPL_EFFORT: &str = "herdr_impl_effort";

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn harness(kind: &str) -> Result<Agent, String> {
    match parse_agent_label(kind) {
        Some(kind @ (Agent::Codex | Agent::Claude | Agent::Antigravity)) => Ok(kind),
        _ => Err(format!(
            "native nstack implement handoff is unavailable for {kind:?}"
        )),
    }
}

/// Check the nstack `implement` skill in the target machine and repo using the harness CLI.
/// This runs on the socket worker before sending the launch to the app loop.
pub(super) fn check_availability(method: &Method) -> Result<(), (&'static str, String)> {
    let (task, cwd, non_git) = match method {
        Method::AgentHandoffImplement(p) => (&p.task, Some(Path::new(&p.repo_root)), false),
        Method::AgentHandoffImplementAt(p) => (
            &p.task,
            match &p.target {
                ImplementTarget::Direct { cwd } => Some(Path::new(cwd)),
                ImplementTarget::Bet => None,
            },
            true,
        ),
        _ => return Ok(()),
    };
    let kind = harness(&task.kind).map_err(|message| ("implement_unavailable", message))?;
    let program = agent_label(kind);
    let mut command = crate::noninteractive_process::command(program);
    command.args(["plugin", "list", "--json"]);
    if let Some(cwd) = cwd {
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err((
                "invalid_implement_repo",
                "expected an absolute path to an existing directory on the server".into(),
            ));
        }
        command.current_dir(cwd);
    }
    if kind == Agent::Codex {
        command.args(["--marketplace", "nstack"]);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| ("implement_probe_failed", err.to_string()))?;
    let output = runtime
        .block_on(async {
            let mut command = tokio::process::Command::from(command);
            command.kill_on_drop(true);
            tokio::time::timeout(PROBE_TIMEOUT, command.output()).await
        })
        .map_err(|_| {
            (
                "implement_probe_failed",
                format!("{program} plugin list timed out"),
            )
        })?
        .map_err(|err| {
            (
                "implement_unavailable",
                format!("could not run {program}: {err}"),
            )
        })?;
    if !output.status.success() {
        return Err((
            "implement_probe_failed",
            format!(
                "{program} plugin list failed ({}); run it in the target repository for details",
                output.status
            ),
        ));
    }
    let plugins: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        (
            "implement_probe_failed",
            format!("{program} plugin list did not return JSON"),
        )
    })?;
    let minor = if non_git { 4 } else { 2 };
    if !has_implement_skill(kind, &plugins, non_git) {
        return Err((
            "implement_skill_unavailable",
            format!("enable nstack 1.{minor}.0 or newer in {program} on the target machine"),
        ));
    }
    Ok(())
}

fn has_implement_skill(kind: Agent, plugins: &serde_json::Value, non_git: bool) -> bool {
    let (entries, key, name) = match kind {
        Agent::Codex => (&plugins["installed"], "pluginId", "nstack@nstack"),
        Agent::Claude => (plugins, "id", "nstack@nstack"),
        Agent::Antigravity => (plugins, "name", "nstack"),
        _ => return false,
    };
    entries.as_array().is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry[key] == name
                && entry["enabled"] == true
                && (!(non_git || kind == Agent::Codex)
                    || entry["version"].as_str().is_some_and(|version| {
                        let mut parts = version.split('.');
                        let major = parts.next().and_then(|part| part.parse::<u64>().ok());
                        let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
                        matches!(major, Some(2..))
                            || (major == Some(1)
                                && minor.is_some_and(|v| v >= if non_git { 4 } else { 2 }))
                    }))
                && match kind {
                    Agent::Codex => true,
                    Agent::Claude => entry["installPath"].as_str().is_some_and(|path| {
                        Path::new(path).join("skills/implement/SKILL.md").is_file()
                    }),
                    Agent::Antigravity => entry["skills"]
                        .as_array()
                        .is_some_and(|skills| skills.iter().any(|skill| skill == "implement")),
                    _ => false,
                }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn has_implement_skill(kind: Agent, plugins: &serde_json::Value) -> bool {
        super::has_implement_skill(kind, plugins, false)
    }

    #[test]
    fn non_git_needs_mode_aware_skill() {
        for (version, expected) in [("1.3.0", false), ("1.4.0", true), ("2.0.0", true)] {
            let plugins =
                json!([{"name":"nstack","enabled":true,"skills":["implement"],"version":version}]);
            assert_eq!(
                super::has_implement_skill(Agent::Antigravity, &plugins, true),
                expected
            );
        }
    }

    #[test]
    fn native_implement_availability_requires_an_enabled_implement_skill() {
        let codex_plugin = |version, enabled| {
            json!({
                "installed": [{"pluginId": "nstack@nstack", "enabled": enabled, "version": version}]
            })
        };
        assert!(has_implement_skill(
            Agent::Codex,
            &codex_plugin("1.2.0", true)
        ));
        assert!(has_implement_skill(
            Agent::Codex,
            &codex_plugin("2.0.0", true)
        ));
        assert!(!has_implement_skill(
            Agent::Codex,
            &codex_plugin("1.1.3", true)
        ));
        assert!(!has_implement_skill(
            Agent::Codex,
            &codex_plugin("1.2.0", false)
        ));

        let cache =
            std::env::temp_dir().join(format!("herdr-implement-test-{}", std::process::id()));
        let claude = json!([{"id": "nstack@nstack", "enabled": true, "installPath": cache}]);
        let missing = !has_implement_skill(Agent::Claude, &claude);
        let skill = cache.join("skills/implement/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(skill, "# Implement").unwrap();
        let available = has_implement_skill(Agent::Claude, &claude);
        std::fs::remove_dir_all(cache).unwrap();
        assert!(missing);
        assert!(available);

        let agy_plugin = |skills| json!([{"name": "nstack", "enabled": true, "skills": skills}]);
        assert!(has_implement_skill(
            Agent::Antigravity,
            &agy_plugin(vec!["implement"])
        ));
        assert!(!has_implement_skill(
            Agent::Antigravity,
            &agy_plugin(vec!["review"])
        ));
        assert!(harness("opencode").is_err());
    }
}
