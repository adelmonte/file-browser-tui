//! Open With's "Other Application": every installed app, narrowed by typing.

use std::path::PathBuf;

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::App;
use crate::apps::DesktopApp;
use crate::ui::theme;

pub struct AppPicker {
    paths: Vec<PathBuf>,
    apps: Vec<DesktopApp>,
    query: String,
    cursor: usize,
    /// Indices into `apps` that match the query.
    results: Vec<usize>,
    selected: usize,
    scroll: usize,
    /// The rows of the list last drawn, on screen.
    list: Rect,
}

pub enum Outcome {
    Stay,
    Close,
    Choose(DesktopApp, Vec<PathBuf>),
}

/// Apps with every typed word in their name or id, names starting with the
/// query first.
fn search(apps: &[DesktopApp], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut found: Vec<usize> = (0..apps.len())
        .filter(|&i| {
            let text = format!("{} {}", apps[i].name, apps[i].id).to_lowercase();
            query.split_whitespace().all(|w| text.contains(w))
        })
        .collect();
    found.sort_by_key(|&i| !apps[i].name.to_lowercase().starts_with(&query));
    found
}

fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 1;
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > width {
            break;
        }
        out.push(c);
    }
    out + "\u{2026}"
}

impl AppPicker {
    pub fn new(paths: Vec<PathBuf>, apps: Vec<DesktopApp>) -> Self {
        let results = search(&apps, "");
        Self { paths, apps, query: String::new(), cursor: 0, results, selected: 0, scroll: 0, list: Rect::default() }
    }

    fn step(&mut self, by: isize) {
        let last = self.results.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(by).min(last);
        let rows = (self.list.height as usize).max(1);
        self.scroll = self.scroll.clamp((self.selected + 1).saturating_sub(rows), self.selected);
    }

    fn take(&self) -> Outcome {
        match self.results.get(self.selected) {
            Some(&i) => Outcome::Choose(self.apps[i].clone(), self.paths.clone()),
            None => Outcome::Stay,
        }
    }

    pub fn handle_key(&mut self, ev: KeyEvent) -> Outcome {
        let page = self.list.height.max(1) as isize;
        match ev.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Enter => return self.take(),
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-page),
            KeyCode::PageDown => self.step(page),
            _ => {
                let before = self.query.clone();
                crate::lineedit::edit_undoable("app-picker", &mut self.query, &mut self.cursor, ev);
                if self.query != before {
                    self.results = search(&self.apps, &self.query);
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
        }
        Outcome::Stay
    }

    /// A left click: picks an app, or opens with it if already picked.
    pub fn click(&mut self, col: u16, row: u16) -> Outcome {
        if self.list.contains((col, row).into()) {
            let i = self.scroll + (row - self.list.y) as usize;
            if i < self.results.len() {
                if i == self.selected {
                    return self.take();
                }
                self.selected = i;
            }
        }
        Outcome::Stay
    }

    pub fn scroll_rows(&mut self, rows: isize) {
        self.step(rows);
    }
}

pub fn rect(term: Rect) -> Rect {
    let (w, h) = (term.width.saturating_sub(4).min(56), term.height.saturating_sub(2).min(24));
    Rect { x: term.width.saturating_sub(w) / 2, y: term.height.saturating_sub(h) / 2, width: w, height: h }
}

pub fn render(f: &mut Frame, app: &mut App, p: &mut AppPicker) {
    let area = rect(f.area());
    let bg = Style::default().bg(theme::panel()).fg(theme::text());
    let what = match p.paths.as_slice() {
        [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        many => format!("{} items", many.len()),
    };
    f.render_widget(Clear, area);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::border()))
            .title(format!(" Open {} with ", fit(&what, (area.width as usize).saturating_sub(16))))
            .style(bg),
        area,
    );
    let inner = Rect { x: area.x + 2, y: area.y + 1, width: area.width.saturating_sub(4), height: area.height.saturating_sub(2) };
    if inner.height < 5 || inner.width < 12 {
        p.list = Rect::default();
        return;
    }

    let field_w = inner.width as usize;
    let cursor = p.cursor.min(p.query.len());
    let (visible, fg) = if p.query.is_empty() {
        (format!("{}Search applications", crate::lineedit::bar_cursor()), theme::muted())
    } else {
        let mut shown = p.query.clone();
        shown.insert(cursor, crate::lineedit::bar_cursor());
        let start = (p.query[..cursor].chars().count() + 1).saturating_sub(field_w);
        (shown.chars().skip(start).collect(), theme::text_strong())
    };
    let visible: String = visible.chars().take(field_w).collect();
    f.render_widget(
        Paragraph::new(format!("{visible:<field_w$}")).style(Style::default().bg(theme::input()).fg(fg)),
        Rect { height: 1, ..inner },
    );

    p.list = Rect { y: inner.y + 2, height: inner.height - 4, ..inner };
    // The window may have changed size since the last key
    p.step(0);
    if p.results.is_empty() {
        f.render_widget(Paragraph::new("No applications match").style(bg.fg(theme::muted())), p.list);
    }
    let rows = p.list.height as usize;
    for (n, &i) in p.results.iter().skip(p.scroll).take(rows).enumerate() {
        let row = Rect { y: p.list.y + n as u16, height: 1, ..p.list };
        let selected = p.scroll + n == p.selected;
        let row_bg = if selected { theme::get().selection } else { theme::get().panel };
        let mut style = Style::default().bg(theme::rgb(row_bg)).fg(theme::text());
        if selected {
            style = style.fg(theme::text_strong()).add_modifier(Modifier::BOLD);
        }
        f.render_widget(Paragraph::new(format!("    {}", fit(&p.apps[i].name, field_w - 5))).style(style), row);
        if let Some(icon) = &p.apps[i].icon {
            crate::ui::sidebar::draw_icon(f, app, icon, Rect { x: row.x + 1, width: 2, ..row }, Some(row_bg));
        }
    }

    f.render_widget(
        Paragraph::new(Line::from(Span::raw("Enter opens \u{b7} Esc cancels"))).style(bg.fg(theme::muted())),
        Rect { y: inner.y + inner.height - 1, height: 1, ..inner },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_narrows_the_apps() {
        let app = |name: &str, id: &str| DesktopApp::named(name, id);
        let apps = [app("Document Viewer", "org.example.view.desktop"), app("Files", "org.example.dolphin.desktop"), app("Viewer", "v.desktop")];
        assert_eq!(search(&apps, ""), [0, 1, 2]);
        assert_eq!(search(&apps, "view"), [2, 0]);
        assert_eq!(search(&apps, "dolphin"), [1]);
        assert_eq!(search(&apps, "viewer doc"), [0]);
        assert!(search(&apps, "nothing").is_empty());
    }
}
