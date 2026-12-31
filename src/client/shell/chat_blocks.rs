//! Graphite transcript styling, applied only to the displayed copy of a pane.
//! Keep terminal bytes, selection coordinates and the retained patch base intact.
use super::*;
use crate::detect::Agent;
use crate::protocol::{
    color_to_u32,
    surface_scroll::{self, SurfaceScroll},
    CellData, PaneSurfacePane, PaneSurfacePatchRow, SurfaceRect,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Plain,
    Heading,
    Question,
    InlineChoice(u16),
    Message,
    Padding,
}

const CLAUDE_ANSWERED: &str = "● Answered Claude's questions:";

struct Block {
    area: SurfaceRect,
    agent: Agent,
    text: u32,
    blue: u32,
    muted: u32,
    background: u32,
    claude: [u32; 2],
}

fn blocks<'a>(
    config: &'a ClientShellConfig,
    snapshot: &'a ClientShellSnapshot,
    panes: &'a [PaneSurfacePane],
) -> impl Iterator<Item = Block> + 'a {
    config.chat_block_bg.into_iter().flat_map(move |bg| {
        panes.iter().filter_map(move |pane| {
            let block = Block::for_pane(config, snapshot, pane, bg)?;
            // Codex draws its own message blocks.
            (block.agent != Agent::Codex).then_some(block)
        })
    })
}

impl Block {
    fn for_pane(
        config: &ClientShellConfig,
        snapshot: &ClientShellSnapshot,
        pane: &PaneSurfacePane,
        bg: ratatui::style::Color,
    ) -> Option<Self> {
        let area = pane.inner_rect;
        if area.width < 3 || area.height == 0 {
            return None;
        }
        let agent = snapshot.agents.iter().find(|a| a.pane_id == pane.pane_id)?;
        let agent = crate::detect::parse_canonical_agent_label(agent.agent.as_deref()?)?;
        if !matches!(agent, Agent::Claude | Agent::Antigravity | Agent::Codex) {
            return None;
        }
        Some(Self {
            area,
            agent,
            text: color_to_u32(config.palette.text),
            blue: color_to_u32(config.palette.blue),
            muted: color_to_u32(config.palette.overlay0),
            background: color_to_u32(bg),
            claude: [config.palette.surface0, config.palette.surface1].map(color_to_u32),
        })
    }

