//! Idle means the agent is not running a turn. It can still have unsent input.
use crate::detect::{Agent, AgentDetection, AgentState};
use crate::terminal::{TerminalRuntime, TerminalState};
use unicode_width::UnicodeWidthStr;

pub(super) const RECHECK_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) enum Readiness {
    Ready,
    Wait(Option<u64>),
}

pub(super) fn check(
    terminal: &TerminalState,
    runtime: &TerminalRuntime,
    agent: Agent,
    previous: Option<u64>,
) -> Readiness {
    if terminal.managed_agent_launch_pending() {
        return Readiness::Wait(None);
    }
    if terminal.state == AgentState::Idle {
        return if ready(runtime, agent) {
            Readiness::Ready
        } else {
            Readiness::Wait(None)
        };
    }

    // Agy keeps reporting Working between turns with a background task,
    // and OSC status can lag an idle prompt. Never change the pane status.
    if agent != Agent::Antigravity
        || !matches!(terminal.state, AgentState::Working | AgentState::Blocked)
        || terminal.hook_authority.is_some()
    {
        return Readiness::Wait(None);
    }
    let revision = runtime.content_seq();
    if !revision.is_multiple_of(2) || runtime.synchronized_output_active() {
        return Readiness::Wait(None);
    }
    if previous != Some(revision) || !ready(runtime, agent) {
        return Readiness::Wait(Some(revision));
    }
    let screen = runtime.detection_text();
    let (detection, rule) = crate::detect::manifest::detect_with_osc_and_rule(
        agent,
        crate::detect::manifest::DetectionInput {
            screen: &screen,
            osc_title: &runtime.agent_osc_title(),
            osc_progress: &runtime.agent_osc_progress(),
        },
    );
    // The task list sits below the composer. Only the between-turn footer
    // authorizes input, never the same empty box above "esc to cancel".
    let background = terminal.state == AgentState::Working
        && rule.as_deref() == Some(crate::detect::agy_transcript::AGY_BACKGROUND_TASKS_RULE_ID)
        && screen
            .trim_end()
            .lines()
            .next_back()
            .is_some_and(|line| line.trim_start().starts_with("? for shortcuts"));
    if confirmed_prompt(detection, background, revision, runtime.content_seq()) {
        Readiness::Ready
    } else {
        Readiness::Wait(Some(revision))
    }
}

fn confirmed_prompt(
    detection: AgentDetection,
    background: bool,
    previous: u64,
    current: u64,
) -> bool {
    previous == current
        && current.is_multiple_of(2)
        && !detection.skip_state_update
        && !detection.visible_blocker
        && ((detection.state == AgentState::Idle
            && detection.visible_idle
            && !detection.visible_working)
            || (background && detection.state == AgentState::Working && detection.visible_working))
}

fn ready(runtime: &TerminalRuntime, agent: Agent) -> bool {
    let revision = runtime.content_seq();
    if !revision.is_multiple_of(2)
        || runtime.synchronized_output_active()
        || runtime.input_pending_redraw()
    {
        return false;
    }
    let marker = match agent {
        Agent::Codex => '›',
        Agent::Claude => '❯',
        Agent::Antigravity => '>',
        // Without a known composer layout, wait for an explicit submission.
        _ => return !runtime.has_unsubmitted_input(),
    };

    // Read the live bottom even when the user has scrolled up. A missing
    // marker (for example, a long paste) cannot prove the prompt is empty.
    let screen = runtime.recent_ansi_snapshot(12);
    empty_composer(&screen.text, marker) && runtime.content_seq() == revision
}

fn empty_composer(screen: &str, marker: char) -> bool {
    let mut below_blank = true;
    let mut need_top_border = None;
    let mut below_border = None;
    let mut text = String::new();
    for line in screen.lines().rev() {
        text.clear();
        let mut placeholder = false;
        // Ghostty emits separate SGRs for faint, foreground and background.
        // Colour components (including 0, 2 and 22) are not style changes.
        let mut faint = false;
        let mut runs = line.split('\x1b');
        text.push_str(runs.next().unwrap_or_default());
        for run in runs {
            let (style, value) = run
                .strip_prefix('[')
                .and_then(|s| s.split_once('m'))
                .unwrap_or(("", run));
            match style {
                "2" => faint = true,
                "" | "0" | "22" => faint = false,
                _ => {}
            }
            if faint && text.trim().strip_prefix(marker) == Some("") {
                placeholder |= !value.trim().is_empty();
            } else {
                text.push_str(value);
            }
        }
        let trimmed = text.trim();
        // The next turn can start redrawing before the state event arrives.
        if marker == '>' && trimmed.starts_with("esc to cancel") {
            return false;
        }
        let border = trimmed.starts_with("───") && trimmed.chars().all(|c| c == '─');
        if let Some(width) = need_top_border {
            // Claude shortens the rule before a session name down to zero
            // dashes in narrow splits. The label still spans the lower rule.
            let top = text.trim_end();
            return border
                || (marker == '❯'
                    && top.width() == width
                    && top
                        .trim_start_matches('─')
                        .strip_prefix(' ')
                        .and_then(|label| label.strip_suffix(" ─"))
                        .is_some_and(|label| !label.is_empty() && !label.starts_with(' ')));
        }
        if let Some(body) = trimmed.strip_prefix(marker) {
            // A blank first line of a multiline draft is still occupied.
            // Codex can render with padding instead of a horizontal rule.
            if !body.trim().is_empty() {
                return false;
            }
            if below_border.is_none() {
                return marker == '›' && below_blank && placeholder;
            }
            // A continuation line can itself contain a prompt marker.
            need_top_border = below_border;
        }
        below_blank = trimmed.is_empty();
        below_border = border.then(|| trimmed.chars().count());
    }
    false
}

