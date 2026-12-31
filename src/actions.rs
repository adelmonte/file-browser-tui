use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    app::App,
    config::PlaceConfig,
    events::{ClipOp, Clipboard, RenameState},
    places::PlaceEntry,
    ui::menu::{MenuAction, MenuTarget},
    ui::properties::PropertiesState,
};

/// Execute a menu action against its target.
pub fn execute(app: &mut App, action: MenuAction, target: MenuTarget) {
    match action {
        MenuAction::None => {}
        MenuAction::Drop(op) => crate::dnd::perform(app, op),
        MenuAction::PickFilter(f) => crate::pick::set_filter(app, f),

        MenuAction::Open => {
            match target {
                MenuTarget::Entry(idx) => {
                    app.selection = Some(idx);
                    app.enter_selected();
                }
                MenuTarget::Device(i) => app.open_device(i),
                _ => {
                    if let Some(path) = target_path(app, target)
                        && path.is_dir() { app.navigate_to(path); }
                }
            }
        }

        MenuAction::OpenWith(i) => {
            if let Some(desktop_app) = app.open_with.get(i).cloned() {
                let paths = action_paths(app, target);
                open_with(app, &desktop_app, &paths);
            }
        }
        MenuAction::OpenWithOther => {
            let paths = action_paths(app, target);
            app.app_picker = Some(crate::ui::app_picker::AppPicker::new(paths, crate::apps::all_apps()));
        }

        MenuAction::OpenPath => {
            if let Some(path) = target_path(app, target) {
                app.reveal(&path);
            }
        }
        MenuAction::OpenNewTab => {
            if let Some(path) = target_path(app, target).filter(|p| p.is_dir()) {
                app.new_tab(path, true);
            }
        }
        MenuAction::CopyToOtherPane => to_other_pane(app, true),
        MenuAction::MoveToOtherPane => to_other_pane(app, false),
        MenuAction::OpenPathNewWindow | MenuAction::OpenNewWindow => {
            if let Some(path) = target_path(app, target) {
                open_new_window(&path);
            }
        }

        MenuAction::OpenTerminal => {
            if let Some(dir) = target_dir(app, target) {
                open_terminal(app, &dir);
            }
        }

        MenuAction::Rename => {
            if let MenuTarget::Entry(idx) = target {
                start_rename(app, idx);
            }
        }

        MenuAction::Cut => clip_target(app, target, ClipOp::Cut),
        MenuAction::Copy => clip_target(app, target, ClipOp::Copy),

        MenuAction::CopyLocation => {
            if let Some(path) = target_path(app, target) {
                copy_to_clipboard(&path.to_string_lossy());
            }
        }

        MenuAction::Undo => app.undo(),
        MenuAction::Paste => {
            if let Some(dest) = target_dir(app, target) {
                paste_clipboard(app, &dest);
            }
        }

        MenuAction::Trash => {
            let paths = action_paths(app, target);
            if paths.iter().any(|p| crate::phone::is_phone(p)) {
                confirm_delete(app, paths);
                return;
            }
            app.fileops.trash(paths);
            app.selection = None;
            app.multi_selection.clear();
        }

        MenuAction::EmptyTrash => app.fileops.empty_trash(),

        MenuAction::NewFolder => create_new(app, true),
        MenuAction::NewFile => create_new(app, false),

        MenuAction::CompressTarGz => compress(app, target, true),
        MenuAction::CompressZip => compress(app, target, false),
        MenuAction::ExtractHere => extract(app, target, false),
        MenuAction::ExtractToFolder => extract(app, target, true),
        MenuAction::SetWallpaper => set_wallpaper(app, target),

        MenuAction::Properties => {
            if let Some(path) = target_path(app, target) {
                app.properties = Some(PropertiesState::new(&path));
            }
        }

        MenuAction::AddToPlaces => add_to_places(app),
        MenuAction::Unmount | MenuAction::SafelyRemove => {
            if let MenuTarget::Device(idx) = target {
                app.unmount_device(idx, action == MenuAction::SafelyRemove);
            }
        }
        MenuAction::RemovePlace => {
            if let MenuTarget::Place(idx) = target {
                remove_place(app, idx);
            }
        }

        MenuAction::SetView(v) => app.set_view_mode(v),
        MenuAction::SetSortField(f) => app.set_sort_field(f),
        MenuAction::SetAscending(asc) => app.set_sort_ascending(asc),
        MenuAction::ToggleFoldersFirst => app.toggle_folders_first(),
        MenuAction::ToggleGroups => app.toggle_groups(),
        MenuAction::ToggleShowHidden => app.toggle_show_hidden(),

        MenuAction::Custom(idx) => run_custom(app, idx, target),

        MenuAction::UserAction(gi, ai) => {
            let Some(action) = app.user_actions.get(gi).and_then(|g| g.actions.get(ai)) else { return; };
            crate::user_actions::run(action, &action_paths(app, target), &app.cwd);
        }
        MenuAction::SendToDevice(i) => {
            if let Some(device) = app.kdeconnect_devices.get(i) {
                crate::user_actions::kdeconnect_share(device, &action_paths(app, target));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

/// Terminals to use when $TERMINAL isn't set, in order.
pub const TERMINALS: &[&str] = &["terminal", "kitty", "ghostty", "wezterm", "foot", "alacritty", "konsole", "gnome-terminal", "xfce4-terminal"];

/// The terminal to start and its arguments: $TERMINAL, else the first of
/// `TERMINALS` that's installed.
pub fn default_terminal() -> String {
    std::env::var("TERMINAL").ok().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| {
        TERMINALS.iter().find(|t| crate::check::has_command(t)).unwrap_or(&TERMINALS[0]).to_string()
    })
}

/// Kitty options every window of the app is launched with (`--kitty`):
/// no padding, and Shift/Ctrl+Shift clicks passed to the app.
const KITTY_ARGS: &[&str] = &[
    "-o", "window_margin_width=0",
    "-o", "window_padding_width=0",
    "-o", "mouse_map=shift+left press grabbed",
    "-o", "mouse_map=shift+left click grabbed",
    "-o", "mouse_map=shift+left doublepress grabbed",
    "-o", "mouse_map=shift+left triplepress grabbed",
    "-o", "mouse_map=ctrl+shift+left press grabbed",
    "-o", "mouse_map=ctrl+shift+left release grabbed",
    // Tab switching keys go to the app's own tabs
    "-o", "map ctrl+tab",
    "-o", "map ctrl+shift+tab",
];

/// The same for terminal.
const TERMINAL_ARGS: &[&str] = &[
    "-o", "window.padding=0",
    "-o", "window.margin=0",
    "-o", "mouse.shift-overrides-grab=false",
    "-o", "keys.ctrl+tab=none",
    "-o", "keys.ctrl+shift+tab=none",
];

/// `terminal` opening a window with this app id, title and folder; the
/// program to run in it comes after. Terminals without the options for it
/// get as much as they know.
fn terminal_window(terminal: &str, app_id: &str, title: &str, dir: Option<&Path>) -> Command {
    let mut parts = terminal.split_whitespace();
    let bin = parts.next().unwrap_or(TERMINALS[0]);
    let mut cmd = Command::new(bin);
    cmd.args(parts);
    let dir_arg = |flag: &str| dir.map(|d| format!("{flag}={}", d.display()));
    let title_arg = |flag: &str| (!title.is_empty()).then(|| format!("{flag}={title}"));
    match Path::new(bin).file_name().and_then(|n| n.to_str()).unwrap_or(bin) {
        "kitty" => {
            cmd.arg(format!("--app-id={app_id}")).args(KITTY_ARGS);
            cmd.args(title_arg("--title")).args(dir_arg("--directory"));
        }
        "terminal" => {
            cmd.args(["--app-id", app_id]).args(TERMINAL_ARGS);
            if !title.is_empty() {
                cmd.args(["-T", title]);
            }
            if let Some(d) = dir {
                cmd.arg("-d").arg(d);
            }
            cmd.arg("-e");
        }
        "foot" | "footclient" => {
            cmd.arg(format!("--app-id={app_id}")).arg("--override=main.pad=0x0");
            cmd.args(title_arg("--title")).args(dir_arg("--working-directory"));
        }
        "ghostty" => {
            cmd.args(["--window-padding-x=0", "--window-padding-y=0"]);
            cmd.args(title_arg("--title")).args(dir_arg("--working-directory")).arg("-e");
        }
        "wezterm" => {
            cmd.args(["start", "--class", app_id]);
            if let Some(d) = dir {
                cmd.arg("--cwd").arg(d);
            }
            cmd.arg("--");
        }
        "alacritty" => {
            cmd.args(["--class", app_id]);
            if !title.is_empty() {
                cmd.args(["-T", title]);
            }
            cmd.arg("-e");
        }
        "gnome-terminal" => {
            cmd.arg("--");
        }
        "xfce4-terminal" => {
            cmd.arg("-x");
        }
        _ => {
            cmd.arg("-e");
        }
    }
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.env(KITTY_ENV, "1");
    cmd
}

/// Another window of the app at `path` (a file opens its folder with it
/// selected).
pub fn open_new_window(path: &Path) {
    if let Some(mut cmd) = window_command(Some(path)) {
        crate::launch::detach(&mut cmd);
    }
}

/// Set in windows started by `window_command`, so the app knows the
/// terminal has its options.
pub const KITTY_ENV: &str = "FILE_BROWSER_TUI_KITTY";

/// A terminal window running this app with its options, at `path` (a file
/// opens its folder with it selected) or the current folder.
pub fn window_command(path: Option<&Path>) -> Option<Command> {
    let exe = std::env::current_exe().ok()?;
    let dir = path.map(|p| if p.is_dir() { p } else { p.parent().unwrap_or(p) });
    let mut cmd = terminal_window(&default_terminal(), "file-browser-tui", "", dir);
    cmd.arg(exe);
    if let Some(path) = path {
        cmd.arg(path);
    }
    Some(cmd)
}

/// A terminal window picking files for the portal, with its own app id so
/// the compositor can float it like a dialog.
pub fn pick_window_command(request: &Path, title: &str) -> Option<Command> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = terminal_window(&default_terminal(), "xdg-desktop-portal-tui", title, None);
    cmd.arg(exe).arg("--pick").arg(request);
    Some(cmd)
}


fn target_path(app: &App, target: MenuTarget) -> Option<PathBuf> {
    match target {
        MenuTarget::Entry(idx) => app.listing.entries.get(idx).map(|e| e.path.clone()),
        MenuTarget::Empty | MenuTarget::SidebarEmpty => Some(app.cwd.clone()),
        MenuTarget::Place(idx) => app.places.get(idx).map(|p| PathBuf::from(&p.path)),
        MenuTarget::Device(idx) => app.devices.get(idx).map(|d| PathBuf::from(&d.path)),
    }
}

/// Files an action applies to: the whole selection when the right-clicked
/// entry is part of it, else just the target.
fn action_paths(app: &App, target: MenuTarget) -> Vec<PathBuf> {
    if let MenuTarget::Entry(idx) = target
        && app.multi_selection.contains(&idx)
    {
        return selected_paths(app);
    }
    target_path(app, target).into_iter().collect()
}

/// Directory the action operates in (the dir itself for dir entries, cwd otherwise).
fn target_dir(app: &App, target: MenuTarget) -> Option<PathBuf> {
    let path = target_path(app, target)?;
    if path.is_dir() { Some(path) } else { path.parent().map(|p| p.to_path_buf()) }
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

fn clip_target(app: &mut App, target: MenuTarget, op: ClipOp) {
    let paths = action_paths(app, target);
    clip_paths(app, paths, op);
}

/// Returns the currently selected paths: multi_selection if non-empty, else single selection.
pub fn selected_paths(app: &App) -> Vec<PathBuf> {
    if !app.multi_selection.is_empty() {
        let mut paths: Vec<PathBuf> = app.multi_selection.iter()
            .filter_map(|&i| app.listing.entries.get(i))
            .map(|e| e.path.clone())
            .collect();
        paths.sort();
        paths
    } else {
        app.selection
            .and_then(|i| app.listing.entries.get(i))
            .map(|e| vec![e.path.clone()])
            .unwrap_or_default()
    }
}

pub fn clip_selection(app: &mut App, op: ClipOp) {
    let paths = selected_paths(app);
    clip_paths(app, paths, op);
}

/// Cut or copy `paths`: ours to paste, and on the system clipboard too.
/// Pasting checks the system clipboard still holds them (something copied
/// in another app since wins), so they must be put there.
fn clip_paths(app: &mut App, paths: Vec<PathBuf>, op: ClipOp) {
    if paths.is_empty() {
        return;
    }
    // Also on the system clipboard, so other apps can paste the files (ones
    // in an archive where they're being unpacked to)
    app.unpack_in_background(&paths);
    let list: String = paths.iter().map(|p| crate::thumbs::file_uri(&crate::vfs::unpacked_path(p)) + "\r\n").collect();
    crate::clipboard::write(Some("text/uri-list"), list.as_bytes());
    mark_cut(if op == ClipOp::Cut { Some(&paths) } else { None });
    let n = paths.len();
    let what = if n == 1 { "1 item".to_string() } else { format!("{n} items") };
    app.notify(match op {
        ClipOp::Copy => format!("Copied {what}"),
        ClipOp::Cut => format!("Cut {what}"),
    });
    app.clipboard = Some(Clipboard { paths, op });
}

pub fn system_clipboard_types() -> Vec<String> {
    crate::clipboard::types()
}

/// Paste into `dest`: our own copied/cut files, else the system clipboard's
/// files, else its image or text after asking for a file name (Dolphin's
/// "Paste Clipboard Contents").
pub fn paste_clipboard(app: &mut App, dest: &Path) {
    // Ours only while the system clipboard still holds it (or can't be
    // read): something copied elsewhere since then wins
    let ours = app.clipboard.as_ref().is_some_and(|clip| {
        let types = system_clipboard_types();
        types.is_empty()
            || crate::clipboard::read(Some("text/uri-list"))
                .map(|l| crate::dnd::parse_uri_list(&String::from_utf8_lossy(&l)))
                .is_some_and(|paths| paths.iter().eq(clip.paths.iter().map(|p| crate::vfs::unpacked_path(p)).collect::<Vec<_>>().iter()))
    });
    if !ours {
        app.clipboard = None;
        // Cut in another of our windows: moved, as there
        if let Some(paths) = cut_elsewhere() {
            mark_cut(None);
            app.fileops.move_to(paths, dest);
            return;
        }
        paste_system(app, dest);
        return;
    }
    let Some(clip) = app.clipboard.clone() else { return; };
    match clip.op {
        ClipOp::Copy => app.fileops.copy(clip.paths, dest),
        ClipOp::Cut => {
            mark_cut(None);
            app.fileops.move_to(clip.paths, dest);
            app.clipboard = None;
        }
    }
}

/// What was last cut, for our other windows: the system clipboard holds
/// only the files, not that they were cut (wl-copy offers one type).
fn cut_note() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join("file-browser-tui-cut")
}

fn mark_cut(paths: Option<&[PathBuf]>) {
    match paths {
        Some(paths) => {
            let text: String = paths.iter().map(|p| p.to_string_lossy().into_owned() + "\n").collect();
            let _ = std::fs::write(cut_note(), text);
        }
        None => {
            let _ = std::fs::remove_file(cut_note());
        }
    }
}

/// The files cut in another of our windows, if they're still what the
/// system clipboard holds.
fn cut_elsewhere() -> Option<Vec<PathBuf>> {
    let note = std::fs::read_to_string(cut_note()).ok()?;
    let cut: Vec<PathBuf> = note.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect();
    let held = crate::dnd::parse_uri_list(&String::from_utf8_lossy(&crate::clipboard::read(Some("text/uri-list"))?));
    let same = !cut.is_empty() && held.iter().eq(cut.iter().map(|p| crate::vfs::unpacked_path(p)).collect::<Vec<_>>().iter());
    same.then_some(cut)
}

fn paste_system(app: &mut App, dest: &Path) {
    let types = system_clipboard_types();
    let has = |t: &str| types.iter().any(|x| x == t);
    if has("text/uri-list")
        && let Some(list) = crate::clipboard::read(Some("text/uri-list"))
    {
        let paths = crate::dnd::parse_uri_list(&String::from_utf8_lossy(&list));
        if !paths.is_empty() {
            app.fileops.copy(paths, dest);
            return;
        }
    }
    let image = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp"]
        .into_iter().find(|t| has(t));
    let (data, stem, ext) = if let Some(t) = image {
        (crate::clipboard::read(Some(t)), "pasted picture", t.trim_start_matches("image/").replace("jpeg", "jpg"))
    } else if types.iter().any(|t| t.starts_with("text/") || t == "UTF8_STRING" || t == "STRING") {
        (crate::clipboard::read(None), "pasted text", "txt".to_string())
    } else {
        (None, "", String::new())
    };
    let Some(data) = data.filter(|d| !d.is_empty()) else {
        app.notify("Nothing to paste".into());
        return;
    };
    let mut name = format!("{stem}.{ext}");
    for n in 2.. {
        if !dest.join(&name).exists() {
            break;
        }
        name = format!("{stem} ({n}).{ext}");
    }
    open_name_prompt(app, crate::events::PromptKind::Paste(data), dest, name);
}

fn open_name_prompt(app: &mut App, kind: crate::events::PromptKind, dest: &Path, placeholder: String) {
    app.name_prompt = Some(crate::events::NamePrompt {
        kind,
        dest: dest.to_path_buf(),
        cursor_pos: 0,
        input: String::new(),
        invalid: false,
        placeholder,
    });
}

/// Create what the name prompt is for; a bad or taken name keeps it open.
pub fn commit_name_prompt(app: &mut App) {
    use crate::events::PromptKind;
    let Some(state) = &mut app.name_prompt else { return; };
    let typed = state.input.trim();
    let name = if typed.is_empty() {
        state.placeholder.clone()
    } else {
        // A pasted picture or text keeps its type when only a name is typed
        let ext = Path::new(&state.placeholder).extension().map(|e| e.to_string_lossy().to_string());
        match ext {
            Some(ext) if matches!(state.kind, PromptKind::Paste(_)) && Path::new(typed).extension().is_none() => format!("{typed}.{ext}"),
            _ => typed.to_string(),
        }
    };
    let name = name.as_str();
    let path = state.dest.join(name);
    let on_phone = crate::phone::is_phone(&path);
    if on_phone && crate::phone::busy() {
        app.notify("The phone is busy copying: try again when that's done".into());
        return;
    }
    let taken = if on_phone { !matches!(crate::phone::stat(&path), Ok(None)) } else { path.symlink_metadata().is_ok() };
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || taken {
        state.invalid = true;
        let why = if taken { format!("There is already a {name} here") } else { "A name can't be empty, . or .., or contain /".to_string() };
        app.notify(why);
        return;
    }
    let state_kind_label = match &state.kind {
        PromptKind::NewFolder => format!("new folder {name}"),
        PromptKind::NewFile => format!("new file {name}"),
        PromptKind::Paste(_) => format!("pasted {name}"),
    };
    let result = if on_phone {
        create_on_phone(&path, &state.kind)
    } else {
        match &state.kind {
            PromptKind::NewFolder => std::fs::create_dir(&path),
            PromptKind::NewFile => std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map(|_| ()),
            PromptKind::Paste(data) => std::fs::write(&path, data),
        }
    };
    if let Err(e) = result {
        tracing::error!("create {}: {e}", path.display());
        state.invalid = true;
        let msg = format!("Couldn't create {name}: {e}");
        app.notify(msg);
        return;
    }
    app.name_prompt = None;
    if !on_phone {
        app.remember_undo(state_kind_label, vec![crate::fileops::Undo::Created(path.clone())]);
    }
    if path.parent() == Some(app.cwd.as_path()) {
        app.reload_dir();
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if let Some(idx) = app.listing.entries.iter().position(|e| e.name == name) {
            app.multi_selection.clear();
            app.selection = Some(idx);
            app.selection_anchor = Some(idx);
            app.ensure_selection_visible();
        }
    }
}

/// Copy text to the system clipboard: OSC 52 (works in Kitty) + the
/// desktop's clipboard tool.
fn copy_to_clipboard(text: &str) {
    let b64 = base64_encode(text.as_bytes());
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();

    crate::clipboard::write(None, text.as_bytes());
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

// ---------------------------------------------------------------------------
// File operations
// ---------------------------------------------------------------------------

fn start_rename(app: &mut App, idx: usize) {
    if app.refuse_read_only(&app.cwd.clone()) {
        return;
    }
    if let Some(entry) = app.listing.entries.get(idx) {
        app.rename_state = Some(RenameState::new(idx, &entry.name.clone(), entry.is_dir));
        app.selection = Some(idx);
    }
}

/// New Folder, New File or a paste on a phone: a file is written here
/// first, then uploaded.
fn create_on_phone(path: &Path, kind: &crate::events::PromptKind) -> std::io::Result<()> {
    use crate::events::PromptKind;
    let data: &[u8] = match kind {
        PromptKind::NewFolder => return crate::phone::mkdir(path).map_err(std::io::Error::other),
        PromptKind::NewFile => &[],
        PromptKind::Paste(data) => data,
    };
    let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let tmp = dir.join(format!("file-browser-tui-new-{}", std::process::id()));
    std::fs::write(&tmp, data)?;
    let r = crate::phone::upload_now(&tmp, path).map_err(std::io::Error::other);
    let _ = std::fs::remove_file(&tmp);
    r
}

pub fn rename_selection(app: &mut App) {
    if let Some(idx) = app.selection {
        start_rename(app, idx);
    }
}

pub fn trash_selection(app: &mut App) {
    let paths = selected_paths(app);
    // Phones have no trash: ask, as for deleting for good
    if paths.iter().any(|p| crate::phone::is_phone(p)) {
        confirm_delete(app, paths);
        return;
    }
    app.fileops.trash(paths);
    app.selection = None;
    app.multi_selection.clear();
}

/// Ask before deleting `paths` for good.
pub fn confirm_delete(app: &mut App, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let display_name = if paths.len() == 1 {
        paths[0].file_name().and_then(|n| n.to_str()).unwrap_or("this item").to_string()
    } else {
        format!("{} items", paths.len())
    };
    app.confirm_delete = Some(crate::events::ConfirmDeleteState { paths, display_name });
}

pub fn permanent_delete(app: &mut App) {
    if let Some(cd) = app.confirm_delete.take() {
        app.fileops.delete(cd.paths);
        app.selection = None;
        app.multi_selection.clear();
    }
}

/// Find an unused "New Folder"/"New File (2)" style name in dir.
fn unique_name(dir: &Path, base: &str) -> PathBuf {
    let candidate = dir.join(base);
    if !candidate.exists() {
        return candidate;
    }
    for n in 2.. {
        let candidate = dir.join(format!("{base} ({n})"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

/// Ask for the new folder's or file's name (created on confirming).
fn create_new(app: &mut App, is_dir: bool) {
    if app.refuse_read_only(&app.cwd.clone()) {
        return;
    }
    let base = if is_dir { "New Folder" } else { "New File" };
    let suggestion = unique_name(&app.cwd, base);
    let name = suggestion.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let kind = if is_dir { crate::events::PromptKind::NewFolder } else { crate::events::PromptKind::NewFile };
    let cwd = app.cwd.clone();
    open_name_prompt(app, kind, &cwd, name);
}

/// Compress the clicked item, or the whole selection it's part of, into an
/// archive beside it: named after the item, or after the folder for several.
fn compress(app: &mut App, target: MenuTarget, targz: bool) {
    let sources = action_paths(app, target);
    let Some(parent) = sources.first().and_then(|s| s.parent()).map(Path::to_path_buf) else { return; };
    if app.refuse_read_only(&parent) {
        return;
    }
    let names: Vec<std::ffi::OsString> = sources.iter()
        .filter(|s| s.parent() == Some(parent.as_path()))
        .filter_map(|s| s.file_name().map(|n| n.to_os_string()))
        .collect();
    let stem = match names.as_slice() {
        [] => return,
        [one] => one.to_string_lossy().into_owned(),
        _ => parent.file_name().map_or_else(|| "Archive".into(), |n| n.to_string_lossy().into_owned()),
    };
    let ext = if targz { "tar.gz" } else { "zip" };
    // A taken name gets its number before the extension
    let out = (1..).map(|n| parent.join(if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") }))
        .find(|p| p.symlink_metadata().is_err())
        .unwrap_or_else(|| parent.join(format!("{stem}.{ext}")));
    // After --, a name starting with - is a name
    let mut cmd = if targz {
        let mut c = Command::new("tar");
        c.arg("-czf").arg(&out).arg("-C").arg(&parent).arg("--");
        c
    } else {
        let mut c = Command::new("zip");
        c.current_dir(&parent).arg("-r").arg(&out).arg("--");
        c
    };
    crate::launch::detach(cmd.args(&names));
}

/// Copy or move the selection to the folder shown on the other side of a
/// split.
pub fn to_other_pane(app: &mut App, copy: bool) {
    let Some(dest) = app.other_pane_cwd() else {
        app.notify("Split the view (F3) to copy or move to the other side".into());
        return;
    };
    let paths = selected_paths(app);
    if paths.is_empty() || dest == app.cwd {
        return;
    }
    if copy {
        app.fileops.copy(paths, &dest);
    } else {
        app.fileops.move_to(paths, &dest);
    }
}

fn extract(app: &mut App, target: MenuTarget, own_folder: bool) {
    let archives: Vec<PathBuf> = action_paths(app, target).into_iter()
        .filter(|p| crate::archive::is_archive(p))
        .collect();
    for archive in archives {
        let name = archive.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        app.notify(format!("Extracting {name}\u{2026}"));
        let tx = app.job_tx.clone();
        std::thread::spawn(move || {
            let folder = own_folder.then(|| crate::archive::stem(&archive));
            let notice = match crate::archive::extract(&archive, folder.as_deref()) {
                Ok(made) => format!("Extracted {name} to {}", made.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()),
                Err(e) => format!("Couldn't extract {name}: {e}"),
            };
            let _ = tx.send(notice);
        });
    }
}

/// Whether the entry is a picture, by its detected type or else its name.
pub fn is_image(entry: &crate::fs::DirEntry) -> bool {
    !entry.is_dir && entry.mime_type.clone()
        .or_else(|| crate::mime::guess_by_name(&entry.path))
        .is_some_and(|m| m.starts_with("image/"))
}

fn set_wallpaper(app: &mut App, target: MenuTarget) {
    let MenuTarget::Entry(idx) = target else { return; };
    let Some(entry) = app.listing.entries.get(idx) else { return; };
    if !is_image(entry) {
        app.notify(format!("{} isn't a picture", entry.name));
        return;
    }
    let (path, name) = (entry.path.clone(), entry.name.clone());
    let tx = app.job_tx.clone();
    std::thread::spawn(move || {
        // Unpacked first when in an archive or on a phone
        let notice = match crate::vfs::materialize(&path) {
            Ok(path) => {
                let path = std::path::absolute(&path).unwrap_or(path);
                match crate::launch::run_own_session(&mut wallpaper_command(&path)) {
                    Ok(out) if out.status.success() => format!("Wallpaper set to {name}"),
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr);
                        let why = err.lines().rev().map(str::trim).find(|l| !l.is_empty())
                            .map_or_else(|| out.status.to_string(), str::to_string);
                        format!("Couldn't set the wallpaper: {why}")
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
                        "Couldn't set the wallpaper: `wallpaper` isn't installed".into(),
                    Err(e) => format!("Couldn't set the wallpaper: {e}"),
                }
            }
            Err(e) => format!("Couldn't unpack {name}: {e}"),
        };
        let _ = tx.send(notice);
    });
}

/// The wallpaper daemon's client showing `path` on every output. The path
/// is absolute, so it never reads as `-` (stdin) or a 0x colour.
fn wallpaper_command(path: &Path) -> Command {
    let mut cmd = Command::new("wallpaper");
    cmd.arg("img").arg(path);
    cmd
}

/// Open files with an app, unpacked first when in an archive or on a phone.
pub fn open_with(app: &mut App, desktop_app: &crate::apps::DesktopApp, paths: &[PathBuf]) {
    let paths: Result<Vec<PathBuf>, String> = paths.iter().map(|p| crate::vfs::materialize(p)).collect();
    match paths {
        Ok(paths) => crate::apps::launch(desktop_app, &paths, &terminal_bin(app)),
        Err(e) => app.notify(format!("Couldn't unpack: {e}")),
    }
}

fn terminal_command(app: &App) -> String {
    if !app.config.terminal_command.is_empty() {
        app.config.terminal_command.clone()
    } else {
        default_terminal()
    }
}

/// Terminal program for apps that need one (Terminal=true).
pub fn terminal_bin(app: &App) -> String {
    terminal_command(app).split_whitespace().next().unwrap_or(TERMINALS[0]).to_string()
}

fn open_terminal(app: &App, dir: &Path) {
    let cmd = terminal_command(app);
    let mut parts = cmd.split_whitespace();
    let Some(bin) = parts.next() else { return; };
    crate::launch::detach(Command::new(bin).args(parts).current_dir(dir));
}

// ---------------------------------------------------------------------------
// Places
// ---------------------------------------------------------------------------

fn add_to_places(app: &mut App) {
    let path = app.cwd.to_string_lossy().to_string();
    if app.places.iter().any(|p| p.path == path) {
        return;
    }
    let name = app.cwd.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "/".into());
    app.places.push(PlaceEntry { name: name.clone(), path: path.clone(), icon: None });
    app.config.places.push(PlaceConfig { name, path, icon: None });
    let _ = app.config.save();
}

fn remove_place(app: &mut App, idx: usize) {
    if idx < app.places.len() {
        let removed = app.places.remove(idx);
        app.config.places.retain(|p| p.path != removed.path);
        let _ = app.config.save();
    }
}

// ---------------------------------------------------------------------------
// Custom config-defined entries
// ---------------------------------------------------------------------------

fn run_custom(app: &App, idx: usize, target: MenuTarget) {
    let Some(entry) = app.config.context_menu.custom.get(idx) else { return; };
    let Some(path) = target_path(app, target) else { return; };
    let dir = if path.is_dir() { path.clone() } else {
        path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| app.cwd.clone())
    };

    let cmd = entry.command
        .replace("%f", &shell_quote(&path.to_string_lossy()))
        .replace("%d", &shell_quote(&dir.to_string_lossy()));

    crate::launch::detach(Command::new("sh").args(["-c", &cmd]).current_dir(&dir));
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_command_shows_the_picture() {
        let cmd = wallpaper_command(Path::new("/home/me/Pictures/-dark 0x1.avif"));
        assert_eq!(cmd.get_program(), "wallpaper");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["img", "/home/me/Pictures/-dark 0x1.avif"]);
    }

    #[test]
    fn only_pictures_are_images() {
        let entry = |name: &str, mime: Option<&str>, is_dir: bool| crate::fs::DirEntry {
            path: PathBuf::from("/tmp").join(name),
            name: name.into(),
            is_dir,
            size: None,
            modified: None,
            created: None,
            accessed: None,
            mime_type: mime.map(str::to_string),
            is_symlink: false,
            depth: 0,
        };
        assert!(is_image(&entry("a.avif", Some("image/avif"), false)));
        assert!(is_image(&entry("b", Some("image/png"), false)));
        assert!(!is_image(&entry("c.png", Some("text/plain"), false)));
        assert!(!is_image(&entry("d.jpg", Some("inode/directory"), true)));
        assert!(!is_image(&entry("e.txt", Some("text/plain"), false)));
    }

    #[test]
    fn terminal_windows_get_their_options() {
        let line = |terminal: &str| {
            let cmd = terminal_window(terminal, "app", "Open a file", Some(Path::new("/tmp")));
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            (cmd.get_program().to_string_lossy().into_owned(), args)
        };
        let (bin, args) = line("terminal");
        assert_eq!(bin, "terminal");
        assert_eq!(args[..2], ["--app-id", "app"]);
        assert_eq!(args[args.len() - 5..], ["-T", "Open a file", "-d", "/tmp", "-e"]);
        let (_, args) = line("/usr/bin/kitty");
        assert_eq!(args[0], "--app-id=app");
        assert_eq!(args[args.len() - 2..], ["--title=Open a file", "--directory=/tmp"]);
        assert_eq!(line("foot -F").1[..2], ["-F", "--app-id=app"]);
        assert_eq!(line("something-else"), ("something-else".into(), vec!["-e".to_string()]));
    }
}