    fn line<'a>(&self, frame: &'a FrameData, y: u16) -> Option<&'a [CellData]> {
        let r = self.area;
        if r.x.checked_add(r.width)? > frame.width || y >= frame.height {
            return None;
        }
        let start = usize::from(y) * usize::from(frame.width) + usize::from(r.x);
        frame.cells.get(start..start + usize::from(r.width))
    }

    fn message(&self, cells: &[CellData], continuation: bool) -> bool {
        let [first, space, ..] = cells else {
            return false;
        };
        let prefix = first.symbol.as_str();
        match self.agent {
            Agent::Antigravity => {
                let user = |c: &CellData| c.fg == self.text && c.modifier == Modifier::BOLD.bits();
                // Only a real "> " prefix can start a block or name a tab.
                let starts = prefix == ">" && user(first) && space.symbol == " " && user(space);
                // Agy can leave plain spaces before the styled indent of a nested
                // bullet. Require a styled space before the text so an indented
                // bold reply doesn't get absorbed. Selected options wrap flush left.
                let wraps = continuation
                    && if prefix == " " {
                        cells.iter().take_while(|c| c.symbol == " ").any(user)
                    } else {
                        user(first)
                    };
                (starts || wraps)
                    && cells
                        .iter()
                        .all(|c| c.bg == 0 && (c.symbol == " " || c.skip || user(c)))
            }
            _ if space.symbol != " " => false,
            Agent::Codex => {
                prefix == "›"
                    && first.bg == self.background
                    && first.fg == self.text
                    && first.modifier & Modifier::BOLD.bits() != 0
                    && cells.iter().all(|c| c.skip || c.bg == self.background)
            }
            Agent::Claude => {
                (prefix == "❯" || (continuation && prefix == " "))
                    && first.bg != 0
                    && self.claude.contains(&first.bg)
                    && space.bg == first.bg
                    && cells
                        .iter()
                        .all(|c| c.bg == first.bg || c.skip || (c.bg == 0 && c.symbol == " "))
            }
            _ => false,
        }
    }

    fn padding(&self, cells: &[CellData], above: bool) -> bool {
        // Agy leaves a muted horizontal rule immediately above the sent prompt.
        let rule = above && self.agent == Agent::Antigravity;
        cells.iter().all(|c| {
            c.bg == 0
                && c.modifier == 0
                && c.hyperlink.is_none()
                && (c.symbol == " " || (rule && c.symbol == "─" && c.fg == 0x023c4043))
        })
    }

    // Agy prints a question before opening the picker. Its default-colour
    // wrapped lines belong to the block only once a submitted answer follows.
    fn agy_answer(&self, frame: &FrameData, start: u16, end: u16) -> Option<u16> {
        for y in start..end {
            let cells = self.line(frame, y)?;
            if self.message(cells, false) {
                return Some(y);
            }
            if cells
                .iter()
                .any(|c| c.bg != 0 || c.fg != 0 || c.modifier != 0)
                || cells.iter().all(|c| c.symbol == " ")
            {
                break;
            }
        }
        None
    }

    // Claude indents wrapped answers and subsequent questions by five columns.
    fn claude_answer_line(&self, cells: &[CellData], first: bool) -> bool {
        let Some((indent, text)) = cells.split_at_checked(5) else {
            return false;
        };
        let prefix = if first {
            indent[2].symbol == "⎿" && text.first().is_some_and(|c| c.symbol == "·")
        } else {
            indent.iter().all(|c| c.symbol == " ")
        };
        prefix
            && text.iter().any(|c| c.symbol != " ")
            && cells
                .iter()
                .all(|c| c.bg == 0 && (c.skip || c.symbol == " " || c.fg == self.muted))
    }

    // The range covers the answer or typed prompt. Rows between start and the
    // range are the question, so a patch can repaint either part independently.
    fn body(&self, frame: &FrameData, start: u16, end: u16) -> Option<std::ops::Range<u16>> {
        if start >= end {
            return None;
        }
        let line = self.line(frame, start)?;
        let first = line.first()?;
        let answer = match (self.agent, first.symbol.as_str()) {
            (Agent::Antigravity, "?")
                if first.fg == 0x0299ccff && first.modifier == Modifier::BOLD.bits() =>
            {
                self.agy_answer(frame, start + 1, end)?
            }
            (Agent::Claude, "●")
                if first.fg == self.muted
                    && line
                        .iter()
                        .flat_map(|c| c.symbol.chars())
                        .take(CLAUDE_ANSWERED.chars().count())
                        .eq(CLAUDE_ANSWERED.chars()) =>
            {
                let answer = start + 1;
                let mut stop = answer;
                while stop < end && self.claude_answer_line(self.line(frame, stop)?, stop == answer)
                {
                    stop += 1;
                }
                return (stop > answer).then_some(answer..stop);
            }
            _ if self.message(line, start == self.area.y) => start,
            _ => return None,
        };
        let mut stop = answer + 1;
        while stop < end && self.message(self.line(frame, stop)?, true) {
            stop += 1;
        }
        Some(answer..stop)
    }

    fn rows<'a>(&'a self, frame: &'a FrameData) -> impl Iterator<Item = (u16, Row)> + 'a {
        let top = self.area.y;
        let end = top.saturating_add(self.area.height).min(frame.height);
        let line = |y| self.line(frame, y).unwrap_or_default();
        let mut body = top..top;
        let mut bottom_padding = None;
        let mut claude_summary = None;
        (top..end).map(move |y| {
            if bottom_padding == Some(y) {
                return (y, Row::Padding);
            }
            if y >= body.end {
                claude_summary = None;
                // Never borrow the only separator between two prompts.
                let shared = body.end == y && y > top;
                if let Some(current) = self.body(frame, y, end) {
                    body = current;
                } else if let Some(next) = self.body(frame, y + 1, end) {
                    body = next;
                    if shared || !self.padding(line(y), true) {
                        return (y, Row::Plain);
                    }
                    // Agy emits one adjacent question/answer pair per choice.
                    // Give the entire group one pair of outer margins.
                    let mut last = body.end;
                    if body.start > y + 1 {
                        while let Some(pair) = self.body(frame, last, end) {
                            if pair.start == last {
                                break;
                            }
                            last = pair.end;
                        }
                    }
                    let paired = last < end
                        && self.padding(line(last), false)
                        && self.body(frame, last + 1, end).is_none();
                    bottom_padding = paired.then_some(last);
                    return (y, if paired { Row::Padding } else { Row::Plain });
                } else {
                    return (y, Row::Plain);
                }
            }
            if y < body.start {
                if self.agent == Agent::Claude {
                    claude_summary = Some(Row::Question);
                    return (y, Row::Heading);
                }
                return (y, Row::Question);
            }
            if let Some(role) = &mut claude_summary {
                let cells = line(y);
                // Each bullet starts a question. The arrow may be on a
                // continuation line, followed by the choice on the same row.
                if cells.get(5).is_some_and(|c| c.symbol == "·") {
                    *role = Row::Question;
                }
                if *role == Row::Question {
                    if let Some(i) = cells.iter().position(|c| c.symbol == "→") {
                        *role = Row::Message;
                        return (y, Row::InlineChoice(i as u16 + 1));
                    }
                }
                return (y, *role);
            }
            (y, Row::Message)
        })
    }

    fn paint(&self, cells: &mut [CellData], style: Row, offset: u16) {
        if style == Row::Plain {
            return;
        }
        for (index, cell) in cells.iter_mut().enumerate() {
            cell.bg = self.background;
            cell.fg = match style {
                Row::Heading => self.muted,
                Row::Question => self.blue,
                Row::InlineChoice(at) if index + usize::from(offset) < usize::from(at) => self.blue,
                Row::Padding if cell.symbol == "─" => self.background,
                _ => self.text,
            };
            cell.modifier &= !Modifier::BOLD.bits();
        }
    }
}

