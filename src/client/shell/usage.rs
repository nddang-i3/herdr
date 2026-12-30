//! Client-only, ephemeral account usage. Machine selection is independent
//! of endpoint activation and pane focus.
mod reader;
mod view;
use super::*;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use reader::{Job, Row, SERVICES};
use std::time::{Duration, Instant, SystemTime};
pub(super) use view::{launcher, Hits};

const REFRESH: Duration = Duration::from_secs(120);
const EXPIRY: Duration = Duration::from_secs(300);
const IDLE: Duration = Duration::from_secs(600);

struct Machine {
    endpoints: Vec<ClientEndpointId>,
    label: String,
    target: Option<String>,
    rows: [Option<Row>; SERVICES.len()],
    job: Option<Job>,
    checked: Option<(Instant, SystemTime)>,
    requested: bool,
}

impl Machine {
    fn new(id: ClientEndpointId, label: String, target: Option<String>) -> Self {
        Self {
            endpoints: vec![id],
            label,
            target,
            rows: Default::default(),
            job: None,
            checked: None,
            requested: false,
        }
    }

    fn age(&self, now: Instant, wall: SystemTime) -> Option<Duration> {
        self.checked.map(|(then, stamp)| {
            now.saturating_duration_since(then)
                .max(wall.duration_since(stamp).unwrap_or(EXPIRY))
        })
    }

    fn poll(&mut self, now: Instant, wall: SystemTime) -> bool {
        let mut changed = false;
        if self.age(now, wall).is_some_and(|age| age >= EXPIRY) {
            self.rows = Default::default();
            self.checked = None;
            changed = true;
        }
        if let Some(job) = &mut self.job {
            loop {
                match job.rows.try_recv() {
                    Ok(row) => {
                        let service = row.service;
                        job.received[service] = true;
                        self.rows[service] = Some(row);
                        changed = true;
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        for (row, received) in self.rows.iter_mut().zip(job.received) {
                            if !received {
                                *row = None;
                            }
                        }
                        self.checked = Some((now, wall));
                        self.job = None;
                        return true;
                    }
                }
            }
        }
        changed
    }
}

#[derive(Default)]
pub(super) struct Usage {
    machines: Vec<Machine>,
    selected: usize,
    scroll: usize,
    last_input: Option<Instant>,
    clock: Option<SystemTime>,
}

impl Usage {
    pub(super) fn catalog(&mut self, profiles: &[SavedSshEndpoint]) {
        let mut next = vec![Machine::new(
            ClientEndpointId::Local,
            crate::platform::hostname().unwrap_or_else(|| "Local".into()),
            None,
        )];
        for profile in profiles.iter().filter(|p| p.enabled) {
            let endpoint = ClientEndpointId::Ssh(profile.id.clone());
            if let Some(existing) = next
                .iter_mut()
                .find(|m| m.target.as_ref() == Some(&profile.target))
            {
                existing.endpoints.push(endpoint);
                continue;
            }
            next.push(Machine::new(
                endpoint,
                profile.label.clone(),
                Some(profile.target.clone()),
            ));
        }
        if next
            .iter()
            .map(|m| (&m.endpoints, &m.label, &m.target))
            .ne(self
                .machines
                .iter()
                .map(|m| (&m.endpoints, &m.label, &m.target)))
        {
            self.machines = next;
            self.select(0);
        }
    }

    fn select(&mut self, index: usize) {
        self.selected = index;
        self.scroll = 0;
        self.last_input = Some(Instant::now());
    }

    fn tick(&mut self, now: Instant, wall: SystemTime, visible: bool, focused: bool) -> bool {
        if self.clock.is_none() && !visible {
            return false;
        }
        let active = visible
            && focused
            && self
                .last_input
                .is_some_and(|last| now.saturating_duration_since(last) < IDLE);
        let mut repaint = false;
        let mut running = 0;
        let mut cached = false;
        for (i, machine) in self.machines.iter_mut().enumerate() {
            repaint |= machine.poll(now, wall) && i == self.selected;
            running += usize::from(machine.job.is_some());
            cached |= machine.checked.is_some();
        }
        if !visible && running == 0 && !cached {
            self.clock = None;
            return false;
        }
        if self.clock.is_none_or(|stamp| {
            wall.duration_since(stamp).unwrap_or(EXPIRY) >= Duration::from_secs(10)
        }) {
            self.clock = Some(wall);
            repaint = true;
        }
        if active {
            // Give the current machine the first free slot. Warm at most two
            // others once per open, then poll only the selected machine.
            for offset in 0..self.machines.len() {
                if running >= 3 {
                    break;
                }
                let index = (self.selected + offset) % self.machines.len();
                let machine = &mut self.machines[index];
                if machine.job.is_none()
                    && (machine.requested
                        || (offset == 0 && machine.age(now, wall).is_none_or(|age| age >= REFRESH)))
                {
                    machine.requested = false;
                    machine.job = Some(Job::start(machine.target.clone()));
                    running += 1;
                    repaint |= offset == 0;
                }
            }
        }
        visible && repaint
    }
}

