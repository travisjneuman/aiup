//! Live fleet progress table and per-host log drawer.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crossterm::event::{Event, KeyCode};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use tokio::sync::watch;

use crate::error::Result;
use crate::fleet::{FleetHostPhase, FleetHostState};

use super::{TerminalGuard, next_event, progress_bar};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardExit {
    Complete,
    Quit,
}

pub fn watch(
    mut receiver: watch::Receiver<Vec<FleetHostState>>,
    color: bool,
    ascii: bool,
    interrupted: &AtomicBool,
) -> Result<DashboardExit> {
    let mut terminal = TerminalGuard::enter()?;
    let mut hosts = receiver.borrow_and_update().clone();
    let mut selected = TableState::default();
    selected.select((!hosts.is_empty()).then_some(0));
    let mut tail = false;
    let mut scroll = 0usize;
    let started = Instant::now();
    let mut elapsed = BTreeMap::new();
    update_clocks(&mut elapsed, &hosts, started);
    let mut spinner = 0;
    let mut dirty = true;
    loop {
        let closed = match receiver.has_changed() {
            Ok(false) => false,
            change => {
                let host = selected.selected().and_then(|index| hosts.get(index))
                    .map(|host| host.host.clone());
                hosts = receiver.borrow_and_update().clone();
                selected.select(host.as_deref()
                    .and_then(|name| hosts.iter().position(|item| item.host == name))
                    .or_else(|| (!hosts.is_empty()).then_some(0)));
                update_clocks(&mut elapsed, &hosts, Instant::now());
                dirty = true;
                change.is_err()
            }
        };
        if closed || (!hosts.is_empty() && hosts.iter().all(|host| terminal_phase(host.phase))) {
            return Ok(DashboardExit::Complete);
        }

        let tick = (started.elapsed().as_millis() / 90) as usize;
        if dirty || tick != spinner {
            spinner = tick;
            terminal.draw(|frame| {
                draw(frame, &hosts, &mut selected, tail, &mut scroll, spinner,
                    &elapsed, color, ascii);
            })?;
            dirty = false;
        }

        match next_event(interrupted)? {
            Some(Event::Key(key)) => {
                let current = selected.selected();
                match key.code {
                    KeyCode::Char('q' | 'Q') => return Ok(DashboardExit::Quit),
                    KeyCode::Esc if tail => { tail = false; scroll = 0; }
                    KeyCode::Esc => return Ok(DashboardExit::Quit),
                    KeyCode::Enter if current.is_some() => { tail = !tail; scroll = 0; }
                    KeyCode::Up if tail => scroll = scroll.saturating_add(1),
                    KeyCode::Down if tail => scroll = scroll.saturating_sub(1),
                    KeyCode::PageUp if tail => scroll = scroll.saturating_add(10),
                    KeyCode::PageDown if tail => scroll = scroll.saturating_sub(10),
                    KeyCode::Home if tail => scroll = usize::MAX,
                    KeyCode::End if tail => scroll = 0,
                    KeyCode::Up => selected.select(current.map(|i| i.saturating_sub(1))),
                    KeyCode::Down => selected.select(current.map(|i| (i + 1).min(hosts.len() - 1))),
                    _ => (),
                }
                dirty = true;
            }
            Some(Event::Resize(..)) => dirty = true,
            _ => (),
        }
    }
}

fn update_clocks(clocks: &mut BTreeMap<String, (u64, Instant)>, hosts: &[FleetHostState], now: Instant) {
    for host in hosts {
        let clock = clocks.entry(host.host.clone()).or_insert((host.elapsed_secs, now));
        if clock.0 != host.elapsed_secs {
            *clock = (host.elapsed_secs, now);
        }
    }
}

fn terminal_phase(phase: FleetHostPhase) -> bool {
    matches!(phase, FleetHostPhase::Done | FleetHostPhase::Failed
        | FleetHostPhase::CouldNotConnect | FleetHostPhase::DisconnectedActive)
}

