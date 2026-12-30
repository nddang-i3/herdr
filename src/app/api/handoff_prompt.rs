//! Idle means the agent is not running a turn. It can still have unsent input.
use crate::detect::Agent;
use crate::terminal::TerminalRuntime;
use unicode_width::UnicodeWidthStr;

pub(super) fn ready(runtime: &TerminalRuntime, agent: Agent) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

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
