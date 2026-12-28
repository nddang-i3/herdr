use super::*;
use ratatui::style::Color::Rgb;

const GREY: u32 = 0x02363737;
const TEXT: u32 = 0x02e4e6e7;

fn terminal(width: u16, height: u16, bytes: &[u8]) -> PaneSurfaceFrame {
    let pane = crate::pane::PaneRuntime::test_with_screen_bytes(width, height, bytes);
    let mut term =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    let screen = term.draw(|f| pane.render(f, f.area(), false)).unwrap();
    let mut data = surface();
    data.panes[0].rect = screen.buffer.area.into();
    data.panes[0].inner_rect = screen.buffer.area.into();
    data.frame = FrameData::from_ratatui_buffer_with_hyperlinks(screen.buffer, None, &[]);
    data
}

fn chat(kind: &str, data: PaneSurfaceFrame) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut snap = snapshot();
    let mut agent = endpoints::agent("test", AgentStatus::Idle, 1);
    agent.agent = Some(kind.into());
    snap.agents.push(agent);
    state.config.chat_block_bg = Some(Rgb(54, 55, 55));
    state.config.palette.surface0 = Rgb(38, 40, 41);
    state.config.palette.surface1 = Rgb(51, 54, 56);
    state.config.palette.text = Rgb(228, 230, 231);
    state.set_snapshot(Box::new(snap));
    state.set_pane_surface(data);
    state
}

fn row(frame: &FrameData, rect: Rect, y: u16) -> &[crate::protocol::CellData] {
    let start = usize::from(rect.y + y) * usize::from(frame.width) + usize::from(rect.x);
    &frame.cells[start..start + usize::from(rect.width)]
}

const AGY: &str = "\r\n\x1b[38;2;228;230;231;1m> A prompt\x1b[m\r\n\x1b[38;2;228;230;231;1m  continued\x1b[m\r\n\r\n  \x1b[38;2;228;230;231mOK\x1b[m\r\n\x1b[38;2;81;223;255m>\x1b[m editing";
const CLAUDE: &str = "\r\n\x1b[48;2;38;40;41;38;2;162;167;171m❯ \x1b[38;2;228;230;231mA prompt      \x1b[m\r\n\x1b[48;2;38;40;41m  \x1b[38;2;228;230;231mcontinued     \x1b[m\r\n\r\n● OK\r\n❯ editing";

#[tokio::test]
async fn graphite_blocks_pad_sent_text_and_preserve_replies_composer_and_source() {
    for (kind, ansi) in [("agy", AGY), ("claude", CLAUDE)] {
        let data = terminal(16, 6, ansi.as_bytes());
        let mut state = chat(kind, data.clone());
        let out = state.compose(100, 30).unwrap();
        let rect = state.hits.panes[0].inner_rect;
        for y in 0..4 {
            let line = row(&out, rect, y);
            assert!(
                line.iter().all(|c| c.bg == GREY && c.fg == TEXT),
                "{kind} row {y}: {:?}",
                line[0]
            );
            assert_eq!(line[2].modifier & Modifier::BOLD.bits(), 0);
        }
        for y in 4..6 {
            assert_eq!(
                row(&out, rect, y),
                row(&data.frame, Rect::new(0, 0, 16, 6), y)
            );
        }
        assert_eq!(state.pane_surface.unwrap().frame.cells, data.frame.cells);
    }
}

#[tokio::test]
async fn keep_code_input_diff_other_panes_and_disabled_profile_unchanged() {
    for (kind, ansi, enabled) in [
        ("codex", AGY, true),
        ("claude", CLAUDE, false),
        ("agy", AGY, false),
        (
            "agy",
            "\r\n> a quote\r\n\x1b[1m> heading\x1b[m\r\n  \x1b[38;2;228;230;231;1m> bold\x1b[m",
            true,
        ),
        (
            "agy",
            "\r\n\x1b[38;2;228;230;231;1m> \x1b[48;2;24;45;66m+code\x1b[m",
            true,
        ),
        (
            "claude",
            "\r\n❯ editor\r\n\x1b[48;2;38;40;41m  source\x1b[m\r\n\x1b[48;2;24;45;66m❯ next\x1b[m",
            true,
        ),
    ] {
        let data = terminal(16, 6, ansi.as_bytes());
        let mut state = chat(kind, data.clone());
        if !enabled {
            state.config.chat_block_bg = None
        }
        let out = state.compose(100, 30).unwrap();
        for y in 0..6 {
            assert_eq!(
                row(&out, state.hits.panes[0].inner_rect, y),
                row(&data.frame, Rect::new(0, 0, 16, 6), y)
            );
        }
    }
}

