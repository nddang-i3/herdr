use super::*;
use ratatui::widgets::{Block, BorderType, Clear, Widget};
use reader::{Limits, Window};
use render::{display_width, put_text};

#[derive(Default)]
pub(in crate::client::shell) struct Hits {
    pub area: Rect,
    pub tabs: Vec<(Rect, usize)>,
    pub close: Rect,
    pub refresh: Rect,
    pub max_scroll: usize,
    pub page: usize,
}

pub(in crate::client::shell) fn launcher(
    buffer: &mut Buffer,
    area: Rect,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    if config.mouse_capture && area.width >= 17 && area.height > 0 {
        let x = area.right() - 7;
        hits.usage_launcher = Rect::new(x, area.y, 6, 1);
        put_text(
            buffer,
            x,
            area.y,
            6,
            " usage",
            Style::default()
                .fg(config.palette.accent)
                .add_modifier(Modifier::BOLD),
        );
    }
}

fn reset_time(remaining: u64) -> String {
    let mins = remaining.div_ceil(60);
    match mins {
        0 => "due".into(),
        1..60 => format!("{mins}m"),
        60..1440 => format!("{}h{:02}m", mins / 60, mins % 60),
        _ => format!("{}d {}h", mins / 1440, mins / 60 % 24),
    }
}

fn quota(b: &mut Buffer, area: Rect, (left, reset): Window, now: u64, p: &Palette) {
    let mut x = area.x;
    let low = left <= 15;
    if area.width >= 22 {
        let n = usize::from(left + 5) / 10;
        put_text(
            b,
            x,
            area.y,
            10,
            "━━━━━━━━━━",
            Style::default().fg(p.surface1),
        );
        put_text(
            b,
            x,
            area.y,
            n as u16,
            "━━━━━━━━━━",
            Style::default().fg(if low { p.red } else { p.accent }),
        );
        x += 11;
    }
    put_text(
        b,
        x,
        area.y,
        4,
        &format!("{left:3}%"),
        Style::default()
            .fg(if low { p.red } else { p.text })
            .add_modifier(Modifier::BOLD),
    );
    if let Some(stamp) = reset {
        put_text(
            b,
            x + 5,
            area.y,
            area.right() - x - 5,
            &reset_time(stamp.saturating_sub(now)),
            Style::default().fg(p.subtext0),
        );
    }
}

#[derive(Default)]
struct Line<'a> {
    label: String,
    style: Style,
    status: &'a str,
    limits: Option<&'a Limits>,
}

fn body<'a>(m: &'a Machine, width: u16, p: &Palette) -> Vec<Line<'a>> {
    let mut lines = Vec::new();
    for (service, row) in SERVICES.iter().zip(&m.rows) {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let status = match row {
            Some(row) if !row.account.contains('@') => &row.account,
            Some(row) if row.groups.is_empty() => "Quota unavailable",
            Some(_) => "",
            None if m.checked.is_some() => "Unavailable",
            None if m.job.is_some() || m.requested => "Checking…",
            None => "Paused",
        };
        lines.push(Line {
            label: service.to_string(),
            style: Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            status,
            ..Default::default()
        });
        let Some(row) = row.as_ref().filter(|r| r.account.contains('@')) else {
            continue;
        };
        let labels = std::iter::once((row.account.clone(), row.groups.get(""), p.text)).chain(
            row.groups
                .iter()
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, limits)| (format!("  ↳ {name}"), Some(limits), p.subtext0)),
        );
        for (label, limits, color) in labels {
            let mut part = String::new();
            let style = Style::default().fg(color);
            for ch in label.chars() {
                if display_width(&part)
                    + unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) as u16
                    > width
                {
                    lines.push(Line {
                        label: std::mem::take(&mut part),
                        style,
                        ..Default::default()
                    });
                }
                part.push(ch);
            }
            lines.push(Line {
                label: part,
                style,
                limits,
                ..Default::default()
            });
        }
    }
    lines
}

