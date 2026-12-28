use super::chat_blocks::{chat, terminal, AGY, CLAUDE};
use super::*;

fn projected(kind: &str, title: &str) -> ClientShellSnapshot {
    let mut snap = snapshot();
    let mut agent = endpoints::agent("test", AgentStatus::Working, 1);
    agent.agent = Some(kind.into());
    agent.terminal_title_stripped = Some(title.into());
    snap.agents.push(agent);
    snap
}

fn label(state: &ClientShellState) -> &str {
    &state.snapshot.as_ref().unwrap().tabs[0].label
}

#[test]
fn task_titles_replace_numbers_and_follow_native_updates() {
    for (kind, initial, title, expected) in [
        ("claude", "Claude Code", "Refactor auth", "Refactor auth"),
        ("codex", "repo", "Fix login | repo", "Fix login"),
    ] {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        state.set_snapshot(Box::new(projected(kind, initial)));
        assert_eq!(label(&state), "1");
        let mut snap = projected(kind, title);
        state.set_snapshot(Box::new(snap.clone()));
        state.set_pane_surface(surface());
        let out = state.compose(100, 30).unwrap();
        assert!(
            frame_rows(&out)[0].contains(expected),
            "{kind}: {}",
            frame_rows(&out)[0]
        );
        assert_eq!(label(&state), expected);
        assert!(!state.snapshot.as_ref().unwrap().tabs[0].custom_label);
        snap.agents[0].terminal_title_stripped = Some("New task".into());
        state.set_snapshot(Box::new(snap.clone()));
        assert_eq!(label(&state), "New task");
        snap.tabs[0].label = "My tab".into();
        snap.tabs[0].custom_label = true;
        state.set_snapshot(Box::new(snap));
        assert_eq!(label(&state), "My tab");
    }
}

#[tokio::test]
async fn submitted_prompt_names_survive_scroll_until_the_agent_changes() {
    for (kind, ansi) in [("agy", AGY), ("claude", CLAUDE)] {
        let mut state = chat(kind, terminal(16, 6, ansi.as_bytes()));
        assert_eq!(label(&state), "A prompt");
        state.set_pane_surface(surface());
        let mut snap = projected(kind, "");
        state.set_snapshot(Box::new(snap.clone()));
        assert_eq!(label(&state), "A prompt");
        snap.agents[0].title = Some("Native summary".into());
        state.set_snapshot(Box::new(snap.clone()));
        assert_eq!(label(&state), "Native summary");
        snap.agents.clear();
        state.set_snapshot(Box::new(snap));
        assert_eq!(label(&state), "1");
    }
}

#[tokio::test]
async fn drafts_and_history_are_ignored_and_first_submission_repaints_the_strip() {
    use crate::protocol::{PaneSurfacePatch, PaneSurfacePatchRow, PaneSurfaceScrollMetrics};
    for (kind, editor, sent) in [
        (
            "agy",
            "\x1b[38;2;81;223;255m>\x1b[m draft",
            "\x1b[38;2;228;230;231;1m> Fix cache",
        ),
        ("claude", "❯ draft", "\x1b[48;2;38;40;41m❯ Fix cache"),
        (
            "codex",
            "\x1b[48;2;44;45;46m› draft",
            "\x1b[38;2;228;230;231;48;2;54;55;55;1;2m› \x1b[22mFix cache     ",
        ),
    ] {
        let data = terminal(16, 6, sent.as_bytes());
        let mut history = data.clone();
        history.panes[0].scroll = Some(PaneSurfaceScrollMetrics {
            offset_from_bottom: 1,
            max_offset_from_bottom: 1,
            viewport_rows: 6,
        });
        assert_eq!(label(&chat(kind, history)), "1");
        let mut state = chat(kind, terminal(16, 6, editor.as_bytes()));
        assert_eq!(label(&state), "1");
        state.compose(100, 30).unwrap();
        let patch = PaneSurfacePatch {
            boot_id: data.boot_id.clone(),
            projection_revision: 1,
            base_surface_revision: 1,
            surface_revision: 2,
            rows: vec![PaneSurfacePatchRow {
                x: 0,
                y: 0,
                cells: data.frame.cells[..16].to_vec(),
            }],
            panes: data.panes,
            cursor: None,
        };
        assert!(
            matches!(
                state.apply_pane_surface_patch(patch),
                ClientPaneSurfacePatchOutcome::Applied(None)
            ),
            "{kind}"
        );
        assert_eq!(label(&state), "Fix cache", "{kind}");
        assert!(frame_rows(&state.compose(100, 30).unwrap())[0].contains("Fix cache"));
    }
}

#[test]
fn titles_respect_tab_ownership_manual_numbers_and_restart() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut snap = projected("codex", "⠋ 修复登录界面的长标题测试和更多内容 | repo");
    let mut other = snap.tabs[0].clone();
    other.tab_id = "tab_2".into();
    other.label = "2".into();
    other.focused = false;
    snap.tabs.push(other);
    state.set_snapshot(Box::new(snap.clone()));
    assert!(label(&state).starts_with("修复"));
    assert!(label(&state).ends_with('…'));
    assert!(unicode_width::UnicodeWidthStr::width(label(&state)) <= 26);
    assert_eq!(state.snapshot.as_ref().unwrap().tabs[1].label, "2");
    snap.boot_id = "new".into();
    snap.agents[0].terminal_title_stripped = None;
    state.set_snapshot(Box::new(snap.clone()));
    assert_eq!(label(&state), "1");
    snap.tabs[0].custom_label = true;
    snap.agents[0].title = Some("Manual number wins".into());
    state.set_snapshot(Box::new(snap));
    assert_eq!(label(&state), "1");
}

#[test]
fn review_tab_label_stays_visible_in_the_native_agents_panel() {
    for sort in [
        crate::config::AgentPanelSortConfig::Spaces,
        crate::config::AgentPanelSortConfig::Priority,
    ] {
        let mut config = Config::default();
        config.ui.agent_panel_sort = sort;
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&config));
        let mut snap = projected("codex", "A different harness title");
        snap.workspaces[0].label = "repo".into();
        snap.tabs[0].label = "Review · cache".into();
        snap.tabs[0].custom_label = true;
        snap.agents[0].agent_status = AgentStatus::Done;
        state.set_snapshot(Box::new(snap));
        state.set_pane_surface(surface());

        let frame = state.compose(106, 30).unwrap();
        let row = state.hits.agents.first().expect("review agent row").0;
        cell_symbol_position(&frame, row, "Review");
        assert!(frame_rows(&frame)[0].contains("Review · cache"));
        assert_eq!(label(&state), "Review · cache");
    }
}
