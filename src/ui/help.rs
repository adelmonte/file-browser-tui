use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::App;
use crate::ui::theme;

/// Keys that aren't configurable, and the mouse.
const FIXED: &[(&str, &str)] = &[
    ("Arrows", "Move selection (Shift extends)"),
    ("Enter", "Open file or enter folder"),
    ("Esc", "Clear selection / close search"),
    ("Double-click", "Open"),
    ("Right-click", "Context menu"),
    ("Drag", "Move (Ctrl copies) / select"),
];

const TITLE: &str = " file-browser-tui · help ";

enum Row {
    Section(&'static str),
    /// keys, description, config name (may be empty)
    Key(String, String, String),
    Text(&'static str),
}

/// Help rows: the bound keys per action (from the keymap), then the fixed ones.
fn help_rows(app: &App) -> Vec<Row> {
    let mut rows = vec![Row::Section("Keys")];
    for (action, combos) in &app.keymap.bound {
        if combos.is_empty() {
            continue;
        }
        let (name, desc) = crate::keys::ACTIONS.iter().find(|a| a.1 == *action).map_or(("", ""), |a| (a.0, a.3));
        let keys: Vec<String> = combos.iter().map(|c| c.label()).collect();
        rows.push(Row::Key(keys.join(", "), desc.to_string(), name.to_string()));
    }
    rows.push(Row::Text("Rebind these in the config's [keys] table, by the names on the right."));
    rows.push(Row::Section("Fixed"));
    rows.extend(FIXED.iter().map(|(k, d)| Row::Key(k.to_string(), d.to_string(), String::new())));
    rows
}

/// Word-wrap `text` to `width` cells. Never returns an empty list.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        let need = if cur.is_empty() { word.width() } else { cur.width() + 1 + word.width() };
        if need > width && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
        while cur.width() > width {
            let mut head = String::new();
            for c in cur.chars() {
                if head.width() + c.width().unwrap_or(0) > width {
                    break;
                }
                head.push(c);
            }
            cur = cur[head.len()..].to_string();
            lines.push(head);
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// The popup's rect, its text area, and the laid-out lines.
fn layout(app: &App, term: Rect) -> (Rect, Rect, Vec<Line<'static>>) {
    let rows = help_rows(app);
    let keys = || rows.iter().filter_map(|r| if let Row::Key(k, d, n) = r { Some((k, d, n)) } else { None });
    let room = term.width.saturating_sub(8) as usize;
    let key_w = keys().map(|(k, ..)| k.width()).max().unwrap_or(8).min(20).min(room / 3).max(4);
    let name_w = keys().map(|(.., n)| n.width()).max().unwrap_or(0);
    let longest = keys().map(|(_, d, _)| d.width()).max().unwrap_or(30);
    let fixed = |names: bool| 1 + key_w + 2 + if names { name_w + 3 } else { 0 };
    let show_names = name_w > 0 && room >= fixed(true) + 30;
    let desc_w = longest.min(60).min(room.saturating_sub(fixed(show_names))).max(10);
    let w = fixed(show_names) + desc_w;

    let width = ((w + 6).max(TITLE.width() + 4) as u16).min(term.width);
    let text_w = width.saturating_sub(6) as usize;

    // Each section's description column is only as wide as its longest entry.
    let mut sec_w = vec![0usize; rows.len()];
    let mut start = 0;
    for i in 0..=rows.len() {
        if i == rows.len() || matches!(rows[i], Row::Section(_)) {
            let m = rows[start..i].iter().filter_map(|r| if let Row::Key(_, d, _) = r { Some(d.width()) } else { None }).max().unwrap_or(0);
            sec_w[start..i].fill(m.min(desc_w));
            start = i;
        }
    }

    let accent = Style::default().fg(theme::accent());
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (ri, r) in rows.iter().enumerate() {
        let desc_w = sec_w[ri];
        match r {
            Row::Section(s) => {
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                let rule = text_w.saturating_sub(s.width() + 1);
                lines.push(Line::from(vec![
                    Span::styled(format!("{s} "), accent),
                    Span::styled("─".repeat(rule), Style::default().fg(theme::border())),
                ]));
            }
            Row::Key(k, d, n) => {
                let kparts = wrap(k, key_w);
                let dparts = wrap(d, desc_w);
                for i in 0..kparts.len().max(dparts.len()) {
                    let key = kparts.get(i).map_or("", String::as_str);
                    let part = dparts.get(i).map_or("", String::as_str);
                    let pad = key_w.saturating_sub(key.width());
                    let dpad = desc_w.saturating_sub(part.width());
                    let mut spans = vec![
                        Span::styled(format!(" {key}{}  ", " ".repeat(pad)), accent),
                        Span::styled(format!("{part}{}", " ".repeat(dpad)), Style::default().fg(theme::text())),
                    ];
                    if show_names && i == 0 && !n.is_empty() {
                        spans.push(Span::styled(format!("   {n}"), Style::default().fg(theme::muted())));
                    }
                    lines.push(Line::from(spans));
                }
            }
            Row::Text(t) => {
                for part in wrap(t, text_w.saturating_sub(1)) {
                    lines.push(Line::from(Span::styled(format!(" {part}"), Style::default().fg(theme::muted()))));
                }
            }
        }
    }

    let height = (lines.len() as u16 + 4).min(term.height.saturating_sub(2).max(5)).min(term.height);
    let rect = Rect { x: term.width.saturating_sub(width) / 2, y: term.height.saturating_sub(height) / 2, width, height };
    let body = Rect { x: rect.x + 3, y: rect.y + 2, width: rect.width.saturating_sub(6), height: rect.height.saturating_sub(4) };
    (rect, body, lines)
}

/// Geometry of the help popup (shared with the occlusion pre-pass).
pub fn help_rect(app: &App, term: Rect) -> Rect {
    layout(app, term).0
}

/// The furthest the help can scroll, and a page's worth of lines.
pub fn scroll_limits(app: &App, term: Rect) -> (u16, u16) {
    let (_, body, lines) = layout(app, term);
    ((lines.len() as u16).saturating_sub(body.height), body.height.max(1))
}

pub fn render_help(f: &mut Frame, app: &App) {
    let (area, body, lines) = layout(app, f.area());
    f.render_widget(Clear, area);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::border()))
            .title(TITLE)
            .style(Style::default().bg(theme::panel())),
        area,
    );