fn phase_label(phase: FleetHostPhase, spinner: usize, ascii: bool) -> (&'static str, Color) {
    let unicode = ["⠋ Running", "⠙ Running", "⠹ Running", "⠸ Running", "⠼ Running",
        "⠴ Running", "⠦ Running", "⠧ Running", "⠇ Running", "⠏ Running"];
    let text = ["| Running", "/ Running", "- Running", "\\ Running"];
    match phase {
        FleetHostPhase::Connecting => ("Connecting", Color::Cyan),
        FleetHostPhase::Running => {
            let frames: &[_] = if ascii { &text } else { &unicode };
            (frames[spinner % frames.len()], Color::Blue)
        }
        FleetHostPhase::Reconnecting => ("Reconnecting", Color::Yellow),
        FleetHostPhase::Done => ("Done", Color::Green),
        FleetHostPhase::Failed => ("Failed", Color::Red),
        FleetHostPhase::CouldNotConnect => ("Could not connect", Color::Red),
        FleetHostPhase::DisconnectedActive => ("Disconnected", Color::Indexed(214)),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw(
    frame: &mut Frame<'_>,
    hosts: &[FleetHostState],
    selected: &mut TableState,
    tail: bool,
    scroll: &mut usize,
    spinner: usize,
    clocks: &BTreeMap<String, (u64, Instant)>,
    color: bool,
    ascii: bool,
) {
    let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
        .areas(frame.area());
    let (table_area, tail_area) = if tail {
        let [table, drawer] = Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)]).areas(body);
        (table, Some(drawer))
    } else {
        (body, None)
    };
    let rows = hosts.iter().map(|host| {
        let (label, phase_color) = phase_label(host.phase, spinner, ascii);
        let state = if color { Cell::from(label).style(Style::default().fg(phase_color)) }
            else { Cell::from(label) };
        let detail = if !host.current_tool.is_empty() && !terminal_phase(host.phase) {
            host.current_tool.as_str()
        } else if !host.summary_note.is_empty() {
            host.summary_note.as_str()
        } else if host.phase == FleetHostPhase::DisconnectedActive {
            "Remote run may still be active"
        } else if host.phase == FleetHostPhase::Running {
            host.log_lines.last().map_or("Starting", String::as_str)
        } else {
            ""
        };
        let bar = if host.total == 0 { String::new() }
            else { progress_bar(host.idx, host.total, ascii) };
        let elapsed = if terminal_phase(host.phase) {
            host.elapsed_secs
        } else {
            let extra = clocks.get(&host.host).map_or(0, |(_, instant)| instant.elapsed().as_secs());
            host.elapsed_secs.saturating_add(extra)
        };
        Row::new(vec![
            Cell::from(host.host.as_str()),
            state,
            Cell::from(detail),
            Cell::from(bar),
            Cell::from(format!("{}:{:02}", elapsed / 60, elapsed % 60)),
            Cell::from(format!("{} / {} / {} / {}", host.updated, host.warnings, host.failed, host.deferred)),
        ])
    });
    let headings = Row::new(["Host", "State", "Phase / Current Tool", "Progress", "Elapsed", "Upd / Warn / Fail / Defer"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let table = Table::new(rows, [
        Constraint::Fill(2), Constraint::Min(13), Constraint::Fill(3),
        Constraint::Length(10), Constraint::Length(7), Constraint::Fill(2),
    ]).header(headings)
        .block(Block::bordered().title(" Fleet "))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(table, table_area, selected);

    if let Some(area) = tail_area {
        if let Some(host) = selected.selected().and_then(|index| hosts.get(index)) {
            let height = area.height.saturating_sub(2) as usize;
            let lines = &host.log_lines;
            *scroll = (*scroll).min(lines.len().saturating_sub(height));
            let end = lines.len().saturating_sub(*scroll);
            let start = end.saturating_sub(height);
            let text = if lines.is_empty() { vec![Line::from("Waiting for log output")] }
                else { lines[start..end].iter().map(|line| Line::from(line.as_str())).collect() };
            frame.render_widget(Paragraph::new(text)
                .block(Block::bordered().title(format!(" {} | Log ", host.host))), area);
        }
    }
    let keys = if tail { "Up/Down Scroll | End Follow | Enter Close log | q Quit" }
        else { "Up/Down Select | Enter Log | q Quit" };
    frame.render_widget(Paragraph::new(keys), footer);
}
