use std::{collections::HashMap, path::PathBuf, sync::mpsc};

use ratatui::layout::{Rect, Size};
use ratatui_image::picker::Picker;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumIter};

use crate::{
    config::Config,
    dirstate::DirStates,
    events::{ClickTracker, Clipboard, ConfirmDeleteState, DragState, RenameState, SidebarTarget},
    fs::{DirEntry, DirListing, mounts::DeviceEntry, mounts::MountEvent, watcher::DirEvent},
    icons::IconCache,
    places::PlaceEntry,
    thumbs::ThumbCache,
    ui::menu::{MenuState, MenuTarget},
    ui::properties::PropertiesState,
    search::{SearchState, SearchUpdate},
    user_actions::{ActionGroup, KdeConnectDevice},
};

// ---------------------------------------------------------------------------
// Enums shared between app, config, and fs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, EnumIter, Display)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    #[default]
    Icons,
    Compact,
    Details,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, EnumIter, Display)]
#[serde(rename_all = "lowercase")]
pub enum SortField {
    #[default]
    Name,
    Size,
    Modified,
    Created,
    Accessed,
    Type,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortState {
    pub field: SortField,
    pub ascending: bool,
}

impl Default for SortState {
    fn default() -> Self {
        Self { field: SortField::Name, ascending: true }
    }
}

// ---------------------------------------------------------------------------
// Grid layout constants
// ---------------------------------------------------------------------------

/// Topbar height in rows (1 padding + 1 content + 1 padding).
pub const TOPBAR_H: u16 = 3;

/// Icon zoom levels, as icon height in terminal rows: one-row steps at
/// small and medium sizes, wider jumps at the top end.
pub const ICON_LEVELS: [u16; 20] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 18, 20, 22, 24, 27];
pub const DEFAULT_ICON_LEVEL: usize = 3;

/// Terminal rows a group header takes in Icons view (label, then a line;
/// one more above it after the first group).
pub const GROUP_HEADER_H: u16 = 2;

/// A horizontal band of the Icons view: a group header or a row of items
/// (entries `start..end`), `y` terminal rows from the top of the content.
#[derive(Debug, Clone, PartialEq)]
pub struct IconBand {
    pub y: usize,
    pub h: u16,
    pub start: usize,
    pub end: usize,
    /// The group's label, for a header.
    pub header: Option<String>,
}

static LAYOUT: std::sync::OnceLock<crate::config::LayoutConfig> = std::sync::OnceLock::new();

/// The config's `[layout]`, set once at startup.
pub fn layout() -> crate::config::LayoutConfig {
    LAYOUT.get().copied().unwrap_or_default()
}

/// Grid geometry for a zoom level: (cell_w, cell_h, icon_rows, img_w).
/// The image is square in pixels, so its width in columns follows the font's
/// aspect; the cell adds a small margin for labels so neighbours sit close
/// together, Dolphin-style. Two label rows sit below the icon.
pub fn icon_dims(level: usize, font: ratatui_image::FontSize) -> (u16, u16, u16, u16) {
    let rows = ICON_LEVELS[level.min(ICON_LEVELS.len() - 1)];
    let (fw, fh) = (font.width.max(1) as f32, font.height.max(1) as f32);
    // Only as wide as the image actually drawn (see icons::GRID_FIT), or
    // every cell carries invisible width
    let img_w = ((rows as f32 * fh / fw * crate::icons::GRID_FIT.max_h).round() as u16).max(2);
    let layout = layout();
    let cell_w = (img_w + layout.icon_spacing).max(8);
    let icon_rows = rows;
    (cell_w, icon_rows + layout.icon_label_lines, icon_rows, img_w)
}

// ---------------------------------------------------------------------------
// Tabs and split view
// ---------------------------------------------------------------------------

/// Declares `ViewState`, the state a folder view (a tab, or one side of a
/// split) keeps of its own, and `App::swap_view` exchanging it with the
/// active view's. The app's own fields are always the active view, so
/// everything else works on it unchanged; other views wait in `tabs`.
macro_rules! per_view {
    ($($field:ident: $ty:ty),* $(,)?) => {
        pub struct ViewState {
            $(pub $field: $ty,)*
            /// The folder's mtime when this view was last active, to see on
            /// return whether its listing went stale.
            seen_mtime: Option<std::time::SystemTime>,
            /// Not loaded yet (opened in the background).
            fresh: bool,
        }

        impl App {
            fn swap_view(&mut self, v: &mut ViewState) {
                $(std::mem::swap(&mut self.$field, &mut v.$field);)*
            }
        }
    };
}

per_view! {
    cwd: PathBuf,
    history_back: Vec<PathBuf>,
    history_forward: Vec<PathBuf>,
    left_selection: HashMap<PathBuf, PathBuf>,
    listing: DirListing,
    selection: Option<usize>,
    scroll_offset: usize,
    scroll_pos: f32,
    scroll_target: f32,
    scroll_tick: std::time::Instant,
    scroll_sub: u16,
    scroll_seen: usize,
    free_space: Option<u64>,
    view_mode: ViewMode,
    sort: SortState,
    show_hidden: bool,
    folders_first: bool,
    show_groups: bool,
    details_rows: Vec<crate::ui::groups::DRow>,
    scrollbar: Option<crate::ui::scrollbar::Geom>,
    item_rects: Vec<(usize, Rect)>,
    icon_size_idx: usize,
    img_w: u16,
    cell_w: u16,
    grid_pitch: u16,
    cell_h: u16,
    icon_rows: u16,
    search: Option<SearchState>,
    details_headers: Vec<(Rect, SortField)>,
    multi_selection: std::collections::HashSet<usize>,
    expanded: std::collections::HashSet<PathBuf>,
    dir_counts: HashMap<PathBuf, (Option<usize>, u64)>,
    selection_anchor: Option<usize>,
    grid_cols: u16,
    icon_bands: Vec<IconBand>,
    icon_layout_key: (u16, u16, bool, SortField, u64),
    details_key: (u64, SortField, bool),
    listing_gen: u64,
    icon_groups: bool,
    grid_area: Rect,
    main_area: Rect,
    reveal_selection: bool,
}

/// A tab: one view, or two side by side (split). `active` is the pane
/// keyboard and menus act on; its slot is empty while it's the app's own
/// state.
pub struct Tab {
    pub panes: Vec<Option<ViewState>>,
    pub active: usize,
}

