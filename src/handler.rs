use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::keys::Action;
use crate::lineedit::{self, Edit};
use crate::{
    search::{SearchMode, SearchScope},
    actions,
    app::{App, TOPBAR_H, ViewMode},
    events::{ClickKind, ClipOp, DragState, DRAG_THRESHOLD},
    ui::{
        compact::{COMPACT_CELL_H, compact_cell_w},
        grid::{cell_at_pos, details_row_at_pos},
        menu::{self, MenuKind, MenuOutcome, MenuState, MenuTarget},
        sidebar,
    },
};

fn close_menu(app: &mut App) {
    app.menu = None;
}


/// Clicks on the search bar: focus the field or toggle a chip. Clicking
/// anywhere else moves focus to the results.
fn search_bar_click(app: &mut App, col: u16, row: u16) -> bool {
    let Some(search) = &mut app.search else { return false; };
    let hit = |r: Rect| contains(r, col, row);
    if hit(search.field_rect) {
        search.focused = true;
        return true;
    }
    if let Some(i) = search.mode_rects.iter().position(|r| hit(*r)) {
        let want = if i == 0 { SearchMode::Name } else { SearchMode::Content };
        if search.mode != want { search.toggle_mode(); app.search_changed(); }
        return true;
    }
    if let Some(i) = search.scope_rects.iter().position(|r| hit(*r)) {
        let want = if i == 0 { SearchScope::Here } else { SearchScope::Home };
        if search.scope != want { search.toggle_scope(); app.search_changed(); }
        return true;
    }
    search.focused = false;
    false
}

fn contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.contains(Position { x: col, y: row })
}

/// Hit-test across all view modes.
pub(crate) fn hit_test(app: &App, col: u16, row: u16) -> Option<usize> {
    let count = app.listing.entries.len();
    match app.view_mode {
        ViewMode::Icons => crate::ui::grid::icon_at_pos(app, col, row),
        ViewMode::Compact => {
            cell_at_pos((col, row), app.grid_area, (app.scroll_offset, 0), app.grid_cols, count, (compact_cell_w(), COMPACT_CELL_H))
        }
        ViewMode::Details => {
            details_row_at_pos(row, app.grid_area, app.scroll_offset, &app.details_rows)
        }
    }
}

/// Handle a click inside the path completion dropdown. Returns true if consumed.
fn path_completion_hit(app: &mut App, col: u16, row: u16) -> bool {
    if !app.path_bar_editing || app.path_completions.is_empty() { return false; }
    let area = app.completions_rect;
    if !contains(area, col, row) { return false; }
    if row <= area.y || row >= area.y + area.height.saturating_sub(1) { return true; }
    let item_row = (row - area.y - 1) as usize;
    if item_row < app.path_completions.len() {
        let path = app.path_completions[item_row].clone();
        app.cancel_path_edit();
        if path.is_dir() { app.navigate_to(path); }
    }
    true
}

fn visible_rows(app: &App) -> usize {
    match app.view_mode {
        ViewMode::Details => app.grid_area.height.saturating_sub(1) as usize,
        ViewMode::Compact => (app.grid_area.height / COMPACT_CELL_H).max(1) as usize,
        ViewMode::Icons   => (app.grid_area.height / app.cell_h).max(1) as usize,
    }
}

fn total_scroll_rows(app: &App) -> usize {
    let n = app.listing.entries.len();
    match app.view_mode {
        ViewMode::Details => app.details_rows.len().max(n),
        ViewMode::Compact | ViewMode::Icons => {
            let cols = app.grid_cols.max(1) as usize;
            n.div_ceil(cols)
        }
    }
}

