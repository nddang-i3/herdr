//! Client-only task names. Keep custom_label false so manual renames still win.
use super::*;
use crate::protocol::{ClientShellAgent, ClientShellTab};

pub(super) fn numbered(tab: &ClientShellTab) -> bool {
    !tab.custom_label && tab.label.parse::<usize>().is_ok()
}

fn primary<'a>(agents: &'a [ClientShellAgent], tab_id: &str) -> Option<&'a ClientShellAgent> {
    // Split focus and agent recency should not change the tab's identity.
    agents
        .iter()
        .filter(|a| {
            a.tab_id == tab_id && matches!(a.agent.as_deref(), Some("agy" | "claude" | "codex"))
        })
        .min_by_key(|a| &a.pane_id)
}

fn short_title(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty()
        || text.chars().any(char::is_control)
        || text.parse::<usize>().is_ok()
        || matches!(
            text.to_ascii_lowercase().as_str(),
            "claude"
                | "claude code"
                | "codex"
                | "codex cli"
                | "openai codex"
                | "agy"
                | "antigravity"
        )
    {
        return None;
    }
    Some(crate::ui::truncate_end(&text, 26))
}

fn native_title(
    agent: &ClientShellAgent,
    panes: &[crate::protocol::ClientShellPane],
) -> Option<String> {
    if let Some(title) = agent.title.as_deref().and_then(short_title) {
        return Some(title);
    }
    // Agy leaves the launching shell's OSC title in place.
    if agent.agent.as_deref() == Some("agy") {
        return None;
    }
    let raw = agent
        .terminal_title_stripped
        .as_deref()
        .or(agent.terminal_title.as_deref())?;
    let title = crate::terminal::stripped_terminal_title(raw)?;
    let title = if agent.agent.as_deref() == Some("codex") {
        title
            .rsplit_once(" | ")
            .map_or(title.as_str(), |(task, _)| task.trim())
    } else {
        title.as_str()
    };
    if title.starts_with(['/', '~']) || title.contains(":/") || title.contains(":~") {
        return None;
    }
    if let Some(pane) = panes.iter().find(|p| p.pane_id == agent.pane_id) {
        for dir in [pane.cwd.as_deref(), pane.foreground_cwd.as_deref()]
            .into_iter()
            .flatten()
        {
            if dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next() == Some(title) {
                return None;
            }
        }
    }
    short_title(title)
}

pub(super) fn project(snapshot: &mut ClientShellSnapshot, previous: Option<&ClientShellSnapshot>) {
    let previous = previous.filter(|old| old.boot_id == snapshot.boot_id);
    for tab in snapshot.tabs.iter_mut().filter(|t| numbered(t)) {
        let Some(agent) = primary(&snapshot.agents, &tab.tab_id) else {
            continue;
        };
        let title = native_title(agent, &snapshot.panes).or_else(|| {
            // Keep a prompt after it scrolls away, only for the same running harness.
            let old = previous?;
            let prior = primary(&old.agents, &tab.tab_id)?;
            if prior.pane_id != agent.pane_id || prior.agent != agent.agent {
                return None;
            }
            let last = old.tabs.iter().find(|t| t.tab_id == tab.tab_id)?;
            (!last.custom_label && !numbered(last)).then(|| last.label.clone())
        });
        if let Some(title) = title {
            tab.label = title;
        }
    }
}

impl ClientShellState {
    pub(super) fn learn_task_tab(&mut self) -> bool {
        let (Some(snapshot), Some(surface)) =
            (self.snapshot.as_deref_mut(), self.pane_surface.as_ref())
        else {
            return false;
        };
        if self.config.chat_block_bg.is_none()
            || self.overlay.is_some()
            || surface.popup.is_some()
            || surface.boot_id != snapshot.boot_id
            || surface.projection_revision != snapshot.revision
        {
            return false;
        }
        let Some(id) = snapshot.focused_tab_id.as_deref() else {
            return false;
        };
        let Some(index) = snapshot
            .tabs
            .iter()
            .position(|tab| tab.tab_id == id && numbered(tab))
        else {
            return false;
        };
        let Some(agent) = primary(&snapshot.agents, id) else {
            return false;
        };
        let Some(title) =
            chat_blocks::first_prompt(&self.config, snapshot, surface, &agent.pane_id)
                .as_deref()
                .and_then(short_title)
        else {
            return false;
        };
        // The active snapshot is a copy. Keep the endpoint's copy in sync on switches.
        if let Some(tab) = self
            .endpoints
            .iter_mut()
            .find(|e| e.endpoint_id == self.active_endpoint_id)
            .and_then(|e| e.snapshot.as_deref_mut())
            .filter(|s| s.boot_id == snapshot.boot_id && s.revision == snapshot.revision)
            .and_then(|s| s.tabs.iter_mut().find(|t| t.tab_id == id && numbered(t)))
        {
            tab.label.clone_from(&title);
        }
        snapshot.tabs[index].label = title;
        self.reveal_focused_tab = true;
        true
    }
}
