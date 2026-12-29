//! Group review terminals with their author in the workspace-sorted agent list.
use std::collections::{HashMap, HashSet};

use crate::api::implement::{IMPL_EFFORT, IMPL_MODEL, IMPL_PARENT};
use crate::api::review::{AGENT_ROLE, REVIEW_EFFORT, REVIEW_MODEL, REVIEW_PARENT};
use crate::protocol::ClientShellAgent;

fn token<'a>(agent: &'a ClientShellAgent, key: &str) -> Option<&'a str> {
    agent
        .tokens
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, v)| v.as_str())
}

pub(super) fn parent(agent: &ClientShellAgent) -> Option<&str> {
    token(agent, REVIEW_PARENT).or_else(|| token(agent, IMPL_PARENT))
}

// One endpoint at a time. Stable preorder keeps siblings in tab order even
// when other agents launched between two handoffs. Missing parents are roots.
pub(super) fn ordered(agents: &[ClientShellAgent]) -> Vec<&ClientShellAgent> {
    if !agents.iter().any(|agent| parent(agent).is_some()) {
        return agents.iter().collect();
    }
    let keys = agents
        .iter()
        .map(|a| (&a.workspace_id, a.pane_id.as_str()))
        .collect::<HashSet<_>>();
    let mut children = HashMap::<_, Vec<_>>::new();
    let mut stack = Vec::new();
    for agent in agents.iter().rev() {
        let key = parent(agent).map(|id| (&agent.workspace_id, id));
        if let Some(key) = key.filter(|k| keys.contains(k)) {
            children.entry(key).or_default().push(agent);
        } else {
            stack.push(agent);
        }
    }
    let mut rows = Vec::with_capacity(agents.len());
    while let Some(agent) = stack.pop() {
        rows.push(agent);
        if let Some(mut reviews) = children.remove(&(&agent.workspace_id, agent.pane_id.as_str())) {
            stack.append(&mut reviews);
        }
    }
    // Malformed metadata (e.g. a cycle) must never hide a terminal.
    if rows.len() != agents.len() {
        return agents.iter().collect();
    }
    rows
}

pub(super) fn capitalized(text: &str) -> String {
    let mut value = text.to_owned();
    if let Some(initial) = value.get_mut(..1) {
        initial.make_ascii_uppercase();
    }
    value
}

pub(super) fn role(agent: &ClientShellAgent) -> Option<&str> {
    token(agent, AGENT_ROLE)
        .or_else(|| token(agent, REVIEW_PARENT).map(|_| "reviewer"))
        .or_else(|| token(agent, IMPL_PARENT).map(|_| "implementer"))
}

// Preserve the supplied version and variant. Never infer an alias's version
// from a static list, as the same alias can resolve differently per session.
fn model_name(model: &str) -> String {
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    let model = model
        .strip_prefix("claude-")
        .or_else(|| model.strip_prefix("Claude "))
        .unwrap_or(model);
    if let Some((family, version)) = model.split_once('-') {
        if let Some((major, minor)) = version.split_once('-') {
            let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            if number(major) && number(minor) && minor.len() <= 2 {
                return format!("{} {major}.{minor}", capitalized(family));
            }
        }
        if version.starts_with(|c: char| c.is_ascii_digit()) {
            if family == "gpt" {
                return format!("GPT-{version}");
            }
            return format!("{} {version}", capitalized(family));
        }
    }
    capitalized(model)
}

pub(super) fn details(agent: &ClientShellAgent) -> (String, Option<String>) {
    let model = token(agent, "model")
        .or_else(|| token(agent, REVIEW_MODEL))
        .or_else(|| token(agent, IMPL_MODEL))
        .map(model_name)
        .unwrap_or_else(|| "Default model".into());
    let effort = token(agent, "effort")
        .or_else(|| token(agent, REVIEW_EFFORT))
        .or_else(|| token(agent, IMPL_EFFORT));
    (model, effort.map(capitalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_keep_versions_without_inventing_them() {
        for (id, display) in [
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-fable-5.2", "Fable 5.2"),
            ("Claude Opus 5.6", "Opus 5.6"),
            ("models/sol-6.2", "Sol 6.2"),
            ("noen", "Noen"),
            ("gpt-5.6", "GPT-5.6"),
            ("opus", "Opus"),
        ] {
            assert_eq!(model_name(id), display);
        }
    }
}