fn dir_mtime(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Image identity rendered in a cell this frame: (rect, bg variant, dimmed).
pub type FrameImage = (Rect, Option<(u8, u8, u8)>, bool);

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

/// Rubber band: anchor cell, current cell, and the selection it adds to
/// (Ctrl held).
/// A folder's item to warm up: path, is a folder, guessed mime type.
type PrefetchItem = (PathBuf, bool, Option<String>);

pub type Band = ((u16, u16), (u16, u16), std::collections::HashSet<usize>);

pub struct App {
    // Navigation
    pub cwd: PathBuf,
    pub history_back: Vec<PathBuf>,
    pub history_forward: Vec<PathBuf>,
    /// The item selected in each folder when it was left, re-selected on
    /// coming back.
    pub left_selection: HashMap<PathBuf, PathBuf>,

    // Directory contents
    pub listing: DirListing,
    pub selection: Option<usize>,
    pub scroll_offset: usize,
    /// Icons view smooth scrolling, in terminal rows: `scroll_pos` eases
    /// toward `scroll_target`; `scroll_offset`/`scroll_sub` (grid row and
    /// rows into it) are derived from it each frame.
    pub scroll_pos: f32,
    pub scroll_target: f32,
    /// When the scroll animation last advanced (it runs on elapsed time).
    scroll_tick: std::time::Instant,
    pub scroll_sub: u16,
    /// `scroll_offset` as last derived; a different value means it was set
    /// directly (new folder, view change) and the animation jumps there.
    scroll_seen: usize,
    /// Bytes available on the cwd's filesystem, refreshed on reload.
    pub free_space: Option<u64>,

    // View settings
    pub view_mode: ViewMode,
    pub sort: SortState,
    pub show_hidden: bool,
    pub folders_first: bool,
    /// Details view groups (per folder).
    pub show_groups: bool,
    /// Details lines (headers and entries) as last laid out.
    pub details_rows: Vec<crate::ui::groups::DRow>,
    pub scrollbar: Option<crate::ui::scrollbar::Geom>,
    pub scrollbar_dragging: bool,
    /// Where each visible entry was drawn this frame (for rubber-band selection).
    pub item_rects: Vec<(usize, Rect)>,
    /// Rubber-band selection in progress.
    pub band: Option<Band>,

    // Icon zoom (index into ICON_LEVELS) and the grid geometry it implies
    pub icon_size_idx: usize,
    pub img_w: u16,
    pub cell_w: u16,
    /// Rendered column pitch: cell_w plus the leftover width spread evenly
    /// between columns, as Dolphin does.
    pub grid_pitch: u16,
    pub cell_h: u16,
    pub icon_rows: u16,

    // Image rendering
    pub picker: Picker,
    pub icon_cache: IconCache,
    pub thumb_cache: ThumbCache,
    pub previews: crate::thumbs::Previews,

    // Background event channels
    pub dir_event_rx: mpsc::Receiver<DirEvent>,
    pub mount_event_rx: mpsc::Receiver<MountEvent>,
    kdeconnect_rx: mpsc::Receiver<Vec<KdeConnectDevice>>,
    phone_rx: mpsc::Receiver<Vec<crate::phone::PhoneInfo>>,
    /// Drives and mounts, as the mount watcher last sent them (`devices`
    /// is these and the phones).
    drives: Vec<DeviceEntry>,
    phones: Vec<crate::phone::PhoneInfo>,

    /// Active search (results replace the listing while it has a query).
    pub search: Option<SearchState>,

    // Context menu extensions (reloaded each time a context menu opens)
    pub user_actions: Vec<ActionGroup>,
    /// Apps for the right-clicked item: the default first (Open With).
    pub open_with: Vec<crate::apps::DesktopApp>,
    pub kdeconnect_devices: Vec<KdeConnectDevice>,
    /// Mount points of phones opened from the sidebar, by device id.
    pub kdeconnect_mounts: HashMap<String, PathBuf>,
    kdeconnect_mount_rx: Option<mpsc::Receiver<(String, Result<PathBuf, String>)>>,
    /// A message shown in the status bar until it expires.
    pub notice: Option<(String, std::time::Instant)>,
    /// Finished operations that can be undone, newest last: a label for
    /// the menu, and the steps.
    pub undo_stack: Vec<(String, Vec<crate::fileops::Undo>)>,
    /// Open tabs (always at least one) and which is shown.
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// This frame's pane areas in the active tab (one, or two when split).
    pub pane_rects: Vec<Rect>,
    /// This frame's tab bar: each tab's area and its close button.
    pub tab_rects: Vec<(usize, Rect, Rect)>,
    /// The inactive pane's thumbnail wishes, planned along with the
    /// active one's (see `queue_visible_icons`).
    other_thumb_jobs: Vec<(PathBuf, String, crate::thumbs::Priority)>,
    collecting_thumb_jobs: bool,
    /// Theme icons for the sidebar (separate keys from the file grid).
    pub sidebar_icons: IconCache,
    /// Icons in the folder icon chooser, drawn bigger than the sidebar's.
    pub picker_icons: IconCache,
    pub place_drag: Option<crate::events::PlaceDrag>,
    /// Details column headers and the sort field each sets.
    pub details_headers: Vec<(Rect, SortField)>,
    /// Last mouse position, for hover highlights.
    pub mouse_pos: Option<(u16, u16)>,

    // Sidebar
    pub places: Vec<PlaceEntry>,
    pub devices: Vec<DeviceEntry>,
    /// Eject buttons drawn this frame: (rect, index into `devices`).
    pub eject_rects: Vec<(Rect, usize)>,
    unmount_tx: mpsc::Sender<(String, Result<(), String>)>,
    /// Background jobs (extracting, ...) report here with a notice to show.
    pub job_tx: mpsc::Sender<String>,
    /// Drives mounted (or not) in the background: device, where it went.
    mounted_tx: mpsc::Sender<(String, Result<PathBuf, String>)>,
    mounted_rx: mpsc::Receiver<(String, Result<PathBuf, String>)>,
    pub unlock_prompt: Option<crate::events::UnlockPrompt>,
    /// Picking files for another program (`--pick`).
    pub pick: Option<crate::pick::Picking>,
    job_rx: mpsc::Receiver<String>,
    unmount_rx: mpsc::Receiver<(String, Result<(), String>)>,
    pub sidebar_w: u16,
    pub sidebar_dragging: bool,
    /// Row → target map built during sidebar render (index = row in inner area).
    pub sidebar_rows: Vec<Option<SidebarTarget>>,
    pub sidebar_area: Rect,

    // Overlay / interaction state
    pub menu: Option<MenuState>,
    pub dnd: crate::dnd::Dnd,
    pub properties: Option<PropertiesState>,
    pub app_picker: Option<crate::ui::app_picker::AppPicker>,
    pub rename_state: Option<RenameState>,
    pub drag_state: DragState,
    pub click_tracker: ClickTracker,
    pub show_help: bool,
    pub help_scroll: u16,
    pub clipboard: Option<Clipboard>,
    pub confirm_delete: Option<ConfirmDeleteState>,
    pub name_prompt: Option<crate::events::NamePrompt>,
    pub conflict_prompt: Option<crate::events::ConflictPrompt>,
    /// The conflict dialog's buttons, as drawn: (rect, what it does).
    pub conflict_buttons: Vec<(Rect, crate::events::ConflictButton)>,
    /// The open name prompt's Create and Cancel buttons.
    pub prompt_buttons: Option<(Rect, Rect)>,

    // Multi-selection
    pub multi_selection: std::collections::HashSet<usize>,
    /// Folders expanded in place in the Details view.
    pub expanded: std::collections::HashSet<PathBuf>,
    /// Item counts shown as folder sizes in Details (None = unreadable).
    pub dir_counts: HashMap<PathBuf, (Option<usize>, u64)>,
    pub selection_anchor: Option<usize>,

    // Path bar editing
    pub path_bar_editing: bool,
    pub path_bar_input: String,
    pub path_bar_cursor: usize,
    /// The whole path is selected (as it opens, or after Ctrl+A): typing
    /// replaces it, Ctrl+C copies it, arrows drop the selection.
    pub path_bar_all: bool,
    /// Column where the path text starts, for clicks that place the cursor.
    pub path_field_x: u16,
    pub path_completions: Vec<PathBuf>,
    pub path_completion_sel: Option<usize>,
    /// Actual rendered completion dropdown rect (for hit-testing).
    pub completions_rect: Rect,

    // Topbar button rects (set during render, used for hit-testing)
    pub topbar_back_rect: Rect,
    pub topbar_fwd_rect: Rect,
    pub topbar_up_rect: Rect,
    pub topbar_view_rect: Rect,
    pub topbar_sort_rect: Rect,
    pub topbar_search_rect: Rect,
    /// Breadcrumb hit areas and the folder each opens.
    pub topbar_crumbs: Vec<(Rect, PathBuf)>,
    pub topbar_path_rect: Rect,

    // Cached layout (updated on each render)
    pub grid_cols: u16,
    /// Icons view layout, from the last frame (see `layout_icons`).
    pub icon_bands: Vec<IconBand>,
    /// What `icon_bands` was laid out for: (columns, cell height, grouped,
    /// sort field, listing generation).
    icon_layout_key: (u16, u16, bool, SortField, u64),
    /// What `details_rows` was laid out for: (listing generation, sort
    /// field, grouped).
    details_key: (u64, SortField, bool),
    /// Bumped whenever the listing is replaced.
    listing_gen: u64,
    /// Folder changes are relisted on a thread: a network folder being
    /// copied into can take seconds to list. Results come back here.
    relist_tx: mpsc::Sender<Relisted>,
    relist_rx: mpsc::Receiver<Relisted>,
    /// A relisting is running; `relist_again` when more changes came meanwhile.
    relisting: bool,
    relist_again: bool,
    /// When the last relisting started: a folder changing all the time (a
    /// download, an archive unpacking into it) is listed a few times a
    /// second, not back to back.
    last_relist: std::time::Instant,
    /// Show in Groups for the Icons view (`show_groups` is Details').
    pub icon_groups: bool,
    pub grid_area: Rect,
    pub main_area: Rect,
    /// The folder opened with something selected (the folder just left,
    /// a file to show): the next frame scrolls to it once it's laid out.
    reveal_selection: bool,

    // Track last terminal size for resize detection
    pub last_terminal_size: Size,

    // Track which path the dir watcher is currently watching
    pub watched_path: PathBuf,

    // Config & per-dir persistence
    pub config: Config,
    pub keymap: crate::keys::Keymap,
    pub fileops: crate::fileops::FileOps,
    /// Quit was pressed while a file operation ran; a second press quits.
    pub quit_armed: Option<std::time::Instant>,
    /// The status bar's cancel button while a file operation runs.
    pub cancel_rect: Option<Rect>,
    /// Folders on screen whose contents' icons are being warmed up (so
    /// opening them shows icons at once), and at what icon size.
    prefetched: std::collections::HashSet<PathBuf>,
    /// Previewable files in folders that were on screen, by folder: their
    /// thumbnails are made ahead for the disk cache.
    thumb_depth: HashMap<PathBuf, Vec<(PathBuf, String)>>,
    prefetched_px: u32,
    prefetch_tx: mpsc::Sender<(PathBuf, bool)>,
    /// Details view folder item counts, read in the background: (folder,
    /// with hidden files, generation) out, the count back.
    count_tx: mpsc::Sender<(PathBuf, bool, u64)>,
    count_rx: mpsc::Receiver<(PathBuf, bool, u64, Option<usize>)>,
    /// Counts older than this are shown but read again (bumped on reload).
    pub count_gen: u64,
    /// Generation last asked for, per folder, so each is asked once.
    pub count_asked: HashMap<PathBuf, u64>,
    prefetch_rx: mpsc::Receiver<Vec<PrefetchItem>>,
    pub dirstates: DirStates,

    // Kitty graphics bookkeeping
    /// Image uploads lifted out of placeholder cells, written before the frame.
    pub kitty_transmits: Vec<String>,
    /// Raw output written after ratatui flushes a frame (Kitty multicell
    /// text, which ratatui can't express).
    pub post_draw: Vec<String>,
    /// Kitty sized text wanted this frame, with the cells it covers: written
    /// after the frame only if new, and only where nothing was drawn over it.
    pub post_text: Vec<(Rect, String)>,
    /// Kitty image ids sent for each item's icon or thumbnail, freed when
    /// it leaves the screen.
    pub kitty_ids: HashMap<PathBuf, Vec<u32>>,
    /// Bytes sent to kitty for each item's images.
    pub kitty_bytes: HashMap<PathBuf, usize>,
    /// Items off screen whose images kitty still holds, oldest first: back
    /// on screen (scrolled back, the folder reopened) they cost nothing.
    kitty_parked: std::collections::VecDeque<PathBuf>,
    /// Ids to free after this frame.
    pub kitty_free: Vec<u32>,
    /// The mount watcher's first device list has arrived.
    pub devices_ready: bool,
    /// What `post_text` put on screen last frame (still there, as ratatui
    /// leaves those cells alone); cleared when the screen is.
    pub post_text_shown: std::collections::HashSet<(Rect, String)>,
    /// Field backgrounds drawn under the text (see ui::underlay), by slot.
    pub underlays: HashMap<u32, crate::ui::underlay::Placed>,
    pub underlays_seen: std::collections::HashSet<u32>,
    /// Underlay slots currently shown under their alternate image id.
    pub underlays_alt: std::collections::HashSet<u32>,
    /// Sidebar icons placed directly (at a cell, not as placeholder text),
    /// by their cell: the icon, its area and its image id.
    pub sidebar_placed: HashMap<(u16, u16), (PathBuf, Rect, u32)>,
    pub sidebar_placed_seen: std::collections::HashSet<(u16, u16)>,
    pub sidebar_next_id: u32,
    /// Rubber band on Kitty: pixel size its pieces were uploaded for, and
    /// where it's shown.
    pub band_uploaded: Option<(u32, u32)>,
    pub band_shown: Option<Rect>,
    /// The encoded band upload for a size, reused by later drags.
    pub band_upload: Option<((u32, u32), String)>,
    /// Images rendered this frame, keyed by path.
    pub frame_images: HashMap<PathBuf, FrameImage>,
    prev_frame_images: HashMap<PathBuf, FrameImage>,
    /// Request a bulk placement wipe after the next draw.
    pub kitty_delete_all: bool,
    /// Images sent this frame, and their bytes (for the frame log).
    pub frame_sent: (usize, usize),
    /// Where the open menu goes this frame, for layers drawn before it.
    pub menu_cover: Vec<Rect>,
    /// Until then, icons still loading show nothing rather than a glyph
    /// that would flash for a few frames.
    pub icons_grace_until: std::time::Instant,
}

impl App {
    pub fn new(
        picker: Picker,
        config: Config,
        dir_event_rx: mpsc::Receiver<DirEvent>,
        mount_event_rx: mpsc::Receiver<MountEvent>,
    ) -> anyhow::Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let sort = SortState {
            field: config.sort.field,
            ascending: config.sort.ascending,
        };
        // Filled by apply_dir_state + reload_dir below
        let listing = DirListing::default();

        let places = crate::places::places_from_config(&config.places);
        let devices = crate::places::default_devices();
        let (unmount_tx, unmount_rx) = mpsc::channel();
        let (job_tx, job_rx) = mpsc::channel();
        let (mounted_tx, mounted_rx) = mpsc::channel();
        let dirstates = DirStates::load();

        let (kdeconnect_tx, kdeconnect_rx) = mpsc::channel();
        let (phone_tx, phone_rx) = mpsc::channel();
        if !cfg!(test) {
            crate::phone::start(phone_tx);
        }
        if config.kdeconnect {
            crate::user_actions::spawn_kdeconnect_watcher(kdeconnect_tx);
        }

        let terminal_size = Size { width: 220, height: 50 };
        let _ = LAYOUT.set(config.layout.clamped());
        let icon_size_idx = config.icon_size_idx.min(ICON_LEVELS.len() - 1);
        let view_mode = config.default_view;
        let (cell_w, cell_h, icon_rows, img_w) = icon_dims(icon_size_idx, picker.font_size());

        let (keymap, mut key_problems) = crate::keys::Keymap::new(&config.keys);
        let (previews, unknown) = crate::thumbs::Previews::new(&config);
        if !unknown.is_empty() {
            let kinds: Vec<&str> = crate::thumbs::KINDS.iter().map(|k| k.0).collect();
            key_problems.push(format!("thumbnails: unknown {} (known: {})", unknown.join(", "), kinds.join(", ")));
        }
        let (prefetch_tx, prefetch_rx) = spawn_prefetch_lister();
        let (relist_tx, relist_rx) = mpsc::channel();
        let (count_tx, count_rx) = spawn_counter();
        if let Some(t) = &config.theme {
            match t.clone().try_into::<crate::ui::theme::Theme>() {
                Ok(t) => crate::ui::theme::set(t),
                Err(e) => key_problems.push(format!("[theme]: {}", e.message())),
            }
        }
        let mut app = Self {
            keymap,
            fileops: crate::fileops::FileOps::new(),
            quit_armed: None,
            cancel_rect: None,
            prefetched: std::collections::HashSet::new(),
            thumb_depth: HashMap::new(),
            prefetched_px: 0,
            prefetch_tx,
            count_tx,
            count_rx,
            count_gen: 0,
            count_asked: HashMap::new(),
            prefetch_rx,
            relist_tx,
            relist_rx,
            relisting: false,
            relist_again: false,
            last_relist: std::time::Instant::now(),
            watched_path: cwd.clone(),
            sidebar_w: config.sidebar_w.clamp(10, 50),
            sidebar_dragging: false,
            sidebar_rows: Vec::new(),
            sidebar_area: Rect::default(),
            show_help: false,
            help_scroll: 0,
            cwd,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            left_selection: HashMap::new(),
            listing,
            selection: None,
            scroll_offset: 0,
            scroll_pos: 0.0,
            scroll_target: 0.0,
            scroll_tick: std::time::Instant::now(),
            scroll_sub: 0,
            scroll_seen: 0,
            free_space: free_space(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))),
            view_mode,
            sort,
            show_hidden: config.show_hidden,
            folders_first: config.folders_first,
            show_groups: config.show_in_groups,
            details_rows: Vec::new(),
            scrollbar: None,
            scrollbar_dragging: false,
            item_rects: Vec::new(),
            band: None,
            icon_size_idx,
            img_w,
            cell_w,
            grid_pitch: cell_w,
            cell_h,
            icon_rows,
            picker,
            icon_cache: { crate::icons::set_theme(&config.icon_theme); crate::icons::resolver::set_folder_icons(&config.folder_icons); IconCache::new(config.folder_previews) },
            thumb_cache: ThumbCache::new(),
            previews,
            dir_event_rx,
            mount_event_rx,
            kdeconnect_rx,
            phone_rx,
            drives: Vec::new(),
            phones: Vec::new(),
            user_actions: Vec::new(),
            open_with: Vec::new(),
            search: None,
            kdeconnect_devices: Vec::new(),
            kdeconnect_mounts: HashMap::new(),
            kdeconnect_mount_rx: None,
            notice: None,
            undo_stack: Vec::new(),
            tabs: vec![Tab { panes: vec![None], active: 0 }],
            active_tab: 0,
            pane_rects: Vec::new(),
            tab_rects: Vec::new(),
            other_thumb_jobs: Vec::new(),
            collecting_thumb_jobs: false,
            sidebar_icons: IconCache::new(false)
                .with_fit(crate::icons::Fit {
                    max_h: 1.0,
                    max_rows: crate::ui::sidebar::ICON_ROWS,
                    valign: crate::icons::VAlign::Center,
                }),
            picker_icons: IconCache::new(false)
                .with_fit(crate::icons::Fit { max_h: 1.0, max_rows: 0.0, valign: crate::icons::VAlign::Center }),
            mouse_pos: None,
            place_drag: None,
            details_headers: Vec::new(),
            places,
            devices,
            eject_rects: Vec::new(),
            unmount_tx,
            job_tx,
            job_rx,
            mounted_tx,
            mounted_rx,
            unlock_prompt: None,
            pick: None,
            unmount_rx,
            menu: None,
            dnd: Default::default(),
            properties: None,
            app_picker: None,
            rename_state: None,
            drag_state: DragState::Idle,
            click_tracker: ClickTracker::default(),
            clipboard: None,
            confirm_delete: None,
            name_prompt: None,
            conflict_prompt: None,
            conflict_buttons: Vec::new(),
            prompt_buttons: None,
            multi_selection: std::collections::HashSet::new(),
            expanded: std::collections::HashSet::new(),
            dir_counts: HashMap::new(),
            selection_anchor: None,
            path_bar_editing: false,
            path_bar_input: String::new(),
            path_bar_cursor: 0,
            path_bar_all: false,
            path_field_x: 0,
            path_completions: Vec::new(),
            path_completion_sel: None,
            completions_rect: Rect::default(),
            topbar_back_rect: Rect::default(),
            topbar_fwd_rect: Rect::default(),
            topbar_up_rect: Rect::default(),
            topbar_view_rect: Rect::default(),
            topbar_sort_rect: Rect::default(),
            topbar_search_rect: Rect::default(),
            topbar_crumbs: Vec::new(),
            topbar_path_rect: Rect::default(),
            grid_cols: 8,
            icon_bands: Vec::new(),
            icon_layout_key: (0, 0, false, SortField::Name, u64::MAX),
            details_key: (u64::MAX, SortField::Name, false),
            listing_gen: 0,
            icon_groups: false,
            grid_area: Rect::default(),
            main_area: Rect::default(),
            reveal_selection: false,
            last_terminal_size: terminal_size,
            config,
            dirstates,
            kitty_transmits: Vec::new(),
            post_draw: Vec::new(),
            post_text: Vec::new(),
            kitty_ids: HashMap::new(),
            kitty_bytes: HashMap::new(),
            kitty_parked: std::collections::VecDeque::new(),
            kitty_free: Vec::new(),
            devices_ready: false,
            post_text_shown: std::collections::HashSet::new(),
            underlays: HashMap::new(),
            underlays_seen: std::collections::HashSet::new(),
            underlays_alt: std::collections::HashSet::new(),
            sidebar_placed: HashMap::new(),
            sidebar_placed_seen: std::collections::HashSet::new(),
            sidebar_next_id: 0,
            band_uploaded: None,
            band_shown: None,
            band_upload: None,
            frame_images: HashMap::new(),
            prev_frame_images: HashMap::new(),
            kitty_delete_all: false,
            frame_sent: (0, 0),
            menu_cover: Vec::new(),
            icons_grace_until: std::time::Instant::now(),
        };
        app.apply_dir_state();
        app.reload_dir();
        if !key_problems.is_empty() {
            app.notify(format!("Config: {}", key_problems.join("; ")));
        }
        Ok(app)
    }

    pub fn reload_dir(&mut self) {
        // While showing results, "reload" means re-running the search
        // (sort/hidden toggles, renames, ...), never listing the folder.
        if let Some(search) = &mut self.search
            && search.has_query()
        {
            search.mark_dirty();
            return;
        }
        let listing = crate::fs::read_dir(&self.cwd, self.show_hidden, self.folders_first, &self.sort);
        let free = free_space(&self.cwd);
        self.apply_listing(listing, free);
    }

    /// `reload_dir` off the main thread, for changes the watcher saw.
    fn relist(&mut self) {
        if self.search.as_ref().is_some_and(|s| s.has_query()) {
            return;
        }
        if crate::phone::is_phone(&self.cwd) {
            self.reload_dir();
            return;
        }
        if self.relisting || self.last_relist.elapsed() < RELIST_GAP {
            self.relist_again = true;
            return;
        }
        self.relisting = true;
        self.last_relist = std::time::Instant::now();
        let job = Relisted {
            dir: self.cwd.clone(),
            hidden: self.show_hidden,
            folders_first: self.folders_first,
            sort: self.sort.clone(),
            listing_gen: self.listing_gen,
            listing: Err(anyhow::anyhow!("not listed")),
            free: None,
        };
        let tx = self.relist_tx.clone();
        std::thread::spawn(move || {
            let mut job = job;
            job.listing = crate::fs::read_dir(&job.dir, job.hidden, job.folders_first, &job.sort);
            job.free = free_space(&job.dir);
            let _ = tx.send(job);
        });
    }

    fn take_relisted(&mut self) {
        while let Ok(r) = self.relist_rx.try_recv() {
            self.relisting = false;
            // Navigated, re-sorted or reloaded since: it's stale
            let current = r.dir == self.cwd && r.hidden == self.show_hidden && r.folders_first == self.folders_first
                && r.sort.field == self.sort.field && r.sort.ascending == self.sort.ascending
                && r.listing_gen == self.listing_gen
                && !self.search.as_ref().is_some_and(|s| s.has_query());
            if current {
                self.apply_listing(r.listing, r.free);
            }
        }
        if self.relist_again && !self.relisting && self.last_relist.elapsed() >= RELIST_GAP {
            self.relist_again = false;
            self.relist();
        }
    }

    fn apply_listing(&mut self, listing: anyhow::Result<DirListing>, free: Option<u64>) {
        let mut listing = match listing {
            Ok(listing) => listing,
            Err(e) => {
                tracing::error!("reload_dir: {e}");
                if !crate::vfs::is_folder(&self.cwd) {
                    self.leave_if_gone();
                    return;
                }
                // This folder's own files stay up when listing it again
                // fails. Just arrived, the files shown are the last
                // folder's: an unreadable folder shows empty, and says why
                let ours = self.listing.entries.first().is_some_and(|e| e.path.parent() == Some(self.cwd.as_path()));
                if ours {
                    return;
                }
                let name = self.cwd.file_name().map_or_else(|| self.cwd.to_string_lossy(), |n| n.to_string_lossy()).into_owned();
                self.notify(format!("Can't open {name}: {e}"));
                DirListing::default()
            }
        };

        if let Some(p) = &self.pick {
            listing.entries.retain(|e| p.shows(&e.path, e.is_dir));
        }
        if self.view_mode == ViewMode::Details && !self.expanded.is_empty() {
            listing.entries = self.with_expanded(listing.entries, 0);
        }
        if self.grouped() {
            listing.entries = crate::ui::groups::arrange(listing.entries, self.sort.field, self.sort.ascending);
        }
        // Counts stay on screen while they're read again: a reload (a file
        // changed here) mustn't blank the size column
        self.count_gen += 1;
        if self.dir_counts.len() > 5000 {
            self.dir_counts.clear();
        }
        self.icons_grace_until = std::time::Instant::now() + std::time::Duration::from_millis(300);

        self.restore_mimes(&mut listing.entries);
        if self.in_archive() {
            for e in &listing.entries {
                self.thumb_cache.skip(&e.path);
            }
        }

        self.listing_gen += 1;
        let old = std::mem::replace(&mut self.listing, listing);
        self.remap_indices(&old);
        self.free_space = free;
        // Files changed since the last listing get new thumbnails
        if !self.in_archive() {
            let was: HashMap<&std::path::Path, Option<std::time::SystemTime>> =
                old.entries.iter().filter(|e| !e.is_dir).map(|e| (e.path.as_path(), e.modified)).collect();
            for e in &self.listing.entries {
                if was.get(e.path.as_path()).is_some_and(|m| *m != e.modified) {
                    self.thumb_cache.forget(&e.path);
                }
            }
        }
    }

    /// Mime types are only resolved once per path; restore them so media
    /// entries keep showing thumbnails instead of generic icons. Unresolved
    /// media get a guess from the name, so their thumbnails (on screen or
    /// ahead) start without waiting for the icon worker to resolve them.
    fn restore_mimes(&self, entries: &mut [DirEntry]) {
        for entry in entries {
            if let Some(mime) = self.icon_cache.cached_mime(&entry.path) {
                entry.mime_type = mime.clone();
            } else if !entry.is_dir
                && let Some(guess) = crate::mime::guess_by_name(&entry.path).filter(|m| self.previews.covers(m))
            {
                entry.mime_type = Some(guess);
            }
        }
    }

    /// Insert the contents of expanded folders after each one (Details tree).
    fn with_expanded(&self, entries: Vec<DirEntry>, depth: u16) -> Vec<DirEntry> {
        let mut out = Vec::with_capacity(entries.len());
        for mut entry in entries {
            entry.depth = depth;
            let open = entry.is_dir && depth < 32 && self.expanded.contains(&entry.path);
            let path = entry.path.clone();
            out.push(entry);
            if open
                && let Ok(children) = crate::fs::read_dir(&path, self.show_hidden, self.folders_first, &self.sort)
            {
                out.extend(self.with_expanded(children.entries, depth + 1));
            }
        }
        out
    }

    /// Expand or collapse a folder in the Details tree.
    pub fn toggle_expand(&mut self, idx: usize) {
        let Some(entry) = self.listing.entries.get(idx) else { return; };
        if !entry.is_dir {
            return;
        }
        let path = entry.path.clone();
        if self.expanded.contains(&path) {
            self.expanded.retain(|p| !p.starts_with(&path));
        } else {
            self.expanded.insert(path);
        }
        self.reload_dir();
    }

    /// Details tree: Right expands a folder (or steps into it), Left
    /// collapses it (or steps out to its parent). Returns false when the
    /// key doesn't apply, so it can move the selection as usual.
    pub fn tree_key(&mut self, expand: bool) -> bool {
        let Some(idx) = self.selection else { return false; };
        let Some(entry) = self.listing.entries.get(idx) else { return false; };
        let open = self.expanded.contains(&entry.path);
        match (expand, entry.is_dir, open) {
            (true, true, false) | (false, true, true) => self.toggle_expand(idx),
            (true, true, true) => {
                if self.listing.entries.get(idx + 1).is_some_and(|e| e.depth > entry.depth) {
                    self.selection = Some(idx + 1);
                }
            }
            (false, _, _) if entry.depth > 0 => {
                let depth = entry.depth;
                self.selection = self.listing.entries[..idx].iter().rposition(|e| e.depth < depth);
            }
            _ => return false,
        }
        self.multi_selection.clear();
        self.ensure_selection_visible();
        true
    }

    /// Re-point every index into the listing at the same path in the new
    /// listing, so a reload never shifts state onto a different file.
    fn remap_indices(&mut self, old: &DirListing) {
        let new_idx: HashMap<&std::path::Path, usize> = self.listing.entries.iter()
            .enumerate()
            .map(|(i, e)| (e.path.as_path(), i))
            .collect();
        let remap = |i: usize| old.entries.get(i).and_then(|e| new_idx.get(e.path.as_path()).copied());

        self.selection = self.selection.and_then(remap);
        self.selection_anchor = self.selection_anchor.and_then(remap);
        self.multi_selection = self.multi_selection.iter().filter_map(|&i| remap(i)).collect();
        self.click_tracker.remap(remap);

        if let Some(rename) = &mut self.rename_state {
            match remap(rename.item_idx) {
                Some(i) => rename.item_idx = i,
                None => self.rename_state = None,
            }
        }

        match &mut self.drag_state {
            DragState::Idle => {}
            DragState::Armed { item_idx, .. } => match remap(*item_idx) {
                Some(i) => *item_idx = i,
                None => self.drag_state = DragState::Idle,
            },
            DragState::Dragging { item_idx, hover_target, .. } => match remap(*item_idx) {
                Some(i) => {
                    *item_idx = i;
                    *hover_target = hover_target.and_then(remap);
                }
                None => self.drag_state = DragState::Idle,
            },
        }

        if let Some(MenuState { target: MenuTarget::Entry(idx), .. }) = &mut self.menu {
            match remap(*idx) {
                Some(i) => *idx = i,
                None => self.menu = None,
            }
        }
    }

    pub fn navigate_to(&mut self, path: PathBuf) {
        if path == self.cwd { return; }
        self.remember_selection();
        let old = std::mem::replace(&mut self.cwd, path);
        self.history_back.push(old);
        self.history_forward.clear();
        self.after_navigate();
    }

    /// Cut and waiting to be pasted: drawn faded, like Dolphin.
    pub fn is_cut(&self, path: &std::path::Path) -> bool {
        self.clipboard.as_ref().is_some_and(|c| c.op == crate::events::ClipOp::Cut && c.paths.iter().any(|p| p == path))
    }

    /// Drawn faded: cut, or hidden (shown with Show hidden on), like Dolphin.
    pub fn is_faded(&self, path: &std::path::Path) -> bool {
        path.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b".")) || self.is_cut(path)
    }

    /// Go to `path`'s folder with it selected (search results' Open Path).
    pub fn reveal(&mut self, path: &std::path::Path) {
        let Some(parent) = path.parent() else { return; };
        let here = parent == self.cwd;
        if here {
            self.close_search();
        } else {
            self.navigate_to(parent.to_path_buf());
        }
        if let Some(idx) = self.listing.entries.iter().position(|e| e.path == path) {
            self.multi_selection.clear();
            self.selection = Some(idx);
            self.selection_anchor = Some(idx);
            if here {
                self.ensure_selection_visible();
            } else {
                self.jump_to_selection();
            }
        }
    }

    pub fn navigate_back(&mut self) {
        if let Some(prev) = self.history_back.pop() {
            self.remember_selection();
            let current = std::mem::replace(&mut self.cwd, prev);
            self.history_forward.push(current.clone());
            self.after_navigate();
            self.restore_selection(&current, false);
        }
    }

    pub fn navigate_forward(&mut self) {
        if let Some(next) = self.history_forward.pop() {
            self.remember_selection();
            let current = std::mem::replace(&mut self.cwd, next);
            self.history_back.push(current.clone());
            self.after_navigate();
            self.restore_selection(&current, false);
        }
    }

    pub fn navigate_up(&mut self) {
        if let Some(parent) = self.cwd.parent().map(|p| p.to_path_buf()) {
            let child = self.cwd.clone();
            self.navigate_to(parent);
            self.restore_selection(&child, true);
        }
    }

    fn remember_selection(&mut self) {
        if self.search.as_ref().is_some_and(|s| s.has_query()) {
            return;
        }
        match self.selection.and_then(|i| self.listing.entries.get(i)) {
            Some(e) => { self.left_selection.insert(self.cwd.clone(), e.path.clone()); }
            None => { self.left_selection.remove(&self.cwd); }
        }
    }

    /// Like Dolphin, coming back to a folder selects what was selected
    /// there, or else the folder just left (that first when going up).
    fn restore_selection(&mut self, came_from: &std::path::Path, prefer_from: bool) {
        let find = |p: &std::path::Path| self.listing.entries.iter().position(|e| e.path == p);
        let left = self.left_selection.get(&self.cwd).and_then(|w| find(w));
        let from = find(came_from);
        let idx = if prefer_from { from.or(left) } else { left.or(from) };
        if let Some(idx) = idx {
            self.selection = Some(idx);
            self.selection_anchor = Some(idx);
            self.jump_to_selection();
        }
    }

    fn after_navigate(&mut self) {
        self.search = None;
        self.expanded.clear();
        self.reset_scroll();
        self.selection = None;
        self.multi_selection.clear();
        self.selection_anchor = None;
        self.click_tracker.reset();
        self.apply_dir_state();
        self.reload_dir();
    }

    /// View settings for the current folder: the global defaults from the
    /// config, overridden by whatever was saved for this folder (Dolphin's
    /// per-folder view properties).
    fn apply_dir_state(&mut self) {
        let state = self.dirstates.get(&self.cwd).cloned().unwrap_or_default();
        let c = &self.config;
        self.view_mode = state.view.unwrap_or(c.default_view);
        self.sort = SortState {
            field: state.sort_field.unwrap_or(c.sort.field),
            ascending: state.sort_ascending.unwrap_or(c.sort.ascending),
        };
        self.folders_first = state.folders_first.unwrap_or(c.folders_first);
        self.show_hidden = state.show_hidden.unwrap_or(c.show_hidden);
        self.show_groups = state.groups.unwrap_or(c.show_in_groups);
        self.icon_groups = state.icon_groups.unwrap_or(false);
        // Folders without their own zoom follow the home folder's
        let home_size = dirs::home_dir().and_then(|h| self.dirstates.get(&h)).and_then(|s| s.icon_size_idx);
        let idx = state.icon_size_idx.or(home_size).unwrap_or(c.icon_size_idx).min(ICON_LEVELS.len() - 1);
        self.set_icon_size(idx);
    }

    /// Move a place to another position in the list and save it.
    pub fn move_place(&mut self, from: usize, to: usize) {
        if from == to || from >= self.places.len() || to >= self.places.len() {
            return;
        }
        let place = self.places.remove(from);
        self.places.insert(to, place);
        if from < self.config.places.len() && to < self.config.places.len() {
            let c = self.config.places.remove(from);
            self.config.places.insert(to, c);
            let _ = self.config.save();
        }
    }

    /// Open a KDE Connect device's storage, mounting it in the background
    /// first (takes a few seconds).
    /// Quit, unless a file operation is running: then the first press warns
    /// and a second within a few seconds cancels it and quits.
    pub fn confirm_quit(&mut self) -> bool {
        if !self.fileops.busy() || self.quit_armed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(4)) {
            self.fileops.cancel();
            return true;
        }
        self.quit_armed = Some(std::time::Instant::now());
        self.notify("A file operation is still running: quit again to cancel it and quit".into());
        false
    }

    /// Open a device from the sidebar: go there if it's mounted, mount a
    /// plugged-in drive first, or ask for an encrypted one's passphrase.
    pub fn open_device(&mut self, i: usize) {
        use crate::fs::mounts::MountKind;
        let Some(dev) = self.devices.get(i).cloned() else { return; };
        match dev.kind {
            MountKind::Phone => {
                // Straight into its storage when it has just the one
                let path = PathBuf::from(&dev.path);
                match crate::phone::read_dir(&path) {
                    Ok(storages) if storages.len() == 1 => self.navigate_to(path.join(&storages[0].name)),
                    Ok(_) => self.navigate_to(path),
                    Err(e) => self.notify(format!("{}: {e}", dev.name)),
                }
            }
            MountKind::Locked => {
                self.unlock_prompt = Some(crate::events::UnlockPrompt {
                    device: dev.source, name: dev.name, input: String::new(), cursor_pos: 0, error: None, busy: false,
                });
            }
            MountKind::Unmounted => {
                self.notify(format!("Mounting {}\u{2026}", dev.name));
                let tx = self.mounted_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send((dev.source.clone(), crate::fs::mounts::mount(&dev.source)));
                });
            }
            _ => {
                let path = PathBuf::from(&dev.path);
                if path.is_dir() {
                    self.navigate_to(path);
                }
            }
        }
    }

    /// Try the typed passphrase (in the background; the prompt shows the
    /// outcome).
    pub fn submit_unlock(&mut self) {
        let Some(p) = &mut self.unlock_prompt else { return; };
        if p.busy || p.input.is_empty() {
            return;
        }
        let passphrase = std::mem::take(&mut p.input);
        p.cursor_pos = 0;
        p.busy = true;
        p.error = None;
        let (tx, device) = (self.mounted_tx.clone(), p.device.clone());
        std::thread::spawn(move || {
            let result = crate::fs::mounts::unlock_and_mount(&device, passphrase.as_bytes());
            drop(passphrase);
            let _ = tx.send((device, result));
        });
    }

    /// The folder on screen vanished (its drive was pulled out or unmounted
    /// elsewhere, or it was deleted): go back to the latest folder in the
    /// history that's still there, else home.
    pub fn leave_if_gone(&mut self) {
        if crate::vfs::is_folder(&self.cwd) {
            return;
        }
        let gone = self.cwd.clone();
        let alive = |p: &PathBuf| crate::vfs::is_folder(p) && !p.starts_with(&gone);
        self.history_back.retain(alive);
        self.history_forward.retain(alive);
        let to = self.history_back.pop()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        self.notify(format!("{} is gone; back in {}", gone.display(), to.display()));
        self.cwd = to;
        self.after_navigate();
    }

    /// Unmount a device in the background (and power the drive off with
    /// `power_off`), leaving it first if we're inside.
    pub fn unmount_device(&mut self, i: usize, power_off: bool) {
        let Some(dev) = self.devices.get(i).filter(|d| d.can_unmount()).cloned() else { return; };
        if self.cwd.starts_with(&dev.path) {
            self.navigate_to(dirs::home_dir().unwrap_or_else(|| "/".into()));
        }
        self.notify(format!("Unmounting {}\u{2026}", dev.name));
        let tx = self.unmount_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((dev.name.clone(), crate::fs::mounts::unmount(&dev, power_off)));
        });
    }

    /// Answer the conflict dialog and close it.
    pub fn answer_conflict(&mut self, button: crate::events::ConflictButton) {
        use crate::events::ConflictButton as B;
        use crate::fileops::Choice;
        let Some(p) = &mut self.conflict_prompt else { return; };
        let choice = match button {
            B::Replace => Choice::Replace,
            B::Skip => Choice::Skip,
            B::Cancel => Choice::Cancel,
            B::AllToggle => {
                p.all = !p.all;
                return;
            }
            B::Rename => {
                let name = p.input.trim();
                let taken = p.conflict.dst.with_file_name(name).symlink_metadata().is_ok();
                if name.is_empty() || name.contains('/') || name == "." || name == ".." || taken {
                    p.invalid = true;
                    return;
                }
                Choice::Rename(name.to_string())
            }
        };
        let all = p.all && p.conflict.more;
        self.conflict_prompt = None;
        self.fileops.resolve(crate::fileops::Resolution { choice, all });
    }

    /// A new view of `cwd` with the current view's settings, to be loaded.
    fn fresh_view(&self, cwd: PathBuf) -> ViewState {
        ViewState {
            cwd,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            left_selection: HashMap::new(),
            listing: DirListing::default(),
            selection: None,
            scroll_offset: 0,
            scroll_pos: 0.0,
            scroll_target: 0.0,
            scroll_tick: std::time::Instant::now(),
            scroll_sub: 0,
            scroll_seen: 0,
            free_space: None,
            view_mode: self.view_mode,
            sort: self.sort.clone(),
            show_hidden: self.show_hidden,
            folders_first: self.folders_first,
            show_groups: self.show_groups,
            details_rows: Vec::new(),
            scrollbar: None,
            item_rects: Vec::new(),
            icon_size_idx: self.icon_size_idx,
            img_w: self.img_w,
            cell_w: self.cell_w,
            grid_pitch: self.grid_pitch,
            cell_h: self.cell_h,
            icon_rows: self.icon_rows,
            search: None,
            details_headers: Vec::new(),
            multi_selection: Default::default(),
            expanded: Default::default(),
            dir_counts: HashMap::new(),
            selection_anchor: None,
            grid_cols: self.grid_cols,
            icon_bands: Vec::new(),
            icon_layout_key: (0, 0, false, SortField::Name, u64::MAX),
            details_key: (u64::MAX, SortField::Name, false),
            listing_gen: 0,
            icon_groups: self.icon_groups,
            grid_area: self.grid_area,
            main_area: self.main_area,
            reveal_selection: false,
            seen_mtime: None,
            fresh: true,
        }
    }

    /// Make `v` the active view; returns the one it replaces. Anything
    /// half-done in the old one (a rename, a menu, a drag) is dropped.
    fn checkout(&mut self, mut v: ViewState) -> ViewState {
        self.rename_state = None;
        self.menu = None;
        self.drag_state = DragState::Idle;
        self.band = None;
        if self.path_bar_editing {
            self.cancel_path_edit();
        }
        let (seen, fresh) = (v.seen_mtime, v.fresh);
        let left_mtime = dir_mtime(&self.cwd);
        self.swap_view(&mut v);
        v.seen_mtime = left_mtime;
        v.fresh = false;
        if fresh {
            self.after_navigate();
        } else if seen.is_none() || seen != dir_mtime(&self.cwd) {
            self.reload_dir();
        }
        v
    }

    pub fn split(&self) -> bool {
        self.tabs[self.active_tab].panes.len() > 1
    }

    /// Run `f` with the active tab's other pane as the app's view (for
    /// drawing it, or looking something up in it); None if not split.
    pub fn with_other_pane<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        let tab = &mut self.tabs[self.active_tab];
        let other = 1 - tab.active.min(1);
        let mut v = tab.panes.get_mut(other)?.take()?;
        self.swap_view(&mut v);
        let r = f(self);
        self.swap_view(&mut v);
        self.tabs[self.active_tab].panes[other] = Some(v);
        Some(r)
    }

    /// The other pane's folder, when split.
    pub fn other_pane_cwd(&self) -> Option<PathBuf> {
        let tab = &self.tabs[self.active_tab];
        tab.panes.get(1 - tab.active.min(1))?.as_ref().map(|v| v.cwd.clone())
    }

    /// Open `path` in a new tab after the others, shown at once or left
    /// in the background (middle-click).
    pub fn new_tab(&mut self, path: PathBuf, show: bool) {
        let mut v = self.fresh_view(path);
        if show {
            let old = self.checkout(v);
            let tab = &mut self.tabs[self.active_tab];
            tab.panes[tab.active] = Some(old);
            self.tabs.push(Tab { panes: vec![None], active: 0 });
            self.active_tab = self.tabs.len() - 1;
        } else {
            v.fresh = true;
            self.tabs.push(Tab { panes: vec![Some(v)], active: 0 });
        }
    }

    pub fn switch_tab(&mut self, i: usize) {
        if i == self.active_tab || i >= self.tabs.len() {
            return;
        }
        let tab = &mut self.tabs[i];
        let Some(v) = tab.panes[tab.active].take() else { return; };
        let old = self.checkout(v);
        let cur = &mut self.tabs[self.active_tab];
        cur.panes[cur.active] = Some(old);
        self.active_tab = i;
    }

    /// Next (`step` 1) or previous (-1) tab, wrapping around.
    pub fn cycle_tab(&mut self, step: isize) {
        let n = self.tabs.len() as isize;
        if n > 1 {
            self.switch_tab((self.active_tab as isize + step).rem_euclid(n) as usize);
        }
    }

    /// Close tab `i`; the last one stays.
    pub fn close_tab(&mut self, i: usize) {
        if self.tabs.len() < 2 || i >= self.tabs.len() {
            return;
        }
        if i == self.active_tab {
            self.switch_tab(if i + 1 < self.tabs.len() { i + 1 } else { i - 1 });
        }
        self.tabs.remove(i);
        if i < self.active_tab {
            self.active_tab -= 1;
        }
    }

    /// F3: split the view (the new side starts at the same folder and gets
    /// the focus), or close the side not in use.
    pub fn toggle_split(&mut self) {
        if self.split() {
            let tab = &mut self.tabs[self.active_tab];
            let other = 1 - tab.active;
            tab.panes.remove(other);
            tab.active = 0;
        } else {
            let v = self.fresh_view(self.cwd.clone());
            let old = self.checkout(v);
            let tab = &mut self.tabs[self.active_tab];
            tab.panes = vec![Some(old), None];
            tab.active = 1;
        }
    }

    /// Make pane `p` of this tab the one in use.
    pub fn focus_pane(&mut self, p: usize) {
        let tab = &mut self.tabs[self.active_tab];
        if p == tab.active || p >= tab.panes.len() {
            return;
        }
        let Some(v) = tab.panes[p].take() else { return; };
        let old = self.checkout(v);
        let tab = &mut self.tabs[self.active_tab];
        let was = tab.active;
        tab.panes[was] = Some(old);
        tab.active = p;
    }

    /// After file operations: everything showing folders reloads; views not
    /// on screen catch up when shown.
    pub fn reload_views(&mut self) {
        self.reload_dir();
        self.with_other_pane(|a| a.reload_dir());
        for tab in &mut self.tabs {
            for v in tab.panes.iter_mut().flatten() {
                v.seen_mtime = None;
            }
        }
    }

    /// Name for a tab: its active pane's folder.
    pub fn tab_title(&self, i: usize) -> String {
        let tab = &self.tabs[i];
        let path = match tab.panes.get(tab.active).and_then(|v| v.as_ref()) {
            Some(v) => v.cwd.clone(),
            None => self.cwd.clone(),
        };
        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string_lossy().to_string())
    }

    pub fn remember_undo(&mut self, label: String, steps: Vec<crate::fileops::Undo>) {
        const KEEP: usize = 50;
        self.undo_stack.push((label, steps));
        if self.undo_stack.len() > KEEP {
            self.undo_stack.remove(0);
        }
    }

    /// Reverse the newest undoable operation, last step first.
    pub fn undo(&mut self) {
        use crate::fileops::Undo;
        let Some((label, steps)) = self.undo_stack.pop() else {
            self.notify("Nothing to undo".into());
            return;
        };
        let mut failed = Vec::new();
        let mut across: Vec<(PathBuf, PathBuf)> = Vec::new();
        for step in steps.iter().rev() {
            match step.revert() {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices
                    && let Undo::Moved { from, to } = step => across.push((to.clone(), from.clone())),
                Err(e) => failed.push(e.to_string()),
            }
        }
        // Moves back to another filesystem go through the copy machinery
        for (now, was) in across {
            if let Some(dir) = was.parent() {
                self.fileops.move_to(vec![now], dir);
            }
        }
        self.reload_dir();
        match failed.as_slice() {
            [] => self.notify(format!("Undid {label}")),
            [one] => self.notify(format!("Undid {label}, except: {one}")),
            [first, ..] => self.notify(format!("Undid {label}, except {} items: {first}, ...", failed.len())),
        }
    }

    pub fn notify(&mut self, text: String) {
        self.notice = Some((text, std::time::Instant::now() + std::time::Duration::from_secs(8)));
    }

    pub fn open_phone(&mut self, i: usize) {
        let Some(device) = self.kdeconnect_devices.get(i).cloned() else { return; };
        if !device.reachable {
            return;
        }
        if let Some(path) = self.kdeconnect_mounts.get(&device.id).filter(|p| p.is_dir()).cloned() {
            self.navigate_to(path);
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.kdeconnect_mount_rx = Some(rx);
        std::thread::spawn(move || {
            let mount = crate::user_actions::kdeconnect_mount(&device);
            let _ = tx.send((device.id, mount));
        });
    }

    /// Save the current sort/filter settings for this folder and re-list.
    fn save_sort_state(&mut self) {
        let (sort, folders_first, show_hidden) = (self.sort.clone(), self.folders_first, self.show_hidden);
        self.dirstates.update(&self.cwd, |s| {
            s.sort_field = Some(sort.field);
            s.sort_ascending = Some(sort.ascending);
            s.folders_first = Some(folders_first);
            s.show_hidden = Some(show_hidden);
        });
        self.reload_dir();
    }

    pub fn set_sort_field(&mut self, field: SortField) {
        self.sort.field = field;
        self.save_sort_state();
    }

    pub fn set_sort_ascending(&mut self, ascending: bool) {
        self.sort.ascending = ascending;
        self.save_sort_state();
    }

    pub fn toggle_folders_first(&mut self) {
        self.folders_first = !self.folders_first;
        self.save_sort_state();
    }

    /// Whether Show in Groups is on for the current view (each view has its
    /// own: Details' defaults on, Icons' off).
    pub fn groups_on(&self) -> bool {
        match self.view_mode {
            ViewMode::Details => self.show_groups,
            ViewMode::Icons => self.icon_groups,
            ViewMode::Compact => false,
        }
    }

    /// Whether the listing is laid out in groups (not while searching).
    pub fn grouped(&self) -> bool {
        self.groups_on() && !self.search.as_ref().is_some_and(|s| s.has_query())
    }

    pub fn toggle_groups(&mut self) {
        match self.view_mode {
            ViewMode::Details => {
                self.show_groups = !self.show_groups;
                let on = self.show_groups;
                self.dirstates.update(&self.cwd, |s| s.groups = Some(on));
            }
            ViewMode::Icons => {
                self.icon_groups = !self.icon_groups;
                let on = self.icon_groups;
                self.dirstates.update(&self.cwd, |s| s.icon_groups = Some(on));
            }
            ViewMode::Compact => return,
        }
        self.reload_dir();
    }

    /// Lay out the Icons view for `cols` columns: rows of items, and with
    /// groups a header before each group, which starts a new row. Kept
    /// until something it depends on changes.
    pub fn layout_icons(&mut self, cols: u16) {
        let grouped = self.grouped();
        let key = (cols, self.cell_h, grouped, self.sort.field, self.listing_gen);
        if key == self.icon_layout_key {
            return;
        }
        self.icon_layout_key = key;
        let cols = cols.max(1) as usize;
        let n = self.listing.entries.len();
        let mut bands = Vec::with_capacity(n / cols + 1);
        let mut y = 0;
        let push_rows = |bands: &mut Vec<IconBand>, y: &mut usize, start: usize, end: usize| {
            for s in (start..end).step_by(cols) {
                bands.push(IconBand { y: *y, h: self.cell_h, start: s, end: (s + cols).min(end), header: None });
                *y += self.cell_h as usize;
            }
        };
        if grouped {
            let mut start = 0;
            while start < n {
                let (key, label) = crate::ui::groups::group_of(&self.listing.entries[start], self.sort.field);
                let end = (start + 1..n)
                    .find(|&i| crate::ui::groups::group_of(&self.listing.entries[i], self.sort.field).0 != key)
                    .unwrap_or(n);
                // Later groups get a blank row above their header
                let h = GROUP_HEADER_H + (start > 0) as u16;
                bands.push(IconBand { y, h, start, end: start, header: Some(label) });
                y += h as usize;
                push_rows(&mut bands, &mut y, start, end);
                start = end;
            }
        } else {
            push_rows(&mut bands, &mut y, 0, n);
        }
        self.icon_bands = bands;
    }

    /// Lay out the Details view's lines: the entries, under group headers
    /// with groups. Kept until the listing or the grouping changes, except
    /// by type, where a file's group can change as its type is worked out.
    pub fn layout_details(&mut self) {
        use crate::ui::groups::{self, DRow};
        let grouped = self.grouped();
        let key = (self.listing_gen, self.sort.field, grouped);
        if key == self.details_key && !(grouped && self.sort.field == SortField::Type) {
            return;
        }
        self.details_key = key;
        self.details_rows = if grouped {
            groups::rows(&self.listing.entries, self.sort.field)
        } else {
            (0..self.listing.entries.len()).map(DRow::Entry).collect()
        };
    }

    /// Height of the whole Icons view content, in terminal rows.
    pub fn icons_height(&self) -> usize {
        self.icon_bands.last().map_or(0, |b| b.y + b.h as usize)
    }

    /// The Icons band holding entry `idx`.
    pub fn band_of(&self, idx: usize) -> Option<usize> {
        let i = self.icon_bands.partition_point(|b| b.end <= idx);
        (i < self.icon_bands.len()).then_some(i)
    }

    /// The Icons band at content row `y`.
    pub fn band_at(&self, y: usize) -> usize {
        self.icon_bands.partition_point(|b| b.y + b.h as usize <= y)
    }

    /// The entry above or below `idx` in Icons view: same column in the
    /// next row of items (past group headers), or the row's last item.
    pub fn icon_neighbor(&self, idx: usize, down: bool) -> Option<usize> {
        let b = self.band_of(idx)?;
        let col = idx - self.icon_bands[b].start;
        let rows: Box<dyn Iterator<Item = &IconBand>> = if down {
            Box::new(self.icon_bands[b + 1..].iter())
        } else {
            Box::new(self.icon_bands[..b].iter().rev())
        };
        let row = rows.into_iter().find(|r| r.header.is_none())?;
        Some((row.start + col).min(row.end - 1))
    }

    /// The Details line showing entry `idx`.
    pub fn details_line(&self, idx: usize) -> usize {
        use crate::ui::groups::DRow;
        self.details_rows.iter().position(|r| *r == DRow::Entry(idx)).unwrap_or(idx)
    }

    pub fn toggle_show_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.save_sort_state();
    }

    /// Set view mode and persist it for the current directory.
    pub fn set_view_mode(&mut self, view: ViewMode) {
        if view != self.view_mode {
            self.view_mode = view;
            // The tree only exists in Details; groups are per view
            if !self.expanded.is_empty() || self.show_groups || self.icon_groups {
                self.reload_dir();
            }
        }
        self.dirstates.update(&self.cwd, |s| s.view = Some(view));
    }

    fn set_icon_size(&mut self, idx: usize) {
        if idx == self.icon_size_idx { return; }
        self.icon_size_idx = idx;
        let (w, h, r, iw) = icon_dims(idx, self.picker.font_size());
        self.cell_w = w;
        self.cell_h = h;
        self.icon_rows = r;
        self.img_w = iw;
        // Icon raster size changed: re-rasterize icons; thumbnails only need
        // re-encoding. Wipe placements after the next draw.
        self.icon_cache.clear();
        self.thumb_cache.clear_protocols();
        self.kitty_delete_all = true;
        // Rows changed height: re-derive the position from the grid row
        self.scroll_pos = (self.scroll_offset * h as usize) as f32;
        self.scroll_target = self.scroll_pos;
        self.scroll_sub = 0;
    }

    /// Step icon size up (+1) or down (-1) and persist per-dir.
    pub fn resize_icons(&mut self, delta: i8) {
        let new_idx = (self.icon_size_idx as i8 + delta)
            .clamp(0, ICON_LEVELS.len() as i8 - 1) as usize;
        if new_idx != self.icon_size_idx {
            self.set_icon_size(new_idx);
            self.dirstates.update(&self.cwd, |s| s.icon_size_idx = Some(new_idx));
        }
    }

    /// Pixel size to render icons at.
    pub fn icon_target_px(&self) -> u32 {
        // The size the grid draws them (icons::fit_to_cells), so a
        // frame full of new icons doesn't resize each one
        let fs = self.picker.font_size();
        let img_w = icon_dims(self.icon_size_idx, fs).3 as u32;
        let max_h = ((fs.height as u32 * self.icon_rows as u32) as f32 * crate::icons::GRID_FIT.max_h) as u32;
        max_h.min(img_w * fs.width as u32).clamp(32, 512)
    }

    /// Give a folder a custom icon (a theme icon name or an image file), or
    /// with `None` its usual one back, and save it in the config.
    pub fn set_folder_icon(&mut self, dir: &std::path::Path, icon: Option<String>) {
        crate::icons::resolver::set_folder_icon(dir, icon.clone());
        self.icon_cache.forget(dir);
        match self.config.save_folder_icon(dir, icon.as_deref()) {
            Ok(()) => self.notify(if icon.is_some() { "Folder icon changed".into() } else { "Folder icon reset".into() }),
            Err(e) => self.notify(format!("Icon changed, but the config couldn't be saved: {e}")),
        }
    }

    /// Return the freedesktop icon name for XDG user directories (Music, Videos, etc.).
    pub fn xdg_folder_icon(path: &std::path::Path) -> Option<String> {
        crate::icons::resolver::xdg_icon(path).map(str::to_string)
    }

    /// Queue icon loads for all visible entries.
    /// Icons and thumbnails for every view on screen: when split, the other
    /// side's wishes are gathered first and planned after this side's.
    /// A menu or dialog is open over the window.
    pub fn overlay_open(&self) -> bool {
        self.menu.is_some() || self.show_help || self.properties.is_some() || self.app_picker.is_some() || self.name_prompt.is_some()
            || self.conflict_prompt.is_some() || self.confirm_delete.is_some() || self.unlock_prompt.is_some()
            || self.pick.as_ref().is_some_and(|p| p.confirm_replace.is_some())
    }

    /// Forget what's on screen, as after a resize: the next frame clears
    /// it and draws everything (cells, kitty text, underlays) afresh.
    pub fn forget_screen(&mut self) {
        self.post_text_shown.clear();
        self.underlays.clear();
        self.kitty_free.extend(self.sidebar_placed.drain().map(|(_, (_, _, id))| id));
        self.band_shown = None;
    }

    /// Something is moving or arriving on its own (icons loading, a smooth
    /// scroll, a file operation, a search, a drag): frames go at full rate.
    pub fn animating(&self) -> bool {
        self.icon_cache.loading() || self.sidebar_icons.loading() || self.picker_icons.loading() || self.thumb_cache.loading()
            || (self.scroll_pos - self.scroll_target).abs() > 0.01
            || self.fileops.busy()
            || self.search.as_ref().is_some_and(|s| s.running)
            || self.band.is_some()
            || !matches!(self.drag_state, DragState::Idle)
            || self.dnd.collecting()
    }

    pub fn queue_all_visible_icons(&mut self) {
        self.other_thumb_jobs.clear();
        if self.split() {
            self.collecting_thumb_jobs = true;
            self.with_other_pane(|a| a.queue_visible_icons());
            self.collecting_thumb_jobs = false;
        }
        self.queue_visible_icons();
    }

    pub fn queue_visible_icons(&mut self) {
        if self.view_mode == ViewMode::Compact {
            return;
        }
        let target_px = self.icon_target_px();
        let (cols, rows_visible) = match self.view_mode {
            ViewMode::Details => (1, self.grid_area.height as usize),
            _ => (self.grid_cols.max(1) as usize, (self.grid_area.height / self.cell_h + 2) as usize),
        };
        let (mut start, mut end) = (self.scroll_offset * cols, ((self.scroll_offset + rows_visible) * cols).min(self.listing.entries.len()));
        // Icons view: the entries in the bands on screen
        if self.view_mode == ViewMode::Icons && !self.icon_bands.is_empty() {
            let top = self.scroll_offset.min(self.icon_bands.len() - 1);
            let bottom = self.band_at(self.icon_bands[top].y + self.scroll_sub as usize + self.grid_area.height as usize)
                .min(self.icon_bands.len() - 1);
            (start, end) = (self.icon_bands[top].start, self.icon_bands[bottom].end.max(self.icon_bands[top].start));
        }
        // Details lines include group headers: take the entries they show
        if self.view_mode == ViewMode::Details && !self.details_rows.is_empty() {
            use crate::ui::groups::DRow;
            let shown = || self.details_rows.iter().skip(self.scroll_offset).take(rows_visible)
                .filter_map(|r| if let DRow::Entry(i) = r { Some(*i) } else { None });
            if let (Some(a), Some(b)) = (shown().min(), shown().max()) {
                (start, end) = (a, (b + 1).min(self.listing.entries.len()));
            }
        }
        // The layout can still be the last folder's (just navigated, not
        // drawn yet): never past this one's entries
        let end = end.min(self.listing.entries.len());
        if start >= end { return; }

        for i in start..end {
            let entry = &self.listing.entries[i];
            let mime = entry.mime_type.clone();
            let is_media = mime.as_deref().is_some_and(|m| self.previews.covers(m))
                && !self.thumb_cache.failed(&entry.path);

            if !is_media {
                let icon_override = if entry.is_dir {
                    crate::icons::resolver::folder_icon(&entry.path)
                        .or_else(|| Self::xdg_folder_icon(&entry.path))
                } else {
                    None
                };
                self.icon_cache.request(&entry.path, entry.is_dir, target_px, icon_override);
            }
        }

        // Thumbnails: what's on screen, then a couple of screens around it
        // (nearest first, more below than above), then the rest of the
        // folder and the visible folders' first items
        let entries = &self.listing.entries;
        let page = end - start;
        let media = |i: usize| {
            let e = &entries[i];
            e.mime_type.as_deref().filter(|m| self.previews.covers(m) && !self.thumb_cache.failed(&e.path)).map(|m| (e.path.as_path(), m))
        };
        let mut jobs: Vec<(&std::path::Path, &str, crate::thumbs::Priority)> = Vec::new();
        jobs.extend((start..end).filter_map(media).map(|(p, m)| (p, m, crate::thumbs::Priority::Visible)));
        let (below, above) = (end..(end + page * 2).min(entries.len()), (start.saturating_sub(page)..start).rev());
        let mut below = below.peekable();
        let mut above = above.peekable();
        while below.peek().is_some() || above.peek().is_some() {
            for i in below.by_ref().take(2).chain(above.next()) {
                if let Some((p, m)) = media(i) {
                    jobs.push((p, m, crate::thumbs::Priority::Ahead));
                }
            }
        }
        // Then the rest of the folder, nearest first, for the disk cache
        // only: scrolling a long folder meets thumbnails already made
        // instead of waiting on each screen's worth
        let far_below = (end + page * 2).min(entries.len())..entries.len();
        let far_above = (0..start.saturating_sub(page)).rev();
        let (mut far_below, mut far_above) = (far_below.peekable(), far_above.peekable());
        let mut rest = 0;
        while rest < 3000 && (far_below.peek().is_some() || far_above.peek().is_some()) {
            for i in far_below.by_ref().take(2).chain(far_above.next()) {
                rest += 1;
                if let Some((p, m)) = media(i) {
                    jobs.push((p, m, crate::thumbs::Priority::Depth));
                }
            }
        }
        for e in &entries[start..end] {
            if let Some(items) = e.is_dir.then(|| self.thumb_depth.get(&e.path)).flatten() {
                jobs.extend(items.iter().map(|(p, m)| (p.as_path(), m.as_str(), crate::thumbs::Priority::Depth)));
            }
        }
        if self.collecting_thumb_jobs {
            self.other_thumb_jobs = jobs.iter().map(|&(p, m, prio)| (p.to_path_buf(), m.to_string(), prio)).collect();
            return;
        }
        let other = &self.other_thumb_jobs;
        jobs.extend(other.iter().map(|(p, m, prio)| (p.as_path(), m.as_str(), *prio)));
        self.thumb_cache.plan(&jobs);

        // Then warm up the visible folders' contents
        if self.prefetched_px != target_px {
            self.prefetched.clear();
            self.thumb_depth.clear();
            self.prefetched_px = target_px;
        }
        for i in start..end {
            let entry = &self.listing.entries[i];
            if entry.is_dir && self.prefetched.insert(entry.path.clone()) {
                let _ = self.prefetch_tx.send((entry.path.clone(), self.show_hidden));
            }
        }
    }

    /// Queue a listed folder's first items as low-priority loads.
    fn prefetch_children(&mut self, children: Vec<PrefetchItem>) {
        let target_px = self.icon_target_px();
        let mut thumbs = Vec::new();
        for (path, is_dir, mime) in children {
            match mime {
                Some(m) if self.previews.covers(&m) => thumbs.push((path, m)),
                _ => {
                    let icon_override = if is_dir {
                        crate::icons::resolver::folder_icon(&path)
                            .or_else(|| Self::xdg_folder_icon(&path))
                    } else {
                        None
                    };
                    self.icon_cache.prefetch(&path, is_dir, target_px, icon_override);
                }
            }
        }
        // One listing per folder: a relisting replaces it
        if let Some(dir) = thumbs.first().and_then(|(p, _)| p.parent()) {
            self.thumb_depth.insert(dir.to_path_buf(), thumbs);
        }
    }

    /// Drain all background channels.
    pub fn drain_channels(&mut self) {
        while let Ok(children) = self.prefetch_rx.try_recv() {
            self.prefetch_children(children);
        }
        if let Some(why) = self.fileops.refused.take() {
            self.notify(why);
        }
        for report in self.fileops.poll() {
            self.notify(report.message());
            if crate::phone::is_phone(&self.cwd) {
                self.reload_dir();
            }
            if self.tabs.len() > 1 || self.split() {
                self.reload_views();
            }
            if !report.undo.is_empty() {
                let n = report.undo.len();
                let what = match report.op {
                    crate::fileops::Op::Copy => "copy",
                    crate::fileops::Op::Move => "move",
                    _ => "trash",
                };
                self.remember_undo(format!("{what} of {}", if n == 1 { "1 item".into() } else { format!("{n} items") }), report.undo);
            }
            self.reload_dir();
        }
        if self.conflict_prompt.is_none() && let Some(c) = self.fileops.conflict.clone() {
            self.menu = None;
            self.conflict_prompt = Some(crate::events::ConflictPrompt::new(c));
        }
        self.sidebar_icons.drain_ready();
        self.picker_icons.drain_ready();
        // One pass over the listing however many arrived: looking each up
        // on its own was slow in a folder of thousands
        let mime_updates: HashMap<PathBuf, Option<String>> = self.icon_cache.drain_ready().into_iter().collect();
        if !mime_updates.is_empty() {
            for entry in self.listing.entries.iter_mut().filter(|e| e.mime_type.is_none()) {
                if let Some(mime) = mime_updates.get(&entry.path) {
                    entry.mime_type = mime.clone();
                }
            }
        }

        self.thumb_cache.drain_ready();

        // Coalesce bursts of events into a single reload
        self.take_relisted();
        if self.dir_event_rx.try_iter().count() > 0 {
            self.relist();
        }

        self.poll_search();

        if let Some(devices) = self.kdeconnect_rx.try_iter().last() {
            self.kdeconnect_devices = devices;
        }

        let phones = self.phone_rx.try_iter().last();
        let drives = match self.mount_event_rx.try_iter().last() {
            Some(MountEvent::Updated(devs)) => Some(devs),
            _ => None,
        };
        if drives.is_some() || phones.is_some() {
            if let Some(d) = drives {
                self.drives = d;
                self.devices_ready = true;
            }
            let unplugged = phones.as_ref().is_some_and(|p| p.len() < self.phones.len());
            if let Some(p) = phones {
                self.phones = p;
            }
            self.devices = self.drives.iter().cloned()
                .chain(self.phones.iter().map(DeviceEntry::phone))
                .collect();
            if unplugged && crate::phone::is_phone(&self.cwd) {
                self.notify("The phone was unplugged".into());
            }
            self.leave_if_gone();
            self.with_other_pane(|a| a.leave_if_gone());
        }
        while let Ok((device, result)) = self.mounted_rx.try_recv() {
            let prompt = self.unlock_prompt.as_mut().filter(|p| p.device == device);
            match (result, prompt) {
                // The device list follows from the mount watcher
                (Ok(path), _) => {
                    self.unlock_prompt = None;
                    self.navigate_to(path);
                }
                (Err(e), Some(p)) => {
                    p.error = Some(e);
                    p.busy = false;
                }
                (Err(e), None) => self.notify(format!("Couldn't mount {device}: {e}")),
            }
        }
        while let Ok((path, hidden, generation, n)) = self.count_rx.try_recv() {
            // Counted with the hidden-files setting that's still on
            if hidden == self.show_hidden {
                self.dir_counts.insert(path, (n, generation));
            }
        }
        while let Ok(notice) = self.job_rx.try_recv() {
            self.notify(notice);
        }
        while let Ok((name, result)) = self.unmount_rx.try_recv() {
            match result {
                Ok(()) => self.notify(format!("{name} can now be safely removed")),
                Err(e) => self.notify(format!("Couldn't unmount {name}: {e}")),
            }
        }

        if let Some(rx) = &self.kdeconnect_mount_rx
            && let Ok((id, mount)) = rx.try_recv()
        {
            self.kdeconnect_mount_rx = None;
            match mount {
                Ok(path) => {
                    self.kdeconnect_mounts.insert(id, path.clone());
                    self.navigate_to(path);
                }
                Err(why) => self.notify(format!("Can't browse the phone: {why}")),
            }
        }

        if let Some(ref mut props) = self.properties {
            props.poll();
        }
    }

    /// Open the search bar, or focus it if already open.
    pub fn open_search(&mut self) {
        match &mut self.search {
            Some(s) => s.focused = true,
            None => self.search = Some(SearchState::new(self.cwd.clone())),
        }
    }

    pub fn close_search(&mut self) {
        if self.search.take().is_some_and(|s| s.has_query()) {
            self.reset_scroll();
            self.reload_dir();
        }
    }

    /// Search query/options changed: re-run, or show the folder again if
    /// the query was cleared.
    pub fn search_changed(&mut self) {
        let Some(search) = &mut self.search else { return; };
        search.mark_dirty();
        if !search.has_query() {
            search.cancel();
            // reload_dir lists the folder only while no query is active
            let s = self.search.take();
            self.reload_dir();
            self.search = s;
        }
    }

    fn poll_search(&mut self) {
        let show_hidden = self.show_hidden;
        let Some(search) = &mut self.search else { return; };
        let update = search.poll(show_hidden);
        // Cleared query: the folder listing is back; drop late results
        if !search.has_query() {
            return;
        }
        let shown = |mut entries: Vec<DirEntry>| {
            if let Some(p) = &self.pick {
                entries.retain(|e| p.shows(&e.path, e.is_dir));
            }
            entries
        };
        let entries = match update {
            SearchUpdate::None => return,
            SearchUpdate::Replace(entries) => {
                let entries = shown(entries);
                self.reset_scroll();
                self.selection = None;
                self.multi_selection.clear();
                self.selection_anchor = None;
                entries
            }
            SearchUpdate::Append(entries) => {
                let mut all = self.listing.entries.clone();
                all.extend(shown(entries));
                all
            }
        };
        let mut listing = DirListing { entries };
        self.restore_mimes(&mut listing.entries);
        crate::fs::sort_entries(&mut listing.entries, self.folders_first, &self.sort);
        self.listing_gen += 1;
        let old = std::mem::replace(&mut self.listing, listing);
        self.remap_indices(&old);
    }

    /// Diff the images rendered this frame against the previous frame.
    /// Returns rects whose Kitty placements must be deleted (or a delete-all
    /// flag for bulk changes), and invalidates the affected protocols so they
    /// re-transmit on their next render.
    /// Every image goes (the icon size changed): every image sent for a
    /// protocol can be freed, and everything is built and placed anew.
    pub fn forget_images(&mut self) {
        self.kitty_delete_all = false;
        self.kitty_free.extend(self.kitty_ids.drain().flat_map(|(_, ids)| ids));
        self.kitty_bytes.clear();
        self.kitty_parked.clear();
        self.underlays.clear();
        self.kitty_free.extend(self.sidebar_placed.drain().map(|(_, (_, _, id))| id));
        self.band_uploaded = None;
        self.band_shown = None;
        self.sidebar_icons.clear_protocols();
        self.picker_icons.clear_protocols();
        self.icon_cache.clear_protocols();
        self.thumb_cache.clear_protocols();
    }

    pub fn kitty_frame_diff(&mut self) -> (Vec<Rect>, bool) {
        const KITTY_PARK_BYTES: usize = 48 << 20;
        let mut deletions: Vec<(PathBuf, Rect)> = Vec::new();

        for (path, (rect, bg, dim)) in &self.prev_frame_images {
            match self.frame_images.get(path) {
                // Unchanged, or moved with the same variant (ratatui-image
                // re-places moved images itself).
                Some((nr, nbg, ndim)) if nbg == bg && ndim == dim && nr == rect => {}
                Some((nr, _, _)) if *nr != *rect => {}
                // Look changed (hover, selection, cut): both looks stay, so
                // going back reuses the image kitty already has. Dropping
                // them also dropped the one just sent, which was then built
                // and sent again: a flicker on every hover change
                Some(_) => {}
                // Vanished (scrolled off, dir changed, occluded by an overlay)
                None => deletions.push((path.clone(), *rect)),
            }
        }

        let delete_all = self.kitty_delete_all;
        self.prev_frame_images = std::mem::take(&mut self.frame_images);

        if delete_all {
            self.forget_images();
            return (Vec::new(), true);
        }

        // Gone from the screen: kitty keeps the images a while, so scrolling
        // back (or reopening the folder) shows them without sending them
        // again; freed oldest first past the budget. Freed at once, a quick
        // scroll up and down sent the same megabytes over and over, enough
        // load on kitty to blink the sidebar's icons
        for (path, _) in &deletions {
            self.kitty_parked.retain(|p| p != path);
            self.kitty_parked.push_back(path.clone());
        }
        if !self.kitty_parked.is_empty() {
            let shown = &self.prev_frame_images;
            self.kitty_parked.retain(|p| !shown.contains_key(p));
        }
        let mut parked: usize = self.kitty_parked.iter().filter_map(|p| self.kitty_bytes.get(p)).sum();
        while parked > KITTY_PARK_BYTES && let Some(path) = self.kitty_parked.pop_front() {
            parked -= self.kitty_bytes.remove(&path).unwrap_or(0);
            self.icon_cache.invalidate(&path);
            self.thumb_cache.invalidate(&path);
            if let Some(ids) = self.kitty_ids.remove(&path) {
                self.kitty_free.extend(ids);
            }
        }
        (deletions.into_iter().map(|(_, r)| r).collect(), false)
    }

    /// Showing a folder inside an archive (or the archive's top).
    pub fn in_archive(&self) -> bool {
        crate::vfs::in_archive(&self.cwd)
    }

    /// Nothing can change inside an archive: say so, and true, if `dir` is in one.
    pub fn refuse_read_only(&mut self, dir: &std::path::Path) -> bool {
        let inside = crate::vfs::in_archive(dir);
        if inside {
            self.notify("Archives open read-only: their contents can't be changed".into());
        }
        inside
    }

    /// Unpack files in an archive for another app to take (a drag, the
    /// clipboard) to where `vfs::unpacked_path` said they'd be.
    pub fn unpack_in_background(&self, paths: &[PathBuf]) {
        // Not whole folders off a phone: a camera folder could be gigabytes
        let on_phone_dir = |p: &PathBuf| crate::phone::is_phone(p) && self.listing.entries.iter().any(|e| &e.path == p && e.is_dir);
        let paths: Vec<PathBuf> = paths.iter().filter(|p| crate::vfs::is_virtual(p) && !on_phone_dir(p)).cloned().collect();
        if paths.is_empty() {
            return;
        }
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            for p in paths {
                if let Err(e) = crate::vfs::materialize(&p) {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let _ = tx.send(format!("Couldn't unpack {name}: {e}"));
                }
            }
        });
    }

    /// Open with the default app; a file in an archive is unpacked first.
    pub fn open_file(&mut self, path: &std::path::Path) {
        let terminal = crate::actions::terminal_bin(self);
        if !crate::vfs::is_virtual(path) {
            crate::apps::open_default(path, &terminal);
            return;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.notify(format!("Unpacking {name}\u{2026}"));
        let path = path.to_path_buf();
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let msg = match crate::vfs::materialize(&path) {
                Ok(real) => {
                    crate::apps::open_default(&real, &terminal);
                    None
                }
                Err(e) => Some(format!("Couldn't unpack {name}: {e}")),
            };
            if let Some(msg) = msg {
                let _ = tx.send(msg);
            }
        });
    }

    pub fn enter_selected(&mut self) {
        if let Some(idx) = self.selection
            && let Some(entry) = self.listing.entries.get(idx).cloned() {
                if entry.is_dir {
                    self.navigate_to(entry.path);
                } else if self.pick.is_some() {
                    crate::pick::accept(self);
                } else if crate::vfs::browsable(&entry.path) && entry.size != Some(0) {
                    self.navigate_to(entry.path);
                } else {
                    self.open_file(&entry.path);
                }
            } else if self.pick.is_some() {
                crate::pick::accept(self);
            }
    }

    pub fn move_selection(&mut self, delta: i32) {
        let len = self.listing.entries.len();
        if len == 0 { return; }
        let new_idx = match self.selection {
            None => 0,
            Some(i) => (i as i32 + delta).clamp(0, len as i32 - 1) as usize,
        };
        self.selection = Some(new_idx);
        self.ensure_selection_visible();
    }

    pub fn move_selection_cols(&mut self, delta_col: i32) {
        self.move_selection(delta_col);
    }

    pub fn move_selection_rows(&mut self, delta_row: i32) {
        if self.view_mode == ViewMode::Icons && let Some(cur) = self.selection {
            let mut idx = cur;
            for _ in 0..delta_row.unsigned_abs() {
                idx = self.icon_neighbor(idx, delta_row > 0).unwrap_or(idx);
            }
            self.move_selection(idx as i32 - cur as i32);
            return;
        }
        let cols = match self.view_mode {
            ViewMode::Details => 1,
            _ => self.grid_cols.max(1) as i32,
        };
        self.move_selection(delta_row * cols);
    }

    /// Rows up or down from the selection as an index step (Icons view
    /// steps over group headers), for extending the selection.
    pub fn row_step(&self, down: bool) -> i32 {
        if self.view_mode == ViewMode::Icons
            && let Some(cur) = self.selection
            && let Some(n) = self.icon_neighbor(cur, down)
        {
            return n as i32 - cur as i32;
        }
        let cols = self.grid_cols.max(1) as i32;
        if down { cols } else { -cols }
    }

    /// Select entry `idx`, or with `extend` everything from the anchor to it.
    pub fn select_to(&mut self, idx: usize, extend: bool) {
        let len = self.listing.entries.len();
        if len == 0 { return; }
        let idx = idx.min(len - 1);
        if extend {
            let anchor = self.selection_anchor.unwrap_or(self.selection.unwrap_or(idx));
            self.selection_anchor = Some(anchor);
            self.multi_selection = (anchor.min(idx)..=anchor.max(idx)).collect();
        } else {
            self.multi_selection.clear();
            self.selection_anchor = None;
        }
        self.selection = Some(idx);
        self.ensure_selection_visible();
    }

    /// The entry a screenful up or down from the selection.
    pub fn page_target(&self, down: bool) -> usize {
        let len = self.listing.entries.len();
        let Some(cur) = self.selection else { return 0; };
        let height = self.grid_area.height.max(1);
        match self.view_mode {
            ViewMode::Icons => {
                let mut idx = cur;
                for _ in 0..(height / self.cell_h.max(1)).max(1) {
                    match self.icon_neighbor(idx, down) {
                        Some(n) => idx = n,
                        None => return if down { len.saturating_sub(1) } else { 0 },
                    }
                }
                idx
            }
            ViewMode::Details => {
                let page = (height as usize).saturating_sub(1).max(1);
                if down { (cur + page).min(len.saturating_sub(1)) } else { cur.saturating_sub(page) }
            }
            ViewMode::Compact => {
                let cols = self.grid_cols.max(1) as usize;
                let page = (height / crate::ui::compact::COMPACT_CELL_H).max(1) as usize * cols;
                if down { (cur + page).min(len.saturating_sub(1)) } else { cur.saturating_sub(page) }
            }
        }
    }

    /// Extend the multi-selection by delta cells from the current anchor.
    pub fn extend_selection(&mut self, delta: i32) {
        let len = self.listing.entries.len();
        if len == 0 { return; }
        let anchor = self.selection_anchor.unwrap_or(self.selection.unwrap_or(0));
        self.selection_anchor = Some(anchor);
        let new_sel = (self.selection.unwrap_or(anchor) as i32 + delta)
            .clamp(0, len as i32 - 1) as usize;
        self.selection = Some(new_sel);
        let lo = anchor.min(new_sel);
        let hi = anchor.max(new_sel);
        self.multi_selection = (lo..=hi).collect();
        self.ensure_selection_visible();
    }

    pub fn reset_scroll(&mut self) {
        self.scroll_offset = 0;
        self.scroll_seen = 0;
        self.scroll_pos = 0.0;
        self.scroll_target = 0.0;
        self.scroll_sub = 0;
    }

    /// Bring the selection into view at once, without the scroll animation:
    /// for a folder that opens with something selected. The view isn't laid
    /// out for the folder until it's drawn, so drawing does it again
    /// (`reveal_selection`).
    fn jump_to_selection(&mut self) {
        self.ensure_selection_visible();
        self.scroll_pos = self.scroll_target;
        self.reveal_selection = true;
    }

    /// The view was just laid out: scroll to the selection if the folder
    /// opened with one.
    pub fn reveal_after_layout(&mut self) {
        if std::mem::take(&mut self.reveal_selection) {
            self.ensure_selection_visible();
            self.scroll_pos = self.scroll_target;
            self.tick_scroll();
        }
    }

    fn max_scroll(&self) -> f32 {
        (self.icons_height() as f32 - self.grid_area.height as f32).max(0.0)
    }

    /// Scroll the Icons view by `rows` terminal rows (animated).
    pub fn scroll_by(&mut self, rows: f32) {
        self.scroll_target = (self.scroll_target + rows).clamp(0.0, self.max_scroll());
    }

    /// Advance the scroll animation one frame. Returns whether it's moving.
    pub fn tick_scroll(&mut self) -> bool {
        let ch = self.cell_h.max(1) as usize;
        if self.view_mode != ViewMode::Icons {
            self.scroll_sub = 0;
            self.scroll_seen = self.scroll_offset;
            self.scroll_pos = (self.scroll_offset * ch) as f32;
            self.scroll_target = self.scroll_pos;
            return false;
        }
        // In Icons view scroll_offset is the band at the top, scroll_sub
        // how far into it
        let _ = ch;
        if self.scroll_offset != self.scroll_seen {
            self.scroll_pos = self.icon_bands.get(self.scroll_offset).map_or(0, |b| b.y) as f32;
            self.scroll_target = self.scroll_pos;
        }
        self.scroll_target = self.scroll_target.clamp(0.0, self.max_scroll());
        // The same ease as ever (35% of the way per 60 Hz frame), but on
        // elapsed time, so frames arriving faster don't speed it up
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.scroll_tick).as_secs_f32().min(0.05);
        self.scroll_tick = now;
        let d = self.scroll_target - self.scroll_pos;
        let moving = d.abs() >= 0.5;
        let k = 1.0 - 0.65f32.powf(dt / (1.0 / 60.0));
        self.scroll_pos = if moving { self.scroll_pos + d * k } else { self.scroll_target };
        let rows = self.scroll_pos.round().max(0.0) as usize;
        self.scroll_offset = self.band_at(rows).min(self.icon_bands.len().saturating_sub(1));
        self.scroll_sub = rows.saturating_sub(self.icon_bands.get(self.scroll_offset).map_or(0, |b| b.y)) as u16;
        self.scroll_seen = self.scroll_offset;
        moving
    }

    pub fn ensure_selection_visible(&mut self) {
        if self.view_mode == ViewMode::Icons {
            // Bring the whole item into view, animated
            let Some(idx) = self.selection else { return; };
            let ch = self.cell_h as f32;
            // Rows as they are for this listing, not the one last drawn
            self.layout_icons(self.grid_cols);
            let Some(b) = self.band_of(idx) else { return; };
            // A group's first row shows its header with it
            let header = b > 0 && self.icon_bands[b - 1].header.is_some();
            let header_h = if header { GROUP_HEADER_H as f32 } else { 0.0 };
            let top = self.icon_bands[b].y as f32 - header_h;
            let ch = ch + header_h;
            let h = self.grid_area.height as f32;
            if top < self.scroll_target {
                self.scroll_target = top;
            } else if top + ch > self.scroll_target + h {
                self.scroll_target = (top + ch - h).max(0.0);
            }
            return;
        }
        let rows_visible = match self.view_mode {
            ViewMode::Details => self.grid_area.height.saturating_sub(1) as usize,
            ViewMode::Compact => (self.grid_area.height / crate::ui::compact::COMPACT_CELL_H).max(1) as usize,
            ViewMode::Icons => (self.grid_area.height / self.cell_h).max(1) as usize,
        };
        let cols = self.grid_cols.max(1) as usize;
        if self.view_mode == ViewMode::Details {
            self.layout_details();
        }
        if let Some(idx) = self.selection {
            let row = match self.view_mode {
                ViewMode::Details => self.details_line(idx),
                _ => idx / cols,
            };
            if row < self.scroll_offset {
                self.scroll_offset = row;
            } else if rows_visible > 0 && row >= self.scroll_offset + rows_visible {
                self.scroll_offset = row + 1 - rows_visible;
            }
        }
    }

    /// Apply the inline rename. Invalid names, existing targets and failed
    /// renames keep the editor open (flagged invalid) instead of committing.
    pub fn commit_rename(&mut self) {
        let Some(state) = &mut self.rename_state else { return; };
        let Some(entry) = self.listing.entries.get(state.item_idx) else {
            self.rename_state = None;
            return;
        };

        let name = state.input.as_str();
        if name == entry.name {
            self.rename_state = None;
            return;
        }
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            state.invalid = true;
            let why = if name.is_empty() { "A name can't be empty" } else if name.contains('/') { "A name can't contain /" } else { "That name is taken by the folder itself" };
            self.notify(why.into());
            return;
        }

        let new_path = entry.path.with_file_name(name);
        let taken = format!("There is already a {name} here");
        if crate::phone::is_phone(&entry.path) {
            // It answers one thing at a time: asking now would hold the
            // window until the file being copied is through
            if crate::phone::busy() {
                self.notify("The phone is busy copying: rename when that's done".into());
                return;
            }
            if !matches!(crate::phone::stat(&new_path), Ok(None)) {
                state.invalid = true;
                self.notify(taken);
                return;
            }
            if let Err(e) = crate::phone::rename(&entry.path, name) {
                state.invalid = true;
                self.notify(format!("Couldn't rename: {e}"));
                return;
            }
            self.rename_state = None;
            self.reload_dir();
            self.select_renamed(&new_path);
            return;
        }
        if let Ok(target) = std::fs::symlink_metadata(&new_path) {
            // Allow case-only renames on case-insensitive filesystems, where
            // the "existing" target is the entry itself.
            use std::os::unix::fs::MetadataExt;
            let same_file = std::fs::symlink_metadata(&entry.path)
                .is_ok_and(|m| m.dev() == target.dev() && m.ino() == target.ino());
            if !same_file {
                tracing::warn!("rename: {:?} already exists", new_path);
                state.invalid = true;
                self.notify(taken);
                return;
            }
        }

        if let Err(e) = std::fs::rename(&entry.path, &new_path) {
            tracing::error!("rename: {e}");
            state.invalid = true;
            self.notify(format!("Couldn't rename: {e}"));
            return;
        }
        let label = format!("rename to {}", new_path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
        self.remember_undo(label, vec![crate::fileops::Undo::Moved { from: entry.path.clone(), to: new_path.clone() }]);
        self.rename_state = None;
        self.reload_dir();
        self.select_renamed(&new_path);
    }

    /// The renamed item stays the selection, and in view where its new
    /// name sorts.
    fn select_renamed(&mut self, new_path: &std::path::Path) {
        self.selection = self.listing.entries.iter().position(|e| e.path == new_path);
        self.selection_anchor = self.selection;
        self.multi_selection.clear();
        self.ensure_selection_visible();
    }

    /// Recompute path completions from the current `path_bar_input`:
    /// folders in the typed parent (itself matched loosely) whose names
    /// start with, contain or roughly spell the last part, best first.
    pub fn update_path_completions(&mut self) {
        let input = self.path_bar_input.trim();
        let (parent, last) = match input.rsplit_once('/') {
            Some((p, l)) => (if p.is_empty() { "/" } else { p }, l),
            None => ("/", input),
        };
        self.path_completions = crate::fs::pathmatch::resolve(std::path::Path::new(parent))
            .map(|dir| crate::fs::pathmatch::candidates(&dir, last, 10))
            .unwrap_or_default();
        self.path_completion_sel = None;
    }

    /// Open the path bar for editing (Ctrl+L / Alt+D / click).
    pub fn start_path_edit(&mut self) {
        self.path_bar_editing = true;
        // With the trailing slash the breadcrumbs show, ready for a child name
        let mut input = self.cwd.to_string_lossy().to_string();
        if !input.ends_with('/') {
            input.push('/');
        }
        self.path_bar_input = input;
        self.path_bar_cursor = self.path_bar_input.len();
        self.path_bar_all = true;
        crate::lineedit::forget();
        self.path_completions.clear();
        self.path_completion_sel = None;
    }

    pub fn cancel_path_edit(&mut self) {
        self.path_bar_editing = false;
        self.path_bar_all = false;
        self.path_bar_input.clear();
        self.path_completions.clear();
        self.path_completion_sel = None;
    }

    /// What a drag of entry `idx` carries: the whole selection when it's
    /// part of it, else the entry alone.
    pub fn drag_paths(&self, idx: usize) -> Vec<PathBuf> {
        if self.multi_selection.contains(&idx) {
            crate::actions::selected_paths(self)
        } else {
            self.listing.entries.get(idx).map(|e| vec![e.path.clone()]).unwrap_or_default()
        }
    }

    pub fn execute_drop(&mut self, src_idx: usize, dst_idx: usize, copy: bool) {
        let Some(dst) = self.listing.entries.get(dst_idx).filter(|e| e.is_dir).map(|e| e.path.clone()) else { return; };
        let sources: Vec<PathBuf> = self.drag_paths(src_idx).into_iter()
            .filter(|s| *s != dst && !dst.starts_with(s))
            .collect();
        if sources.is_empty() {
            return;
        }
        if copy {
            self.fileops.copy(sources, &dst);
        } else {
            self.fileops.move_to(sources, &dst);
        }
    }
}

