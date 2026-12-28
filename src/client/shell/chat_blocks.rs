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
    Message,
    Padding,
}

struct Block {
    area: SurfaceRect,
    agent: Agent,
    text: u32,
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
            let area = pane.inner_rect;
            if area.width < 3 || area.height == 0 {
                return None;
            }
            let agent = snapshot.agents.iter().find(|a| a.pane_id == pane.pane_id)?;
            let agent = crate::detect::parse_canonical_agent_label(agent.agent.as_deref()?)?;
            if !matches!(agent, Agent::Claude | Agent::Antigravity) {
                return None;
            }
            Some(Block {
                area,
                agent,
                text: color_to_u32(config.palette.text),
                background: color_to_u32(bg),
                claude: [config.palette.surface0, config.palette.surface1].map(color_to_u32),
            })
        })
    })
}

impl Block {
    fn line<'a>(&self, frame: &'a FrameData, y: u16) -> Option<&'a [CellData]> {
        let r = self.area;
        if r.x.checked_add(r.width)? > frame.width || y >= frame.height {
            return None;
        }
        let start = usize::from(y) * usize::from(frame.width) + usize::from(r.x);
        frame.cells.get(start..start + usize::from(r.width))
    }

    // Agy emits the same bold, colored two-column prefix on every wrapped row.
    // Its editor and Markdown body do not style the indent this way.
    fn message(&self, cells: &[CellData], continuation: bool) -> bool {
        let [first, space, ..] = cells else {
            return false;
        };
        let prefix = first.symbol.as_str();
        if space.symbol != " " {
            return false;
        }
        match self.agent {
            Agent::Antigravity => {
                (prefix == ">" || (continuation && prefix == " "))
                    && [first, space].iter().all(|c| {
                        c.fg == self.text && c.bg == 0 && c.modifier == Modifier::BOLD.bits()
                    })
                    && cells.iter().all(|c| {
                        c.bg == 0
                            && (c.symbol == " "
                                || c.skip
                                || (c.fg == self.text && c.modifier == Modifier::BOLD.bits()))
                    })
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

    fn rows<'a>(&'a self, frame: &'a FrameData) -> impl Iterator<Item = (u16, Row)> + 'a {
        let top = self.area.y;
        let end = top.saturating_add(self.area.height).min(frame.height);
        let mut previous = false;
        (top..end).map(move |y| {
            let cells = self.line(frame, y).unwrap_or_default();
            let message = self.message(cells, previous || y == top);
            let style = if message {
                Row::Message
            } else if (previous && self.padding(cells, false))
                || (y + 1 < end
                    && self
                        .line(frame, y + 1)
                        .is_some_and(|next| self.message(next, false))
                    && self.padding(cells, true))
            {
                Row::Padding
            } else {
                Row::Plain
            };
            previous = message;
            (y, style)
        })
    }

    fn paint(&self, cells: &mut [CellData], style: Row) {
        if style == Row::Plain {
            return;
        }
        for cell in cells {
            cell.bg = self.background;
            cell.fg = if style == Row::Padding && cell.symbol == "─" {
                self.background
            } else {
                self.text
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
    for block in blocks(config, snapshot, &surface.panes) {
        let left = block.area.x;
        let width = block.area.width.min(area.width.saturating_sub(left));
        if width == 0 {
            continue;
        }
        for (y, style) in block.rows(&surface.frame) {
            if style == Row::Plain || y >= area.height {
                continue;
            }
            let start =
                usize::from(area.y + y) * usize::from(frame.width) + usize::from(area.x + left);
            if let Some(line) = frame.cells.get_mut(start..start + usize::from(width)) {
                block.paint(line, style);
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
            block.paint(&mut span.cells, style);
            true
        });
        for (y, (old, style)) in (block.area.y..).zip(self.rows) {
            if old != style {
                let Some(line) = block.line(frame, y) else {
                    continue;
                };
                let mut cells = line.to_vec();
                block.paint(&mut cells, style);
                patch.push(PaneSurfacePatchRow { x, y, cells });
            }
        }
    }
}