pub fn handle_key(app: &mut App, ev: KeyEvent) -> bool {
    crate::lineedit::bump_cursor();
    // Quit works regardless of any modal state
    if app.keymap.action(&ev) == Some(Action::Quit) {
        return app.confirm_quit();
    }

    // Picking: "replace the existing file?"
    if let Some(p) = &mut app.pick
        && let Some(paths) = p.confirm_replace.take()
    {
        if matches!(ev.code, KeyCode::Enter | KeyCode::Char('y' | 'Y' | 'r' | 'R')) {
            crate::pick::finish(app, paths);
        }
        return false;
    }

    // Help overlay captures all keys: the scroll keys scroll, any other closes
    if app.show_help {
        let s = app.last_terminal_size;
        let (max, page) = crate::ui::help::scroll_limits(app, Rect { x: 0, y: 0, width: s.width, height: s.height });
        let cur = app.help_scroll.min(max);
        app.help_scroll = match ev.code {
            KeyCode::Char('j') | KeyCode::Down => cur.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => cur.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => cur.saturating_add(page),
            KeyCode::PageUp => cur.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => 0,
            KeyCode::Char('G') | KeyCode::End => max,
            _ => {
                app.show_help = false;
                0
            }
        }
        .min(max);
        return false;
    }

    // Properties popup
    if let Some(props) = &mut app.properties {
        if let Some(picker) = &mut props.icon_picker {
            use crate::ui::icon_picker::Outcome;
            match picker.handle_key(ev) {
                Outcome::Stay => {}
                Outcome::Close => props.icon_picker = None,
                Outcome::Choose(icon) => choose_folder_icon(app, icon),
            }
            return false;
        }
        if ev.code == KeyCode::Char('i') && props.icon_dir.is_some() {
            props.open_icon_picker();
            return false;
        }
        if let Some(p) = &mut props.perms {
            let n = p.slots();
            match ev.code {
                KeyCode::Left => { p.cursor = p.cursor.saturating_sub(1); return false; }
                KeyCode::Right => { p.cursor = (p.cursor + 1).min(n - 1); return false; }
                KeyCode::Up => { p.cursor = if p.cursor == 9 { 6 } else { p.cursor.saturating_sub(3) }; return false; }
                KeyCode::Down => { p.cursor = if p.cursor + 3 < 9 { p.cursor + 3 } else { n - 1 }; return false; }
                KeyCode::Tab => { p.cursor = (p.cursor + 1) % n; return false; }
                KeyCode::Char(' ') => { let i = p.cursor; p.toggle(i); return false; }
                KeyCode::Enter if p.changed() => {
                    match p.apply() {
                        Ok(()) => {
                            app.properties = None;
                            app.notify("Permissions changed".into());
                            app.reload_dir();
                        }
                        Err(e) => p.error = Some(e),
                    }
                    return false;
                }
                _ => {}
            }
        }
        if matches!(ev.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
            app.properties = None;
        }
        return false;
    }

    if app.conflict_prompt.is_none()
        && let Some(picker) = &mut app.app_picker
    {
        let outcome = picker.handle_key(ev);
        finish_app_picker(app, outcome);
        return false;
    }

    // A file operation waiting on a name clash. Alt+letter picks like
    // Dolphin's mnemonics; typing edits the new name, Enter renames
    if let Some(ref mut p) = app.conflict_prompt {
        use crate::events::ConflictButton as B;
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        let can_replace = p.conflict.can_replace || p.conflict.both_dirs;
        let button = match ev.code {
            KeyCode::Esc => Some(B::Cancel),
            KeyCode::Enter => Some(B::Rename),
            KeyCode::Char(c) if alt => match c.to_ascii_lowercase() {
                'o' | 'w' if can_replace => Some(B::Replace),
                's' => Some(B::Skip),
                'r' => Some(B::Rename),
                'a' if p.conflict.more => Some(B::AllToggle),
                _ => None,
            },
            _ => {
                if lineedit::edit_undoable("conflict", &mut p.input, &mut p.cursor_pos, ev) == Edit::Changed {
                    p.invalid = false;
                }
                None
            }
        };
        if let Some(b) = button {
            app.answer_conflict(b);
        }
        return false;
    }

    // Passphrase: plain editing, no undo history to keep it in
    if let Some(ref mut p) = app.unlock_prompt {
        match ev.code {
            KeyCode::Esc if !p.busy => app.unlock_prompt = None,
            KeyCode::Enter => app.submit_unlock(),
            _ if !p.busy
                && lineedit::edit(&mut p.input, &mut p.cursor_pos, ev) == Edit::Changed => {
                    p.error = None;
                }
            _ => {}
        }
        return false;
    }
    // New folder/file/pasted content name prompt
    if let Some(ref mut p) = app.name_prompt {
        match ev.code {
            KeyCode::Esc => { app.name_prompt = None; }
            KeyCode::Enter => { actions::commit_name_prompt(app); }
            _ => {
                if lineedit::edit_undoable("prompt", &mut p.input, &mut p.cursor_pos, ev) == Edit::Changed {
                    p.invalid = false;
                }
            }
        }
        return false;
    }

    // Permanent-delete confirmation popup
    if app.confirm_delete.is_some() {
        match ev.code {
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                actions::permanent_delete(app);
            }
            _ => {
                app.confirm_delete = None;
            }
        }
        return false;
    }

    // Menu (context menu / view dropdown / sort dropdown)
    if app.menu.is_some() {
        let mut m = app.menu.take().unwrap();
        match menu::handle_menu_key(&mut m, ev.code) {
            MenuOutcome::Close | MenuOutcome::Outside => { close_menu(app); }
            MenuOutcome::Action(action) => {
                close_menu(app);
                actions::execute(app, action, m.target);
            }
            MenuOutcome::Consumed => {
                app.menu = Some(m);
            }
        }
        return false;
    }

    // Rename mode
    if let Some(ref mut rename) = app.rename_state {
        match ev.code {
            KeyCode::Esc => { app.rename_state = None; }
            KeyCode::Enter => { app.commit_rename(); }
            _ => {
                if lineedit::edit_selecting("rename", &mut rename.input, &mut rename.cursor_pos, &mut rename.anchor, ev) == Edit::Changed {
                    rename.invalid = false;
                }
            }
        }
        return false;
    }

    // Path bar editing
    if app.path_bar_editing {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        if lineedit::undo_key("path", &mut app.path_bar_input, &mut app.path_bar_cursor, ev) {
            app.path_bar_all = false;
            app.update_path_completions();
            return false;
        }
        let before = (app.path_bar_input.clone(), app.path_bar_cursor);
        let typed = match ev.code {
            KeyCode::Char(c) if !ctrl && !alt => Some(c),
            _ => None,
        };
        match ev.code {
            KeyCode::Esc => app.cancel_path_edit(),
            KeyCode::Char('a') if ctrl => {
                app.path_bar_all = true;
                app.path_bar_cursor = app.path_bar_input.len();
            }
            KeyCode::Char('c' | 'x') if ctrl => {
                // The whole location, without the slash added for typing
                let text = app.path_bar_input.trim();
                let text = if text.len() > 1 { text.trim_end_matches('/') } else { text };
                crate::clipboard::write(None, text.as_bytes());
                if ev.code == KeyCode::Char('x') {
                    app.path_bar_input.clear();
                    app.path_bar_cursor = 0;
                    app.path_bar_all = false;
                    app.update_path_completions();
                } else {
                    app.notify("Location copied".into());
                }
            }
            KeyCode::Char('v') if ctrl => {
                if let Some(data) = crate::clipboard::read(None) {
                    let text: String = String::from_utf8_lossy(&data).trim().chars().filter(|c| !c.is_control()).collect();
                    // A copied file:// link pastes as its path
                    let text = text.strip_prefix("file://").map(|p| crate::dnd::percent_decode(p).to_string_lossy().to_string()).unwrap_or(text);
                    if app.path_bar_all {
                        app.path_bar_input.clear();
                        app.path_bar_cursor = 0;
                        app.path_bar_all = false;
                    }
                    app.path_bar_input.insert_str(app.path_bar_cursor, &text);
                    app.path_bar_cursor += text.len();
                    app.update_path_completions();
                }
            }
            KeyCode::Enter => {
                let target = if let Some(sel) = app.path_completion_sel {
                    app.path_completions.get(sel).cloned()
                } else {
                    // What's typed, or the folder it most likely means
                    crate::fs::pathmatch::resolve(std::path::Path::new(app.path_bar_input.trim()))
                };
                match target {
                    Some(path) => {
                        app.cancel_path_edit();
                        app.navigate_to(path);
                    }
                    None => app.notify(format!("No folder like {}", app.path_bar_input.trim())),
                }
            }
            _ if app.path_bar_all && !matches!(ev.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab) => {
                // The selection goes; arrows land at its ends, typing or
                // deleting replaces it
                app.path_bar_all = false;
                let len = app.path_bar_input.len();
                match ev.code {
                    KeyCode::Right | KeyCode::End => app.path_bar_cursor = len,
                    KeyCode::Char('e' | 'f') if ctrl => app.path_bar_cursor = len,
                    KeyCode::Left | KeyCode::Home => app.path_bar_cursor = 0,
                    KeyCode::Char('b') if ctrl => app.path_bar_cursor = 0,
                    KeyCode::Backspace | KeyCode::Delete => {
                        app.path_bar_input.clear();
                        app.path_bar_cursor = 0;
                        app.update_path_completions();
                    }
                    KeyCode::Char(_) if !ctrl && !alt => {
                        app.path_bar_input.clear();
                        app.path_bar_cursor = 0;
                        lineedit::edit(&mut app.path_bar_input, &mut app.path_bar_cursor, ev);
                        app.update_path_completions();
                    }
                    _ => {
                        if lineedit::edit(&mut app.path_bar_input, &mut app.path_bar_cursor, ev) == Edit::Changed {
                            app.update_path_completions();
                        }
                    }
                }
            }
            KeyCode::Tab => {
                let sel = app.path_completion_sel.unwrap_or(0);
                if let Some(p) = app.path_completions.get(sel).cloned() {
                    app.path_bar_input = p.to_string_lossy().to_string() + "/";
                    app.path_bar_cursor = app.path_bar_input.len();
                    app.path_bar_all = false;
                    app.update_path_completions();
                }
            }
            KeyCode::Down => {
                if !app.path_completions.is_empty() {
                    let next = app.path_completion_sel
                        .map(|s| (s + 1).min(app.path_completions.len() - 1))
                        .unwrap_or(0);
                    app.path_completion_sel = Some(next);
                }
            }
            KeyCode::Up => {
                app.path_completion_sel = match app.path_completion_sel {
                    Some(0) | None => None,
                    Some(s) => Some(s - 1),
                };
            }
            _ => {
                if lineedit::edit(&mut app.path_bar_input, &mut app.path_bar_cursor, ev) == Edit::Changed {
                    app.update_path_completions();
                }
            }
        }
        if app.path_bar_editing {
            lineedit::record("path", before, &app.path_bar_input, typed);
        }
        return false;
    }

    // Search field focused: typing edits the query
    if let Some(search) = &mut app.search
        && search.focused
    {
        match ev.code {
            KeyCode::Esc => app.close_search(),
            KeyCode::Enter | KeyCode::Down => {
                search.focused = false;
                if app.selection.is_none() && !app.listing.entries.is_empty() {
                    app.selection = Some(0);
                }
            }
            KeyCode::Tab => { search.toggle_mode(); app.search_changed(); }
            KeyCode::BackTab => { search.toggle_scope(); app.search_changed(); }
            _ => {
                if lineedit::edit_undoable("search", &mut search.query, &mut search.cursor, ev) == Edit::Changed {
                    app.search_changed();
                }
            }
        }
        return false;
    }

    // Picking: the name field takes typing; Tab goes between it and the files
    if let Some(p) = &mut app.pick {
        if p.has_name_field() && ev.code == KeyCode::Tab {
            p.name_focused = !p.name_focused;
            return false;
        }
        if p.name_focused {
            match ev.code {
                KeyCode::Esc => crate::pick::cancel(app),
                KeyCode::Enter => crate::pick::accept(app),
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                    p.name_focused = false;
                    if let Some(action) = app.keymap.action(&ev) {
                        return run_action(app, action);
                    }
                }
                _ => { lineedit::edit_undoable("pick", &mut p.name, &mut p.cursor, ev); }
            }
            return false;
        }
        if ev.code == KeyCode::Esc && app.search.is_none() {
            crate::pick::cancel(app);
            return false;
        }
    }

    if let Some(action) = app.keymap.action(&ev) {
        return run_action(app, action);
    }

    false
}

