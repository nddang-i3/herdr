use std::collections::HashMap;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Widget},
};

use super::*;

pub(super) struct AgentRow<'a> {
    pub(super) pane_id: &'a str,
    pub(super) endpoint: Option<&'a ClientShellEndpoint>,
    workspace: &'a ClientShellWorkspace,
    group_size: usize,
    agent: &'a crate::protocol::ClientShellAgent,
    branch: String,
    default_rows: bool,
    pub(super) status: crate::api::schema::AgentStatus,
    pub(super) focused: bool,
    pub(super) rows: Vec<Vec<crate::ui::ResolvedToken>>,
}

pub(super) fn ordered_agent_pane_ids(
    snapshot: &ClientShellSnapshot,
    sort: crate::config::AgentPanelSortConfig,
) -> Vec<String> {
    if snapshot.agent_view_label.is_some() {
        return snapshot
            .agent_order
            .iter()
            .filter(|pane_id| {
                snapshot
                    .agents
                    .iter()
                    .any(|agent| agent.pane_id == pane_id.as_str())
            })
            .cloned()
            .collect();
    }
    let mut agents = if sort == crate::config::AgentPanelSortConfig::Spaces {
        review_tree::ordered(&snapshot.agents)
    } else {
        snapshot.agents.iter().collect()
    };
    if sort == crate::config::AgentPanelSortConfig::Priority {
        agents.sort_by_key(|agent| {
            (
                std::cmp::Reverse(status_priority(agent.agent_status)),
                std::cmp::Reverse(agent.state_change_seq),
            )
        });
    }
    agents
        .into_iter()
        .map(|agent| agent.pane_id.clone())
        .collect()
}

pub(super) fn render_agent_panel(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !render_agent_panel_header(
        buffer,
        area,
        snapshot.agent_view_label.as_deref(),
        config,
        hits,
    ) {
        return;
    }

    let rows = ordered_agent_pane_ids(snapshot, config.agent_panel_sort)
        .into_iter()
        .filter_map(|pane_id| {
            let agent = snapshot
                .agents
                .iter()
                .find(|agent| agent.pane_id == pane_id)?;
            agent_row(snapshot, agent, config, None)
        })
        .collect::<Vec<_>>();
    render_agent_list(
        buffer,
        area,
        rows,
        snapshot.agent_view_label.as_deref(),
        config,
        agent_scroll,
        hits,
    );
}

