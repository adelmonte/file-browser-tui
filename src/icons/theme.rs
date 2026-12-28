//! Freedesktop icon theme lookup: the user's theme (from kdeglobals), its
//! Inherits chain, then hicolor. Each theme's index.theme is read once an
//! icon isn't in the themes before it; each icon name is looked up on
//! demand (a few stats) and cached, since listing every icon in large
//! themes takes half a second.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, RwLock},
};

/// One icon directory of a theme.
struct IconDir {
    path: PathBuf,
    /// index.theme's Context (Places, Apps, ...), lowercased.
    context: String,
}

/// Themes not read yet, in inheritance order, and every theme seen.
struct Unread {
    queue: Vec<String>,
    seen: HashSet<String>,
}

/// The icon directories (existing ones, all base dirs) of the `i`th theme
/// in inheritance order, best first: big rasters and vectors win. Themes
/// are read as they're reached: most icons are in the first, and checking
/// the hundreds of directories of the others is slow from a cold disk.
fn level(i: usize) -> Option<Arc<Vec<IconDir>>> {
    static READ: RwLock<Vec<Arc<Vec<IconDir>>>> = RwLock::new(Vec::new());
    static UNREAD: LazyLock<Mutex<Unread>> = LazyLock::new(|| {
        Mutex::new(Unread { queue: vec![user_theme()], seen: HashSet::new() })
    });
    let read = || READ.read().unwrap().get(i).cloned();
    if let Some(dirs) = read() {
        return Some(dirs);
    }
    // Its own lock, so icons in the themes already read don't wait for this
    let mut unread = UNREAD.lock().unwrap();
    loop {
        if let Some(dirs) = read() {
            return Some(dirs);
        }
        let dirs = read_next(&mut unread)?;
        READ.write().unwrap().push(Arc::new(dirs));
    }
}

/// Every theme's icon directories (see `level`).
fn levels() -> impl Iterator<Item = Arc<Vec<IconDir>>> {
    (0..).map_while(level)
}

/// An icon name the theme (or a theme it inherits) has.
pub struct Listed {
    pub name: String,
    /// The file it resolves to, as `lookup` would find it.
    pub path: PathBuf,
    pub context: String,
}

/// Every icon name in the theme chain, each with the file it resolves to.
/// Lists every directory, which takes a while on big themes: run it off
/// the UI thread.
pub fn list_all() -> Vec<Listed> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dirs in levels() {
        for dir in dirs.iter() {
            let Ok(rd) = std::fs::read_dir(&dir.path) else { continue; };
            for entry in rd.flatten() {
                let file = entry.file_name();
                let Some((name, ext)) = file.to_str().and_then(|f| f.rsplit_once('.')) else { continue; };
                if !matches!(ext, "png" | "svg" | "svgz" | "xpm") || !seen.insert(name.to_string()) {
                    continue;
                }
                out.push(Listed { name: name.to_string(), path: entry.path(), context: dir.context.clone() });
            }
        }
    }
    out
}

/// Read the first theme in the background so the first lookup doesn't wait.
pub fn prewarm() {
    std::thread::spawn(|| { level(0); });
}

/// Icon file for a theme icon name (or a path, absolute or from ~/), as
/// (path, is_svg).
pub fn lookup(name: &str) -> Option<(PathBuf, bool)> {
    static CACHE: Mutex<Option<HashMap<String, Option<PathBuf>>>> = Mutex::new(None);
    let path = if name.starts_with('/') || name.starts_with("~/") {
        let p = match name.strip_prefix("~/") {
            Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
            None => PathBuf::from(name),
        };
        p.exists().then_some(p)?
    } else {
        if let Some(hit) = CACHE.lock().unwrap().get_or_insert_with(HashMap::new).get(name) {
            return hit.clone().map(with_kind);
        }
        let found = find(name);
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(name.to_string(), found.clone());
        found?
    };
    Some(with_kind(path))
}

fn with_kind(path: PathBuf) -> (PathBuf, bool) {
    let is_svg = path.extension().is_some_and(|e| e == "svg" || e == "svgz");
    (path, is_svg)
}