/// Do a bound action; true means quit.
fn run_action(app: &mut App, action: Action) -> bool {
    use crate::ui::menu::{MenuAction, MenuTarget};
    // Menu actions on the selection, or the folder itself without one
    let target = app.selection.map_or(MenuTarget::Empty, MenuTarget::Entry);
    match action {
        Action::Quit => return app.confirm_quit(),
        Action::Help => {
            app.show_help = true;
            app.help_scroll = 0;
        }
        Action::Search => app.open_search(),
        Action::SelectAll => {
            let n = app.listing.entries.len();
            if n > 0 {
                app.multi_selection = (0..n).collect();
                app.selection = Some(app.selection.unwrap_or(0).min(n - 1));
            }
        }
        Action::EditPath => app.start_path_edit(),
        Action::Back => app.navigate_back(),
        Action::Forward => app.navigate_forward(),
        Action::Up => app.navigate_up(),
        Action::Home => app.navigate_to(app.config.home_page()),
        Action::Reload => app.reload_dir(),
        Action::ToggleHidden => app.toggle_show_hidden(),
        Action::NewFolder => actions::execute(app, MenuAction::NewFolder, MenuTarget::Empty),
        Action::NewFile => actions::execute(app, MenuAction::NewFile, MenuTarget::Empty),
        Action::Rename => actions::rename_selection(app),
        Action::Copy => actions::clip_selection(app, ClipOp::Copy),
        Action::Cut => actions::clip_selection(app, ClipOp::Cut),
        Action::Paste => {
            let cwd = app.cwd.clone();
            actions::paste_clipboard(app, &cwd);
        }
        Action::CopyLocation => actions::execute(app, MenuAction::CopyLocation, target),
        Action::Trash => actions::trash_selection(app),
        Action::Undo => app.undo(),
        Action::Open => app.enter_selected(),
        Action::Cancel => {
            if app.search.is_some() {
                app.close_search();
            } else {
                app.selection = None;
                app.multi_selection.clear();
                app.drag_state = DragState::Idle;
            }
        }
        Action::MoveLeft | Action::MoveRight => {
            let right = action == Action::MoveRight;
            // Details view: Left/Right fold and unfold the folder tree first
            if !(app.view_mode == ViewMode::Details && app.tree_key(right)) {
                app.multi_selection.clear();
                app.selection_anchor = None;
                app.move_selection_cols(if right { 1 } else { -1 });
            }
        }
        Action::MoveUp | Action::MoveDown => {
            app.multi_selection.clear();
            app.selection_anchor = None;
            app.move_selection_rows(if action == Action::MoveDown { 1 } else { -1 });
        }
        Action::SelectLeft => app.extend_selection(-1),
        Action::SelectRight => app.extend_selection(1),
        Action::SelectUp | Action::SelectDown => {
            let step = app.row_step(action == Action::SelectDown);
            app.extend_selection(step);
        }
        Action::First | Action::SelectToFirst => app.select_to(0, action == Action::SelectToFirst),
        Action::Last | Action::SelectToLast => {
            let last = app.listing.entries.len().saturating_sub(1);
            app.select_to(last, action == Action::SelectToLast);
        }
        Action::PageUp | Action::PageDown | Action::SelectPageUp | Action::SelectPageDown => {
            let down = matches!(action, Action::PageDown | Action::SelectPageDown);
            let target = app.page_target(down);
            app.select_to(target, matches!(action, Action::SelectPageUp | Action::SelectPageDown));
        }
        Action::Delete => {
            let paths = actions::selected_paths(app);
            actions::confirm_delete(app, paths);
        }
        Action::Properties => actions::execute(app, MenuAction::Properties, target),
        Action::OpenTerminal => actions::execute(app, MenuAction::OpenTerminal, MenuTarget::Empty),
        Action::SetWallpaper => actions::execute(app, MenuAction::SetWallpaper, target),
        Action::ZoomIn => app.resize_icons(1),
        Action::ZoomOut => app.resize_icons(-1),
        Action::ViewIcons => app.set_view_mode(ViewMode::Icons),
        Action::ViewCompact => app.set_view_mode(ViewMode::Compact),
        Action::ViewDetails => app.set_view_mode(ViewMode::Details),
        Action::SidebarNarrower => app.sidebar_w = app.sidebar_w.saturating_sub(2).max(8),
        Action::SidebarWider => app.sidebar_w = (app.sidebar_w + 2).min(50),
        Action::NewTab => {
            // A selected folder opens in it, else this one, as in Dolphin
            let path = app.selection.and_then(|i| app.listing.entries.get(i))
                .filter(|e| e.is_dir && app.multi_selection.len() <= 1)
                .map(|e| e.path.clone())
                .unwrap_or_else(|| app.cwd.clone());
            app.new_tab(path, true);
        }
        Action::CloseTab => app.close_tab(app.active_tab),
        Action::NextTab => app.cycle_tab(1),
        Action::PrevTab => app.cycle_tab(-1),
        Action::SplitView => app.toggle_split(),
        Action::OtherPane => {
            if app.split() {
                let p = 1 - app.tabs[app.active_tab].active;
                app.focus_pane(p);
            }
        }
        Action::CopyToOtherPane => actions::to_other_pane(app, true),
        Action::MoveToOtherPane => actions::to_other_pane(app, false),
    }
    false
}