/// Ask for item counts of folders shown in Details, unless already known
/// for this generation or asked for.
impl App {
    pub fn want_counts(&mut self, folders: &[PathBuf]) {
        for path in folders {
            let fresh = self.dir_counts.get(path).is_some_and(|&(_, g)| g >= self.count_gen);
            if fresh || self.count_asked.get(path) == Some(&self.count_gen) {
                continue;
            }
            self.count_asked.insert(path.clone(), self.count_gen);
            let _ = self.count_tx.send((path.clone(), self.show_hidden, self.count_gen));
        }
    }
}

/// Background counter of folder items (Details view sizes), so a slow or
/// dead network folder never stalls drawing.
#[allow(clippy::type_complexity)]
fn spawn_counter() -> (mpsc::Sender<(PathBuf, bool, u64)>, mpsc::Receiver<(PathBuf, bool, u64, Option<usize>)>) {
    let (tx, rx) = mpsc::channel::<(PathBuf, bool, u64)>();
    let (out_tx, out_rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((path, hidden, generation)) = rx.recv() {
            let n = match std::fs::read_dir(&path) {
                Ok(rd) => Some(rd.filter_map(|d| d.ok())
                    .filter(|d| hidden || !d.file_name().to_string_lossy().starts_with('.'))
                    .count()),
                Err(_) => crate::vfs::read_dir(&path, hidden).ok().map(|e| e.len()),
            };
            if out_tx.send((path, hidden, generation, n)).is_err() {
                break;
            }
        }
    });
    (tx, out_rx)
}

