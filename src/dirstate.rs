use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::{SortField, ViewMode};

/// Per-directory view settings, persisted across sessions.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DirState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<ViewMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_size_idx: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_field: Option<SortField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_ascending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folders_first: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<bool>,
    /// Show in Groups in Icons view (Details has its own, `groups`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_groups: Option<bool>,
}

#[derive(Debug, Default)]
pub struct DirStates {
    map: HashMap<String, DirState>,
    /// Folders whose state this window changed.
    changed: std::collections::HashSet<String>,
    /// Set when the on-disk file failed to parse, so we never overwrite it.
    pub load_error: Option<String>,
}

impl DirStates {
    pub fn load() -> Self {
        let path = state_path();
        let Ok(text) = std::fs::read_to_string(&path) else { return Self::default(); };
        match toml::from_str(&text) {
            Ok(map) => Self { map, changed: Default::default(), load_error: None },
            Err(e) => {
                tracing::error!("dirstate {}: {e}", path.display());
                Self { map: HashMap::new(), changed: Default::default(), load_error: Some(format!("{}: {e}", path.display())) }
            }
        }
    }

    pub fn save(&mut self) {
        if self.load_error.is_some() || self.changed.is_empty() {
            return;
        }
        self.save_to(&state_path());
    }

    /// Other windows save here too: what's on disk is kept, with only the
    /// folders this window changed written over it (each window used to
    /// write all it knew, undoing the others' changes). Written beside the
    /// file and renamed, so it's never left half-written.
    fn save_to(&mut self, path: &Path) {
        let on_disk = std::fs::read_to_string(path).ok()
            .and_then(|text| toml::from_str::<HashMap<String, DirState>>(&text).ok());
        if let Some(mut disk) = on_disk {
            for key in &self.changed {
                if let Some(state) = self.map.get(key) {
                    disk.insert(key.clone(), state.clone());
                }
            }
            self.map = disk;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(text) = toml::to_string_pretty(&self.map) else { return; };
        let mut part = path.as_os_str().to_owned();
        part.push(format!(".{}.part", std::process::id()));
        if std::fs::write(&part, text).and_then(|_| std::fs::rename(&part, path)).is_err() {
            let _ = std::fs::remove_file(&part);
        }
    }

    pub fn get(&self, dir: &Path) -> Option<&DirState> {
        self.map.get(dir.to_string_lossy().as_ref())
    }

    /// Modify the saved state for `dir` and persist it.
    pub fn update(&mut self, dir: &Path, f: impl FnOnce(&mut DirState)) {
        let key = dir.to_string_lossy().to_string();
        f(self.map.entry(key.clone()).or_default());
        self.changed.insert(key);
        self.save();
    }
}

fn state_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("file-browser-tui/dirstate.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_keep_each_others_changes() {
        let path = std::env::temp_dir().join(format!("fbt-dirstate-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut a, mut b) = (DirStates::default(), DirStates::default());
        let set = |s: &mut DirStates, dir: &str, hidden: bool| {
            s.map.entry(dir.into()).or_default().show_hidden = Some(hidden);
            s.changed.insert(dir.into());
            s.save_to(&path);
        };
        set(&mut a, "/a", true);
        set(&mut b, "/b", true);
        set(&mut a, "/c", false);
        let on_disk: HashMap<String, DirState> = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk.len(), 3);
        assert_eq!(a.map.get("/b").and_then(|s| s.show_hidden), Some(true));
        let _ = std::fs::remove_file(&path);
    }
}