// The test PTY sends bytes to a channel without drawing the next prompt.
#[cfg(test)]
pub(super) async fn redraw_parent(app: &crate::app::App, tid: &crate::terminal::TerminalId) {
    let runtime = app.terminal_runtimes.get(tid).unwrap();
    runtime.test_process_pty_bytes(b"\x1b[H");
    tokio::time::timeout(RECHECK_DELAY, async {
        while runtime.input_pending_redraw() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_parent_requires_a_confirmed_prompt_and_an_unchanged_pty() {
        let idle = AgentDetection {
            state: AgentState::Idle,
            visible_idle: true,
            visible_working: false,
            visible_blocker: false,
            skip_state_update: false,
        };
        assert!(confirmed_prompt(idle, false, 2, 2));
        assert!(!confirmed_prompt(idle, false, 2, 4));
        assert!(!confirmed_prompt(idle, false, 3, 3));
        let task = AgentDetection {
            state: AgentState::Working,
            visible_idle: false,
            visible_working: true,
            ..idle
        };
        assert!(confirmed_prompt(task, true, 2, 2));
        assert!(!confirmed_prompt(task, true, 2, 4));
        assert!(!confirmed_prompt(task, false, 2, 2));
        assert!(!confirmed_prompt(
            AgentDetection {
                visible_blocker: true,
                ..task
            },
            true,
            2,
            2
        ));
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
            assert!(!confirmed_prompt(uncertain, false, 2, 2));
        }
    }

    #[tokio::test]
    async fn only_empty_or_placeholder_composers_are_ready() {
        for (agent, empty, draft) in [
            (
                Agent::Codex,
                "\x1b[1m› \x1b[0m\x1b[2mSuggestion\x1b[0m\r\n\r\nstatus",
                "› Suggestion",
            ),
            (
                Agent::Claude,
                "───\r\n❯\u{a0}\x1b[2mTry this\x1b[0m\r\n───",
                "❯\u{a0}Try this\r\n───",
            ),
            (
                Agent::Antigravity,
                "───\r\n> \r\n───",
                "> \r\n  second line\r\n───",
            ),
        ] {
            let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, empty.as_bytes());
            assert!(ready(&runtime, agent), "{agent:?}");
            runtime.test_process_pty_bytes(b"\r\n");
            runtime.test_process_pty_bytes(draft.as_bytes());
            assert!(!ready(&runtime, agent), "{agent:?}");
            runtime.test_process_pty_bytes(b"\x1b[2J");
            assert!(!ready(&runtime, agent), "{agent:?}");
        }
    }

    #[test]
    fn active_turn_footer_vetoes_a_stale_idle_state() {
        assert!(!empty_composer(
            "───\n>\n───\n\x1b[2mesc to cancel\x1b[0m",
            '>'
        ));
        assert!(empty_composer(
            "esc to cancel\n───\n>\n───\n? for shortcuts",
            '>'
        ));
    }

    #[test]
    fn faint_ends_at_a_reset_even_after_colour_changes() {
        for reset in ["0", "22", ""] {
            let screen = format!("› \x1b[2m\x1b[38;2;22;0;2mhint\x1b[{reset}m draft");
            assert!(!empty_composer(&screen, '›'));
        }
        assert!(!empty_composer("› \x1b[38;2;1;2;3mdraft", '›'));
    }

    #[tokio::test]
    async fn named_claude_needs_an_empty_row_and_a_plain_lower_rule() {
        for prefix in ["", "─", "──", "────"] {
            let top = format!("{prefix} my session ─");
            let rule = "─".repeat(top.width());
            for (row, below, expected) in [
                ("❯\u{a0}\x1b[2mTry something\x1b[0m", rule.as_str(), true),
                ("❯ ", "────", false),
                ("❯ draft", rule.as_str(), false),
                ("❯ ", "  next line\r\n────", false),
                ("❯ ", "─── label ─", false),
                ("❯ draft\r\n  ❯ ", "────", false),
                ("❯ draft\r\n  ─── name ─\r\n  ❯ ", "────", false),
            ] {
                let screen = format!("\x1b[38;2;136;136;136m{top}\x1b[0m\r\n{row}\r\n{below}");
                let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, screen.as_bytes());
                assert_eq!(ready(&runtime, Agent::Claude), expected, "{screen:?}");
            }
        }
    }

    #[test]
    fn a_marker_inside_a_multiline_draft_is_not_an_empty_prompt() {
        assert!(!empty_composer("───\n› first line\n  › \n───", '›'));
        assert!(!empty_composer("───\n❯ \n  second line\n───", '❯'));
        assert!(!empty_composer("───\n❯ \x1b[2mhint\x1b[0m draft\n───", '❯'));
    }

    #[tokio::test]
    async fn unknown_layout_tracks_input_through_focus_and_cursor_changes() {
        let (runtime, _rx) = TerminalRuntime::test_with_channel(80, 24);
        for key in [b"draft".as_slice(), b"\x1b[O", b"\x1b[D"] {
            runtime
                .try_send_bytes(bytes::Bytes::from_static(key))
                .unwrap();
            assert!(runtime.has_unsubmitted_input());
        }
        runtime
            .try_send_bytes(bytes::Bytes::from_static(b"\r"))
            .unwrap();
        assert!(!runtime.has_unsubmitted_input());
    }

    #[tokio::test]
    async fn unpainted_input_blocks_even_when_the_screen_still_looks_empty() {
        let (runtime, mut rx) = TerminalRuntime::test_with_channel(80, 24);
        runtime.test_process_pty_bytes("───\r\n› \r\n───".as_bytes());
        assert!(ready(&runtime, Agent::Codex));
        runtime.try_send_paste("unsent".into()).unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(!ready(&runtime, Agent::Codex));
    }
}