pub(super) fn render_agent_panel_header(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) -> bool {
    if area.height == 0 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        &"─".repeat(area.width as usize),
        Style::default().fg(config.palette.surface_dim),
    );
    if area.height < 2 {
        return false;
    }
    put_text(
        buffer,
        area.x,
        area.y + 1,
        area.width,
        " agents",
        Style::default()
            .fg(config.palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let sort_label = agent_view_label.unwrap_or(match config.agent_panel_sort {
        crate::config::AgentPanelSortConfig::Spaces => "grouped",
        crate::config::AgentPanelSortConfig::Priority => "priority",
    });
    let sort_width = display_width(sort_label).min(area.width as usize) as u16;
    let sort_rect = Rect::new(
        area.right().saturating_sub(sort_width),
        area.y + 1,
        sort_width,
        1,
    );
    hits.agent_sort_toggle = if config.mouse_capture && agent_view_label.is_none() {
        sort_rect
    } else {
        Rect::default()
    };
    put_text(
        buffer,
        sort_rect.x,
        sort_rect.y,
        sort_rect.width,
        sort_label,
        Style::default()
            .fg(if agent_view_label.is_some() {
                config.palette.accent
            } else {
                config.palette.overlay0
            })
            .add_modifier(Modifier::BOLD),
    );
    true
}

pub(super) struct AgentLayout {
    pub(super) heights: Vec<u16>,
    pub(super) gaps: Vec<u16>,
    pub(super) height: u16,
}

impl AgentRow<'_> {
    fn omit_workspace(&mut self) {
        use crate::ui::ResolvedTokenKind::{HarnessLogo, StateIcon, Workspace};
        for line in &mut self.rows {
            line.retain(|token| !matches!(token.kind, Workspace(_)));
        }
        self.rows.retain(|line| !line.is_empty());
        if let [first, second] = self.rows.as_mut_slice() {
            if first
                .iter()
                .all(|token| matches!(token.kind, StateIcon | HarnessLogo(..)))
            {
                first.append(second);
                self.rows.pop();
            }
        }
    }

    fn show_role(&mut self, role: &str, grouped: bool) {
        use crate::ui::{ResolvedToken, ResolvedTokenKind as Kind};
        let item = |kind| ResolvedToken {
            kind,
            style: Default::default(),
        };
        self.rows.truncate(1);
        let line = &mut self.rows[0];
        line.retain(|t| matches!(t.kind, Kind::StateIcon | Kind::HarnessLogo(..)));
        let (model, effort) = review_tree::details(self.agent);
        line.push(item(Kind::Agent(review_tree::capitalized(role))));
        if !grouped {
            line.push(item(Kind::Workspace(self.workspace.label.clone())));
        }
        let mut details = vec![item(Kind::Agent(model))];
        if let Some(level) = effort {
            details.push(item(Kind::Custom(level)));
        }
        self.rows.push(details);
    }

    // Rows have already been ordered for keyboard and mouse navigation.
    fn connect_reviews(group: &mut [Self]) {
        if !group
            .iter()
            .any(|row| review_tree::parent(row.agent).is_some())
        {
            return;
        }
        let mut last = HashMap::new();
        for (index, row) in group.iter().enumerate() {
            if let Some(parent) = review_tree::parent(row.agent) {
                last.insert(parent, index);
            }
        }
        let mut ancestors = Vec::new();
        for (index, row) in group.iter_mut().enumerate() {
            let parent = review_tree::parent(row.agent);
            while ancestors.last().is_some_and(|(id, _)| Some(*id) != parent) {
                ancestors.pop();
            }
            if let Some(parent) = parent.filter(|_| !ancestors.is_empty()) {
                for (_, continues) in &ancestors[ancestors.len().saturating_sub(6).max(1)..] {
                    row.branch.push_str(if *continues { "│  " } else { "   " });
                }
                row.branch.push_str(if last[&parent] == index {
                    "└─ "
                } else {
                    "├─ "
                });
            }
            if last.contains_key(row.pane_id) {
                ancestors.push((row.pane_id, parent.is_some_and(|p| last[&p] != index)));
            }
        }
    }

    fn same_group(&self, other: &Self) -> bool {
        self.workspace.workspace_id == other.workspace.workspace_id
            && self.endpoint.map(|e| &e.endpoint_id) == other.endpoint.map(|e| &e.endpoint_id)
    }
}