#[tokio::test]
async fn wrapped_unicode_and_paragraph_breaks_keep_coordinates_and_selection() {
    let data=terminal(16,6,"\x1b[38;2;60;64;67m──────\x1b[m\r\n\x1b[38;2;228;230;231;1m> a世界\r\n  \r\n  next\x1b[m\r\n\r\n  OK".as_bytes());
    let mut state = chat("agy", data.clone());
    let out = state.compose(100, 30).unwrap();
    let rect = state.hits.panes[0].inner_rect;
    for y in 0..5 {
        for (styled, source) in
            row(&out, rect, y)
                .iter()
                .zip(row(&data.frame, Rect::new(0, 0, 16, 6), y))
        {
            assert_eq!(styled.bg, GREY, "row {y}");
            assert_eq!(styled.symbol, source.symbol);
            assert_eq!(styled.skip, source.skip);
        }
    }
    state.selection = Some(crate::selection::Selection::absolute_range(
        "pane_1".into(),
        (3, 2),
        (3, 5),
    ));
    let selected = state.compose(100, 30).unwrap();
    assert_ne!(row(&selected, rect, 3)[3], row(&out, rect, 3)[3]);
    assert_eq!(row(&selected, rect, 3)[10], row(&out, rect, 3)[10]);
}

#[tokio::test]
async fn sparse_edits_and_scrolls_match_full_composition_without_stale_padding() {
    use crate::protocol::{surface_scroll::SurfaceScroll, PaneSurfacePatch, PaneSurfacePatchRow};
    for (kind, ansi) in [("agy", AGY), ("claude", CLAUDE)] {
        let data = terminal(16, 6, ansi.as_bytes());
        let mut state = chat(kind, data.clone());
        let mut before = state.compose(100, 30).unwrap().frame;
        let pane = &data.panes[0];
        let mut changed = data.frame.cells[18].clone();
        changed.symbol = "Z".into();
        for (step, (shift, x, cells)) in [
            (0, 2, vec![changed]),
            (0, 0, vec![data.frame.cells[0].clone()]),
            (0, 0, vec![data.frame.cells[16].clone()]),
            (2, 0, vec![]),
            (-2, 0, vec![]),
        ]
        .into_iter()
        .enumerate()
        {
            let patch = PaneSurfacePatch {
                boot_id: data.boot_id.clone(),
                projection_revision: 1,
                base_surface_revision: step as u64 + 1,
                surface_revision: step as u64 + 2,
                rows: if cells.is_empty() {
                    vec![]
                } else {
                    vec![PaneSurfacePatchRow { x, y: 1, cells }]
                },
                panes: data.panes.clone(),
                cursor: None,
            };
            let scrolls = if shift == 0 {
                vec![]
            } else {
                vec![SurfaceScroll {
                    rect: pane.inner_rect,
                    shift,
                }]
            };
            let ClientPaneSurfacePatchOutcome::Applied(Some(patch)) =
                state.apply_pane_surface_scroll_patch(scrolls, patch)
            else {
                panic!("expected retained patch")
            };
            let patched = apply_composed_surface_patch(&before, patch).unwrap();
            let full = state.compose(100, 30).unwrap().frame;
            assert_eq!(patched.cells, full.cells, "{kind} step {step}");
            before = full;
        }
    }
}

#[tokio::test]
#[ignore = "manual client composition benchmark"]
async fn chat_render_scale_profile() {
    for count in [1u16, 15] {
        let mut data = terminal(150, 60, b"");
        let mut snap = snapshot();
        let (width, height) = if count == 1 { (150, 60) } else { (50, 12) };
        let template = terminal(width, height, AGY.as_bytes());
        data.panes.clear();
        for i in 0..count {
            let mut pane = template.panes[0].clone();
            pane.pane_id = format!("pane_{i}");
            pane.rect.x = (i % 3) * width;
            pane.rect.y = (i / 3) * height;
            pane.inner_rect = pane.rect;
            let mut agent = endpoints::agent("preview", AgentStatus::Idle, 1);
            agent.pane_id = pane.pane_id.clone();
            agent.agent = Some("agy".into());
            snap.agents.push(agent);
            for y in 0..height {
                let start = usize::from((pane.rect.y + y) * 150 + pane.rect.x);
                data.frame.cells[start..start + usize::from(width)].clone_from_slice(row(
                    &template.frame,
                    Rect::new(0, 0, width, height),
                    y,
                ));
            }
            data.panes.push(pane);
        }
        let mut state = chat("agy", data);
        state.set_snapshot(Box::new(snap));
        for enabled in [false, true] {
            state.config.chat_block_bg = enabled.then_some(Rgb(54, 55, 55));
            let mut samples = Vec::new();
            for _ in 0..11 {
                let start = std::time::Instant::now();
                for _ in 0..100 {
                    std::hint::black_box(state.compose(210, 68).unwrap());
                }
                samples.push(start.elapsed().as_micros() / 100);
            }
            samples.sort_unstable();
            eprintln!(
                "chat 150x60 panes={count} enabled={enabled} median_us={} range={}..{}",
                samples[5], samples[0], samples[10]
            );
        }
    }
}
