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
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::error::Result;
use crate::model::CategoryDef;
use crate::platform::{open_url, term};

use super::{
    ACTIVE_POLL, IDLE_POLL, TerminalGuard, ansi_color, ctrl, fg_style, muted_style, next_event,
    panel_block, progress_bar, wrapped_line_count,
};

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
    fn next_for_mode(self, mode: Mode) -> Self {
        match mode {
            Mode::Browse => match self {
                Self::Overview => Self::All,
                Self::All => Self::Installed,
                Self::Installed => Self::Managed,
                Self::Managed => Self::Detected,
                Self::Detected => Self::Available,
                Self::Available => Self::Overview,
            },
            Mode::Install | Mode::Remove => match self {
                Self::Overview => Self::All,
                _ => Self::Overview,
            },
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
    Progress {
        checked: usize,
        total: usize,
    },
    Finished,
    Unavailable(String),
}

enum UpdateEffect {
    None,
    RedrawOnly,
    Rebuild,
}

enum KeyOutcome {
    Unchanged,
    Changed,
    Exit(CatalogAction),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Category(usize),
    Tool { category: usize, item: usize },
}

struct Picker {
    options: CatalogOptions,
    categories: Vec<CategoryDef>,
    category_indices: BTreeMap<String, usize>,
    items: Vec<CatalogItem>,
    ids: BTreeMap<String, usize>,
    search_text: Vec<Utf32String>,
    matcher: Matcher,
    query: String,
    groups: Vec<Vec<usize>>,
    category_order: Vec<usize>,
    rows: Vec<Row>,
    visible_row_items: BTreeSet<usize>,
    visible_tool_count: usize,
    cursor: Option<usize>,
    scroll_top: usize,
    collapsed: BTreeSet<usize>,
    selected: BTreeSet<usize>,
    checking: bool,
    checked_count: usize,
    total_checks: usize,
    show_updates: bool,
    notice: String,
    help: bool,
    help_scroll: u16,
    help_max_scroll: u16,
    jump: Option<usize>,
    preview_scroll: u16,
    preview_max_scroll: u16,
}

pub fn browse(
    categories: Vec<CategoryDef>,
    items: Vec<CatalogItem>,
    options: CatalogOptions,
    mut updates: Option<Receiver<UpdateMessage>>,
    total_checks: usize,
    interrupted: &AtomicBool,
) -> Result<CatalogAction> {
    let mut picker = Picker::new(
        categories,
        items,
        options,
        updates.is_some(),
        total_checks,
        true,
    );
    let mut terminal = TerminalGuard::enter()?;
    let mut dirty = true;
    loop {
        if let Some(rx) = updates.as_ref() {
            let mut need_rebuild = false;
            let mut need_redraw = false;
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(message) => match picker.apply_update(message) {
                        UpdateEffect::None => (),
                        UpdateEffect::RedrawOnly => need_redraw = true,
                        UpdateEffect::Rebuild => {
                            need_rebuild = true;
                            need_redraw = true;
                        }
                    },
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if picker.checking {
                            picker.checking = false;
                            need_rebuild = true;
                            need_redraw = true;
                        }
                        disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if disconnected {
                updates = None;
            }
            if need_rebuild {
                picker.rebuild(false);
            }
            if need_redraw {
                dirty = true;
            }
        }
        if dirty {
            terminal.draw(|frame| picker.draw(frame))?;
            dirty = false;
        }
        let timeout = if updates.is_some() {
            ACTIVE_POLL
        } else {
            IDLE_POLL
        };
        match next_event(interrupted, timeout)? {
            Some(Event::Key(key)) => match picker.on_key(key)? {
                KeyOutcome::Exit(action) => return Ok(action),
                KeyOutcome::Changed => dirty = true,
                KeyOutcome::Unchanged => (),
            },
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
    let picker = Picker::new(categories, items, options, false, 0, false);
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
        total_checks: usize,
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
        let category_indices = categories
            .iter()
            .enumerate()
            .map(|(i, category)| (category.id.clone(), i))
            .collect();
        let collapsed = categories
            .iter()
            .enumerate()
            .filter(|(_, category)| {
                interactive
                    && options.view == View::Overview
                    && options.category.is_none()
                    && category.id != "updates"
            })
            .map(|(index, _)| index)
            .collect();
        let ids = items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.id.clone(), i))
            .collect();
        let search_text = items
            .iter()
            .map(|item| {
                format!(
                    "{} {} {} {} {}",
                    item.id, item.label, item.search_aliases, item.category, item.channel
                )
                .into()
            })
            .collect();
        let mut picker = Self {
            options,
            categories,
            category_indices,
            items,
            ids,
            search_text,
            matcher: Matcher::new(NucleoConfig::DEFAULT),
            query: String::new(),
            groups: Vec::new(),
            category_order: Vec::new(),
            rows: Vec::new(),
            visible_row_items: BTreeSet::new(),
            visible_tool_count: 0,
            cursor: None,
            scroll_top: 0,
            collapsed,
            selected: BTreeSet::new(),
            checking,
            checked_count: 0,
            total_checks,
            show_updates: interactive && checking && total_checks > 0,
            notice: String::new(),
            help: false,
            help_scroll: 0,
            help_max_scroll: 0,
            jump: None,
            preview_scroll: 0,
            preview_max_scroll: 0,
        };
        picker.rebuild(false);
        picker
    }

    fn apply_update(&mut self, message: UpdateMessage) -> UpdateEffect {
        match message {
            UpdateMessage::Tool {
                id,
                latest,
                status,
                update_available,
            } => {
                if let Some(&index) = self.ids.get(&id) {
                    let was_available = self.items[index].update_available;
                    let item = &mut self.items[index];
                    item.latest = latest;
                    item.update_available = update_available;
                    if !status.is_empty() {
                        item.status = status;
                    }
                    if was_available != update_available {
                        return UpdateEffect::Rebuild;
                    }
                    let focused = matches!(
                        self.selected_row(),
                        Some(Row::Tool { item: cur, .. }) if cur == index
                    );
                    if focused {
                        return UpdateEffect::RedrawOnly;
                    }
                }
                UpdateEffect::None
            }
            UpdateMessage::Progress { checked, total } => {
                self.checked_count = checked;
                self.total_checks = total;
                UpdateEffect::RedrawOnly
            }
            UpdateMessage::Finished => {
                self.checking = false;
                self.checked_count = self.total_checks;
                UpdateEffect::Rebuild
            }
            UpdateMessage::Unavailable(reason) => {
                self.checking = false;
                self.notice = reason;
                UpdateEffect::Rebuild
            }
        }
    }

    fn rebuild(&mut self, focus_best: bool) {
        let previous = if focus_best { None } else { self.selected_row() };
        let updates = self.category_indices.get("updates").copied();
        let view_allows_updates = !matches!(self.options.view, View::Available | View::Detected);
        let query: Vec<Utf32String> = self
            .query
            .split_whitespace()
            .map(|word| {
                word.chars()
                    .map(nucleo_matcher::chars::normalize)
                    .map(nucleo_matcher::chars::to_lower_case)
                    .collect::<String>()
                    .into()
            })
            .collect();
        let mut groups = vec![Vec::new(); self.categories.len()];
        let mut visible_tools = 0usize;
        for (index, item) in self.items.iter().enumerate() {
            if !visible(&self.options, item) {
                continue;
            }
            let score = if query.is_empty() {
                0
            } else {
                let text: Utf32Str<'_> = self.search_text[index].slice(..);
                let score = query.iter().try_fold(0u32, |total, word| {
                    self.matcher
                        .fuzzy_match(text, word.slice(..))
                        .map(|score| total.saturating_add(u32::from(score)))
                });
                let Some(score) = score else { continue };
                score
            };
            let mut shown = false;
            if let Some(&category) = self.category_indices.get(item.category.as_str()) {
                if category_matches(self.options.category.as_deref(), &item.category) {
                    groups[category].push((index, score));
                    shown = true;
                }
            }
            if let Some(updates) = updates {
                if item.update_available
                    && self.options.mode == Mode::Browse
                    && view_allows_updates
                    && category_matches(self.options.category.as_deref(), "updates")
                {
                    groups[updates].push((index, score));
                    shown = true;
                }
            }
            if shown {
                visible_tools += 1;
            }
        }
        self.visible_tool_count = visible_tools;
        self.category_order = (0..groups.len()).collect();
        if !query.is_empty() {
            self.category_order.sort_by_key(|&index| {
                (
                    self.categories[index].id != "updates",
                    Reverse(groups[index].iter().map(|&(_, score)| score).max().unwrap_or(0)),
                )
            });
        }
        self.groups = groups
            .into_iter()
            .map(|mut group| {
                group.sort_by(|&(a, score_a), &(b, score_b)| {
                    let a = &self.items[a];
                    let b = &self.items[b];
                    score_b
                        .cmp(&score_a)
                        .then_with(|| {
                            if self.options.sort_by_label {
                                a.label.cmp(&b.label)
                            } else {
                                a.id.cmp(&b.id)
                            }
                        })
                        .then_with(|| a.id.cmp(&b.id))
                });
                group.into_iter().map(|(index, _)| index).collect()
            })
            .collect();
        self.refresh_rows(previous, !query.is_empty());
    }

    fn refresh_rows(&mut self, previous: Option<Row>, searching: bool) {
        let before = self.selected_row();
        self.rows.clear();
        self.visible_row_items.clear();
        let view_allows_updates = !matches!(self.options.view, View::Available | View::Detected);
        for &category in &self.category_order {
            let group = &self.groups[category];
            let show_updates = self.categories[category].id == "updates"
                && self.show_updates
                && self.options.mode == Mode::Browse
                && view_allows_updates
                && !searching
                && category_matches(self.options.category.as_deref(), "updates");
            if group.is_empty() && !show_updates {
                continue;
            }
            self.rows.push(Row::Category(category));
            if searching || !self.collapsed.contains(&category) {
                self.rows
                    .extend(group.iter().map(|&item| Row::Tool { category, item }));
                self.visible_row_items.extend(group.iter().copied());
            }
        }
        self.cursor = previous
            .and_then(|old| self.rows.iter().position(|&row| row == old))
            .or_else(|| {
                if searching {
                    self.rows
                        .iter()
                        .position(|row| matches!(row, Row::Tool { .. }))
                } else {
                    None
                }
            })
            .or_else(|| (!self.rows.is_empty()).then_some(0));
        if self.selected_row() != before {
            self.preview_scroll = 0;
        }
    }

    fn selected_row(&self) -> Option<Row> {
        self.cursor.and_then(|index| self.rows.get(index)).copied()
    }

    fn advance(&mut self, delta: isize) -> bool {
        if let Some(index) = self.cursor {
            if self.rows.is_empty() {
                return false;
            }
            let next = index.saturating_add_signed(delta).min(self.rows.len() - 1);
            if next != index {
                self.cursor = Some(next);
                self.preview_scroll = 0;
                return true;
            }
        }
        false
    }

    fn expand(&mut self, category: usize, expand: bool) {
        if expand {
            self.collapsed.remove(&category);
        } else {
            self.collapsed.insert(category);
        }
        self.refresh_rows(Some(Row::Category(category)), !self.query.trim().is_empty());
    }

    fn hidden_selected_count(&self) -> usize {
        if self.selected.is_empty() {
            return 0;
        }
        self.selected
            .iter()
            .filter(|id| !self.visible_row_items.contains(id))
            .count()
    }

    fn visible_tool_count(&self) -> usize {
        self.visible_tool_count
    }

    fn on_key(&mut self, key: KeyEvent) -> Result<KeyOutcome> {
        let cleared_notice = !self.notice.is_empty();
        self.notice.clear();

        if self.help {
            let changed = match key.code {
                KeyCode::Esc | KeyCode::Char('?') => {
                    self.help = false;
                    self.help_scroll = 0;
                    true
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    let prev = self.help_scroll;
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                    self.help_scroll != prev
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let prev = self.help_scroll;
                    self.help_scroll = self.help_scroll.saturating_add(1).min(self.help_max_scroll);
                    self.help_scroll != prev
                }
                KeyCode::PageUp => {
                    let prev = self.help_scroll;
                    self.help_scroll = self.help_scroll.saturating_sub(8);
                    self.help_scroll != prev
                }
                KeyCode::PageDown => {
                    let prev = self.help_scroll;
                    self.help_scroll = self.help_scroll.saturating_add(8).min(self.help_max_scroll);
                    self.help_scroll != prev
                }
                KeyCode::Home => {
                    let prev = self.help_scroll;
                    self.help_scroll = 0;
                    self.help_scroll != prev
                }
                KeyCode::End => {
                    let prev = self.help_scroll;
                    self.help_scroll = self.help_max_scroll;
                    self.help_scroll != prev
                }
                _ => false,
            };
            return Ok(if changed || cleared_notice {
                KeyOutcome::Changed
            } else {
                KeyOutcome::Unchanged
            });
        }

        if let Some(index) = self.jump {
            let changed = self.on_jump_key(key, index);
            return Ok(if changed || cleared_notice {
                KeyOutcome::Changed
            } else {
                KeyOutcome::Unchanged
            });
        }

        let row = self.selected_row();
        let preview_mod = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT)
            && !key.modifiers.contains(KeyModifiers::CONTROL);

        let mut changed = false;
        if preview_mod && matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown) {
            let prev = self.preview_scroll;
            match key.code {
                KeyCode::Up => self.preview_scroll = self.preview_scroll.saturating_sub(1),
                KeyCode::Down => {
                    self.preview_scroll = self.preview_scroll.saturating_add(1).min(self.preview_max_scroll);
                }
                KeyCode::PageUp => self.preview_scroll = self.preview_scroll.saturating_sub(8),
                KeyCode::PageDown => {
                    self.preview_scroll = self.preview_scroll.saturating_add(8).min(self.preview_max_scroll);
                }
                _ => (),
            }
            changed = self.preview_scroll != prev;
        } else if ctrl(key, 'y') {
            let prev = self.preview_scroll;
            self.preview_scroll = self.preview_scroll.saturating_sub(1);
            changed = self.preview_scroll != prev;
        } else if ctrl(key, 'e') {
            let prev = self.preview_scroll;
            self.preview_scroll = self.preview_scroll.saturating_add(1).min(self.preview_max_scroll);
            changed = self.preview_scroll != prev;
        } else if ctrl(key, 'j') || ctrl(key, 'k') {
            changed = self.advance(if ctrl(key, 'j') { 1 } else { -1 });
        } else if ctrl(key, 'u') {
            if !self.query.is_empty() {
                self.query.clear();
                self.rebuild(false);
                changed = true;
            }
        } else if ctrl(key, 'w') {
            if !self.query.is_empty() {
                while self.query.ends_with(char::is_whitespace) {
                    self.query.pop();
                }
                while !self.query.is_empty() && !self.query.ends_with(char::is_whitespace) {
                    self.query.pop();
                }
                self.rebuild(!self.query.is_empty());
                changed = true;
            }
        } else if ctrl(key, 'x') {
            if !self.selected.is_empty() {
                self.selected.clear();
                self.notice = "Selection cleared".into();
            } else {
                self.notice = "No tools selected".into();
            }
            changed = true;
        } else if ctrl(key, 'g') {
            self.jump = self.rows.iter().find_map(|row| {
                if let Row::Category(index) = *row {
                    Some(index)
                } else {
                    None
                }
            });
            changed = self.jump.is_some();
        } else if ctrl(key, 'v') {
            let next_view = self.options.view.next_for_mode(self.options.mode);
            if next_view != self.options.view {
                self.options.view = next_view;
                self.selected.clear();
                self.preview_scroll = 0;
                self.collapsed.clear();
                if self.options.view == View::Overview && self.options.category.is_none() {
                    self.collapsed.extend(
                        self.categories
                            .iter()
                            .enumerate()
                            .filter(|(_, category)| category.id != "updates")
                            .map(|(index, _)| index),
                    );
                }
                self.rebuild(false);
                changed = true;
            }
        } else if ctrl(key, 's') {
            self.options.sort_by_label = !self.options.sort_by_label;
            self.rebuild(false);
            changed = true;
        } else if self.options.mode == Mode::Browse && ctrl(key, 'd') {
            if let Some(Row::Tool { item, .. }) = row {
                if let Some(action) = self.action(item, Mode::Remove) {
                    return Ok(KeyOutcome::Exit(action));
                }
                changed = true;
            }
        } else if self.options.mode == Mode::Browse && ctrl(key, 'r') {
            if let Some(Row::Tool { item, .. }) = row {
                if let Some(action @ CatalogAction::Update(_)) = self.action(item, Mode::Browse) {
                    return Ok(KeyOutcome::Exit(action));
                }
                if self.notice.is_empty() {
                    self.notice = "Select installed tools to update".into();
                }
                changed = true;
            }
        } else if ctrl(key, 'o') {
            if let Some(Row::Tool { item, .. }) = row {
                let url = &self.items[item].docs;
                if url.is_empty() {
                    self.notice = "No documentation URL".into();
                } else if let Err(error) = open_url(url) {
                    self.notice = error.to_string();
                } else {
                    self.notice = format!("Opened docs for {}", self.items[item].label);
                }
                changed = true;
            }
        } else {
            match key.code {
                KeyCode::Up => changed = self.advance(-1),
                KeyCode::Down => changed = self.advance(1),
                KeyCode::PageUp => changed = self.advance(-10),
                KeyCode::PageDown => changed = self.advance(10),
                KeyCode::Home => {
                    if let Some(cur) = self.cursor {
                        if cur != 0 {
                            self.cursor = Some(0);
                            self.preview_scroll = 0;
                            changed = true;
                        }
                    }
                }
                KeyCode::End => {
                    if let Some(cur) = self.cursor {
                        let last = self.rows.len().saturating_sub(1);
                        if cur != last {
                            self.cursor = Some(last);
                            self.preview_scroll = 0;
                            changed = true;
                        }
                    }
                }
                KeyCode::Esc if !self.query.is_empty() => {
                    self.query.clear();
                    self.rebuild(false);
                    changed = true;
                }
                KeyCode::Esc if !self.selected.is_empty() => {
                    self.selected.clear();
                    self.notice = "Selection cleared (press Esc again to exit)".into();
                    changed = true;
                }
                KeyCode::Esc => return Ok(KeyOutcome::Exit(CatalogAction::None)),
                KeyCode::Backspace => {
                    if self.query.pop().is_some() {
                        self.rebuild(!self.query.is_empty());
                        changed = true;
                    }
                }
                KeyCode::Char('?') => {
                    self.help = true;
                    self.help_scroll = 0;
                    changed = true;
                }
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left
                    if self.query.trim().is_empty() && matches!(row, Some(Row::Category(_))) =>
                {
                    if let Some(Row::Category(category)) = row {
                        let expand = match key.code {
                            KeyCode::Left => false,
                            KeyCode::Right => true,
                            _ => self.collapsed.contains(&category),
                        };
                        self.expand(category, expand);
                        changed = true;
                    }
                }
                KeyCode::Left if self.query.trim().is_empty() => {
                    if let Some(Row::Tool { category, .. }) = row {
                        self.expand(category, false);
                        changed = true;
                    }
                }
                KeyCode::Tab => {
                    if let Some(Row::Tool { item, .. }) = row {
                        if !self.selected.remove(&item) {
                            self.selected.insert(item);
                        }
                        changed = true;
                    }
                }
                KeyCode::Enter => {
                    if let Some(Row::Tool { item, .. }) = row {
                        if let Some(action) = self.action(item, self.options.mode) {
                            return Ok(KeyOutcome::Exit(action));
                        }
                        changed = true;
                    }
                }
                KeyCode::Char(ch)
                    if !ch.is_control()
                        && !(ch.is_whitespace() && self.query.is_empty())
                        && (!key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            || key
                                .modifiers
                                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)) =>
                {
                    self.query.push(ch);
                    self.rebuild(true);
                    changed = true;
                }
                _ => (),
            }
        }
        Ok(if changed || cleared_notice {
            KeyOutcome::Changed
        } else {
            KeyOutcome::Unchanged
        })
    }

    fn action(&mut self, focused: usize, mode: Mode) -> Option<CatalogAction> {
        let hidden = self.hidden_selected_count();
        if hidden > 0 {
            let noun = if hidden == 1 { "tool is" } else { "tools are" };
            self.notice = format!(
                "{hidden} selected {noun} hidden by filter or collapse (Ctrl+X to clear)"
            );
            return None;
        }
        let selected = if self.selected.is_empty() {
            vec![focused]
        } else {
            self.selected.iter().copied().collect()
        };
        let action: fn(Vec<String>) -> CatalogAction = match mode {
            Mode::Remove => CatalogAction::Remove,
            Mode::Install => CatalogAction::Install,
            Mode::Browse if selected.iter().all(|&index| self.items[index].installed) => {
                CatalogAction::Update
            }
            Mode::Browse if selected.iter().all(|&index| !self.items[index].installed) => {
                CatalogAction::Install
            }
            Mode::Browse => {
                self.notice = "Select either installed tools or available tools to continue".into();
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

    fn on_jump_key(&mut self, key: KeyEvent, index: usize) -> bool {
        let choices = self.category_choices();
        let current = choices
            .iter()
            .position(|&choice| choice == index)
            .unwrap_or_default();
        match key.code {
            KeyCode::Esc => {
                self.jump = None;
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let next = choices.get(current.saturating_sub(1)).copied();
                let changed = next != self.jump;
                self.jump = next;
                changed
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let next = choices.get(current + 1).copied().or(Some(index));
                let changed = next != self.jump;
                self.jump = next;
                changed
            }
            KeyCode::Enter => {
                self.jump = None;
                if let Some(position) = self
                    .rows
                    .iter()
                    .position(|&row| row == Row::Category(index))
                {
                    if self.cursor != Some(position) {
                        self.cursor = Some(position);
                        self.preview_scroll = 0;
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn category_choices(&self) -> Vec<usize> {
        self.rows
            .iter()
            .filter_map(|row| {
                if let Row::Category(index) = *row {
                    Some(index)
                } else {
                    None
                }
            })
            .collect()
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let [body, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).areas(area);
        let narrow = area.width < 92;
        let (list_area, preview_area) = if !narrow {
            let [list, preview] =
                Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)])
                    .areas(body);
            (list, Some(preview))
        } else if body.height >= 12 {
            let [list, preview] =
                Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)])
                    .areas(body);
            (list, Some(preview))
        } else {
            (body, None)
        };

        let title = match self.options.mode {
            Mode::Browse => "Catalog",
            Mode::Install => "Install",
            Mode::Remove => "Remove",
        };
        let tool_count = self.visible_tool_count();
        let mut list_title = format!(" {title} | {} | {tool_count} ", self.options.view.name());
        if let Some(cat) = &self.options.category {
            let _ = write!(list_title, "| {cat} ");
        }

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
        let list_inner_width = usize::from(list_area.width.saturating_sub(2));
        let picker: &Picker = self;
        let visible_rows = self.rows[self.scroll_top..end]
            .iter()
            .map(|row| picker.draw_row(*row, list_inner_width));
        let list = List::new(visible_rows)
            .block(panel_block(
                Line::styled(list_title, Style::default().add_modifier(Modifier::BOLD)),
                self.options.color,
                self.options.ascii,
                !self.help && self.jump.is_none(),
            ))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD));
        let mut list_state = ListState::default();
        list_state.select(
            self.cursor
                .filter(|cursor| (self.scroll_top..end).contains(cursor))
                .map(|cursor| cursor - self.scroll_top),
        );
        frame.render_stateful_widget(list, list_area, &mut list_state);

        if let Some(preview_rect) = preview_area {
            let current_scroll = self.preview_scroll;
            let (clamped_scroll, max_scroll_u16) = {
                let preview_lines = self.preview();
                let preview_inner_w = preview_rect.width.saturating_sub(2);
                let preview_inner_h = usize::from(preview_rect.height.saturating_sub(2));
                let wrapped = wrapped_line_count(&preview_lines, preview_inner_w);
                let max_scroll = wrapped.saturating_sub(preview_inner_h);
                let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
                let clamped = current_scroll.min(max_scroll_u16);

                let mut preview_block = panel_block(
                    Line::styled(" Preview ", Style::default().add_modifier(Modifier::BOLD)),
                    self.options.color,
                    self.options.ascii,
                    false,
                );
                if max_scroll > 0 {
                    let top = usize::from(clamped) + 1;
                    let bottom = (usize::from(clamped) + preview_inner_h).min(wrapped);
                    let hint = if preview_rect.width >= 38 {
                        format!(" Alt+Up/Down scroll ({top}-{bottom}/{wrapped}) ")
                    } else {
                        format!(" {top}-{bottom}/{wrapped} ")
                    };
                    preview_block = preview_block.title_bottom(Line::styled(
                        hint,
                        muted_style(self.options.color),
                    ));
                }
                frame.render_widget(
                    Paragraph::new(preview_lines)
                        .block(preview_block)
                        .wrap(Wrap { trim: false })
                        .scroll((clamped, 0)),
                    preview_rect,
                );
                (clamped, max_scroll_u16)
            };
            self.preview_max_scroll = max_scroll_u16;
            self.preview_scroll = clamped_scroll;
        } else {
            self.preview_max_scroll = 0;
            self.preview_scroll = 0;
        }

        let search_line = if self.query.is_empty() {
            Line::from(vec![
                Span::styled(
                    "Search: ",
                    fg_style(self.options.color, Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled("type to filter...", muted_style(self.options.color)),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    "Search: ",
                    fg_style(self.options.color, Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::raw(self.query.as_str()),
            ])
        };

        let status_line = self.status_line(usize::from(footer.width));
        frame.render_widget(Paragraph::new(vec![search_line, status_line]), footer);

        if self.help {
            let badges = if self.options.ascii {
                "Badges: ^ Update | * Installed | ~ Detected | + Available | ! Held/Excluded"
            } else {
                "Badges: ↑ Update | ✓ Installed | ~ Detected | + Available | ! Held/Excluded"
            };
            let help_lines: Vec<Line<'_>> = vec![
                Line::from("Type to search | Backspace Delete | Ctrl+W Word | Ctrl+U Clear"),
                Line::from("Up/Down or Ctrl+J/K Move | PgUp/PgDn Page | Home/End Jump"),
                Line::from("Tab Select | Ctrl+X Clear selection | Enter Act or expand"),
                Line::from("Left/Right Collapse or expand | Ctrl+G Jump to category"),
                Line::from("Ctrl+V Switch view | Ctrl+S Toggle sort (ID/label)"),
                Line::from("Alt+Up/Down or Ctrl+Y/E Scroll preview"),
                Line::from("Ctrl+R Update | Ctrl+D Remove | Ctrl+O Open docs"),
                Line::from("? Toggle help | Esc Clear search/selection or exit | Ctrl+C Abort"),
                Line::default(),
                Line::styled(badges, muted_style(self.options.color)),
            ];
            let (scroll, max_scroll) = overlay(
                frame,
                " Keys ",
                help_lines,
                self.help_scroll,
                self.options.color,
                self.options.ascii,
            );
            self.help_scroll = scroll;
            self.help_max_scroll = max_scroll;
        } else {
            self.help_max_scroll = 0;
        }

        if let Some(selected) = self.jump {
            let choices = self.category_choices();
            let avail_height = usize::from(area.height.saturating_sub(4)).max(1);
            let position = choices
                .iter()
                .position(|&choice| choice == selected)
                .unwrap_or_default();
            let start = position.saturating_sub(avail_height.saturating_sub(2) / 2);
            let lines: Vec<Line<'_>> = choices
                .into_iter()
                .skip(start)
                .take(avail_height)
                .map(|index| {
                    let style = if index == selected {
                        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
                    } else {
                        self.category_style(index)
                    };
                    Line::styled(self.categories[index].name.as_str(), style)
                })
                .collect();
            let _ = overlay(
                frame,
                " Jump to category ",
                lines,
                0,
                self.options.color,
                self.options.ascii,
            );
        }
    }

    fn status_line(&self, width: usize) -> Line<'_> {
        if !self.notice.is_empty() {
            return Line::styled(
                self.notice.as_str(),
                fg_style(self.options.color, Color::Yellow).add_modifier(Modifier::BOLD),
            );
        }
        let sort = if self.options.sort_by_label { "label" } else { "ID" };
        let hidden = self.hidden_selected_count();
        let mut spans = Vec::new();
        if self.selected.is_empty() {
            spans.push(Span::raw("0 selected"));
        } else if hidden > 0 {
            let text = if width >= 56 {
                format!(
                    "{} selected ({hidden} hidden, Ctrl+X clear)",
                    self.selected.len()
                )
            } else {
                format!("{} sel ({hidden} hidden, ^X)", self.selected.len())
            };
            spans.push(Span::styled(
                text,
                fg_style(self.options.color, Color::Yellow).add_modifier(Modifier::BOLD),
            ));
        } else {
            let text = if width >= 56 {
                format!("{} selected (Ctrl+X clear)", self.selected.len())
            } else {
                format!("{} sel (^X)", self.selected.len())
            };
            spans.push(Span::styled(
                text,
                fg_style(self.options.color, Color::Cyan).add_modifier(Modifier::BOLD),
            ));
        }

        if width >= 72 {
            spans.push(Span::raw(format!(
                " | Sort {sort} | Ctrl+V view | ? Help | Esc exit"
            )));
        } else if width >= 48 {
            spans.push(Span::raw(format!(" | Sort {sort} | ? Help | Esc exit")));
        } else {
            spans.push(Span::raw(" | ? Help"));
        }
        Line::from(spans)
    }

    fn category_style(&self, category: usize) -> Style {
        if self.options.color {
            Style::default().fg(ansi_color(term::category_color(
                &self.categories[category].id,
            )))
        } else {
            Style::default()
        }
    }

    fn draw_row(&self, row: Row, inner_width: usize) -> ListItem<'_> {
        match row {
            Row::Category(index) => {
                let category = &self.categories[index];
                let group = &self.groups[index];
                let installed = group
                    .iter()
                    .filter(|&&item| self.items[item].installed)
                    .count();
                let updates_in_group = group
                    .iter()
                    .filter(|&&item| self.items[item].update_available)
                    .count();
                let collapsed = self.query.trim().is_empty() && self.collapsed.contains(&index);
                let arrow = match (collapsed, self.options.ascii) {
                    (true, false) => "▸",
                    (false, false) => "▾",
                    (true, true) => ">",
                    (false, true) => "v",
                };
                let emoji = if self.options.ascii || category.emoji.is_empty() {
                    String::new()
                } else {
                    format!("{} ", category.emoji)
                };
                let header_style = self.category_style(index).add_modifier(Modifier::BOLD);

                if category.id == "updates" {
                    let mut spans = vec![Span::styled(
                        format!("{arrow} {emoji}{}", category.name),
                        header_style,
                    )];
                    if self.checking {
                        let bar_width = if inner_width >= 52 {
                            10
                        } else if inner_width >= 40 {
                            6
                        } else {
                            0
                        };
                        if bar_width > 0 {
                            let bar = progress_bar(
                                self.checked_count,
                                self.total_checks,
                                bar_width,
                                self.options.ascii,
                            );
                            spans.push(Span::styled(format!("  {bar}"), self.category_style(index)));
                        }
                        spans.push(Span::raw(format!(
                            "  {} found ({}/{})",
                            group.len(),
                            self.checked_count,
                            self.total_checks
                        )));
                    } else if group.is_empty() {
                        spans.push(Span::styled(
                            "  Up to date",
                            muted_style(self.options.color),
                        ));
                    } else {
                        spans.push(Span::styled(
                            format!("  {} ready", group.len()),
                            fg_style(self.options.color, Color::Green).add_modifier(Modifier::BOLD),
                        ));
                    }
                    return ListItem::new(Line::from(spans));
                }

                let bar_width = if inner_width >= 48 {
                    10
                } else if inner_width >= 36 {
                    6
                } else {
                    0
                };
                let mut spans = vec![Span::styled(
                    format!("{arrow} {emoji}{}", category.name),
                    header_style,
                )];
                if bar_width > 0 {
                    let bar = progress_bar(installed, group.len(), bar_width, self.options.ascii);
                    spans.push(Span::styled(format!("  {bar}"), self.category_style(index)));
                }
                spans.push(Span::raw(format!("  {installed}/{}", group.len())));
                if updates_in_group > 0 && inner_width >= 34 {
                    let arrow_up = if self.options.ascii { "^" } else { "↑" };
                    spans.push(Span::styled(
                        format!(" {arrow_up}{updates_in_group}"),
                        fg_style(self.options.color, Color::Green).add_modifier(Modifier::BOLD),
                    ));
                }
                ListItem::new(Line::from(spans))
            }
            Row::Tool { category: _, item } => {
                let is_selected = self.selected.contains(&item);
                let item = &self.items[item];
                let (badge, badge_style) = status_badge(item, self.options.ascii, self.options.color);
                let checkbox_style = if is_selected {
                    fg_style(self.options.color, Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    muted_style(self.options.color)
                };
                let prefix = if is_selected { "[x]" } else { "[ ]" };

                let mut spans = vec![
                    Span::styled(format!("  {prefix} "), checkbox_style),
                    Span::styled(format!("{badge} "), badge_style),
                    Span::raw(item.label.as_str()),
                ];
                if inner_width >= 40 && !item.id.eq_ignore_ascii_case(&item.label) {
                    spans.push(Span::styled(
                        format!("  {}", item.id),
                        muted_style(self.options.color),
                    ));
                }
                if item.update_available && !item.latest.is_empty() && inner_width >= 48 {
                    let arrow = if self.options.ascii { "->" } else { "→" };
                    spans.push(Span::styled(
                        format!("  {arrow} {}", item.latest),
                        fg_style(self.options.color, Color::Green),
                    ));
                }
                ListItem::new(Line::from(spans))
            }
        }
    }

    fn preview(&self) -> Vec<Line<'_>> {
        match self.selected_row() {
            Some(Row::Category(index)) => {
                let category = &self.categories[index];
                let group = &self.groups[index];
                let installed = group
                    .iter()
                    .filter(|&&item| self.items[item].installed)
                    .count();
                let updates = group
                    .iter()
                    .filter(|&&item| self.items[item].update_available)
                    .count();
                let mut lines = vec![Line::styled(
                    category.name.as_str(),
                    self.category_style(index).add_modifier(Modifier::BOLD),
                )];
                if !category.blurb.is_empty() {
                    lines.push(Line::default());
                    lines.push(Line::from(category.blurb.as_str()));
                }
                lines.push(Line::default());
                if category.id == "updates" {
                    if self.checking {
                        lines.push(Line::from(format!(
                            "Checking installed tools for updates ({}/{})...",
                            self.checked_count, self.total_checks
                        )));
                    } else if group.is_empty() {
                        lines.push(Line::from("No verified updates found."));
                    } else {
                        let noun = if group.len() == 1 { "update" } else { "updates" };
                        lines.push(Line::styled(
                            format!("{} verified {noun} ready.", group.len()),
                            fg_style(self.options.color, Color::Green).add_modifier(Modifier::BOLD),
                        ));
                    }
                } else {
                    lines.push(Line::from(format!(
                        "Tools: {} total, {} installed",
                        group.len(),
                        installed
                    )));
                    if updates > 0 {
                        let noun = if updates == 1 { "update" } else { "updates" };
                        lines.push(Line::styled(
                            format!("{updates} {noun} ready"),
                            fg_style(self.options.color, Color::Green).add_modifier(Modifier::BOLD),
                        ));
                    }
                    lines.push(Line::default());
                    lines.push(Line::styled(
                        "Enter or Right to expand | Left to collapse",
                        muted_style(self.options.color),
                    ));
                }
                lines
            }
            Some(Row::Tool { category, item }) => {
                let item = &self.items[item];
                let name = self
                    .category_indices
                    .get(item.category.as_str())
                    .map_or(item.category.as_str(), |&idx| self.categories[idx].name.as_str());
                let (badge, badge_style) =
                    status_badge(item, self.options.ascii, self.options.color);
                let mut lines = vec![
                    Line::styled(
                        item.label.as_str(),
                        self.category_style(category).add_modifier(Modifier::BOLD),
                    ),
                    Line::styled(item.id.as_str(), muted_style(self.options.color)),
                    Line::from(vec![
                        Span::styled(format!("{badge} "), badge_style),
                        Span::styled(
                            if item.status.is_empty() {
                                "-"
                            } else {
                                item.status.as_str()
                            },
                            badge_style,
                        ),
                    ]),
                    Line::default(),
                ];

                let version_summary = if item.update_available && !item.latest.is_empty() {
                    let arrow = if self.options.ascii { "->" } else { "→" };
                    let cur = if item.version.is_empty() {
                        "?"
                    } else {
                        item.version.as_str()
                    };
                    Some(format!("{cur} {arrow} {}", item.latest))
                } else {
                    None
                };

                if let Some(ref upgrade) = version_summary {
                    lines.push(Line::from(vec![
                        Span::styled("Update: ", Style::default().add_modifier(Modifier::BOLD)),
                        Span::styled(
                            upgrade.clone(),
                            fg_style(self.options.color, Color::Green).add_modifier(Modifier::BOLD),
                        ),
                    ]));
                } else {
                    push_field(&mut lines, "Installed", &item.version, true);
                    push_field(&mut lines, "Latest", &item.latest, false);
                }
                push_field(&mut lines, "Category", name, true);
                push_field(&mut lines, "Channel", &item.channel, true);
                push_field(&mut lines, "Lifecycle", &item.lifecycle, false);
                push_field(&mut lines, "Path", &item.path, false);
                push_field(&mut lines, "Docs", &item.docs, false);
                push_field(&mut lines, "Notes", &item.notes, false);

                let hint = match self.options.mode {
                    Mode::Remove if item.removable => Some("Enter: remove"),
                    Mode::Install if item.installable => Some("Enter: install"),
                    Mode::Browse if item.installed && item.managed && item.removable => {
                        Some("Enter: update | Ctrl+D: remove")
                    }
                    Mode::Browse if item.installed && item.managed => Some("Enter: update"),
                    Mode::Browse if !item.installed && item.installable => Some("Enter: install"),
                    _ => None,
                };
                if hint.is_some() || !item.docs.is_empty() {
                    lines.push(Line::default());
                    let mut parts = Vec::new();
                    if let Some(action_hint) = hint {
                        parts.push(action_hint);
                    }
                    if !item.docs.is_empty() {
                        parts.push("Ctrl+O: docs");
                    }
                    lines.push(Line::styled(
                        parts.join(" | "),
                        muted_style(self.options.color),
                    ));
                }
                lines
            }
            None => vec![Line::from("No matching tools.")],
        }
    }
}