pub(super) fn agent_layout(
    rows: &mut [AgentRow<'_>],
    config: &ClientShellConfig,
    agent_view_label: Option<&str>,
    body_height: u16,
) -> AgentLayout {
    // Reserve one heading above the first visible agent. Later headings occupy
    // gaps between groups, so scroll offsets and focus indices stay agent-based.
    let grouped = config.agent_panel_sort == crate::config::AgentPanelSortConfig::Spaces
        && agent_view_label.is_none()
        && body_height >= 3;
    for row in rows.iter_mut().filter(|row| row.default_rows) {
        if let Some(role) = review_tree::role(row.agent) {
            row.show_role(role, grouped);
        }
    }
    let mut gaps = vec![config.agents.row_gap; rows.len()];
    if grouped {
        let mut end = 0;
        for group in rows.chunk_by_mut(AgentRow::same_group) {
            AgentRow::connect_reviews(group);
            let count = group.len();
            for row in group {
                row.group_size = count;
                if row.default_rows {
                    row.omit_workspace();
                }
            }
            end += count;
            gaps[end - 1] = config.agents.row_gap.max(1).saturating_add(1);
        }
    }
    if let Some(last) = gaps.last_mut() {
        *last = 0;
    }
    let heights = rows
        .iter()
        .map(|row| row.rows.len().clamp(1, u16::MAX as usize) as u16)
        .collect();
    AgentLayout {
        heights,
        gaps,
        height: body_height.saturating_sub(u16::from(grouped)),
    }
}

fn render_divider(buffer: &mut Buffer, rect: Rect, row: &AgentRow<'_>, palette: &Palette) {
    let width = rect.width as usize;
    let count = row.group_size.to_string();
    let name = Style::default()
        .fg(palette.text)
        .add_modifier(Modifier::BOLD);
    let rule = Style::default().fg(palette.surface0);
    let muted = Style::default().fg(palette.overlay0);
    let label = &row.workspace.label;
    if width < 11 + count.len() {
        buffer.set_stringn(
            rect.x,
            rect.y,
            crate::ui::truncate_end(label, width),
            width,
            name,
        );
        return;
    }
    let label = crate::ui::truncate_end(label, width - 9 - count.len());
    let fill = width.saturating_sub(8 + display_width(&label) + count.len());
    let line = Line::from(vec![
        ratatui::text::Span::styled("── ", rule),
        ratatui::text::Span::styled(label, name),
        ratatui::text::Span::styled(format!(" {} ", "─".repeat(fill)), rule),
        ratatui::text::Span::styled(count, muted),
        ratatui::text::Span::styled(" ──", rule),
    ]);
    line.render(rect, buffer);
}

pub(super) fn render_agent_list(
    buffer: &mut Buffer,
    area: Rect,
    mut rows: Vec<AgentRow<'_>>,
    agent_view_label: Option<&str>,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    let body = Rect::new(
        area.x,
        area.y.saturating_add(3),
        area.width,
        area.height.saturating_sub(3),
    );
    hits.agent_body = body;
    if body.is_empty() || rows.is_empty() {
        *agent_scroll = 0;
        if agent_view_label.is_some() && !body.is_empty() {
            put_text(
                buffer,
                body.x,
                body.y,
                body.width,
                " no matching agents",
                Style::default()
                    .fg(config.palette.overlay0)
                    .add_modifier(Modifier::DIM),
            );
        }
        return;
    }

    let layout = agent_layout(&mut rows, config, agent_view_label, body.height);
    let metrics = super::scroll::list_scroll_metrics(
        &layout.heights,
        &layout.gaps,
        layout.height,
        *agent_scroll,
    );
    hits.agent_max_scroll = metrics.max_offset_from_bottom;
    hits.agent_scroll_metrics = Some(metrics);
    *agent_scroll = metrics
        .max_offset_from_bottom
        .saturating_sub(metrics.offset_from_bottom);
    let show_scrollbar = metrics.max_offset_from_bottom > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    let mut y = body.y + (body.height - layout.height);
    for (index, row) in rows.iter().enumerate().skip(*agent_scroll) {
        let height = layout.heights[index].min(layout.height);
        if y.saturating_add(height) > body.bottom() {
            break;
        }
        if row.group_size > 0 && (index == *agent_scroll || !row.same_group(&rows[index - 1])) {
            render_divider(
                buffer,
                Rect::new(body.x, y - 1, content_width, 1),
                row,
                &config.palette,
            );
        }
        let rect = Rect::new(body.x, y, content_width, height);
        render_agent_row(buffer, rect, row, config);
        if let Some(endpoint) = row.endpoint {
            if endpoint.status != ClientEndpointStatus::Online {
                buffer.set_style(
                    rect,
                    Style::default()
                        .fg(config.palette.overlay0)
                        .add_modifier(Modifier::DIM),
                );
            }
            hits.endpoint_agents
                .push((rect, endpoint.endpoint_id.clone(), row.pane_id.to_owned()));
        } else {
            hits.agents.push((rect, row.pane_id.to_owned()));
        }
        y = y.saturating_add(height).saturating_add(layout.gaps[index]);
    }

    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.agent_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, &config.palette);
    }
}

