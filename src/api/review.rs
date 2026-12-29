use std::path::Path;
use std::time::Duration;

use crate::detect::{agent_label, parse_agent_label, Agent};

use super::schema::AgentHandoffReviewParams;

// Shared metadata on the reviewer terminal, also available through agent.get.
pub(crate) const AGENT_ROLE: &str = "herdr_agent_role";
pub(crate) const REVIEW_ID: &str = "herdr_review_id";
pub(crate) const REVIEW_REPORT: &str = "herdr_review_report";
pub(crate) const REVIEW_PARENT: &str = "herdr_review_parent";
pub(crate) const REVIEW_MODEL: &str = "herdr_review_model";
pub(crate) const REVIEW_EFFORT: &str = "herdr_review_effort";

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn harness(kind: &str) -> Result<Agent, String> {
    match parse_agent_label(kind) {
        Some(kind @ (Agent::Codex | Agent::Claude | Agent::Antigravity)) => Ok(kind),
        _ => Err(format!(
            "native nstack review handoff is unavailable for {kind:?}"
        )),
    }
}

/// Check the plugin in the target machine and worktree using the harness CLI.
/// This runs on the socket worker before sending the launch to the app loop.
pub(super) fn check_availability(
    params: &AgentHandoffReviewParams,
) -> Result<(), (&'static str, String)> {
    let kind = harness(&params.kind).map_err(|message| ("review_unavailable", message))?;
    let cwd = Path::new(&params.worktree);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err((
            "invalid_review_worktree",
            "worktree must be an absolute path to an existing directory on the server".into(),
        ));
    }

    let program = agent_label(kind);
    let mut command = crate::noninteractive_process::command(program);
    command.args(["plugin", "list", "--json"]).current_dir(cwd);
    if kind == Agent::Codex {
        command.args(["--marketplace", "nstack"]);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| ("review_probe_failed", err.to_string()))?;
    let output = runtime
        .block_on(async {
            let mut command = tokio::process::Command::from(command);
            command.kill_on_drop(true);
            tokio::time::timeout(PROBE_TIMEOUT, command.output()).await
        })
        .map_err(|_| {
            (
                "review_probe_failed",
                format!("{program} plugin list timed out"),
            )
        })?
        .map_err(|err| {
            (
                "review_unavailable",
                format!("could not run {program}: {err}"),
            )
        })?;
    if !output.status.success() {
        return Err((
            "review_probe_failed",
            format!(
                "{program} plugin list failed ({}); run it in the review worktree for details",
                output.status
            ),
        ));
    }
    let plugins: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        (
            "review_probe_failed",
            format!("{program} plugin list did not return JSON"),
        )
    })?;
    if !has_review_skill(kind, &plugins) {
        return Err((
            "review_skill_unavailable",
            format!("enable nstack 1.1.0 or newer in {program} on the target machine"),
        ));
    }
    Ok(())
}

fn has_review_skill(kind: Agent, plugins: &serde_json::Value) -> bool {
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
                && match kind {
                    Agent::Codex => entry["version"].as_str().is_some_and(|version| {
                        let mut parts = version.split('.');
                        let major = parts.next().and_then(|part| part.parse::<u64>().ok());
                        let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
                        matches!(major, Some(2..))
                            || (major == Some(1) && matches!(minor, Some(1..)))
                    }),
                    Agent::Claude => entry["installPath"].as_str().is_some_and(|path| {
                        Path::new(path).join("skills/review/SKILL.md").is_file()
                    }),
                    Agent::Antigravity => entry["skills"]
                        .as_array()
                        .is_some_and(|skills| skills.iter().any(|skill| skill == "review")),
                    _ => false,
                }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_review_availability_requires_an_enabled_review_skill() {
        let codex_plugin = |version, enabled| {
            json!({
                "installed": [{"pluginId": "nstack@nstack", "enabled": enabled, "version": version}]
            })
        };
        assert!(has_review_skill(Agent::Codex, &codex_plugin("1.1.0", true)));
        assert!(!has_review_skill(
            Agent::Codex,
            &codex_plugin("1.0.0", true)
        ));
        assert!(!has_review_skill(
            Agent::Codex,
            &codex_plugin("1.1.0", false)
        ));

        let cache = std::env::temp_dir().join(format!("herdr-review-test-{}", std::process::id()));
        let claude = json!([{"id": "nstack@nstack", "enabled": true, "installPath": cache}]);
        let missing = !has_review_skill(Agent::Claude, &claude);
        let skill = cache.join("skills/review/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(skill, "# Review").unwrap();
        let available = has_review_skill(Agent::Claude, &claude);
        std::fs::remove_dir_all(cache).unwrap();
        assert!(missing);
        assert!(available);

        let agy_plugin = |skills| json!([{"name": "nstack", "enabled": true, "skills": skills}]);
        assert!(has_review_skill(
            Agent::Antigravity,
            &agy_plugin(vec!["review"])
        ));
        assert!(!has_review_skill(
            Agent::Antigravity,
            &agy_plugin(vec!["bro"])
        ));
        assert!(harness("opencode").is_err());
    }
}