/// Set the icon chosen in Properties' icon chooser, and go back to
/// Properties.
fn choose_folder_icon(app: &mut App, icon: Option<String>) {
    let Some(dir) = app.properties.as_mut().and_then(|p| p.icon_picker.take()).map(|p| p.dir) else { return; };
    app.set_folder_icon(&dir, icon);
    if let Some(props) = &mut app.properties {
        props.refresh_icon();
    }
}

fn finish_app_picker(app: &mut App, outcome: crate::ui::app_picker::Outcome) {
    use crate::ui::app_picker::Outcome;
    match outcome {
        Outcome::Stay => {}
        Outcome::Close => app.app_picker = None,
        Outcome::Choose(desktop_app, paths) => {
            app.app_picker = None;
            actions::open_with(app, &desktop_app, &paths);
        }
    }
}

pub fn handle_mouse(app: &mut App, ev: MouseEvent) {
    let col = ev.column;
    let row = ev.row;

    // Under a name clash's dialog, which can come up at any time
    if app.conflict_prompt.is_none()
        && let Some(picker) = &mut app.app_picker
    {
        use crate::ui::app_picker::Outcome;
        let s = app.last_terminal_size;
        let area = crate::ui::app_picker::rect(Rect { x: 0, y: 0, width: s.width, height: s.height });
        let outcome = match ev.kind {
            MouseEventKind::Down(MouseButton::Left) if contains(area, col, row) => picker.click(col, row),
            MouseEventKind::Down(_) if !contains(area, col, row) => Outcome::Close,
            MouseEventKind::ScrollDown => { picker.scroll_rows(1); Outcome::Stay }
            MouseEventKind::ScrollUp => { picker.scroll_rows(-1); Outcome::Stay }
            MouseEventKind::Moved => { app.mouse_pos = Some((col, row)); Outcome::Stay }
            _ => Outcome::Stay,
        };
        finish_app_picker(app, outcome);
        return;
    }

    // The folder icon chooser takes the mouse while open
    if let Some(picker) = app.properties.as_mut().and_then(|p| p.icon_picker.as_mut()) {
        use crate::ui::icon_picker::Outcome;
        let s = app.last_terminal_size;
        let area = crate::ui::icon_picker::rect(Rect { x: 0, y: 0, width: s.width, height: s.height });
        let outcome = match ev.kind {
            MouseEventKind::Down(MouseButton::Left) if contains(area, col, row) => picker.click(col, row),
            MouseEventKind::Down(_) if !contains(area, col, row) => Outcome::Close,
            MouseEventKind::ScrollDown => { picker.scroll_rows(1); Outcome::Stay }
            MouseEventKind::ScrollUp => { picker.scroll_rows(-1); Outcome::Stay }
            _ => Outcome::Stay,
        };
        match outcome {
            Outcome::Stay => {}
            Outcome::Close => if let Some(p) = &mut app.properties { p.icon_picker = None; },
            Outcome::Choose(icon) => choose_folder_icon(app, icon),
        }
        if let MouseEventKind::Moved = ev.kind {
            app.mouse_pos = Some((col, row));
        }
        return;
    }

    if app.show_help && matches!(ev.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
        let s = app.last_terminal_size;
        let (max, _) = crate::ui::help::scroll_limits(app, Rect { x: 0, y: 0, width: s.width, height: s.height });
        let cur = app.help_scroll.min(max);
        app.help_scroll = if ev.kind == MouseEventKind::ScrollDown { cur.saturating_add(3).min(max) } else { cur.saturating_sub(3) };
        return;
    }

    // Picking: the bottom bar's field and buttons
    if let Some(p) = &mut app.pick {
        if let Some(paths) = p.confirm_replace.take() {
            if ev.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some((replace, cancel)) = app.prompt_buttons
            {
                if contains(replace, col, row) {
                    crate::pick::finish(app, paths);
                } else if !contains(cancel, col, row) && let Some(p) = &mut app.pick {
                    p.confirm_replace = Some(paths);
                }
            } else if let Some(p) = &mut app.pick {
                p.confirm_replace = Some(paths);
            }
            return;
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left) && app.menu.is_none() {
            if contains(p.accept_rect, col, row) {
                crate::pick::accept(app);
                return;
            }
            if contains(p.cancel_rect, col, row) {
                crate::pick::cancel(app);
                return;
            }
            if contains(p.name_rect, col, row) {
                p.name_focused = true;
                // Text starts after the field's padding column
                let at = (col.saturating_sub(p.name_rect.x + 1)) as usize;
                p.cursor = p.name.char_indices().nth(at).map_or(p.name.len(), |(i, _)| i);
                return;
            }
            if contains(p.filter_rect, col, row) {
                // A dropdown at the window's foot: it opens upward, just
                // above the button
                let items = crate::pick::filter_menu(p);
                let r = p.filter_rect;
                let tall = app.picker.protocol_type() == ratatui_image::picker::ProtocolType::Kitty;
                let (_, h) = menu::menu_size(&items, tall);
                app.menu = Some(MenuState::new(MenuKind::Sort, MenuTarget::Empty, items, (r.x, r.y.saturating_sub(h + 1))));
                return;
            }
        }
    }

    // Dialogs are modal: only their buttons respond
    if app.conflict_prompt.is_some() {
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(&(_, b)) = app.conflict_buttons.iter().find(|(r, _)| contains(*r, col, row))
        {
            app.answer_conflict(b);
        }
        return;
    }
    if let Some(p) = &app.unlock_prompt {
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some((unlock, cancel)) = app.prompt_buttons
        {
            if contains(unlock, col, row) {
                app.submit_unlock();
            } else if contains(cancel, col, row) && !p.busy {
                app.unlock_prompt = None;
            }
        }
        return;
    }
    if app.confirm_delete.is_some() {
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some((delete, cancel)) = app.prompt_buttons
        {
            let s = app.last_terminal_size;
            let dialog = crate::ui::confirm_delete_rect(Rect { x: 0, y: 0, width: s.width, height: s.height });
            if contains(delete, col, row) {
                actions::permanent_delete(app);
            } else if contains(cancel, col, row) || !contains(dialog, col, row) {
                app.confirm_delete = None;
            }
        }
        return;
    }
    if app.name_prompt.is_some() {
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some((create, cancel)) = app.prompt_buttons
        {
            if contains(create, col, row) {
                actions::commit_name_prompt(app);
            } else if contains(cancel, col, row) {
                app.name_prompt = None;
            }
        }
        return;
    }

    // Tab bar: a click shows the tab, its x or a middle-click closes it
    if let MouseEventKind::Down(button) = ev.kind
        && app.menu.is_none()
        && let Some(&(i, _, close)) = app.tab_rects.iter().find(|(_, r, _)| contains(*r, col, row))
    {
        match button {
            MouseButton::Left if contains(close, col, row) => app.close_tab(i),
            MouseButton::Left => app.switch_tab(i),
            MouseButton::Middle => app.close_tab(i),
            MouseButton::Right => {}
        }
        return;
    }
    // A press or the wheel in the other side of a split brings it into use
    if matches!(ev.kind, MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
        && app.menu.is_none()
        && app.split()
        && matches!(app.drag_state, DragState::Idle)
    {
        let active = app.tabs[app.active_tab].active;
        if let Some(other) = app.pane_rects.get(1 - active.min(1)).copied()
            && contains(other, col, row)
        {
            if app.rename_state.is_some() {
                app.commit_rename();
                app.rename_state = None;
            }
            app.focus_pane(1 - active);
        }
    }
    // Middle-click on a folder opens it in a new tab, left in the background
    if ev.kind == MouseEventKind::Down(MouseButton::Middle) && app.menu.is_none() {
        if let Some(e) = hit_test(app, col, row).and_then(|i| app.listing.entries.get(i)).filter(|e| e.is_dir) {
            let path = e.path.clone();
            app.new_tab(path, false);
        }
        return;
    }

    match ev.kind {
        MouseEventKind::Down(MouseButton::Left) if app.rename_state.is_some() => {
            // Clicking elsewhere finishes the rename, like Dolphin; a name
            // that can't be applied is dropped
            crate::lineedit::bump_cursor();
            let idx = app.rename_state.as_ref().map(|r| r.item_idx);
            if hit_test(app, col, row) == idx {
                return;
            }
            app.commit_rename();
            app.rename_state = None;
            handle_mouse(app, ev);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Sidebar border drag: clicking on the right edge of the sidebar
            if col == app.sidebar_w.saturating_sub(1) && row >= TOPBAR_H && app.menu.is_none() {
                app.sidebar_dragging = true;
                return;
            }

            if app.menu.is_none() && crate::ui::scrollbar::hit(app, col, row) {
                app.scrollbar_dragging = true;
                crate::ui::scrollbar::scroll_to(app, row);
                return;
            }

            // Open menu consumes all clicks (outside click just closes it)
            if app.menu.is_some() {
                let mut m = app.menu.take().unwrap();
                match menu::handle_menu_click(&mut m, col, row) {
                    MenuOutcome::Close | MenuOutcome::Outside => { close_menu(app); }
                    MenuOutcome::Action(action) => {
                        close_menu(app);
                        actions::execute(app, action, m.target);
                    }
                    MenuOutcome::Consumed => {
                        app.menu = Some(m);
                    }
                }
                return;
            }

            if path_completion_hit(app, col, row) { return; }
            if search_bar_click(app, col, row) { return; }
            if app.path_bar_editing && !contains(app.topbar_path_rect, col, row) {
                app.cancel_path_edit();
            }

            if let Some(props) = &mut app.properties {
                let s = app.last_terminal_size;
                let area = crate::ui::properties::properties_rect(props, Rect { x: 0, y: 0, width: s.width, height: s.height });
                if props.icon_hit.get().is_some_and(|r| contains(r, col, row)) {
                    props.open_icon_picker();
                    return;
                }
                let hit = props.hits.borrow().iter().find(|(r, _)| contains(*r, col, row)).map(|h| h.1);
                match (hit, &mut props.perms) {
                    (Some(i), Some(p)) => { p.cursor = i; p.toggle(i); }
                    _ if contains(area, col, row) => {}
                    _ => app.properties = None,
                }
                return;
            }
            if app.show_help {
                app.show_help = false;
                return;
            }

            if app.cancel_rect.is_some_and(|r| contains(r, col, row)) {
                app.fileops.cancel();
                return;
            }

            // Topbar
            if row < TOPBAR_H {
                handle_topbar_click(app, col, row);
                return;
            }

            // Sidebar
            if let Some(&(_, i)) = app.eject_rects.iter().find(|(r, _)| contains(*r, col, row)) {
                app.unmount_device(i, false);
                return;
            }
            if let Some(target) = sidebar::target_at(app, col, row) {
                let path: Option<std::path::PathBuf> = match target {
                    // Opens on release, unless it turns into a reorder drag
                    crate::events::SidebarTarget::Place(i) => {
                        app.place_drag = Some(crate::events::PlaceDrag { from: i, origin_row: row, active: false, target: None });
                        None
                    }
                    crate::events::SidebarTarget::Device(i) => {
                        app.open_device(i);
                        None
                    }
                    crate::events::SidebarTarget::Phone(i) => {
                        app.open_phone(i);
                        None
                    }
                };
                if let Some(path) = path
                    && path.exists() { app.navigate_to(path); }
                return;
            }
            if sidebar::contains(app, col, row) { return; }

            // Details headers sort; clicking the active one flips direction
            if app.view_mode == ViewMode::Details
                && let Some(&(_, field)) = app.details_headers.iter().find(|(r, _)| contains(*r, col, row))
            {
                if app.sort.field == field {
                    app.set_sort_ascending(!app.sort.ascending);
                } else {
                    app.set_sort_field(field);
                }
                return;
            }

            // Details tree: the arrow left of a folder's icon expands it
            if app.view_mode == ViewMode::Details
                && let Some(idx) = hit_test(app, col, row)
                && let Some(e) = app.listing.entries.get(idx)
                && e.is_dir
            {
                let x = crate::ui::details::expander_x(app.grid_area, e.depth);
                if col >= x && col < x + 2 {
                    app.toggle_expand(idx);
                    return;
                }
            }

            // Grid
            if let Some(idx) = hit_test(app, col, row) {
                let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
                // Shift+Click selects the range from the anchor; with Ctrl
                // it's added to the selection
                if ev.modifiers.contains(KeyModifiers::SHIFT) {
                    let anchor = app.selection_anchor.or(app.selection).unwrap_or(idx);
                    if !ctrl {
                        app.multi_selection.clear();
                    }
                    app.multi_selection.extend(anchor.min(idx)..=anchor.max(idx));
                    app.selection = Some(idx);
                    app.selection_anchor = Some(anchor);
                    return;
                }
                // Ctrl+Click toggles individual items in multi-selection
                if ctrl {
                    // The single selection so far becomes part of the set
                    if app.multi_selection.is_empty()
                        && let Some(s) = app.selection.filter(|&s| s != idx)
                    {
                        app.multi_selection.insert(s);
                    }
                    if app.multi_selection.contains(&idx) {
                        app.multi_selection.remove(&idx);
                    } else {
                        app.multi_selection.insert(idx);
                        app.selection = Some(idx);
                        app.selection_anchor = Some(idx);
                    }
                    return;
                }

                match app.click_tracker.record(idx) {
                    ClickKind::Single => {
                        crate::pick::clicked(app, idx);
                        if let Some(p) = &mut app.pick {
                            p.name_focused = false;
                        }
                        // A press on one of several selected items may be
                        // the start of dragging them all: they stay selected
                        // until the button comes up without a drag
                        if !app.multi_selection.contains(&idx) {
                            app.multi_selection.clear();
                        }
                        app.selection_anchor = Some(idx);
                        app.selection = Some(idx);
                        app.drag_state = DragState::Armed { item_idx: idx, origin: (col, row) };
                    }
                    ClickKind::Double => {
                        app.multi_selection.clear();
                        app.selection = Some(idx);
                        let entry = &app.listing.entries[idx];
                        if entry.is_dir {
                            let path = entry.path.clone();
                            app.navigate_to(path);
                        } else if app.pick.is_some() {
                            crate::pick::clicked(app, idx);
                            crate::pick::accept(app);
                        } else {
                            app.enter_selected();
                        }
                    }
                }
            } else {
                // Empty space: start a rubber band (Ctrl adds to the selection)
                let keep = ev.modifiers.contains(KeyModifiers::CONTROL);
                let base = if keep {
                    let mut b = app.multi_selection.clone();
                    b.extend(app.selection);
                    b
                } else {
                    app.selection = None;
                    app.multi_selection.clear();
                    app.selection_anchor = None;
                    Default::default()
                };
                app.drag_state = DragState::Idle;
                if app.main_area.contains(ratatui::layout::Position { x: col, y: row }) {
                    app.band = Some(((col, row), (col, row), base));
                }
            }
        }

        MouseEventKind::Drag(MouseButton::Left) => {
            if app.scrollbar_dragging {
                crate::ui::scrollbar::scroll_to(app, row);
                return;
            }
            if app.band.is_some() {
                update_band(app, col, row);
                return;
            }

            // Sidebar resize drag
            if app.sidebar_dragging {
                app.sidebar_w = col.clamp(8, 50) + 1;
                return;
            }

            // Reordering places
            if let Some(mut drag) = app.place_drag {
                if row != drag.origin_row {
                    drag.active = true;
                }
                if drag.active {
                    drag.target = match sidebar::target_at(app, col, row) {
                        Some(crate::events::SidebarTarget::Place(j)) => Some(j),
                        _ => drag.target,
                    };
                }
                app.place_drag = Some(drag);
                return;
            }

            match app.drag_state.clone() {
                DragState::Armed { item_idx, origin } => {
                    let dc = col.abs_diff(origin.0);
                    let dr = row.abs_diff(origin.1);
                    if dc + dr >= DRAG_THRESHOLD {
                        app.drag_state = DragState::Dragging {
                            item_idx,
                            origin,
                            current_pos: (col, row),
                            hover_target: None,
                        };
                    }
                }
                DragState::Dragging { item_idx, origin, .. } => {
                    // Not onto itself, nor onto a folder that's being dragged along
                    let hover = hit_test(app, col, row)
                        .filter(|&i| i != item_idx && !(app.multi_selection.contains(&item_idx) && app.multi_selection.contains(&i)))
                        .filter(|&i| app.listing.entries.get(i).is_some_and(|e| e.is_dir));
                    app.drag_state = DragState::Dragging {
                        item_idx,
                        origin,
                        current_pos: (col, row),
                        hover_target: hover,
                    };
                }
                _ => {}
            }
        }

        MouseEventKind::Up(MouseButton::Left) => {
            app.sidebar_dragging = false;
            if std::mem::take(&mut app.scrollbar_dragging) || app.band.take().is_some() {
                return;
            }
            if let Some(drag) = app.place_drag.take() {
                if !drag.active {
                    if let Some(p) = app.places.get(drag.from).map(|p| std::path::PathBuf::from(&p.path))
                        && p.exists()
                    {
                        app.navigate_to(p);
                    }
                } else if let Some(to) = drag.target {
                    app.move_place(drag.from, to);
                }
                return;
            }
            let copy = ev.modifiers.contains(KeyModifiers::CONTROL);
            let active = app.tabs[app.active_tab].active;
            let other_pane = app.split().then(|| app.pane_rects.get(1 - active.min(1)).copied()).flatten()
                .filter(|r| contains(*r, col, row));
            if let DragState::Dragging { item_idx, .. } = app.drag_state.clone()
                && other_pane.is_some()
            {
                // Dropped on the other side: into the folder under the
                // pointer there, else the folder it shows
                let sources = app.drag_paths(item_idx);
                let dest = app.with_other_pane(|a| {
                    hit_test(a, col, row).and_then(|i| a.listing.entries.get(i)).filter(|e| e.is_dir)
                        .map(|e| e.path.clone()).unwrap_or_else(|| a.cwd.clone())
                });
                if let Some(dest) = dest && !sources.is_empty() && !sources.iter().any(|s| s.parent() == Some(dest.as_path()) || *s == dest) {
                    if copy {
                        app.fileops.copy(sources, &dest);
                    } else {
                        app.fileops.move_to(sources, &dest);
                    }
                }
            } else if let DragState::Dragging { item_idx, hover_target, .. } = app.drag_state.clone()
                && let Some(dst_idx) = hover_target {
                    app.execute_drop(item_idx, dst_idx, copy);
                }
            // A plain click on one of several selected items: it alone
            // stays selected
            if let DragState::Armed { item_idx, .. } = app.drag_state
                && app.multi_selection.contains(&item_idx)
            {
                app.multi_selection.clear();
                app.selection = Some(item_idx);
            }
            // Stale ghost placements are cleaned by the post-draw frame diff.
            app.drag_state = DragState::Idle;
        }

        MouseEventKind::Down(MouseButton::Right) => {
            close_menu(app);
            let target = context_target_at(app, col, row);
            if let Some(target) = target {
                if let MenuTarget::Entry(idx) = target {
                    // On an item outside the selection: the menu is for it
                    // alone, so it alone shows as selected
                    if !app.multi_selection.contains(&idx) {
                        app.multi_selection.clear();
                        app.selection_anchor = Some(idx);
                    }
                    app.selection = Some(idx);
                }
                app.user_actions = crate::user_actions::load();
                app.open_with = match target {
                    MenuTarget::Entry(idx) => app.listing.entries.get(idx).map(|e| {
                        let mime = if e.is_dir {
                            "inode/directory".to_string()
                        } else {
                            e.mime_type.clone().or_else(|| crate::mime::detect(&e.path))
                                .unwrap_or_else(|| "application/octet-stream".into())
                        };
                        crate::apps::apps_for_file(&mime, !e.is_dir && e.size == Some(0))
                    }).unwrap_or_default(),
                    _ => Vec::new(),
                };
                let items = menu::build_context_menu(app, target);
                if !items.is_empty() {
                    // On a place or device: below it, so it stays whole
                    // (its name is centered across both rows, which a menu
                    // over one of them would break)
                    let row = match sidebar::target_at(app, col, row) {
                        Some(t) => (row..app.last_terminal_size.height)
                            .find(|&r| sidebar::target_at(app, col, r) != Some(t))
                            .unwrap_or(row),
                        None => row,
                    };
                    app.menu = Some(MenuState::new(MenuKind::Context, target, items, (col, row)));
                }
            }
        }

        MouseEventKind::Moved => {
            app.mouse_pos = Some((col, row));
            if let Some(ref mut m) = app.menu {
                menu::handle_menu_hover(m, col, row);
            }
        }

        MouseEventKind::ScrollDown => {
            if app.menu.is_some() { return; }
            if app.view_mode == ViewMode::Icons {
                app.scroll_by(app.cell_h as f32 * 0.5);
                return;
            }
            let vis = visible_rows(app);
            let total = total_scroll_rows(app);
            if app.scroll_offset + vis < total {
                app.scroll_offset += 1;
            }
        }

        MouseEventKind::ScrollUp => {
            if app.menu.is_some() { return; }
            if app.view_mode == ViewMode::Icons {
                app.scroll_by(-(app.cell_h as f32 * 0.5));
                return;
            }
            if app.scroll_offset > 0 {
                app.scroll_offset -= 1;
            }
        }

        _ => {}
    }
}

/// Move the rubber band's corner and select what it touches.
fn update_band(app: &mut App, col: u16, row: u16) {
    let Some((anchor, _, base)) = app.band.take() else { return; };
    let area = app.grid_area;
    let cur = (col.clamp(area.x, area.right().saturating_sub(1)), row.clamp(area.y, area.bottom().saturating_sub(1)));
    let r = crate::ui::band_rect(anchor, cur);
    let hits: Vec<usize> = app.item_rects.iter()
        .filter(|(_, ir)| ir.intersects(r))
        .map(|(i, _)| *i)
        .collect();
    app.multi_selection = base.iter().copied().chain(hits.iter().copied()).collect();
    app.selection = hits.last().copied().or(app.selection.filter(|s| base.contains(s)));
    if app.multi_selection.len() == 1 {
        // A single item is a plain selection
        app.multi_selection.clear();
    }
    app.band = Some((anchor, cur, base));
}

/// What a right-click at this position should open a menu for.
fn context_target_at(app: &App, col: u16, row: u16) -> Option<MenuTarget> {
    if row < TOPBAR_H {
        return None;
    }
    if let Some(target) = sidebar::target_at(app, col, row) {
        return Some(match target {
            crate::events::SidebarTarget::Place(i) => MenuTarget::Place(i),
            crate::events::SidebarTarget::Device(i) => MenuTarget::Device(i),
            crate::events::SidebarTarget::Phone(_) => MenuTarget::SidebarEmpty,
        });
    }
    if sidebar::contains(app, col, row) {
        return Some(MenuTarget::SidebarEmpty);
    }
    if contains(app.main_area, col, row) {
        return Some(match hit_test(app, col, row) {
            Some(idx) => MenuTarget::Entry(idx),
            None => MenuTarget::Empty,
        });
    }
    None
}

fn handle_topbar_click(app: &mut App, col: u16, row: u16) {
    if contains(app.topbar_back_rect, col, row) {
        app.navigate_back();
    } else if contains(app.topbar_fwd_rect, col, row) {
        app.navigate_forward();
    } else if contains(app.topbar_up_rect, col, row) {
        app.navigate_up();
    } else if contains(app.topbar_view_rect, col, row) {
        let r = app.topbar_view_rect;
        let items = menu::build_view_menu(app);
        app.menu = Some(MenuState::new(MenuKind::View, MenuTarget::Empty, items, (r.x, TOPBAR_H)));
    } else if contains(app.topbar_sort_rect, col, row) {
        let r = app.topbar_sort_rect;
        let items = menu::build_sort_menu(app);
        app.menu = Some(MenuState::new(MenuKind::Sort, MenuTarget::Empty, items, (r.x, TOPBAR_H)));
    } else if contains(app.topbar_search_rect, col, row) {
        if app.search.is_some() { app.close_search(); } else { app.open_search(); }
    } else if let Some(path) = app.topbar_crumbs.iter()
        .find(|(r, _)| contains(*r, col, row))
        .map(|(_, p)| p.clone())
    {
        if path != app.cwd { app.navigate_to(path); }
    } else if contains(app.topbar_path_rect, col, row) {
        if app.path_bar_editing {
            // A click in the text drops the selection and puts the cursor there
            app.path_bar_all = false;
            let n = col.saturating_sub(app.path_field_x) as usize;
            app.path_bar_cursor = app.path_bar_input.char_indices().nth(n).map_or(app.path_bar_input.len(), |(i, _)| i);
        } else {
            app.start_path_edit();
        }
    }
}




#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    fn app_in(name: &str, make: impl Fn(&std::path::Path)) -> (App, ratatui::Terminal<ratatui::backend::TestBackend>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fbt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        make(&dir);
        let (_a, dr) = std::sync::mpsc::channel();
        let (_b, mr) = std::sync::mpsc::channel();
        let mut app = App::new(ratatui_image::picker::Picker::halfblocks(), crate::config::Config::default(), dr, mr).unwrap();
        app.navigate_to(dir.clone());
        app.set_view_mode(ViewMode::Icons);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        draw(&mut app, &mut term);
        (app, term, dir)
    }

    fn draw(app: &mut App, term: &mut ratatui::Terminal<ratatui::backend::TestBackend>) {
        app.tick_scroll();
        term.draw(|f| crate::ui::render(f, app)).unwrap();
    }

    fn mouse(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) {
        handle_mouse(app, MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
    }

    fn cell(app: &App, name: &str) -> (usize, (u16, u16)) {
        let idx = app.listing.entries.iter().position(|e| e.name == name).unwrap();
        let r = app.item_rects.iter().find(|(i, _)| *i == idx).unwrap().1;
        (idx, (r.x + r.width / 2, r.y + 1))
    }

    #[test]
    fn pressing_a_selected_item_keeps_the_selection_for_a_drag() {
        let (mut app, _term, dir) = app_in("multidrag", |d| {
            std::fs::create_dir(d.join("folder")).unwrap();
            for f in ["a", "b", "c"] {
                std::fs::write(d.join(f), "").unwrap();
            }
        });
        let (a, at_a) = cell(&app, "a");
        let (b, _) = cell(&app, "b");
        let (folder, at_folder) = cell(&app, "folder");
        app.multi_selection = [a, b, folder].into();
        app.selection = Some(b);

        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), at_a);
        assert_eq!(app.multi_selection.len(), 3);
        assert_eq!(app.drag_paths(a).len(), 3);
        // Onto a folder that's dragged along: not a target
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (at_a.0 + 3, at_a.1));
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), at_folder);
        assert!(matches!(app.drag_state, DragState::Dragging { hover_target: None, .. }));
        app.drag_state = DragState::Idle;

        // Without a drag, the click leaves the one item selected
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), at_a);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), at_a);
        assert!(app.multi_selection.is_empty());
        assert_eq!(app.selection, Some(a));

        // A right-click outside the selection is for that item alone
        app.multi_selection = [a, b].into();
        let (c, at_c) = cell(&app, "c");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Right), at_c);
        assert!(app.multi_selection.is_empty());
        assert_eq!(app.selection, Some(c));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_file_can_be_opened_with_any_app() {
        let (mut app, mut term, dir) = app_in("openwith", |d| std::fs::write(d.join("empty"), "").unwrap());
        let (_, at) = cell(&app, "empty");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Right), at);
        let m = app.menu.take().expect("a menu");
        let sub = m.items.iter().find(|i| i.label.ends_with("Open With")).expect("Open With");
        assert_eq!(sub.submenu.last().unwrap().action, menu::MenuAction::OpenWithOther);
        actions::execute(&mut app, menu::MenuAction::OpenWithOther, m.target);
        draw(&mut app, &mut term);
        let text = |t: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            t.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>()
        };
        assert!(text(&term).contains(" Open empty with "));
        for c in "zzqx".chars() {
            handle_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        draw(&mut app, &mut term);
        assert!(text(&term).contains("No applications match"));
        // Nothing to open with: stays, and Esc leaves
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.app_picker.is_some());
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.app_picker.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn going_up_shows_the_folder_left() {
        let (mut app, mut term, dir) = app_in("goup", |d| {
            for i in 0..400 {
                std::fs::create_dir(d.join(format!("dir{i:03}"))).unwrap();
            }
        });
        // Left while scrolled down, as after browsing in it
        app.navigate_to(dir.join("dir390"));
        draw(&mut app, &mut term);
        app.scroll_offset = 3;
        app.navigate_up();
        draw(&mut app, &mut term);
        let idx = app.selection.expect("the folder left is selected");
        assert_eq!(app.listing.entries[idx].name, "dir390");
        let rect = app.item_rects.iter().find(|(i, _)| *i == idx).expect("and on screen").1;
        assert_eq!(rect.height, app.cell_h);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_folder_shows_empty() {
        use std::os::unix::fs::PermissionsExt;
        let (mut app, _term, dir) = app_in("locked", |d| {
            std::fs::write(d.join("file"), "").unwrap();
            std::fs::create_dir(d.join("locked")).unwrap();
            std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        });
        assert_eq!(app.listing.entries.len(), 2);
        app.navigate_to(dir.join("locked"));
        if std::fs::read_dir(dir.join("locked")).is_err() {
            assert!(app.listing.entries.is_empty());
            assert!(app.notice.as_ref().is_some_and(|n| n.0.starts_with("Can't open locked")));
        }
        let _ = std::fs::set_permissions(dir.join("locked"), std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(dir);
    }
}