impl ClientShellState {
    pub(super) fn open_usage(&mut self, outcome: &mut ClientShellInput) {
        if self.usage.machines.is_empty() {
            self.usage.catalog(&[]);
        }
        let index = self
            .usage
            .machines
            .iter()
            .position(|m| m.endpoints.contains(&self.active_endpoint_id))
            .unwrap_or_default();
        self.usage.select(index);
        let now = Instant::now();
        let wall = SystemTime::now();
        self.usage.clock = Some(wall);
        for (i, machine) in self.usage.machines.iter_mut().enumerate() {
            machine.poll(now, wall);
            machine.requested = i < 3
                && machine.job.is_none()
                && machine.age(now, wall).is_none_or(|age| age >= REFRESH);
        }
        self.overlay = Some(ClientShellOverlay::Usage);
        outcome.repaint = true;
    }

    pub(crate) fn tick_usage(&mut self, now: Instant) -> bool {
        let visible = matches!(self.overlay, Some(ClientShellOverlay::Usage));
        if !visible && self.usage.clock.is_none() {
            return false;
        }
        self.usage.tick(
            now,
            SystemTime::now(),
            visible,
            self.outer_focused != Some(false),
        )
    }

    pub(super) fn usage_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) {
        if matches!(
            crate::input::resolve_direct_binding(&self.config.keybinds.keybinds, key),
            Some(crate::input::KeybindMatch::Action(
                crate::input::KeybindAction::Usage
            ))
        ) {
            self.usage_action(KeyCode::Esc, outcome);
        } else if key.modifiers.is_empty()
            || (key.modifiers == KeyModifiers::SHIFT && key.code == KeyCode::Char('R'))
        {
            self.usage_action(key.code, outcome);
        }
    }

    fn usage_action(&mut self, code: KeyCode, outcome: &mut ClientShellInput) {
        let usage = &mut self.usage;
        let hits = &self.hits.usage;
        let n = usage.machines.len();
        let scroll = usage.scroll.min(hits.max_scroll);
        match code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Left if n > 0 => usage.select((usage.selected + n - 1) % n),
            KeyCode::Right if n > 0 => usage.select((usage.selected + 1) % n),
            KeyCode::Char('r' | 'R') if n > 0 => {
                let m = &mut usage.machines[usage.selected];
                m.requested = m.job.is_none();
            }
            KeyCode::Up => usage.scroll = scroll.saturating_sub(1),
            KeyCode::Down => usage.scroll = (scroll + 1).min(hits.max_scroll),
            KeyCode::PageUp => usage.scroll = scroll.saturating_sub(hits.page),
            KeyCode::PageDown => usage.scroll = (scroll + hits.page).min(hits.max_scroll),
            KeyCode::Home => usage.scroll = 0,
            KeyCode::End => usage.scroll = hits.max_scroll,
            _ => return,
        }
        usage.last_input = Some(Instant::now());
        outcome.repaint = true;
    }

    pub(super) fn usage_mouse(&mut self, mouse: MouseEvent, outcome: &mut ClientShellInput) {
        let point = (mouse.column, mouse.row);
        let hits = &self.hits.usage;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if !super::contains(hits.area, point) || super::contains(hits.close, point) {
                    self.usage_action(KeyCode::Esc, outcome);
                } else if super::contains(hits.refresh, point) {
                    self.usage_action(KeyCode::Char('r'), outcome);
                } else if let Some((_, index)) = hits
                    .tabs
                    .iter()
                    .find(|(area, _)| super::contains(*area, point))
                {
                    self.usage.select(*index);
                    outcome.repaint = true;
                }
            }
            MouseEventKind::ScrollUp => self.usage_action(KeyCode::Up, outcome),
            MouseEventKind::ScrollDown => self.usage_action(KeyCode::Down, outcome),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_handles_sleep_and_no_work_starts_when_paused() {
        let mut usage = Usage::default();
        usage.catalog(&[]);
        let start = Instant::now();
        let wall = SystemTime::now();
        usage.clock = Some(wall);
        usage.machines[0].checked = Some((start, wall));
        usage.tick(start + REFRESH, wall, false, true);
        usage.tick(start + REFRESH, wall, true, false);
        assert!(usage.machines[0].checked.is_some());
        usage.tick(start, wall + EXPIRY, false, true);
        assert!(usage.machines[0].checked.is_none());
        usage.tick(start + IDLE, wall + IDLE, true, true);
        assert!(usage.machines[0].job.is_none());
    }

    #[test]
    fn opens_on_matching_target_before_any_surface_arrives() {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        let first = SavedSshEndpoint::new("build", "build", "default").unwrap();
        let second = SavedSshEndpoint::new("build-work", "build", "work").unwrap();
        let id = ClientEndpointId::Ssh(second.id.clone());
        state.set_endpoint_catalog(&[first, second]);
        state.active_endpoint_id = id;
        state.open_usage(&mut ClientShellInput::default());
        assert_eq!(state.usage.machines.len(), 2);
        assert_eq!(state.usage.selected, 1);
        let frame = state.compose(100, 24).unwrap();
        assert!(!state.hits.usage.area.is_empty());
        let text: String = frame
            .cells
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert!(text.contains("Weekly left"));
    }

    #[test]
    fn catalog_filters_disabled_and_duplicate_targets() {
        let mut usage = Usage::default();
        let mut off = SavedSshEndpoint::new("off", "off", "default").unwrap();
        off.enabled = false;
        let on = SavedSshEndpoint::new("on", "on", "default").unwrap();
        usage.catalog(&[off, on.clone(), on]);
        assert_eq!(usage.machines.len(), 2);
        usage.select(1);
        usage.catalog(&[]);
        assert_eq!(usage.selected, 0);
        assert_eq!(usage.machines.len(), 1);
    }
}