fn find(name: &str) -> Option<PathBuf> {
    for dirs in levels() {
        for dir in dirs.iter() {
            for ext in ["png", "svg", "svgz", "xpm"] {
                let p = dir.path.join(format!("{name}.{ext}"));
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn base_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(d) = dirs::data_dir() { out.push(d.join("icons")); }
    if let Some(h) = dirs::home_dir() { out.push(h.join(".icons")); }
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    out.extend(system.split(':').filter(|s| !s.is_empty()).map(|d| Path::new(d).join("icons")));
    out
}

/// `icon_theme` from the config: used instead of the desktop's theme.
static OVERRIDE: OnceLock<String> = OnceLock::new();

/// Use this icon theme rather than the desktop's (empty: the desktop's).
/// Must be called before the first lookup.
pub fn set_theme(name: &str) {
    if !name.trim().is_empty() {
        let _ = OVERRIDE.set(name.trim().to_string());
    }
}

/// The theme icons come from (see `user_theme`).
pub fn theme_name() -> String {
    user_theme()
}

/// The icon theme to use: the config's, then the desktop's (KDE's
/// kdeglobals, GTK's settings.ini, GNOME's gsettings), then the first of
/// a few common themes that's installed, else hicolor.
fn user_theme() -> String {
    if let Some(name) = OVERRIDE.get() {
        return name.clone();
    }
    let config = dirs::config_dir().unwrap_or_default();
    let ini_value = |file: &str, section: &str, key: &str| -> Option<String> {
        let text = std::fs::read_to_string(config.join(file)).ok()?;
        let mut in_section = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                in_section = line == section;
            } else if in_section
                && let Some((k, v)) = line.split_once('=')
                && k.trim() == key
            {
                return Some(v.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty());
            }
        }
        None
    };
    let gsettings = || -> Option<String> {
        let out = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "icon-theme"])
            .stderr(std::process::Stdio::null())
            .output().ok()?;
        let v = String::from_utf8_lossy(&out.stdout).trim().trim_matches('\'').to_string();
        (out.status.success() && !v.is_empty()).then_some(v)
    };
    let kde = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_uppercase().contains("KDE"));
    let gtk = || ini_value("gtk-4.0/settings.ini", "[Settings]", "gtk-icon-theme-name")
        .or_else(|| ini_value("gtk-3.0/settings.ini", "[Settings]", "gtk-icon-theme-name"));
    let kdeglobals = || ini_value("kdeglobals", "[Icons]", "Theme");
    let found = if kde { kdeglobals().or_else(gtk) } else { gtk().or_else(kdeglobals) }
        .or_else(gsettings);
    let installed = |name: &str| base_dirs().iter().any(|d| d.join(name).join("index.theme").exists());
    found.filter(|t| installed(t))
        .or_else(|| ["breeze", "Papirus", "Adwaita"].into_iter().find(|t| installed(t)).map(str::to_string))
        .unwrap_or_else(|| "hicolor".into())
}

/// index.theme sections: directory -> (Size, Scale), plus Inherits.
/// A theme's icon directories with their preference score and context,
/// and its parents.
type ThemeIndex = (Vec<(String, u32, String)>, Vec<String>);

fn read_index(theme_dir: &Path) -> Option<ThemeIndex> {
    let text = std::fs::read_to_string(theme_dir.join("index.theme")).ok()?;
    let mut inherits = Vec::new();
    let mut dirs: Vec<(String, u32, String)> = Vec::new();
    let mut section = String::new();
    let (mut size, mut scale, mut scalable, mut context) = (0u32, 1u32, false, String::new());
    let flush = |section: &str, size: u32, scale: u32, scalable: bool, context: &str, dirs: &mut Vec<(String, u32, String)>| {
        if !section.is_empty() && section != "Icon Theme" {
            // Prefer the biggest raster, but a vector over anything smaller
            // than 256px (a theme's 256px PNGs are its hand-tuned art)
            let score = if scalable { 255 } else { size * scale };
            dirs.push((section.to_string(), score, context.to_lowercase()));
        }
    };
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            flush(&section, size, scale, scalable, &context, &mut dirs);
            section = name.to_string();
            (size, scale, scalable) = (0, 1, false);
            context.clear();
        } else if let Some((k, v)) = line.split_once('=') {
            match (section.as_str(), k.trim()) {
                ("Icon Theme", "Inherits") => inherits = v.split(',').map(|s| s.trim().to_string()).collect(),
                (_, "Size") => size = v.trim().parse().unwrap_or(0),
                (_, "Scale") => scale = v.trim().parse().unwrap_or(1),
                (_, "Type") => scalable = v.trim() == "Scalable",
                (_, "Context") => context = v.trim().to_string(),
                _ => {}
            }
        }
    }
    flush(&section, size, scale, scalable, &context, &mut dirs);
    Some((dirs, inherits))
}

/// Read the next theme's icon directories; `None` after the last.
fn read_next(unread: &mut Unread) -> Option<Vec<IconDir>> {
    let theme = loop {
        let theme = if !unread.queue.is_empty() {
            unread.queue.remove(0)
        } else if !unread.seen.contains("hicolor") {
            "hicolor".to_string()
        } else {
            return None;
        };
        if unread.seen.insert(theme.clone()) {
            break theme;
        }
    };
    let mut inherits = Vec::new();
    let mut dirs: Vec<(IconDir, u32)> = Vec::new();
    for base in base_dirs() {
        let theme_dir = base.join(&theme);
        let Some((sub, inh)) = read_index(&theme_dir) else { continue; };
        if inherits.is_empty() { inherits = inh; }
        // An index can list hundreds of directories that aren't there:
        // don't check inside those whose top one is missing
        let present: HashSet<_> = std::fs::read_dir(&theme_dir).into_iter()
            .flatten().flatten().map(|e| e.file_name()).collect();
        dirs.extend(sub.into_iter()
            .filter(|(d, _, _)| Path::new(d).iter().next().is_some_and(|top| present.contains(top)))
            .map(|(d, score, context)| (IconDir { path: theme_dir.join(d), context }, score))
            .filter(|(d, _)| d.path.is_dir()));
    }
    // Stable: equal scores keep base-dir order (user dirs first)
    dirs.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    unread.queue.extend(inherits.into_iter().filter(|t| !unread.seen.contains(t)));
    Some(dirs.into_iter().map(|(d, _)| d).collect())
}