/// Background lister for prefetching: a folder's first items roughly as
/// they'll show (folders first, by name), with their guessed mime types.
fn spawn_prefetch_lister() -> (mpsc::Sender<(PathBuf, bool)>, mpsc::Receiver<Vec<PrefetchItem>>) {
    let (tx, rx) = mpsc::channel::<(PathBuf, bool)>();
    let (out_tx, out_rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((dir, show_hidden)) = rx.recv() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut items: Vec<(PathBuf, bool)> = rd.take(2000).flatten()
                .filter(|e| show_hidden || !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| { let p = e.path(); let d = p.is_dir(); (p, d) })
                .collect();
            items.sort_by_cached_key(|(p, d)| (!*d, p.file_name().map(|n| n.to_string_lossy().to_lowercase())));
            let children = items.into_iter().take(48)
                .map(|(p, d)| { let m = if d { None } else { crate::mime::guess_by_name(&p) }; (p, d, m) })
                .collect();
            if out_tx.send(children).is_err() {
                break;
            }
        }
    });
    (tx, out_rx)
}

/// The least time between two background relistings of a folder.
const RELIST_GAP: std::time::Duration = std::time::Duration::from_millis(150);

/// A background relisting of `dir`, and what it was listed for.
struct Relisted {
    dir: PathBuf,
    hidden: bool,
    folders_first: bool,
    sort: SortState,
    listing_gen: u64,
    listing: anyhow::Result<DirListing>,
    free: Option<u64>,
}

fn free_space(path: &std::path::Path) -> Option<u64> {
    let st = nix::sys::statvfs::statvfs(path).ok()?;
    Some(st.blocks_available() as u64 * st.fragment_size() as u64)
}



