//! In-memory catalog picker and its plain table fallback.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str, Utf32String};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::error::Result;
use crate::model::CategoryDef;
use crate::platform::{open_url, term};

use super::{TerminalGuard, ctrl, next_event, progress_bar};

#[derive(Debug, PartialEq, Eq)]
pub enum CatalogAction {
    None,
    Install(Vec<String>),
    Update(Vec<String>),
    Remove(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Browse,
    Install,
    Remove,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Overview,
    All,
    Installed,
    Managed,
    Detected,
    Available,
}

impl View {
    fn next(self) -> Self {
        match self {
            Self::Overview => Self::All,
            Self::All => Self::Installed,
            Self::Installed => Self::Managed,
            Self::Managed => Self::Detected,
            Self::Detected => Self::Available,
            Self::Available => Self::Overview,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::All => "all",
            Self::Installed => "installed",
            Self::Managed => "managed",
            Self::Detected => "detected",
            Self::Available => "available",
        }
    }
}

pub struct CatalogOptions {
    pub mode: Mode,
    pub view: View,
    pub sort_by_label: bool,
    pub category: Option<String>,
    pub color: bool,
    pub ascii: bool,
}

#[derive(Default)]
pub struct CatalogItem {
    pub id: String,
    pub label: String,
    pub category: String,
    pub lifecycle: String,
    pub version: String,
    pub latest: String,
    pub channel: String,
    pub path: String,
    pub docs: String,
    pub status: String,
    pub notes: String,
    pub search_aliases: String,
    pub installed: bool,
    pub managed: bool,
    pub installable: bool,
    pub removable: bool,
    pub update_available: bool,
}

pub enum UpdateMessage {
    Tool {
        id: String,
        latest: String,
        status: String,
        update_available: bool,
    },
    Finished,
    Unavailable(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Category(usize),
    Tool { category: usize, item: usize },
}

struct Picker {
    options: CatalogOptions,
    categories: Vec<CategoryDef>,
    items: Vec<CatalogItem>,
    ids: BTreeMap<String, usize>,
    search_text: Vec<Utf32String>,
    matcher: Matcher,
    query: String,
    groups: Vec<Vec<usize>>,
    category_order: Vec<usize>,
    rows: Vec<Row>,
    cursor: Option<usize>,
    scroll_top: usize,
    collapsed: BTreeSet<usize>,
    selected: BTreeSet<usize>,
    checking: bool,
    show_updates: bool,
    notice: String,
    help: bool,
    jump: Option<usize>,
}

pub fn browse(
    categories: Vec<CategoryDef>,
    items: Vec<CatalogItem>,
    options: CatalogOptions,
    updates: Option<Receiver<UpdateMessage>>,
    interrupted: &AtomicBool,
) -> Result<CatalogAction> {
    let mut picker = Picker::new(categories, items, options, updates.is_some(), true);
    let mut terminal = TerminalGuard::enter()?;
    let mut dirty = true;
    loop {
        if let Some(updates) = updates.as_ref() {
            let mut changed = false;
            loop {
                match updates.try_recv() {
                    Ok(message) => {
                        picker.apply_update(message);
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        changed |= picker.checking;
                        picker.checking = false;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if changed {
                picker.rebuild(false);
                dirty = true;
            }
        }
        if dirty {
            terminal.draw(|frame| picker.draw(frame))?;
            dirty = false;
        }
        match next_event(interrupted)? {
            Some(Event::Key(key)) => {
                if let Some(action) = picker.on_key(key)? {
                    return Ok(action);
                }
                dirty = true;
            }
            Some(Event::Resize(..)) => dirty = true,
            _ => (),
        }
    }
}

pub fn render_plain(
    categories: Vec<CategoryDef>,
    items: Vec<CatalogItem>,
    options: CatalogOptions,
) -> String {
    let picker = Picker::new(categories, items, options, false, false);
    let mut output = String::new();
    for (index, group) in picker.groups.iter().enumerate() {
        if group.is_empty() {
            continue;
        }
        let category = &picker.categories[index];
        let _ = writeln!(output, "{}", category.name);
        for item in group.iter().map(|&index| &picker.items[index]) {
            let _ = writeln!(
                output,
                "  {:<24}  {:<30}  {:<18}  {}",
                item.id,
                item.label,
                if item.version.is_empty() { "-" } else { &item.version },
                item.status
            );
        }
    }
    if output.is_empty() {
        output.push_str("No matching tools.\n");
    }
    output
}

impl Picker {
    fn new(
        mut categories: Vec<CategoryDef>,
        items: Vec<CatalogItem>,
        options: CatalogOptions,
        checking: bool,
        interactive: bool,
    ) -> Self {
        let mut known: BTreeSet<_> = categories.iter().map(|category| category.id.clone()).collect();
        for item in &items {
            if known.insert(item.category.clone()) {
                categories.push(CategoryDef {
                    id: item.category.clone(),
                    order: u32::MAX,
                    name: item.category.clone(),
                    emoji: String::new(),
                    blurb: String::new(),
                });
            }
        }
        categories.sort_by_key(|category| (category.id != "updates", category.order));
        let collapsed = categories.iter().enumerate()
            .filter(|(_, category)| interactive && options.view == View::Overview
                && options.category.is_none() && category.id != "updates")
            .map(|(index, _)| index)
            .collect();
        let ids = items.iter().enumerate().map(|(i, item)| (item.id.clone(), i)).collect();
        let search_text = items.iter().map(|item| {
            format!("{} {} {} {} {}", item.id, item.label, item.search_aliases, item.category, item.channel)
                .into()
        }).collect();
        let mut picker = Self {
            options, categories, items, ids, search_text,
            matcher: Matcher::new(NucleoConfig::DEFAULT),
            query: String::new(), groups: Vec::new(), category_order: Vec::new(), rows: Vec::new(),
            cursor: None, scroll_top: 0, collapsed, selected: BTreeSet::new(),
            checking, show_updates: interactive, notice: String::new(), help: false, jump: None,
        };
        picker.rebuild(false);
        picker
    }

    fn apply_update(&mut self, message: UpdateMessage) {
        match message {
            UpdateMessage::Tool { id, latest, status, update_available } => {
                if let Some(&index) = self.ids.get(&id) {
                    let item = &mut self.items[index];
                    item.latest = latest;
                    item.update_available = update_available;
                    if !status.is_empty() {
                        item.status = status;
                    }
                }
            }
            UpdateMessage::Finished => self.checking = false,
            UpdateMessage::Unavailable(reason) => {
                self.checking = false;
                self.notice = reason;
            }
        }
    }

    fn rebuild(&mut self, focus_best: bool) {
        let previous = if focus_best { None } else { self.selected_row() };
        let categories: BTreeMap<_, _> = self.categories.iter().enumerate()
            .map(|(i, category)| (category.id.as_str(), i)).collect();
        let updates = categories.get("updates").copied();
        let query: Vec<Utf32String> = self.query.split_whitespace().map(|word| {
            word.chars().map(nucleo_matcher::chars::normalize)
                .map(nucleo_matcher::chars::to_lower_case).collect::<String>().into()
        }).collect();
        let mut groups = vec![Vec::new(); self.categories.len()];
        for (index, item) in self.items.iter().enumerate() {
            if !visible(&self.options, item) {
                continue;
            }
            let score = if query.is_empty() {
                0
            } else {
                let text: Utf32Str<'_> = self.search_text[index].slice(..);
                let score = query.iter().try_fold(0u32, |total, word| {
                    self.matcher.fuzzy_match(text, word.slice(..))
                        .map(|score| total.saturating_add(u32::from(score)))
                });
                let Some(score) = score else { continue };
                score
            };
            if let Some(&category) = categories.get(item.category.as_str()) {
                if category_matches(self.options.category.as_deref(), &item.category) {
                    groups[category].push((index, score));
                }
            }
            if let Some(updates) = updates {
                if item.update_available && self.options.mode == Mode::Browse
                    && category_matches(self.options.category.as_deref(), "updates")
                {
                    groups[updates].push((index, score));
                }
            }
        }
        self.category_order = (0..groups.len()).collect();
        if !query.is_empty() {
            self.category_order.sort_by_key(|&index| (
                self.categories[index].id != "updates",
                Reverse(groups[index].iter().map(|&(_, score)| score).max().unwrap_or(0)),
            ));
        }
        self.groups = groups.into_iter().map(|mut group| {
            group.sort_by(|&(a, score_a), &(b, score_b)| {
                let a = &self.items[a];
                let b = &self.items[b];
                score_b.cmp(&score_a).then_with(|| {
                    if self.options.sort_by_label {
                        a.label.cmp(&b.label)
                    } else {
                        a.id.cmp(&b.id)
                    }
                }).then_with(|| a.id.cmp(&b.id))
            });
            group.into_iter().map(|(index, _)| index).collect()
        }).collect();
        self.refresh_rows(previous, !query.is_empty());
    }

    fn refresh_rows(&mut self, previous: Option<Row>, searching: bool) {
        self.rows.clear();
        for &category in &self.category_order {
            let group = &self.groups[category];
            let show_updates = self.categories[category].id == "updates" && self.show_updates
                && self.options.mode == Mode::Browse && !searching
                && category_matches(self.options.category.as_deref(), "updates");
            if group.is_empty() && !show_updates {
                continue;
            }
            self.rows.push(Row::Category(category));
            if searching || !self.collapsed.contains(&category) {
                self.rows.extend(group.iter().map(|&item| Row::Tool { category, item }));
            }
        }
        self.cursor = previous.and_then(|old| self.rows.iter().position(|&row| row == old))
            .or_else(|| {
                if searching {
                    self.rows.iter().position(|row| matches!(row, Row::Tool { .. }))
                } else {
                    None
                }
            })
            .or_else(|| (!self.rows.is_empty()).then_some(0));
    }

    fn selected_row(&self) -> Option<Row> {
        self.cursor.and_then(|index| self.rows.get(index)).copied()
    }

    fn advance(&mut self, delta: isize) {
        if let Some(index) = self.cursor {
            self.cursor = Some(index.saturating_add_signed(delta).min(self.rows.len() - 1));
        }
    }

    fn expand(&mut self, category: usize, expand: bool) {
        if expand { self.collapsed.remove(&category); } else { self.collapsed.insert(category); }
        self.refresh_rows(Some(Row::Category(category)), !self.query.trim().is_empty());
    }

    fn on_key(&mut self, key: KeyEvent) -> Result<Option<CatalogAction>> {
        if self.help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.help = false;
            }
            return Ok(None);
        }
        if let Some(index) = self.jump {
            self.on_jump_key(key, index);
            return Ok(None);
        }
        let row = self.selected_row();
        if ctrl(key, 'j') || ctrl(key, 'k') {
            self.advance(if ctrl(key, 'j') { 1 } else { -1 });
        } else if ctrl(key, 'u') {
            self.query.clear();
            self.rebuild(false);
        } else if ctrl(key, 'g') {
            self.jump = self.rows.iter().find_map(|row| {
                if let Row::Category(index) = *row { Some(index) } else { None }
            });
        } else if ctrl(key, 'v') {
            self.options.view = self.options.view.next();
            self.collapsed.clear();
            if self.options.view == View::Overview && self.options.category.is_none() {
                self.collapsed.extend(self.categories.iter().enumerate()
                    .filter(|(_, category)| category.id != "updates").map(|(index, _)| index));
            }
            self.rebuild(false);
        } else if ctrl(key, 's') {
            self.options.sort_by_label = !self.options.sort_by_label;
            self.rebuild(false);
        } else if self.options.mode == Mode::Browse && ctrl(key, 'd') {
            if let Some(Row::Tool { item, .. }) = row {
                return Ok(self.action(item, Mode::Remove));
            }
        } else if self.options.mode == Mode::Browse && ctrl(key, 'r') {
            if let Some(Row::Tool { item, .. }) = row {
                if let Some(action @ CatalogAction::Update(_)) = self.action(item, Mode::Browse) {
                    return Ok(Some(action));
                }
                self.notice = "Select installed tools to update".into();
            }
        } else if ctrl(key, 'o') {
            if let Some(Row::Tool { item, .. }) = row {
                let url = &self.items[item].docs;
                if url.is_empty() {
                    self.notice = "No documentation URL".into();
                } else if let Err(error) = open_url(url) {
                    self.notice = error.to_string();
                }
            }
        } else {
            match key.code {
                KeyCode::Up => self.advance(-1),
                KeyCode::Down => self.advance(1),
                KeyCode::PageUp => self.advance(-10),
                KeyCode::PageDown => self.advance(10),
                KeyCode::Esc if !self.query.is_empty() => { self.query.clear(); self.rebuild(false); }
                KeyCode::Esc => return Ok(Some(CatalogAction::None)),
                KeyCode::Backspace => { self.query.pop(); self.rebuild(true); }
                KeyCode::Char('?') => self.help = true,
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left
                    if matches!(row, Some(Row::Category(_))) =>
                {
                    if let Some(Row::Category(category)) = row {
                        let expand = match key.code {
                            KeyCode::Left => false,
                            KeyCode::Right => true,
                            _ => self.collapsed.contains(&category),
                        };
                        self.expand(category, expand);
                    }
                }
                KeyCode::Left => {
                    if let Some(Row::Tool { category, .. }) = row {
                        self.expand(category, false);
                    }
                }
                KeyCode::Tab => {
                    if let Some(Row::Tool { item, .. }) = row {
                        if !self.selected.remove(&item) { self.selected.insert(item); }
                    }
                }
                KeyCode::Enter => {
                    if let Some(Row::Tool { item, .. }) = row {
                        return Ok(self.action(item, self.options.mode));
                    }
                }
                KeyCode::Char(ch) if !ch.is_control() && (
                    !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    || key.modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
                ) => {
                    self.query.push(ch);
                    self.rebuild(true);
                }
                _ => (),
            }
        }
        Ok(None)
    }

    fn action(&mut self, focused: usize, mode: Mode) -> Option<CatalogAction> {
        let selected = if self.selected.is_empty() {
            vec![focused]
        } else {
            self.selected.iter().copied().collect()
        };
        let action: fn(Vec<String>) -> CatalogAction = match mode {
            Mode::Remove => CatalogAction::Remove,
            Mode::Install => CatalogAction::Install,
            Mode::Browse if selected.iter().all(|&index| self.items[index].installed) => CatalogAction::Update,
            Mode::Browse if selected.iter().all(|&index| !self.items[index].installed) => CatalogAction::Install,
            Mode::Browse => {
                self.notice = "Select installed tools or available tools to continue".into();
                return None;
            }
        };
        let mut ids = Vec::with_capacity(selected.len());
        for index in selected {
            let item = &self.items[index];
            let allowed = match mode {
                Mode::Remove => item.removable,
                Mode::Install => item.installable,
                Mode::Browse if item.installed => item.managed,
                Mode::Browse => item.installable,
            };
            if !allowed {
                self.notice = format!("No action is available for {}", item.label);
                return None;
            }
            ids.push(item.id.clone());
        }
        Some(action(ids))
    }

    fn on_jump_key(&mut self, key: KeyEvent, index: usize) {
        let choices = self.category_choices();
        let current = choices.iter().position(|&choice| choice == index).unwrap_or_default();
        match key.code {
            KeyCode::Esc => self.jump = None,
            KeyCode::Up => self.jump = choices.get(current.saturating_sub(1)).copied(),
            KeyCode::Down => self.jump = choices.get(current + 1).copied().or(Some(index)),
            KeyCode::Enter => {
                self.jump = None;
                if let Some(position) = self.rows.iter().position(|&row| row == Row::Category(index)) {
                    self.cursor = Some(position);
                }
            }
            _ => (),
        }
    }

    fn category_choices(&self) -> Vec<usize> {
        self.rows.iter().filter_map(|row| {
            if let Row::Category(index) = *row { Some(index) } else { None }
        }).collect()
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(2)])
            .areas(frame.area());
        let [list_area, preview_area] = Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)])
            .areas(body);
        let title = match self.options.mode {
            Mode::Browse => "Catalog",
            Mode::Install => "Install",
            Mode::Remove => "Remove",
        };
        let height = usize::from(list_area.height.saturating_sub(2));
        self.scroll_top = self.scroll_top.min(self.rows.len().saturating_sub(height));
        if let Some(cursor) = self.cursor {
            if cursor < self.scroll_top {
                self.scroll_top = cursor;
            } else if cursor >= self.scroll_top.saturating_add(height) {
                self.scroll_top = (cursor + 1).saturating_sub(height);
            }
        }
        let end = self.scroll_top.saturating_add(height).min(self.rows.len());
        let picker: &Picker = self;
        let visible = self.rows[self.scroll_top..end].iter().map(|row| picker.draw_row(*row));
        let list = List::new(visible)
            .block(Block::bordered().title(format!(" {title} | {} ", self.options.view.name())))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD));
        let mut list_state = ListState::default();
        list_state.select(self.cursor
            .filter(|cursor| (self.scroll_top..end).contains(cursor))
            .map(|cursor| cursor - self.scroll_top));
        frame.render_stateful_widget(list, list_area, &mut list_state);
        frame.render_widget(Paragraph::new(self.preview()).block(Block::bordered().title(" Preview "))
            .wrap(Wrap { trim: false }), preview_area);
        let sort = if self.options.sort_by_label { "label" } else { "ID" };
        let status = if self.notice.is_empty() {
            format!("{} selected | Sort {sort} | ? Help", self.selected.len())
        } else {
            self.notice.clone()
        };
        frame.render_widget(Paragraph::new(vec![
            Line::from(format!("Search: {}", self.query)),
            Line::from(status),
        ]), footer);
        if self.help {
            overlay(frame, " Keys ", vec![
                "Type to search | Backspace Delete | Ctrl+U Clear",
                "Up/Down or Ctrl+J/K Move | Tab Select",
                "Enter Act or expand | Left/Right Collapse/expand",
                "Ctrl+G Categories | Ctrl+V View | Ctrl+S Sort",
                "Ctrl+R Update | Ctrl+D Remove | Ctrl+O Docs",
                "? Help | Esc Back | Ctrl+C Quit",
            ].into_iter().map(Line::from).collect());
        }
        if let Some(selected) = self.jump {
            let choices = self.category_choices();
            let height = frame.area().height.saturating_sub(4) as usize;
            let position = choices.iter().position(|&choice| choice == selected).unwrap_or_default();
            let start = position.saturating_sub(height.saturating_sub(2) / 2);
            overlay(frame, " Jump to category ", choices.into_iter().skip(start).take(height).map(|index| {
                let style = if index == selected { Style::default().add_modifier(Modifier::REVERSED) }
                    else { self.category_style(index) };
                Line::styled(self.categories[index].name.as_str(), style)
            }).collect());
        }
    }

    fn category_style(&self, category: usize) -> Style {
        if self.options.color {
            Style::default().fg(Color::Indexed(term::category_color_256(&self.categories[category].id)))
        } else {
            Style::default()
        }
    }

    fn draw_row(&self, row: Row) -> ListItem<'_> {
        match row {
            Row::Category(index) => {
                let category = &self.categories[index];
                let group = &self.groups[index];
                let installed = group.iter().filter(|&&item| self.items[item].installed).count();
                let collapsed = self.query.trim().is_empty() && self.collapsed.contains(&index);
                let arrow = match (collapsed, self.options.ascii) {
                    (true, false) => "▸", (false, false) => "▾",
                    (true, true) => ">", (false, true) => "v",
                };
                let emoji = if self.options.ascii || category.emoji.is_empty() {
                    String::new()
                } else {
                    format!("{} ", category.emoji)
                };
                let right = if category.id == "updates" && self.checking {
                    format!("{} found | Checking", group.len())
                } else {
                    format!("{installed}/{}", group.len())
                };
                let bar = progress_bar(installed, group.len(), self.options.ascii);
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{arrow} {emoji}{}  {bar}  ", category.name), self.category_style(index)),
                    Span::raw(right),
                ]))
            }
            Row::Tool { category, item } => {
                let prefix = if self.selected.contains(&item) { "[x]" } else { "[ ]" };
                let item = &self.items[item];
                ListItem::new(Line::from(vec![
                    Span::styled(format!("  {prefix} "), self.category_style(category)),
                    Span::raw(item.label.as_str()),
                    Span::styled(format!("  {}", item.id), Style::default().add_modifier(Modifier::DIM)),
                ]))
            }
        }
    }

    fn preview(&self) -> Vec<Line<'_>> {
        match self.selected_row() {
            Some(Row::Category(index)) => {
                let category = &self.categories[index];
                let mut lines = vec![
                    Line::styled(category.name.as_str(), self.category_style(index).add_modifier(Modifier::BOLD)),
                    Line::from(category.blurb.as_str()),
                ];
                if category.id == "updates" {
                    if self.checking {
                        lines.push(Line::from("Checking installed tools for updates"));
                    } else if self.groups[index].is_empty() {
                        lines.push(Line::from("No verified updates found"));
                    }
                }
                lines
            }
            Some(Row::Tool { category, item }) => {
                let item = &self.items[item];
                let name = self.categories.iter().find(|def| def.id == item.category)
                    .map_or(item.category.as_str(), |def| def.name.as_str());
                let mut lines = vec![
                    Line::styled(item.label.as_str(), self.category_style(category).add_modifier(Modifier::BOLD)),
                    Line::from(item.id.as_str()),
                    Line::default(),
                ];
                for (label, value) in [
                    ("Category", name),
                    ("Lifecycle", &item.lifecycle),
                    ("Installed", &item.version),
                    ("Latest", &item.latest),
                    ("Channel", &item.channel),
                    ("Path", &item.path),
                    ("Docs", &item.docs),
                    ("Status", &item.status),
                    ("Notes", &item.notes),
                ] {
                    let value = if value.is_empty() { "-" } else { value };
                    lines.push(Line::from(vec![
                        Span::styled(format!("{label}: "), Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(value),
                    ]));
                }
                lines
            }
            None => vec![Line::from("No matching tools")],
        }
    }
}

fn visible(options: &CatalogOptions, item: &CatalogItem) -> bool {
    let in_mode = match options.mode {
        Mode::Browse => true,
        Mode::Install => item.installable && !item.installed,
        Mode::Remove => item.removable && item.installed,
    };
    in_mode && match options.view {
        View::Overview | View::All => true,
        View::Installed => item.installed,
        View::Managed => item.managed && item.installed,
        View::Detected => item.installed && !item.managed,
        View::Available => item.installable && !item.installed,
    }
}

fn category_matches(filter: Option<&str>, category: &str) -> bool {
    filter.is_none_or(|filter| {
        category == filter
            || category.strip_prefix(filter).is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn overlay(frame: &mut Frame<'_>, title: &str, lines: Vec<Line<'_>>) {
    let area = frame.area();
    let width = area.width.min(66);
    let height = area.height.min(u16::try_from(lines.len()).unwrap_or(u16::MAX).saturating_add(2));
    let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(Block::bordered().title(title))
        .alignment(Alignment::Left).wrap(Wrap { trim: false }), rect);
}