fn harness_logo(agent: crate::detect::Agent) -> Option<crate::ui::ResolvedToken> {
    use crate::detect::Agent;
    use ratatui::style::Color::Rgb;
    // Each mark occupies two columns. Ghostty uses the blank cell for wide glyphs.
    // The Antigravity color font supplies its own palette. White is its fallback.
    let (glyph, color) = match agent {
        Agent::Antigravity => ("\u{f5001} ", Rgb(255, 255, 255)),
        Agent::Claude => ("\u{f5002} ", Rgb(245, 154, 118)),
        Agent::Codex => ("\u{f5003} ", Rgb(255, 255, 255)),
        _ => return None,
    };
    Some(crate::ui::ResolvedToken {
        kind: crate::ui::ResolvedTokenKind::HarnessLogo(glyph, color),
        style: Default::default(),
    })
}

pub(super) fn agent_row<'a>(
    snapshot: &'a ClientShellSnapshot,
    agent: &'a crate::protocol::ClientShellAgent,
    config: &ClientShellConfig,
    endpoint: Option<&'a ClientShellEndpoint>,
) -> Option<AgentRow<'a>> {
    let workspace = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == agent.workspace_id)?;
    let tab = snapshot.tabs.iter().find(|tab| tab.tab_id == agent.tab_id);
    let pane = snapshot
        .panes
        .iter()
        .find(|pane| pane.pane_id == agent.pane_id);
    let tab_count = snapshot
        .tabs
        .iter()
        .filter(|candidate| candidate.workspace_id == agent.workspace_id)
        .count();
    let tab_label = tab
        .filter(|tab| tab_count > 1 || !task_tabs::numbered(tab))
        .map(|tab| tab.label.as_str());
    let labels = agent
        .state_labels
        .iter()
        .cloned()
        .collect::<HashMap<_, _>>();
    let tokens = agent.tokens.iter().cloned().collect::<HashMap<_, _>>();
    let state_text = labels
        .get(status_text(agent.agent_status))
        .map(String::as_str)
        .unwrap_or_else(|| sidebar_status_text(agent.agent_status));
    let canonical_agent = agent
        .agent
        .as_deref()
        .and_then(crate::detect::parse_agent_label);
    // Only the built-in layout moves its workspace token to the heading.
    // Custom rows may rely on the workspace as their only label.
    static DEFAULT: std::sync::LazyLock<crate::config::AgentsSidebarConfig> =
        std::sync::LazyLock::new(Default::default);
    let default_rows = config.agents.rows_for_agent(canonical_agent) == &DEFAULT.rows;
    let logo = canonical_agent
        .filter(|_| default_rows && config.harness_logos)
        .and_then(harness_logo);
    let agent_label = if logo.is_some() {
        // Keep custom names and metadata, even if another harness has that name.
        let custom = |label: &&str| {
            let alias = match canonical_agent {
                Some(crate::detect::Agent::Claude) => "Claude Code",
                Some(crate::detect::Agent::Codex) => "Codex CLI",
                _ => "Antigravity",
            };
            !label.eq_ignore_ascii_case(alias)
                && !agent
                    .agent
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(label))
        };
        agent
            .display_agent
            .as_deref()
            .filter(custom)
            .or_else(|| agent.name.as_deref().filter(custom))
    } else {
        agent
            .display_agent
            .as_deref()
            .or(agent.name.as_deref())
            .or(agent.agent.as_deref())
            .or(agent.title.as_deref())
    };
    // A restored chat can have neither a native title nor a visible sent prompt.
    // Keep this hint out of the snapshot so the first real title can replace it.
    let tab_label = tab_label.or_else(|| {
        if logo.is_none() || agent_label.is_some() {
            return None;
        }
        let pane = pane?;
        pane.label.as_deref().or_else(|| {
            pane.foreground_cwd
                .as_deref()
                .or(pane.cwd.as_deref())?
                .rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
        })
    });
    let mut rows = crate::ui::sidebar_agent_rows(
        &config.agents,
        crate::ui::AgentTokenContext {
            machine: endpoint.map(|e| e.label.as_str()),
            workspace: &workspace.label,
            tab: tab_label,
            pane: agent
                .title
                .as_deref()
                .or_else(|| pane.and_then(|pane| pane.label.as_deref())),
            agent_label,
            terminal_title: agent.terminal_title.as_deref(),
            terminal_title_stripped: agent.terminal_title_stripped.as_deref(),
            canonical_agent,
            tokens: &tokens,
        },
        state_text,
    );
    if let Some(logo) = logo {
        // The built-in first line always begins with the status indicator.
        rows[0].insert(1, logo);
    }
    Some(AgentRow {
        default_rows,
        pane_id: &agent.pane_id,
        workspace,
        endpoint,
        group_size: 0,
        agent,
        branch: String::new(),
        status: agent.agent_status,
        focused: agent.focused,
        rows,
    })
}