impl Usage {
    pub(in crate::client::shell) fn render(&self, b: &mut Buffer, p: &Palette) -> Hits {
        let mut hits = Hits::default();
        let Some(machine) = self.machines.get(self.selected) else {
            return hits;
        };
        let dim = Style::default().fg(p.subtext0);
        let accent = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
        let w = b.area.width.min(84);
        if w < 55 || b.area.height < 11 {
            hits.area = b.area;
            Clear.render(b.area, b);
            put_text(
                b,
                b.area.x,
                b.area.y,
                w,
                "Usage needs 55 × 11 · Esc close",
                accent,
            );
            return hits;
        }
        let wide = w >= 79;
        let cell = if wide { 22 } else { 13 };
        let column = w - 2 - cell * 2;
        let lines = body(machine, column - 3, p);
        let h = b
            .area
            .height
            .min((lines.len() + 8).min(u16::MAX as usize) as u16);
        let x = b.area.x + (b.area.width - w) / 2;
        let y = b.area.y + (b.area.height - h) / 2;
        hits.area = Rect::new(x, y, w, h);
        Clear.render(hits.area, b);
        Block::bordered()
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(p.panel_bg))
            .border_style(dim)
            .render(hits.area, b);
        let clock = self.clock.unwrap_or(SystemTime::UNIX_EPOCH);
        let now = clock
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let busy = machine.job.is_some() || machine.requested;
        let status = match machine.checked {
            Some(_) if busy => " Updating… ".into(),
            Some(_) if machine.rows.iter().all(Option::is_none) => " Unavailable ".into(),
            Some((_, stamp)) => format!(
                " Checked {}s ago ",
                clock.duration_since(stamp).unwrap_or_default().as_secs()
            ),
            None if busy => " Checking… ".into(),
            None => " Paused · press R ".into(),
        };
        put_text(b, x + 2, y, 7, " Usage ", accent);
        put_text(b, x + w - 2 - display_width(&status), y, 30, &status, dim);
        let count = self.machines.len().min(3);
        let size = (w - 4) / count as u16;
        let start = self
            .selected
            .saturating_sub(1)
            .min(self.machines.len() - count);
        for (slot, index) in (start..start + count).enumerate() {
            let area = Rect::new(x + 2 + slot as u16 * size, y + 1, size - 1, 1);
            let label = &self.machines[index].label;
            let style = if index == self.selected {
                accent.bg(p.selection_bg)
            } else {
                dim
            };
            b.set_style(area, style);
            let inset = area.width.saturating_sub(display_width(label)) / 2;
            put_text(b, area.x + inset, area.y, area.width - inset, label, style);
            hits.tabs.push((area, index));
        }
        put_text(b, x + 2, y + 3, 10, "Account", dim);
        let window_labels = if wide {
            ["5h left · reset", "Weekly left · reset"]
        } else {
            ["5h left", "Weekly left"]
        };
        let five = x + column;
        put_text(b, five, y + 3, cell, window_labels[0], dim);
        put_text(b, five + cell, y + 3, cell, window_labels[1], dim);
        let divider = "─".repeat(usize::from(w - 4));
        for row in [y + 4, y + h - 3] {
            put_text(b, x + 2, row, w - 4, &divider, dim.fg(p.surface1));
        }
        hits.page = usize::from(h - 8);
        hits.max_scroll = lines.len().saturating_sub(hits.page);
        let scroll = self.scroll.min(hits.max_scroll);
        for (i, line) in lines.iter().skip(scroll).take(hits.page).enumerate() {
            let row = y + 5 + i as u16;
            put_text(b, x + 2, row, column - 3, &line.label, line.style);
            put_text(b, x + 11, row, w - 13, line.status, dim);
            if let Some(limits) = line.limits {
                for (left, kind) in [(five, "5h"), (five + cell, "week")] {
                    if let Some(window) = limits.get(kind) {
                        quota(b, Rect::new(left, row, cell, 1), *window, now, p);
                    }
                }
            }
        }
        if hits.max_scroll > 0 {
            let position = format!(" ↑↓ {}–{}/{} ", scroll + 1, scroll + hits.page, lines.len());
            put_text(
                b,
                x + (w - display_width(&position)) / 2,
                y + h - 3,
                w - 4,
                &position,
                accent,
            );
        }
        let footer = y + h - 2;
        put_text(b, x + 2, footer, 13, "← → machine", dim);
        hits.refresh = Rect::new(x + w - 23, footer, 9, 1);
        hits.close = Rect::new(x + w - 11, footer, 9, 1);
        put_text(b, hits.refresh.x, footer, 9, "r refresh", dim);
        put_text(b, hits.close.x, footer, 9, "Esc close", dim);
        hits
    }
}