pub(super) fn compose(
    config: &ClientShellConfig,
    snapshot: &ClientShellSnapshot,
    surface: &PaneSurfaceFrame,
    area: Rect,
    frame: &mut FrameData,
) {
    for mut block in blocks(config, snapshot, &surface.panes) {
        // The retained frame can be taller than the viewport during a resize.
        block.area.height = block
            .area
            .height
            .min(area.height.saturating_sub(block.area.y));
        let left = block.area.x;
        let width = block.area.width.min(area.width.saturating_sub(left));
        if width == 0 {
            continue;
        }
        for (y, style) in block.rows(&surface.frame) {
            if style == Row::Plain {
                continue;
            }
            let start =
                usize::from(area.y + y) * usize::from(frame.width) + usize::from(area.x + left);
            if let Some(line) = frame.cells.get_mut(start..start + usize::from(width)) {
                block.paint(line, style, 0);
            }
        }
    }
}

pub(super) struct Previous {
    block: Block,
    rows: Vec<(Row, Row)>,
}

// Track only row roles for changed panes. The terminal scrolls the painted rows
// before applying spans, so compare against the same permutation here.
pub(super) fn before_patch(
    config: &ClientShellConfig,
    snapshot: Option<&ClientShellSnapshot>,
    frame: &FrameData,
    panes: &[PaneSurfacePane],
    scrolls: &[SurfaceScroll],
) -> Vec<Previous> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    blocks(config, snapshot, panes)
        .map(|block| {
            let mut rows: Vec<_> = block.rows(frame).map(|(_, r)| (r, Row::Plain)).collect();
            if let Some(scroll) = scrolls.iter().find(|s| s.rect == block.area) {
                surface_scroll::for_each_swap(rows.len(), scroll.shift, |a, b| rows.swap(a, b));
            }
            Previous { block, rows }
        })
        .collect()
}

impl Previous {
    pub(super) fn update(mut self, frame: &FrameData, patch: &mut Vec<PaneSurfacePatchRow>) {
        let block = self.block;
        let x = block.area.x;
        let right = x.saturating_add(block.area.width);
        for ((_, style), pair) in block.rows(frame).zip(&mut self.rows) {
            pair.1 = style;
        }
        // Keep partial spans when the role is unchanged. If the role changes,
        // replace all spans of this row with one fresh copy, including padding
        // rows whose raw cells did not change.
        patch.retain_mut(|span| {
            if span.x < x || span.x >= right || span.y < block.area.y {
                return true;
            }
            let Some(&(old, style)) = self.rows.get(usize::from(span.y - block.area.y)) else {
                return true;
            };
            if old != style {
                return false;
            }
            block.paint(&mut span.cells, style, span.x - x);
            true
        });
        for (y, (old, style)) in (block.area.y..).zip(self.rows) {
            if old != style {
                let Some(line) = block.line(frame, y) else {
                    continue;
                };
                let mut cells = line.to_vec();
                block.paint(&mut cells, style, 0);
                patch.push(PaneSurfacePatchRow { x, y, cells });
            }
        }
    }
}

/// Only sent messages qualify. In particular, never copy draft input into the tab strip.
pub(super) fn first_prompt(
    config: &ClientShellConfig,
    snapshot: &ClientShellSnapshot,
    surface: &PaneSurfaceFrame,
    pane_id: &str,
) -> Option<String> {
    let pane = surface.panes.iter().find(|p| p.pane_id == pane_id)?;
    if pane
        .scroll
        .as_ref()
        .is_some_and(|s| s.offset_from_bottom > 0)
    {
        return None;
    }
    let block = Block::for_pane(config, snapshot, pane, config.chat_block_bg?)?;
    let end = block
        .area
        .y
        .saturating_add(block.area.height)
        .min(surface.frame.height);
    let mut y = block.area.y;
    while y < end {
        let line = block.line(&surface.frame, y)?;
        // A selected option uses the same "> " marker as a typed prompt.
        if block.agent == Agent::Antigravity && line[0].symbol == "?" {
            if let Some(answer) = block.body(&surface.frame, y, end) {
                y = answer.end;
                continue;
            }
        }
        if block.message(line, false) {
            let text: String = line[2..]
                .iter()
                .filter(|c| !c.skip)
                .map(|c| c.symbol.as_str())
                .collect();
            if !text.trim().is_empty() && !text.trim_start().starts_with('/') {
                return Some(text);
            }
        }
        y += 1;
    }
    None
}