fn render_agent_row(
    buffer: &mut Buffer,
    rect: Rect,
    row: &AgentRow<'_>,
    config: &ClientShellConfig,
) {
    let palette = &config.palette;
    let row_style = if row.focused {
        Style::default().bg(palette.active_row_bg)
    } else {
        Style::default()
    };
    let name_style = if row.focused {
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.subtext0)
            .add_modifier(Modifier::BOLD)
    };
    let status_style = Style::default().fg(status_color(row.status, palette));
    let secondary = Style::default().fg(palette.overlay0);
    let icon = (
        status_icon(row.status, config.status_indicators),
        Style::default().fg(status_color(row.status, palette)),
    );
    let fallback;
    let rows = if row.rows.is_empty() {
        fallback = [vec![crate::ui::ResolvedToken {
            kind: crate::ui::ResolvedTokenKind::StateIcon,
            style: Default::default(),
        }]];
        fallback.as_slice()
    } else {
        row.rows.as_slice()
    };
    for (index, tokens) in rows.iter().take(rect.height as usize).enumerate() {
        let indent = if index == 0 { 1 } else { 3 };
        let mut spans = vec![ratatui::text::Span::raw(" ")];
        let width = display_width(&row.branch);
        let branch_width = width.min(rect.width.saturating_sub(3) as usize);
        if branch_width > 0 {
            let branch = row
                .branch
                .chars()
                .skip(width - branch_width)
                .map(|ch| match (index, ch) {
                    (0, _) => ch,
                    (_, '├' | '│') => '│',
                    _ => ' ',
                })
                .collect::<String>();
            spans.push(ratatui::text::Span::styled(branch, secondary));
        }
        if index > 0 {
            spans.push(ratatui::text::Span::raw("  "));
        }
        spans.extend(crate::ui::resolved_token_spans(
            tokens,
            icon,
            status_style,
            name_style,
            if row.default_rows && index == 0 && review_tree::role(row.agent).is_some() {
                name_style
            } else {
                secondary
            },
            secondary,
            palette,
            rect.width.saturating_sub((indent + branch_width) as u16) as usize,
        ));
        Paragraph::new(Line::from(spans)).style(row_style).render(
            Rect::new(rect.x, rect.y + index as u16, rect.width, 1),
            buffer,
        );
    }
}

fn put_text(buffer: &mut Buffer, x: u16, y: u16, width: u16, text: &str, style: Style) {
    for (offset, character) in text.chars().take(width as usize).enumerate() {
        if let Some(cell) = buffer.cell_mut((x + offset as u16, y)) {
            cell.set_char(character).set_style(style);
        }
    }
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn sidebar_status_text(status: crate::api::schema::AgentStatus) -> &'static str {
    use crate::api::schema::AgentStatus;
    match status {
        AgentStatus::Blocked => "blocked",
        AgentStatus::Done => "done",
        AgentStatus::Working => "working",
        AgentStatus::Idle | AgentStatus::Unknown => "idle",
    }
}
