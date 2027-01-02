//! Live fleet progress table and per-host log drawer.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crossterm::event::{Event, KeyCode};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use tokio::sync::watch;

use crate::error::Result;
use crate::fleet::{FleetHostPhase, FleetHostState};

use super::{
    ACTIVE_POLL, IDLE_POLL, TerminalGuard, fg_style, muted_style, next_event, panel_block,
    progress_bar, wrapped_line_count, wrapped_str_lines,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardExit {
    Complete,
    Quit,
}

#[derive(Default)]
struct LogViewState {
    open: bool,
    can_open: bool,
    /// `None` pins the log drawer to the latest line (follow mode).
    /// `Some(top)` pins the drawer to visual line `top` from the start.
    top: Option<usize>,
    max_scroll: usize,
    inner_width: u16,
}

pub fn watch(
    mut receiver: watch::Receiver<Vec<FleetHostState>>,
    color: bool,
    ascii: bool,
    interrupted: &AtomicBool,
) -> Result<DashboardExit> {
    let mut hosts = receiver.borrow_and_update().clone();
    if !hosts.is_empty() && hosts.iter().all(|host| terminal_phase(host.phase)) {
        return Ok(DashboardExit::Complete);
    }

    let mut terminal = TerminalGuard::enter()?;
    let mut selected = TableState::default();
    selected.select((!hosts.is_empty()).then_some(0));
    let mut log = LogViewState::default();
    let started = Instant::now();
    let mut elapsed = BTreeMap::new();
    update_clocks(&mut elapsed, &hosts, started);
    let mut spinner = 0usize;
    let mut last_sec = 0u64;
    let mut dirty = true;

    loop {
        let closed = match receiver.has_changed() {
            Ok(false) => false,
            change => {
                let selected_host = selected
                    .selected()
                    .and_then(|index| hosts.get(index))
                    .map(|host| host.host.clone());
                let old_lines = if log.open && log.top.is_some() {
                    selected_host
                        .as_deref()
                        .and_then(|name| hosts.iter().find(|item| item.host == name))
                        .map(|item| Arc::clone(&item.log_lines))
                } else {
                    None
                };
                hosts = receiver.borrow_and_update().clone();
                selected.select(
                    selected_host
                        .as_deref()
                        .and_then(|name| hosts.iter().position(|item| item.host == name))
                        .or_else(|| (!hosts.is_empty()).then_some(0)),
                );
                if log.open {
                    if let (Some(top), Some(old), Some(name)) =
                        (log.top, old_lines.as_deref(), selected_host.as_deref())
                    {
                        if let Some(updated) = hosts.iter().find(|item| item.host == name) {
                            log.top = Some(adjust_log_top(
                                top,
                                old.as_slice(),
                                updated.log_lines.as_slice(),
                                log.inner_width,
                            ));
                        }
                    }
                }
                update_clocks(&mut elapsed, &hosts, Instant::now());
                dirty = true;
                change.is_err()
            }
        };
        if closed || (!hosts.is_empty() && hosts.iter().all(|host| terminal_phase(host.phase))) {
            return Ok(DashboardExit::Complete);
        }

        let has_running = hosts
            .iter()
            .any(|host| host.phase == FleetHostPhase::Running);
        let has_active = hosts.iter().any(|host| !terminal_phase(host.phase));
        let now_elapsed = started.elapsed();
        let tick = (now_elapsed.as_millis() / 90) as usize;
        let sec = now_elapsed.as_secs();
        let animate = (has_running && tick != spinner) || (has_active && sec != last_sec);

        if dirty || animate {
            spinner = tick;
            last_sec = sec;
            terminal.draw(|frame| {
                draw(
                    frame,
                    &hosts,
                    &mut selected,
                    &mut log,
                    spinner,
                    &elapsed,
                    color,
                    ascii,
                );
            })?;
            dirty = false;
        }

        let timeout = if has_running { ACTIVE_POLL } else { IDLE_POLL };
        match next_event(interrupted, timeout)? {
            Some(Event::Key(key)) => {
                let current = selected.selected();
                match key.code {
                    KeyCode::Char('q' | 'Q') => return Ok(DashboardExit::Quit),
                    KeyCode::Esc if log.open => {
                        log.open = false;
                        log.top = None;
                        dirty = true;
                    }
                    KeyCode::Esc => return Ok(DashboardExit::Quit),
                    KeyCode::Enter if current.is_some() && log.can_open => {
                        log.open = !log.open;
                        log.top = None;
                        dirty = true;
                    }
                    KeyCode::Up | KeyCode::Char('k') if log.open => {
                        if log.max_scroll > 0 {
                            let next = match log.top {
                                None => log.max_scroll.saturating_sub(1),
                                Some(top) => top.saturating_sub(1),
                            };
                            if log.top != Some(next) {
                                log.top = Some(next);
                                dirty = true;
                            }
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') if log.open => {
                        if let Some(top) = log.top {
                            let next = top.saturating_add(1);
                            log.top = if next >= log.max_scroll {
                                None
                            } else {
                                Some(next)
                            };
                            dirty = true;
                        }
                    }
                    KeyCode::PageUp if log.open => {
                        if log.max_scroll > 0 {
                            let next = match log.top {
                                None => log.max_scroll.saturating_sub(10),
                                Some(top) => top.saturating_sub(10),
                            };
                            if log.top != Some(next) {
                                log.top = Some(next);
                                dirty = true;
                            }
                        }
                    }
                    KeyCode::PageDown if log.open => {
                        if let Some(top) = log.top {
                            let next = top.saturating_add(10);
                            log.top = if next >= log.max_scroll {
                                None
                            } else {
                                Some(next)
                            };
                            dirty = true;
                        }
                    }
                    KeyCode::Home | KeyCode::Char('g') if log.open => {
                        if log.max_scroll > 0 && log.top != Some(0) {
                            log.top = Some(0);
                            dirty = true;
                        }
                    }
                    KeyCode::End | KeyCode::Char('G') if log.open => {
                        if log.top.is_some() {
                            log.top = None;
                            dirty = true;
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if let Some(index) = current {
                            let next = index.saturating_sub(1);
                            if next != index {
                                selected.select(Some(next));
                                dirty = true;
                            }
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some(index) = current {
                            let next = (index + 1).min(hosts.len().saturating_sub(1));
                            if next != index {
                                selected.select(Some(next));
                                dirty = true;
                            }
                        }
                    }
                    KeyCode::Home | KeyCode::Char('g') => {
                        if !hosts.is_empty() && current != Some(0) {
                            selected.select(Some(0));
                            dirty = true;
                        }
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        let last = hosts.len().saturating_sub(1);
                        if !hosts.is_empty() && current != Some(last) {
                            selected.select(Some(last));
                            dirty = true;
                        }
                    }
                    _ => (),
                }
            }
            Some(Event::Resize(..)) => dirty = true,
            _ => (),
        }
    }
}

fn adjust_log_top(
    top: usize,
    old_lines: &[Arc<str>],
    new_lines: &[Arc<str>],
    inner_width: u16,
) -> usize {
    if old_lines.is_empty() || new_lines.starts_with(old_lines) {
        return top;
    }
    let dropped_count = (1..=old_lines.len())
        .find(|&offset| new_lines.starts_with(&old_lines[offset..]))
        .unwrap_or(old_lines.len());
    let max_width = usize::from(inner_width);
    let dropped_visual: usize = old_lines[..dropped_count]
        .iter()
        .map(|line| wrapped_str_lines(line, max_width))
        .sum();
    top.saturating_sub(dropped_visual)
}

fn update_clocks(
    clocks: &mut BTreeMap<String, (u64, FleetHostPhase, Instant)>,
    hosts: &[FleetHostState],
    now: Instant,
) {
    for host in hosts {
        let clock = clocks
            .entry(host.host.clone())
            .or_insert((host.elapsed_secs, host.phase, now));
        if clock.0 != host.elapsed_secs || clock.1 != host.phase {
            *clock = (host.elapsed_secs, host.phase, now);
        }
    }
}

fn terminal_phase(phase: FleetHostPhase) -> bool {
    phase.is_terminal()
}

fn phase_label(
    phase: FleetHostPhase,
    spinner: usize,
    ascii: bool,
    compact: bool,
) -> (&'static str, Color, bool) {
    const UNICODE_RUN: [&str; 10] = [
        "⠋ Running",
        "⠙ Running",
        "⠹ Running",
        "⠸ Running",
        "⠼ Running",
        "⠴ Running",
        "⠦ Running",
        "⠧ Running",
        "⠇ Running",
        "⠏ Running",
    ];
    const UNICODE_RUN_SHORT: [&str; 10] = [
        "⠋ Run", "⠙ Run", "⠹ Run", "⠸ Run", "⠼ Run", "⠴ Run", "⠦ Run", "⠧ Run", "⠇ Run", "⠏ Run",
    ];
    const ASCII_RUN: [&str; 4] = ["| Running", "/ Running", "- Running", "\\ Running"];
    const ASCII_RUN_SHORT: [&str; 4] = ["| Run", "/ Run", "- Run", "\\ Run"];

    match phase {
        FleetHostPhase::Connecting => {
            let label = match (ascii, compact) {
                (false, false) => "… Connecting",
                (true, false) => ".. Connecting",
                (false, true) => "… Conn",
                (true, true) => ".. Conn",
            };
            (label, Color::Cyan, false)
        }
        FleetHostPhase::Running => {
            let frames: &[&str] = match (ascii, compact) {
                (false, false) => &UNICODE_RUN,
                (false, true) => &UNICODE_RUN_SHORT,
                (true, false) => &ASCII_RUN,
                (true, true) => &ASCII_RUN_SHORT,
            };
            (frames[spinner % frames.len()], Color::Cyan, true)
        }
        FleetHostPhase::Waiting => {
            let label = match (ascii, compact) {
                (false, false) => "◷ Waiting",
                (true, false) => "~ Waiting",
                (false, true) => "◷ Wait",
                (true, true) => "~ Wait",
            };
            (label, Color::Yellow, false)
        }
        FleetHostPhase::Reconnecting => {
            let label = match (ascii, compact) {
                (false, false) => "↻ Reconnecting",
                (true, false) => "~ Reconnecting",
                (false, true) => "↻ Reconn",
                (true, true) => "~ Reconn",
            };
            (label, Color::Yellow, false)
        }
        FleetHostPhase::Done => {
            let label = if ascii { "* Done" } else { "✓ Done" };
            (label, Color::Green, false)
        }
        FleetHostPhase::Failed => {
            let label = if ascii { "X Failed" } else { "✗ Failed" };
            (label, Color::Red, true)
        }
        FleetHostPhase::CouldNotConnect => {
            let label = if ascii { "X No SSH" } else { "✗ No SSH" };
            (label, Color::Red, true)
        }
        FleetHostPhase::DisconnectedActive => {
            let label = if compact { "! Disconn" } else { "! Disconnected" };
            (label, Color::Yellow, true)
        }
    }
}

fn fleet_title(hosts: &[FleetHostState], width: u16) -> String {
    let mut active = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut disconnected = 0usize;
    for host in hosts {
        match host.phase {
            FleetHostPhase::Connecting
            | FleetHostPhase::Running
            | FleetHostPhase::Waiting
            | FleetHostPhase::Reconnecting => active += 1,
            FleetHostPhase::Done => done += 1,
            FleetHostPhase::Failed | FleetHostPhase::CouldNotConnect => failed += 1,
            FleetHostPhase::DisconnectedActive => disconnected += 1,
        }
    }
    if width < 52 {
        if disconnected > 0 {
            return format!(" Fleet | {active}a {done}d {failed}f {disconnected}! ");
        }
        return format!(" Fleet | {active}a {done}d {failed}f ");
    }
    let mut parts = Vec::new();
    if active > 0 {
        parts.push(format!("{active} active"));
    }
    if done > 0 {
        parts.push(format!("{done} done"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if disconnected > 0 {
        parts.push(format!("{disconnected} disconnected"));
    }
    if parts.is_empty() {
        " Fleet ".into()
    } else {
        format!(" Fleet | {} ", parts.join(", "))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw(
    frame: &mut Frame<'_>,
    hosts: &[FleetHostState],
    selected: &mut TableState,
    log: &mut LogViewState,
    spinner: usize,
    clocks: &BTreeMap<String, (u64, FleetHostPhase, Instant)>,
    color: bool,
    ascii: bool,
) {
    let area = frame.area();
    let [body, footer] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    log.can_open = body.height >= 10;
    if !log.can_open {
        log.open = false;
        log.top = None;
    }
    let (table_area, tail_area) = if log.open {
        let [table, drawer] =
            Layout::vertical([Constraint::Percentage(54), Constraint::Percentage(46)]).areas(body);
        (table, Some(drawer))
    } else {
        (body, None)
    };

    let show_progress = table_area.width >= 96;
    let show_elapsed = table_area.width >= 70;
    let compact_state = table_area.width < 70;
    let wide_counts = table_area.width >= 96;

    let rows: Vec<Row<'_>> = hosts
        .iter()
        .map(|host| {
            let (label, phase_color, bold) =
                phase_label(host.phase, spinner, ascii, compact_state);
            let mut state_style = fg_style(color, phase_color);
            if bold {
                state_style = state_style.add_modifier(Modifier::BOLD);
            }
            let state = Cell::from(label).style(state_style);

            let base_detail = if !host.current_tool.is_empty() && !terminal_phase(host.phase) {
                host.current_tool.as_str()
            } else if !host.summary_note.is_empty() {
                host.summary_note.as_str()
            } else if host.phase == FleetHostPhase::CouldNotConnect {
                "Could not connect over SSH"
            } else if host.phase == FleetHostPhase::DisconnectedActive {
                "Remote run may still be active"
            } else if host.phase == FleetHostPhase::Running {
                host.log_lines
                    .last()
                    .map_or("Starting", AsRef::<str>::as_ref)
            } else {
                ""
            };
            let detail = if !show_progress && host.total > 0 && !terminal_phase(host.phase) {
                if base_detail.is_empty() {
                    format!("[{}/{}]", host.idx, host.total)
                } else {
                    format!("[{}/{}] {base_detail}", host.idx, host.total)
                }
            } else {
                base_detail.to_owned()
            };

            let host_label = if host.is_local && table_area.width >= 76 {
                format!("{} (local)", host.host)
            } else if host.is_local {
                format!("{}*", host.host)
            } else {
                host.host.clone()
            };

            let counts = if wide_counts {
                format!(
                    "{} / {} / {} / {}",
                    host.updated, host.warnings, host.failed, host.deferred
                )
            } else {
                format!(
                    "{}/{}/{}/{}",
                    host.updated, host.warnings, host.failed, host.deferred
                )
            };
            let counts_cell = if color && host.failed > 0 {
                Cell::from(counts).style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
            } else if color && host.warnings > 0 {
                Cell::from(counts).style(Style::default().fg(Color::Yellow))
            } else {
                Cell::from(counts)
            };

            let mut cells = vec![Cell::from(host_label), state, Cell::from(detail)];
            if show_progress {
                let bar = if host.total == 0 {
                    String::new()
                } else {
                    progress_bar(host.idx, host.total, 10, ascii)
                };
                cells.push(Cell::from(bar));
            }
            if show_elapsed {
                let elapsed = if terminal_phase(host.phase) || host.phase == FleetHostPhase::Waiting {
                    host.elapsed_secs
                } else {
                    let extra = clocks
                        .get(&host.host)
                        .map_or(0, |(_, _, instant)| instant.elapsed().as_secs());
                    host.elapsed_secs.saturating_add(extra)
                };
                cells.push(Cell::from(format!("{}:{:02}", elapsed / 60, elapsed % 60)));
            }
            cells.push(counts_cell);
            Row::new(cells)
        })
        .collect();

    let (headings, widths): (Row<'_>, Vec<Constraint>) = if show_progress {
        (
            Row::new(["Host", "State", "Phase / Tool", "Progress", "Time", "U / W / F / D"]),
            vec![
                Constraint::Fill(2),
                Constraint::Length(14),
                Constraint::Fill(3),
                Constraint::Length(10),
                Constraint::Length(6),
                Constraint::Length(13),
            ],
        )
    } else if show_elapsed {
        (
            Row::new(["Host", "State", "Phase / Tool", "Time", "U/W/F/D"]),
            vec![
                Constraint::Fill(2),
                Constraint::Length(14),
                Constraint::Fill(3),
                Constraint::Length(6),
                Constraint::Length(11),
            ],
        )
    } else {
        (
            Row::new(["Host", "State", "Detail", "U/W/F/D"]),
            vec![
                Constraint::Fill(2),
                Constraint::Length(10),
                Constraint::Fill(2),
                Constraint::Length(9),
            ],
        )
    };
    let headings = headings.style(Style::default().add_modifier(Modifier::BOLD));

    let title = fleet_title(hosts, table_area.width);
    let table = Table::new(rows, widths)
        .header(headings)
        .block(panel_block(
            Line::styled(title, Style::default().add_modifier(Modifier::BOLD)),
            color,
            ascii,
            !log.open,
        ))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD));
    frame.render_stateful_widget(table, table_area, selected);

    if let Some(drawer_area) = tail_area {
        if let Some(host) = selected.selected().and_then(|index| hosts.get(index)) {
            let inner_w = drawer_area.width.saturating_sub(2);
            let inner_h = usize::from(drawer_area.height.saturating_sub(2));
            let text: Vec<Line<'_>> = if host.log_lines.is_empty() {
                vec![Line::styled("Waiting for log output...", muted_style(color))]
            } else {
                host.log_lines
                    .iter()
                    .map(|line| Line::from(AsRef::<str>::as_ref(line)))
                    .collect()
            };
            let total_visual = wrapped_line_count(&text, inner_w);
            let max_scroll = total_visual.saturating_sub(inner_h);
            log.inner_width = inner_w;
            log.max_scroll = max_scroll;
            if max_scroll == 0 {
                log.top = None;
            } else if let Some(top) = log.top {
                if top >= max_scroll {
                    log.top = None;
                }
            }
            let effective_top = log.top.unwrap_or(max_scroll);
            let top_u16 = u16::try_from(effective_top).unwrap_or(u16::MAX);

            let title_line = if log.top.is_some() {
                let first = effective_top + 1;
                let last = (effective_top + inner_h).min(total_visual);
                Line::from(vec![
                    Span::styled(
                        format!(" {} | Log ({first}-{last}/{total_visual}) ", host.host),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "[PAUSED] ",
                        fg_style(color, Color::Yellow).add_modifier(Modifier::BOLD),
                    ),
                ])
            } else {
                Line::from(vec![
                    Span::styled(
                        format!(" {} | Log ({}) ", host.host, host.log_lines.len()),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "[FOLLOW] ",
                        fg_style(color, Color::Green),
                    ),
                ])
            };

            frame.render_widget(
                Paragraph::new(text)
                    .block(panel_block(title_line, color, ascii, true))
                    .wrap(Wrap { trim: false })
                    .scroll((top_u16, 0)),
                drawer_area,
            );
        }
    } else {
        log.max_scroll = 0;
    }

    let local_active = hosts
        .iter()
        .any(|host| host.is_local && !terminal_phase(host.phase));
    let quit_word = if local_active { "Close view" } else { "Detach" };
    let quit_short = if local_active { "Close" } else { "Detach" };
    let w = footer.width;
    let keys = if log.open {
        if w >= 66 {
            format!("Up/Down Scroll | PgUp/Dn Page | End Follow | Enter/Esc Close log | q {quit_word}")
        } else if w >= 46 {
            format!("Up/Dn Scroll | End Follow | Enter Log | q {quit_short}")
        } else {
            format!("Up/Dn | End | Enter | q {quit_short}")
        }
    } else if !log.can_open {
        format!("Up/Dn Select | q {quit_short}")
    } else if w >= 52 {
        format!("Up/Down Select | Enter Open log | q {quit_word}")
    } else {
        format!("Up/Dn Sel | Enter Log | q {quit_short}")
    };
    frame.render_widget(Paragraph::new(keys), footer);
}