fn push_field<'a>(lines: &mut Vec<Line<'a>>, label: &'static str, value: &'a str, always: bool) {
    if value.is_empty() && !always {
        return;
    }
    let display = if value.is_empty() { "-" } else { value };
    lines.push(Line::from(vec![
        Span::styled(format!("{label}: "), Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(display),
    ]));
}

fn status_badge(item: &CatalogItem, ascii: bool, color: bool) -> (&'static str, Style) {
    let held_or_excluded =
        item.status.starts_with("Excluded") || item.status.starts_with("Held");
    if item.update_available {
        (
            if ascii { "^" } else { "↑" },
            fg_style(color, Color::Green).add_modifier(Modifier::BOLD),
        )
    } else if held_or_excluded {
        (
            "!",
            fg_style(color, Color::Yellow).add_modifier(Modifier::BOLD),
        )
    } else if item.installed && item.managed {
        (
            if ascii { "*" } else { "✓" },
            fg_style(color, Color::Cyan),
        )
    } else if item.installed {
        ("~", fg_style(color, Color::Yellow))
    } else if item.installable {
        ("+", muted_style(color))
    } else {
        (if ascii { "-" } else { "·" }, muted_style(color))
    }
}

fn visible(options: &CatalogOptions, item: &CatalogItem) -> bool {
    let in_mode = match options.mode {
        Mode::Browse => true,
        Mode::Install => item.installable && !item.installed,
        Mode::Remove => item.removable && item.installed,
    };
    in_mode
        && match options.view {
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
            || category
                .strip_prefix(filter)
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn overlay(
    frame: &mut Frame<'_>,
    title: &str,
    lines: Vec<Line<'_>>,
    scroll: u16,
    color: bool,
    ascii: bool,
) -> (u16, u16) {
    let area = frame.area();
    let width = area.width.min(72);
    let inner_width = width.saturating_sub(2);
    let wrapped = wrapped_line_count(&lines, inner_width);
    let desired_height = u16::try_from(wrapped).unwrap_or(u16::MAX).saturating_add(2);
    let height = area.height.min(desired_height);
    let inner_height = usize::from(height.saturating_sub(2));
    let max_scroll = u16::try_from(wrapped.saturating_sub(inner_height)).unwrap_or(u16::MAX);
    let scroll = scroll.min(max_scroll);

    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let mut block = panel_block(
        Line::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        color,
        ascii,
        true,
    );
    if max_scroll > 0 {
        let hint = if width >= 34 {
            " Up/Down scroll | Esc close "
        } else {
            " Up/Down | Esc "
        };
        block = block.title_bottom(Line::styled(hint, muted_style(color)));
    }
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        rect,
    );
    (scroll, max_scroll)
}
