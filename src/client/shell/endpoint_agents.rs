use super::render::put_text;
use super::*;

pub(super) fn render_collapsed(
    buffer: &mut Buffer,
    area: Rect,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let rows = super::aggregate_navigation::aggregate_agent_rows(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
    );
    for (index, row) in rows.into_iter().take(area.height as usize).enumerate() {
        let rect = Rect::new(area.x, area.y + index as u16, area.width, 1);
        if row.agent.focused && row.endpoint.endpoint_id == active_endpoint_id {
            buffer.set_style(rect, Style::default().bg(config.palette.active_row_bg));
        }
        let initial = row.endpoint.label.chars().next().unwrap_or('?');
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width,
            &format!(
                "{initial}{}",
                status_icon(row.agent.agent_status, config.status_indicators)
            ),
            Style::default()
                .fg(if row.endpoint.stale() {
                    config.palette.overlay0
                } else {
                    status_color(row.agent.agent_status, &config.palette)
                })
                .add_modifier(if row.endpoint.stale() {
                    Modifier::DIM
                } else {
                    Modifier::empty()
                }),
        );
        hits.endpoint_agents.push((
            rect,
            row.endpoint.endpoint_id.clone(),
            row.agent.pane_id.clone(),
        ));
    }
}

pub(super) fn render_expanded(
    buffer: &mut Buffer,
    area: Rect,
    agent_view_label: Option<&str>,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    agent_scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if !super::agent_sidebar::render_agent_panel_header(
        buffer,
        area,
        agent_view_label,
        config,
        hits,
    ) {
        return;
    }
    let rows = agent_rows(endpoints, active_endpoint_id, config);
    super::agent_sidebar::render_agent_list(
        buffer,
        area,
        rows,
        agent_view_label,
        config,
        agent_scroll,
        hits,
    );
}

impl ClientShellState {
    pub(super) fn reveal_endpoint_agent(
        &mut self,
        endpoint_id: &ClientEndpointId,
        pane_id: &str,
        body_height: u16,
    ) {
        if body_height == 0 {
            return;
        }
        let mut rows = agent_rows(&self.endpoints, &self.active_endpoint_id, &self.config);
        let Some(target) = rows.iter().position(|row| {
            row.endpoint.is_some_and(|e| &e.endpoint_id == endpoint_id) && row.pane_id == pane_id
        }) else {
            return;
        };
        let layout = super::agent_sidebar::agent_layout(
            &mut rows,
            &self.config,
            self.snapshot
                .as_ref()
                .and_then(|s| s.agent_view_label.as_deref()),
            body_height,
        );
        self.agent_scroll = super::scroll::list_scroll_start_to_reveal(
            &layout.heights,
            &layout.gaps,
            layout.height,
            self.agent_scroll,
            target,
        );
    }
}

fn agent_rows<'a>(
    endpoints: &'a [ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
) -> Vec<super::agent_sidebar::AgentRow<'a>> {
    super::aggregate_navigation::aggregate_agent_rows(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
    )
    .into_iter()
    .filter_map(|row| {
        let mut agent = super::agent_sidebar::agent_row(
            row.endpoint.snapshot,
            row.agent,
            config,
            Some(&endpoints[row.endpoint.endpoint_index]),
        )?;
        agent.focused &= row.endpoint.endpoint_id == active_endpoint_id;
        Some(agent)
    })
    .collect()
}