    let max_scroll = (lines.len() as u16).saturating_sub(body.height);
    let scroll = app.help_scroll.min(max_scroll);
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), body);

    let pos = if max_scroll == 0 { String::new() } else { format!("{}% · ", scroll as usize * 100 / max_scroll as usize) };
    let foot = format!(" {pos}j/k scroll · Esc close ");
    let fw = (foot.width() as u16).min(area.width.saturating_sub(4));
    if area.height >= 2 {
        let fr = Rect::new(area.right().saturating_sub(fw + 2), area.bottom() - 1, fw, 1);
        f.render_widget(Span::styled(foot, Style::default().fg(theme::muted())), fr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_on_words() {
        assert_eq!(wrap("one two three four", 9), vec!["one two", "three", "four"]);
        assert_eq!(wrap("", 5), vec![String::new()]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    fn draw(app: &App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| render_help(f, app)).unwrap();
        term.backend().buffer().clone()
    }

    fn text(buf: &ratatui::buffer::Buffer) -> String {
        let a = buf.area;
        (0..a.height).map(|y| (0..a.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string() + "\n").collect()
    }

    #[test]
    fn renders_without_truncation_and_scrolls() {
        let picker = ratatui_image::picker::Picker::halfblocks();
        let (_a, dr) = std::sync::mpsc::channel();
        let (_b, mr) = std::sync::mpsc::channel();
        let mut app = crate::app::App::new(picker, crate::config::Config::default(), dr, mr).unwrap();
        for (w, h) in [(120, 40), (50, 20)] {
            let buf = draw(&app, w, h);
            assert!(buf.content.iter().all(|c| !c.modifier.contains(ratatui::style::Modifier::BOLD)));
            let (max, _) = scroll_limits(&app, Rect::new(0, 0, w, h));
            let mut all = String::new();
            for s in 0..=max {
                app.help_scroll = s;
                all += &text(&draw(&app, w, h)).split_whitespace().collect::<Vec<_>>().join(" ");
                all.push(' ');
            }
            // Every word of every bound action's description shows up
            // somewhere (unbound ones aren't listed)
            for (_, _, _, d) in crate::keys::ACTIONS.iter().filter(|a| !a.2.is_empty()) {
                for word in d.split(' ') {
                    assert!(all.contains(word), "{word} missing at {w}x{h}");
                }
            }
            if std::env::var_os("HELP_DUMP").is_some() {
                eprintln!("{}", text(&draw(&app, w, h)));
            }
            app.help_scroll = 0;
        }
    }
}
