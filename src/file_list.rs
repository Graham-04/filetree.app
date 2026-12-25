use crate::{
    extraction::{Extractions, Zip},
    file_tags::{self, Tag},
    motion::{self, Presence},
    native_icons,
    search_input::SearchInput,
    storage::View,
    ui::{self, dp, radius, row, text_size},
};
use anyhow::Context as _;
use chrono::{DateTime, Local};
use gpui::{
    Animation, AnimationExt, App, BorderStyle, Bounds, Context, CursorStyle, DispatchPhase, Entity,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, IntoElement, KeyBinding, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, Render, ScrollHandle, SharedString,
    Subscription, Task, UniformListScrollHandle, Window, actions, canvas, div, ease_in_out, point,
    prelude::*, px, quad, relative, rgb, rgba, size, uniform_list,
};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
    time::{Duration, Instant, SystemTime},
};

actions!(
    file_list,
    [
        SelectAll,
        ClearSelection,
        OpenSelected,
        SelectPrevious,
        SelectNext,
        ExtendPrevious,
        ExtendNext,
        SelectFirst,
        SelectLast,
        SelectLeft,
        SelectRight,
        ExtendLeft,
        ExtendRight,
        QuickLookSelected,
        TrashSelected,
        CopySelectedPaths,
        NewFolder,
        CommitRename,
        CancelRename,
        RenameSelected
    ]
);

pub(super) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-a", SelectAll, Some("FileList")),
        KeyBinding::new("escape", ClearSelection, Some("FileList")),
        KeyBinding::new("enter", RenameSelected, Some("FileList")),
        KeyBinding::new("cmd-down", OpenSelected, Some("FileList")),
        KeyBinding::new("up", SelectPrevious, Some("FileList")),
        KeyBinding::new("down", SelectNext, Some("FileList")),
        KeyBinding::new("shift-up", ExtendPrevious, Some("FileList")),
        KeyBinding::new("shift-down", ExtendNext, Some("FileList")),
        KeyBinding::new("alt-up", SelectFirst, Some("FileList")),
        KeyBinding::new("alt-down", SelectLast, Some("FileList")),
        // Across tiles; rows ignore them.
        KeyBinding::new("left", SelectLeft, Some("FileList")),
        KeyBinding::new("right", SelectRight, Some("FileList")),
        KeyBinding::new("shift-left", ExtendLeft, Some("FileList")),
        KeyBinding::new("shift-right", ExtendRight, Some("FileList")),
        KeyBinding::new("space", QuickLookSelected, Some("FileList")),
        KeyBinding::new("cmd-backspace", TrashSelected, Some("FileList")),
        KeyBinding::new("alt-cmd-c", CopySelectedPaths, Some("FileList")),
        KeyBinding::new("shift-cmd-n", NewFolder, Some("FileList")),
        KeyBinding::new("r", RenameSelected, Some("FileList")),
        KeyBinding::new("enter", CommitRename, Some("Rename")),
        KeyBinding::new("escape", CancelRename, Some("Rename")),
    ]);
}

/// How a folder sorts until a column heading is clicked: most recently
/// modified first, so what was just worked on is at the top.
const DEFAULT_SORT: Column = Column::Modified;
const DEFAULT_ASCENDING: bool = false;

/// The list's padding left and right of the rows or tiles.
const INSET: f32 = 14.;
/// Each tile's cell, including the space around it, and its icon.
const TILE_WIDTH: f32 = 104.;
const TILE_HEIGHT: f32 = 112.;
const TILE_ICON: f32 = 64.;
/// How much narrower than its tile a name's text is: the gap between
/// neighbors and the padding inside the name's highlight.
const TILE_NAME_MARGIN: f32 = 18.;

/// What the list asks the browser to do. The list owns selection and inline
/// editing; the browser performs file operations and shows menus.
pub(super) enum Request {
    /// Double-click, Enter, or ⌘↓.
    Open(Vec<PathBuf>),
    ExtractionFinished,
    QuickLook(Vec<PathBuf>),
    Trash(Vec<PathBuf>),
    CopyPath(Vec<PathBuf>),
    NewFolder,
    /// An inline rename was committed with a changed name.
    Rename {
        from: PathBuf,
        name: String,
    },
    /// Files dropped from this list, another tab, or any app. `into` is the
    /// folder row they were dropped on, or `None` for the list itself.
    Drop {
        paths: Vec<PathBuf>,
        into: Option<PathBuf>,
    },
    /// A drag of these paths out of the list ended, wherever it dropped.
    DragEnded(Vec<PathBuf>),
    /// A right-click at `position` (window coordinates). `paths` is the
    /// selection it applies to, empty on blank space.
    ContextMenu {
        position: Point<Pixels>,
        paths: Vec<PathBuf>,
    },
}

impl EventEmitter<Request> for FileList {}

/// An inline rename in progress.
struct Renaming {
    path: PathBuf,
    editor: Entity<SearchInput>,
    _blur: Subscription,
}

/// Folders browse in place; files and packages such as `.app` bundles open
/// in their default application.
pub(super) fn opens_as_folder(path: &Path) -> anyhow::Result<bool> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("Could not access {}", path.display()))?;
    Ok(metadata.is_dir() && !is_package(path))
}

fn is_package(path: &std::path::Path) -> bool {
    use cocoa::base::{NO, id, nil};
    use objc::{class, msg_send, sel, sel_impl};
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: NSWorkspace package lookup is thread-safe. Drain temporary
    // Foundation objects on the worker that performed the lookup.
    unsafe {
        let _pool = objc::rc::StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
        let manager: id = msg_send![class!(NSFileManager), defaultManager];
        let native_path: id = msg_send![manager,
            stringWithFileSystemRepresentation: bytes.as_ptr().cast::<std::ffi::c_char>()
            length: bytes.len()
        ];
        if native_path == nil {
            return false;
        }
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let package: cocoa::base::BOOL = msg_send![workspace, isFilePackageAtPath: native_path];
        package != NO
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct FileEntry {
    pub name: SharedString,
    pub path: PathBuf,
    sort_name: String,
    modified: Option<SystemTime>,
    bytes: Option<u64>,
    icon: native_icons::FileIcon,
    package: bool,
    /// A folder that accepts drops: not a package such as `.app`.
    drop_target: bool,
}

/// A folder macOS privacy settings keep the app out of, and the setting that
/// lets it in.
#[derive(Clone, Debug)]
pub(super) struct NoAccess {
    name: String,
    setting: PrivacySetting,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum PrivacySetting {
    /// Desktop, Documents, Downloads, and volumes each have their own switch.
    FilesAndFolders,
    /// Everything else protected, such as the Trash.
    FullDiskAccess,
}

impl PrivacySetting {
    fn label(self) -> &'static str {
        match self {
            Self::FilesAndFolders => "Files and Folders",
            Self::FullDiskAccess => "Full Disk Access",
        }
    }

    /// Opens System Settings at this pane of Privacy & Security.
    fn open(self) {
        let pane = match self {
            Self::FilesAndFolders => "Privacy_FilesAndFolders",
            Self::FullDiskAccess => "Privacy_AllFiles",
        };
        let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
        if let Err(error) = std::process::Command::new("/usr/bin/open").arg(url).spawn() {
            eprintln!("Could not open System Settings: {error}");
        }
    }
}

impl std::fmt::Display for NoAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Filetree doesn’t have access to “{}”. Allow it in System Settings › Privacy & \
             Security › {}.",
            self.name,
            self.setting.label()
        )
    }
}

impl std::error::Error for NoAccess {}

/// What the list shows in place of rows when it has none.
#[derive(Clone)]
enum Message {
    Text(SharedString),
    NoAccess(NoAccess),
}

pub(super) fn read_directory(
    directory: &Path,
    cancelled: &AtomicBool,
    preview: impl FnOnce(Vec<FileEntry>),
) -> anyhow::Result<Vec<FileEntry>> {
    fsearch::no_materialize();
    let listing = match fs::read_dir(directory) {
        Ok(listing) => listing,
        // Denied by macOS privacy settings (or plain permissions): say where
        // to grant access rather than showing "Operation not permitted".
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let name = directory
                .file_name()
                .unwrap_or(directory.as_os_str())
                .to_string_lossy();
            // Desktop, Documents, Downloads, and volumes have their own
            // switches; everything else protected, such as the Trash, needs
            // Full Disk Access.
            let own_switch = ["Desktop", "Documents", "Downloads"].contains(&name.as_ref())
                || directory.starts_with("/Volumes");
            let setting = if own_switch {
                PrivacySetting::FilesAndFolders
            } else {
                PrivacySetting::FullDiskAccess
            };
            let name = if name == ".Trash" {
                "Trash".into()
            } else {
                name.into_owned()
            };
            return Err(NoAccess { name, setting }.into());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {}", directory.display()));
        }
    };
    let mut paths = Vec::new();
    let mut first = Vec::new();
    let mut preview = Some(preview);
    for entry in listing {
        anyhow::ensure!(!cancelled.load(AtomicOrdering::Relaxed), "Read cancelled");
        paths.push(
            entry
                .with_context(|| format!("Could not finish reading {}", directory.display()))?
                .path(),
        );
        if paths.len() == 128
            && let Some(send) = preview.take()
        {
            first = read_entries(std::mem::take(&mut paths), cancelled)?;
            send(first.clone());
        }
    }
    // Sorted in the default order here, off the UI thread, so the list's own
    // sort finds it already in order.
    let mut entries = if first.is_empty() {
        read_entries(paths, cancelled)?
    } else {
        first.extend(read_entries(paths, cancelled)?);
        first
    };
    entries.sort_unstable_by(|a, b| compare_entries(a, b, DEFAULT_SORT, DEFAULT_ASCENDING));
    Ok(entries)
}

// Do not tie up the shared Rayon pool with removable media. A blocked
// syscall cannot be interrupted, but the next entry can be skipped.
pub(super) fn read_entries(
    paths: Vec<PathBuf>,
    cancelled: &AtomicBool,
) -> anyhow::Result<Vec<FileEntry>> {
    use rayon::prelude::*;
    let read = |path| {
        anyhow::ensure!(!cancelled.load(AtomicOrdering::Relaxed), "Read cancelled");
        Ok(FileEntry::read(path))
    };
    if paths
        .first()
        .is_some_and(|path| path.starts_with("/Volumes"))
    {
        paths.into_iter().map(read).collect()
    } else {
        paths.into_par_iter().with_min_len(256).map(read).collect()
    }
}

impl FileEntry {
    pub(super) fn read(path: PathBuf) -> Self {
        let name: SharedString = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
        let link = fs::symlink_metadata(&path).ok();
        // Only links need a second read, for the size and date of their target.
        let target = match &link {
            Some(meta) if meta.file_type().is_symlink() => fs::metadata(&path).ok(),
            _ => link.clone(),
        };
        let folder = target.as_ref().is_some_and(|meta| meta.is_dir());
        let package = folder && path.extension().is_some() && is_package(&path);
        FileEntry {
            drop_target: folder && !package,
            icon: native_icons::FileIcon::classify(&path, link.as_ref()),
            package,
            sort_name: name.to_lowercase(),
            name,
            modified: target.as_ref().and_then(|meta| meta.modified().ok()),
            bytes: target
                .as_ref()
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len()),
            path,
        }
    }
}

/// Drops dotfiles. In a folder only the entry's own name counts, so browsing
/// inside a hidden folder still lists it; search results also drop anything
/// inside a hidden folder. Returns the same listing when nothing is hidden.
pub(super) fn without_hidden(entries: Rc<[FileEntry]>, in_search: bool) -> Rc<[FileEntry]> {
    use std::os::unix::ffi::OsStrExt;
    let hidden = |entry: &FileEntry| {
        if in_search {
            entry
                .path
                .components()
                .any(|component| component.as_os_str().as_bytes().starts_with(b"."))
        } else {
            entry.name.starts_with('.')
        }
    };
    if !entries.iter().any(hidden) {
        return entries;
    }
    entries
        .iter()
        .filter(|entry| !hidden(entry))
        .cloned()
        .collect()
}

/// Untrusted file dates may exceed Chrono's range. Round down to a
/// whole second, including before the Unix epoch.
pub(super) fn local_date(time: SystemTime) -> Option<DateTime<Local>> {
    let seconds = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(delta) => i64::try_from(delta.as_secs()).ok()?,
        Err(error) => {
            let delta = error.duration();
            -i64::try_from(delta.as_secs()).ok()? - i64::from(delta.subsec_nanos() != 0)
        }
    };
    let utc = DateTime::from_timestamp(seconds, 0)?;
    let local = utc.with_timezone(&Local);
    utc.naive_utc().checked_add_offset(*local.offset())?;
    Some(local)
}

/// Local-time modification label, using Today and Yesterday for recent dates.
fn modified_label(modified: Option<SystemTime>, today: chrono::NaiveDate) -> SharedString {
    let Some(date) = modified.and_then(local_date) else {
        return "—".into();
    };
    let format = if date.date_naive() == today {
        "Today, %-I:%M %p"
    } else if today.pred_opt() == Some(date.date_naive()) {
        "Yesterday, %-I:%M %p"
    } else {
        "%b %-d, %Y, %-I:%M %p"
    };
    date.format(format).to_string().into()
}

pub(super) fn format_size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    for unit in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        value /= 1000.;
        if value < 1000. || unit == "EB" {
            return format!("{value:.1} {unit}");
        }
    }
    unreachable!("all u64 sizes fit the unit scale")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Column {
    Name,
    Modified,
    Size,
}

fn optional_cmp<T: Ord>(a: Option<T>, b: Option<T>, ascending: bool) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            if ascending {
                a.cmp(&b)
            } else {
                b.cmp(&a)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_entries(a: &FileEntry, b: &FileEntry, column: Column, ascending: bool) -> Ordering {
    let primary = match column {
        Column::Name => {
            if ascending {
                a.sort_name.cmp(&b.sort_name)
            } else {
                b.sort_name.cmp(&a.sort_name)
            }
        }
        Column::Modified => optional_cmp(a.modified, b.modified, ascending),
        Column::Size => optional_cmp(a.bytes, b.bytes, ascending),
    };
    primary
        .then_with(|| a.sort_name.cmp(&b.sort_name))
        .then_with(|| a.path.cmp(&b.path))
}

struct ColumnResize {
    column: Column,
    start_x: Pixels,
    width: f32,
}

// Sorted, disjoint half-open ranges. Selecting a million contiguous files
// takes one range; membership is a binary search rather than a per-file set.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Selection(Vec<Range<usize>>);

impl Selection {
    fn contains(&self, index: usize) -> bool {
        let slot = self.0.partition_point(|range| range.end <= index);
        self.0.get(slot).is_some_and(|range| range.contains(&index))
    }

    fn replace(&mut self, range: Range<usize>) {
        self.0.clear();
        if !range.is_empty() {
            self.0.push(range);
        }
    }

    fn add(&mut self, mut range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let start = self.0.partition_point(|item| item.end < range.start);
        let mut end = start;
        while end < self.0.len() && self.0[end].start <= range.end {
            range.start = range.start.min(self.0[end].start);
            range.end = range.end.max(self.0[end].end);
            end += 1;
        }
        self.0.splice(start..end, [range]);
    }

    fn toggle(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let mut edges: Vec<usize> = self
            .0
            .iter()
            .flat_map(|item| [item.start, item.end])
            .collect();
        for point in [range.start, range.end] {
            let index = edges.partition_point(|edge| *edge < point);
            edges.insert(index, point);
        }
        self.0.clear();
        let mut open = None;
        let mut index = 0;
        while index < edges.len() {
            let point = edges[index];
            let mut end = index + 1;
            while end < edges.len() && edges[end] == point {
                end += 1;
            }
            if (end - index) % 2 == 1 {
                if let Some(start) = open.take() {
                    self.0.push(start..point);
                } else {
                    open = Some(point);
                }
            }
            index = end;
        }
    }
}

fn selection_in_order(order: &[usize], selected_entries: &[bool]) -> Selection {
    let mut selection = Selection::default();
    let mut start = None;
    for (row, entry) in order.iter().enumerate() {
        if selected_entries[*entry] {
            start.get_or_insert(row);
        } else if let Some(first) = start.take() {
            selection.0.push(first..row);
        }
    }
    if let Some(first) = start {
        selection.0.push(first..order.len());
    }
    selection
}

struct Drag {
    origin: Point<Pixels>,
    current: Point<Pixels>,
    baseline: Selection,
    extend: bool,
    toggle: bool,
    active: bool,
    /// Under the marquee: one range of rows, or a block of tiles.
    hits: Selection,
    last_frame: Instant,
    /// The row or tile height it started with; a zoom ends it.
    row_height: Pixels,
}

pub(super) struct FileList {
    view: View,
    entries: Rc<[FileEntry]>,
    details: HashMap<PathBuf, (Vec<Tag>, native_icons::FileIcon)>,
    details_task: Option<Task<()>>,
    order: Vec<usize>,
    sort_column: Column,
    ascending: bool,
    explicit_sort: bool,
    extractions: Extractions,
    modified_width: f32,
    size_width: f32,
    resizing: Option<ColumnResize>,
    message: Option<Message>,
    /// Pending until a load runs long enough to deserve the bar, so quick
    /// results never flash it.
    loading: Option<Task<()>>,
    show_loading: bool,
    scroll: ScrollHandle,
    virtual_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    selected: Selection,
    anchor: Option<usize>,
    searching: bool,
    search_limit: Option<usize>,
    reveal_scroll: bool,
    drag: Option<Drag>,
    /// Refreshed rows waiting for a gesture to end, and the empty-list message.
    pending_entries: Option<(Rc<[FileEntry]>, &'static str)>,
    renaming: Option<Renaming>,
    /// A press on a row that may become a file drag.
    press: Option<Press>,
    /// Paths in a native drag that has not ended yet.
    dragging_out: Option<Vec<PathBuf>>,
    presented: bool,
    tile_motion: TileMotion,
    view_fade: Option<ViewFade>,
}

/// A mouse press on a row, until it is released or becomes a drag.
struct Press {
    origin: Point<Pixels>,
    /// A plain press on an already selected row keeps the whole selection,
    /// so it can be dragged, and selects only that row on release.
    collapse_to: Option<DisplayedItem>,
}

/// Retain the identity drawn in a hitbox across scrolling and folder refreshes.
#[derive(Clone)]
struct DisplayedItem {
    row: usize,
    path: PathBuf,
}

impl DisplayedItem {
    fn resolve(&self, entries: &[FileEntry], order: &[usize]) -> Option<usize> {
        if order
            .get(self.row)
            .is_some_and(|&i| entries[i].path == self.path)
        {
            Some(self.row)
        } else {
            order.iter().position(|&i| entries[i].path == self.path)
        }
    }
}

impl FileList {
    pub(super) fn position(&self) -> Option<crate::history::Position> {
        (self.loading.is_none() || !self.entries.is_empty()).then(|| {
            crate::history::Position::capture(
                self.scroll.offset(),
                self.selected_rows()
                    .map(|row| self.entries[self.order[row]].path.as_path()),
                self.anchor
                    .and_then(|row| self.order.get(row))
                    .map(|index| self.entries[*index].path.as_path()),
            )
        })
    }

    pub(super) fn restore(&mut self, position: crate::history::Position, cx: &mut Context<Self>) {
        self.reveal_paths(&position.selected, cx);
        if let Some(anchor) = position.anchor
            && let Some(row) = self
                .order
                .iter()
                .position(|&i| self.entries[i].path == anchor)
        {
            self.anchor = Some(row);
        }
        if let Some(offset) = position.offset {
            self.reveal_scroll = false;
            self.scroll.set_offset(offset);
        }
    }

    pub(super) fn package(&self, path: &Path) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.path == path && entry.package)
    }

    // Only request Finder tags and custom icons for rows on screen. Keep
    // one batch in flight and discard its task when the listing changes.
    fn load_details(&mut self, rows: Range<usize>, cx: &mut Context<Self>) {
        if self.details_task.is_some() {
            return;
        }
        let items: Vec<_> = rows
            .filter_map(|row| {
                let entry = &self.entries[*self.order.get(row)?];
                (!self.details.contains_key(&entry.path))
                    .then(|| (entry.path.clone(), entry.icon.clone()))
            })
            .collect();
        if items.is_empty() {
            return;
        }
        let worker = cx.background_executor().clone();
        if self.details.len() > 2048 {
            self.details.clear();
        }
        self.details_task = Some(cx.spawn(async move |this, cx| {
            let details = worker
                .spawn(async move {
                    fsearch::no_materialize();
                    items
                        .into_iter()
                        .map(|(path, icon)| {
                            let tags = file_tags::read(&path).unwrap_or_default();
                            (path, (tags, icon.with_custom_icon()))
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.details_task = None;
                this.details.extend(details);
                cx.notify();
            });
        }));
    }

    fn icon(&self, entry: &FileEntry) -> native_icons::FileIcon {
        self.details
            .get(&entry.path)
            .map(|(_, icon)| icon)
            .unwrap_or(&entry.icon)
            .clone()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn contains_paths(&self, paths: &HashSet<&Path>) -> bool {
        self.entries
            .iter()
            .any(|entry| paths.contains(entry.path.as_path()))
    }

    pub(super) fn new(entries: Rc<[FileEntry]>, view: View, cx: &mut Context<Self>) -> Self {
        let virtual_scroll = UniformListScrollHandle::new();
        let scroll = virtual_scroll.0.borrow().base_handle.clone();
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_unstable_by(|a, b| {
            compare_entries(&entries[*a], &entries[*b], DEFAULT_SORT, DEFAULT_ASCENDING)
        });
        Self {
            view,
            entries,
            details: HashMap::new(),
            details_task: None,
            order,
            sort_column: DEFAULT_SORT,
            ascending: DEFAULT_ASCENDING,
            explicit_sort: false,
            extractions: Extractions::default(),
            modified_width: 188.,
            size_width: 92.,
            resizing: None,
            message: None,
            loading: None,
            show_loading: false,
            scroll,
            virtual_scroll,
            focus: cx.focus_handle(),
            selected: Selection::default(),
            anchor: None,
            searching: false,
            search_limit: None,
            reveal_scroll: false,
            drag: None,
            pending_entries: None,
            renaming: None,
            press: None,
            dragging_out: None,
            presented: false,
            tile_motion: TileMotion::default(),
            view_fade: None,
        }
    }

    /// Shows the folder as rows or tiles, from the top.
    pub(super) fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.view == view {
            return;
        }
        // Fade the two layouts as units. An unfinished fade turns back from
        // where it is: the layout it was leaving returns with the scroll
        // position it kept.
        let (incoming, mut tiles) = match self.view_fade.take() {
            Some(fade) => (fade.scroll, fade.tiles),
            None => (
                UniformListScrollHandle::new(),
                Presence::lasting(self.view == View::Tiles, VIEW_FADE),
            ),
        };
        let previous = std::mem::replace(&mut self.virtual_scroll, incoming);
        self.scroll = self.virtual_scroll.0.borrow().base_handle.clone();
        if self.presented && !self.entries.is_empty() && !motion::reduced() {
            tiles.set(view == View::Tiles);
            self.view_fade = Some(ViewFade {
                view: self.view,
                scroll: previous,
                tiles,
            });
        }
        self.tile_motion = TileMotion::default();
        self.view = view;
        self.drag = None;
        cx.notify();
    }

    /// Items per line: tiles that fit the list's width, or one row.
    fn columns(&self, window: &Window) -> usize {
        match self.view {
            View::List => 1,
            View::Tiles => Tiles::new(self.scroll.bounds().size.width, window).columns,
        }
    }

    /// The height of one line of rows or tiles.
    fn line_height(&self, window: &Window) -> Pixels {
        let height = dp(match self.view {
            View::List => row::HEIGHT,
            View::Tiles => TILE_HEIGHT,
        })
        .to_pixels(window.rem_size());
        // UniformList lays out each line as a root and repeats its rounded height.
        (height * window.scale_factor()).round() / window.scale_factor()
    }

    /// Shows why the folder could not be listed: a way into System Settings
    /// when macOS privacy settings are the reason, otherwise the error.
    pub(super) fn set_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.message = Some(match error.downcast_ref::<NoAccess>() {
            Some(no_access) => Message::NoAccess(no_access.clone()),
            None => Message::Text(format!("{error:#}").into()),
        });
        self.stop_loading();
        cx.notify();
    }

    /// Shows a thin indeterminate bar at the top once a load takes over 150ms.
    pub(super) fn start_loading(&mut self, cx: &mut Context<Self>) {
        self.set_entries(Rc::from([]), cx);
        self.loading = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.show_loading = true;
                cx.notify();
            });
        }));
    }

    pub(super) fn preview(&mut self, entries: Rc<[FileEntry]>, cx: &mut Context<Self>) {
        if self.loading.is_some() && self.entries.is_empty() {
            self.entries = entries;
            self.order = (0..self.entries.len()).collect();
            self.reorder();
            cx.notify();
        }
    }

    fn stop_loading(&mut self) {
        self.loading = None;
        self.show_loading = false;
    }

    pub(super) fn expect_extractions(&mut self, archives: Vec<Zip>) {
        for zip in archives {
            self.extractions.expect(zip, &self.entries);
        }
    }

    pub(super) fn consume_extraction_reveal(&mut self, path: &Path) -> bool {
        self.extractions.consume_reveal(path)
    }

    fn arrange_extractions(
        &mut self,
        selected: &HashSet<&Path>,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let arrivals = self
            .extractions
            .arrange(&self.entries, &mut self.order, selected);
        for _ in 0..arrivals.count {
            cx.emit(Request::ExtractionFinished);
        }
        arrivals.select
    }

    /// Refreshed rows for the same folder or search retain selection by path,
    /// sorting, and scroll offset. Let an in-progress gesture finish against
    /// the rows it started with.
    pub(super) fn reconcile_entries(
        &mut self,
        entries: Rc<[FileEntry]>,
        empty_message: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.details.clear();
        self.details_task = None;
        self.stop_loading();
        self.pending_entries = Some((entries, empty_message));
        if self.drag.is_none() && self.resizing.is_none() {
            self.apply_pending_entries(cx);
        }
        cx.notify();
    }

    fn apply_pending_entries(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((entries, empty_message)) = self.pending_entries.take() else {
            return false;
        };
        self.message = entries
            .is_empty()
            .then(|| Message::Text(empty_message.into()));
        if self.entries == entries {
            return false;
        }
        // Keep the old listing alive just for this reconciliation. A full
        // selection needs one borrowed key per file, not another copy of every path.
        let previous = self.entries.clone();
        let selected: HashSet<_> = self
            .selected_rows()
            .map(|row| previous[self.order[row]].path.as_path())
            .collect();
        let anchor = self
            .anchor
            .and_then(|row| self.order.get(row))
            .map(|entry| self.entries[*entry].path.clone());
        if self.view == View::Tiles {
            self.remember_tiles();
        }
        self.entries = entries;
        self.order = (0..self.entries.len()).collect();
        if self.explicit_sort {
            self.reorder();
        }
        if let Some(row) = self.arrange_extractions(&selected, cx) {
            self.selected.replace(row..row + 1);
            self.anchor = Some(row);
            self.reveal_scroll = true;
            return true;
        }
        if selected.is_empty() && anchor.is_none() {
            return true;
        }
        let selected_entries: Vec<_> = self
            .entries
            .iter()
            .map(|entry| selected.contains(entry.path.as_path()))
            .collect();
        self.selected = selection_in_order(&self.order, &selected_entries);
        self.anchor = anchor.and_then(|path| {
            self.order
                .iter()
                .position(|entry| self.entries[*entry].path == path)
        });
        true
    }

    pub(super) fn show_search_results(
        &mut self,
        entries: Rc<[FileEntry]>,
        limit: Option<usize>,
        quiet: bool,
        cx: &mut Context<Self>,
    ) {
        if quiet {
            self.reconcile_entries(entries, "No matching files", cx);
        } else {
            let empty = entries.is_empty();
            self.set_entries(entries, cx);
            if empty {
                self.message = Some(Message::Text("No matching files".into()));
            }
        }
        self.searching = true;
        self.search_limit = limit;
    }

    /// Folder rows arrive in modified order, searches in relevance order.
    pub(super) fn set_entries(&mut self, entries: Rc<[FileEntry]>, cx: &mut Context<Self>) {
        if self.view == View::Tiles && !Rc::ptr_eq(&self.entries, &entries) {
            self.remember_tiles();
        }
        self.message = None;
        self.searching = false;
        self.extractions = Extractions::default();
        self.search_limit = None;
        self.details.clear();
        self.details_task = None;
        self.renaming = None;
        self.stop_loading();
        self.virtual_scroll.0.borrow_mut().deferred_scroll_to_item = None;
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.entries = entries;
        self.order = (0..self.entries.len()).collect();
        self.selected = Selection::default();
        self.anchor = None;
        self.reveal_scroll = false;
        self.drag = None;
        self.pending_entries = None;
        self.press = None;
        if self.explicit_sort {
            self.reorder();
        }
        cx.notify();
    }

    fn reorder(&mut self) {
        self.order.sort_unstable_by(|a, b| {
            compare_entries(
                &self.entries[*a],
                &self.entries[*b],
                self.sort_column,
                self.ascending,
            )
        });
    }

    fn sort(&mut self, column: Column, cx: &mut Context<Self>) {
        self.finish_drag(cx);
        self.extractions = Extractions::default();
        self.explicit_sort = true;
        let mut selected = vec![false; self.entries.len()];
        for (row, entry) in self.order.iter().enumerate() {
            selected[*entry] = self.selected.contains(row);
        }
        let anchor = self.anchor.and_then(|row| self.order.get(row)).copied();
        if column == self.sort_column {
            self.ascending = !self.ascending;
        } else {
            self.sort_column = column;
            self.ascending = column == Column::Name;
        }
        self.reorder();
        self.selected = selection_in_order(&self.order, &selected);
        self.anchor = anchor.and_then(|entry| self.order.iter().position(|index| *index == entry));
        self.scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    fn resize_columns(&mut self, event: &MouseMoveEvent, window: &Window, cx: &mut Context<Self>) {
        let Some(resize) = &self.resizing else {
            return;
        };
        if !event.dragging() {
            self.end_drag(cx);
            return;
        }
        let scale = f32::from(dp(1.).to_pixels(window.rem_size()));
        let width = resize.width - f32::from(event.position.x - resize.start_x) / scale;
        match resize.column {
            Column::Modified => self.modified_width = width.clamp(136., 320.),
            Column::Size => self.size_width = width.clamp(64., 180.),
            Column::Name => {}
        }
        cx.notify();
    }

    fn column_header(
        &self,
        label: &'static str,
        column: Column,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.sort_column == column;
        div()
            .id(label)
            .relative()
            .h_full()
            .flex()
            .items_center()
            .gap(dp(6.))
            .px(dp(8.))
            .when(column == Column::Name, |header| {
                header
                    .flex_1()
                    .min_w(dp(100.))
                    // Line the label up with the row icons.
                    .pl(dp(14. + 6.))
            })
            .when(column == Column::Modified, |header| {
                header.w(dp(self.modified_width)).flex_shrink_0()
            })
            .when(column == Column::Size, |header| {
                header.w(dp(self.size_width)).flex_shrink_0().justify_end()
            })
            .cursor_pointer()
            .hover(|header| header.bg(rgb(0x252525)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus.focus(window);
                this.sort(column, cx);
            }))
            .child(label)
            .when(active, |header| {
                header.child(native_icons::symbol(
                    if self.ascending {
                        "chevron.up"
                    } else {
                        "chevron.down"
                    },
                    9.,
                ))
            })
            .when(column != Column::Name, |header| {
                header.child(
                    div()
                        .id((label, 0_usize))
                        .absolute()
                        .left(dp(0.))
                        .top_0()
                        .bottom_0()
                        .w(dp(6.))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.finish_drag(cx);
                                let width = if column == Column::Modified {
                                    this.modified_width
                                } else {
                                    this.size_width
                                };
                                this.resizing = Some(ColumnResize {
                                    column,
                                    start_x: event.position.x,
                                    width,
                                });
                                cx.notify();
                            }),
                        )
                        .on_click(|_, _, cx| cx.stop_propagation()),
                )
            })
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .h(dp(row::HEIGHT))
            .flex_shrink_0()
            .pr(dp(14.))
            .bg(rgb(0x181818))
            .text_size(dp(text_size::DETAIL))
            .text_color(rgb(0xaaaaaa))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.column_header("Name", Column::Name, cx))
            .child(self.column_header("Date Modified", Column::Modified, cx))
            .child(self.column_header("Size", Column::Size, cx))
    }

    /// A press released without dragging: a plain click on a row in a
    /// multiple selection selects just that row.
    fn release_press(&mut self, cx: &mut Context<Self>) {
        if let Some(Press {
            collapse_to: Some(item),
            ..
        }) = self.press.take()
            && let Some(row) = item.resolve(&self.entries, &self.order)
        {
            self.selected.replace(row..row + 1);
            self.anchor = Some(row);
            cx.notify();
        }
    }

    pub(super) fn end_drag(&mut self, cx: &mut Context<Self>) {
        self.release_press(cx);
        // The release a native drag posts when it ends.
        if let Some(paths) = self.dragging_out.take() {
            cx.emit(Request::DragEnded(paths));
        }
        let resizing = self.resizing.take().is_some();
        if self.finish_drag(cx) || resizing {
            cx.notify();
        }
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let drag = self.drag.take();
        let finished = drag.is_some();
        if let Some(drag) = drag.filter(|drag| drag.active) {
            if drag.toggle {
                self.selected = drag.baseline;
                for range in drag.hits.0 {
                    self.selected.toggle(range);
                }
            } else if drag.extend {
                self.selected = drag.baseline;
                for range in drag.hits.0 {
                    self.selected.add(range);
                }
            } else {
                self.selected = drag.hits;
            }
        }
        let updated = self.resizing.is_none() && self.apply_pending_entries(cx);
        finished || updated
    }

    fn is_selected(&self, index: usize) -> bool {
        match self.drag.as_ref().filter(|drag| drag.active) {
            Some(drag) if drag.toggle => drag.baseline.contains(index) ^ drag.hits.contains(index),
            Some(drag) if drag.extend => drag.baseline.contains(index) || drag.hits.contains(index),
            Some(drag) => drag.hits.contains(index),
            None => self.selected.contains(index),
        }
    }

    fn content_point(&self, position: Point<Pixels>) -> Point<Pixels> {
        position - self.scroll.bounds().origin - self.scroll.offset()
    }

    pub(super) fn focus(&self, window: &mut Window) {
        self.focus.focus(window);
    }

    /// Selects items requested by the system and scrolls to the first one
    /// once the list is laid out.
    pub(super) fn reveal_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            self.selected.0.clear();
            self.anchor = None;
            self.reveal_scroll = false;
            cx.notify();
            return;
        }
        let paths: HashSet<_> = paths.iter().collect();
        let selected: Vec<_> = self
            .entries
            .iter()
            .map(|entry| paths.contains(&entry.path))
            .collect();
        self.selected = selection_in_order(&self.order, &selected);
        self.anchor = self.selected.0.first().map(|range| range.start);
        self.reveal_scroll = self.anchor.is_some();
        cx.notify();
    }

    /// Moves the selection by `step` rows (clamped to the list), or extends it
    /// from the anchor when `extend` is set, and scrolls the moved row into view.
    fn step_selection(
        &mut self,
        step: isize,
        extend: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let head = self.anchor.map(|anchor| {
            match self.selected.0.iter().find(|range| range.contains(&anchor)) {
                Some(range) if range.start < anchor => range.start,
                Some(range) => range.end - 1,
                None => anchor,
            }
        });
        let Some((range, anchor, target)) =
            arrow_selection(self.anchor, head, self.entries.len(), step, extend)
        else {
            return;
        };
        self.drag = None;
        self.selected.replace(range);
        self.anchor = Some(anchor);
        self.virtual_scroll
            .scroll_to_item(target / self.columns(window), gpui::ScrollStrategy::Top);
        cx.notify();
    }

    fn selected_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.selected.0.iter().flat_map(|range| range.clone())
    }

    /// The selected rows' paths, in display order, at most the requested limit.
    pub(super) fn selected_paths(&self, limit: usize) -> Vec<PathBuf> {
        self.selected_rows()
            .take(limit)
            .map(|row| self.entries[self.order[row]].path.clone())
            .collect()
    }

    /// Emits `request` for the selection, if anything is selected.
    fn request_selected(&mut self, request: fn(Vec<PathBuf>) -> Request, cx: &mut Context<Self>) {
        let paths = self.selected_paths(usize::MAX);
        if !paths.is_empty() {
            cx.emit(request(paths));
        }
    }

    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        self.request_selected(Request::Open, cx);
    }

    fn item_mouse_down(
        &self,
        row: usize,
        list: Entity<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + use<> {
        let target = DisplayedItem {
            row,
            path: self.entries[self.order[row]].path.clone(),
        };
        move |event, window, cx| {
            if !matches!(event.button, MouseButton::Left | MouseButton::Right) {
                return;
            }
            cx.stop_propagation();
            list.update(cx, |this, cx| {
                let Some(row) = target.resolve(&this.entries, &this.order) else {
                    return;
                };
                if event.button == MouseButton::Right {
                    this.right_mouse_down(Some(row), event, window, cx);
                } else {
                    this.press_item(row, &target, event, window, cx);
                }
            });
        }
    }

    /// Right-click selects the row under the pointer unless it is already
    /// part of the selection, as in Finder; on blank space it clears it.
    fn right_mouse_down(
        &mut self,
        row: Option<usize>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window);
        self.drag = None;
        match row {
            Some(row) if !self.selected.contains(row) => {
                self.selected.replace(row..row + 1);
                self.anchor = Some(row);
            }
            Some(_) => {}
            None => {
                self.selected.0.clear();
                self.anchor = None;
            }
        }
        cx.emit(Request::ContextMenu {
            position: event.position,
            paths: self.selected_paths(usize::MAX),
        });
        cx.notify();
    }

    /// Edits `path`'s name in its row, with the name before any extension
    /// selected. Enter or clicking away commits; Escape cancels.
    pub(super) fn begin_rename(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self
            .order
            .iter()
            .position(|&entry| self.entries[entry].path == path)
        else {
            return;
        };
        self.selected.replace(row..row + 1);
        self.anchor = Some(row);
        self.drag = None;
        self.virtual_scroll
            .scroll_to_item(row / self.columns(window), gpui::ScrollStrategy::Top);
        let name = self.entries[self.order[row]].name.to_string();
        let stem = match name.rfind('.') {
            Some(dot) if dot > 0 && !self.entries[self.order[row]].drop_target => dot,
            _ => name.len(),
        };
        let editor = cx.new(|cx| SearchInput::new("", cx));
        editor.update(cx, |input, cx| input.edit(name, 0..stem, window, cx));
        let focus = editor.read(cx).focus_handle(cx);
        let blur = cx.on_blur(&focus, window, |this, _, cx| this.commit_rename(cx));
        self.renaming = Some(Renaming {
            path: path.to_path_buf(),
            editor,
            _blur: blur,
        });
        cx.notify();
    }

    /// Renames the selection when it is exactly one item.
    pub(super) fn rename_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_paths(2).as_slice() {
            [path] => {
                let path = path.clone();
                self.begin_rename(&path, window, cx);
            }
            _ => crate::ui::beep(),
        }
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        let name = renaming.editor.read(cx).text().to_owned();
        let unchanged = renaming
            .path
            .file_name()
            .is_some_and(|current| current.to_string_lossy() == name);
        if !unchanged {
            cx.emit(Request::Rename {
                from: renaming.path,
                name,
            });
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        self.focus.focus(window);
        cx.notify();
    }

    /// Shows `from` as `to` at once, keeping it selected; the next listing
    /// confirms it.
    pub(super) fn apply_rename(&mut self, from: &Path, entry: &FileEntry, cx: &mut Context<Self>) {
        let Some(index) = self.entries.iter().position(|entry| entry.path == from) else {
            return;
        };
        let mut entries = self.entries.to_vec();
        entries[index] = entry.clone();
        self.replace_keeping_selection(entries, std::slice::from_ref(&entry.path), cx);
    }

    /// Adds a just-created item and starts renaming it.
    pub(super) fn insert_and_rename(
        &mut self,
        entry: FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = entry.path.clone();
        let mut entries: Vec<FileEntry> = self
            .entries
            .iter()
            .filter(|e| e.path != path)
            .cloned()
            .collect();
        entries.push(entry);
        if self.view == View::Tiles {
            self.remember_tiles();
        }
        self.replace_keeping_selection(entries, std::slice::from_ref(&path), cx);
        self.begin_rename(&path, window, cx);
    }

    /// Drops `paths` from the rows, keeping the order and the selection of the
    /// rows that remain. When no selected row remains, the row that took the
    /// place of the last removed one is selected, as in Finder.
    pub(super) fn remove_paths(&mut self, paths: &HashSet<PathBuf>, cx: &mut Context<Self>) {
        self.extractions.remove(paths);
        if self
            .pending_entries
            .as_ref()
            .is_some_and(|(entries, _)| entries.iter().any(|entry| paths.contains(&entry.path)))
        {
            self.pending_entries = None;
        }
        let removed: Vec<bool> = self
            .entries
            .iter()
            .map(|entry| paths.contains(&entry.path))
            .collect();
        let Some(last_removed) = self.order.iter().rposition(|entry| removed[*entry]) else {
            return;
        };
        if self.view == View::Tiles {
            self.remember_tiles();
        }
        let mut new_index = vec![None; self.entries.len()];
        let mut entries = Vec::with_capacity(removed.iter().filter(|&&deleted| !deleted).count());
        for (index, entry) in self.entries.iter().enumerate() {
            if !removed[index] {
                new_index[index] = Some(entries.len());
                entries.push(entry.clone());
            }
        }
        let mut selected = vec![false; entries.len()];
        for (row, entry) in self.order.iter().enumerate() {
            if let Some(index) = new_index[*entry] {
                selected[index] = self.selected.contains(row);
            }
        }
        let anchor = self
            .anchor
            .and_then(|row| self.order.get(row))
            .and_then(|entry| new_index[*entry]);
        let order: Vec<usize> = self
            .order
            .iter()
            .filter_map(|entry| new_index[*entry])
            .collect();
        if !self.selected.0.is_empty() && !selected.contains(&true) && !order.is_empty() {
            let removed_rows = self.order[..=last_removed]
                .iter()
                .filter(|entry| removed[**entry])
                .count();
            let next = (last_removed + 1 - removed_rows).min(order.len() - 1);
            selected[order[next]] = true;
        }
        self.entries = entries.into();
        self.order = order;
        self.selected = selection_in_order(&self.order, &selected);
        self.anchor = anchor
            .filter(|entry| selected[*entry])
            .and_then(|entry| self.order.iter().position(|index| *index == entry))
            .or_else(|| self.selected.0.first().map(|range| range.start));
        self.drag = None;
        cx.notify();
    }

    /// Replaces the rows in place, keeping scroll and sort, and selects `select`.
    fn replace_keeping_selection(
        &mut self,
        entries: Vec<FileEntry>,
        select: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.entries = entries.into();
        self.order = (0..self.entries.len()).collect();
        self.reorder();
        self.arrange_extractions(&HashSet::new(), cx);
        let rows: Vec<bool> = self
            .entries
            .iter()
            .map(|entry| select.contains(&entry.path))
            .collect();
        self.selected = selection_in_order(&self.order, &rows);
        self.anchor = self.selected.0.first().map(|range| range.start);
        self.drag = None;
        cx.notify();
    }

    fn press_item(
        &mut self,
        index: usize,
        target: &DisplayedItem,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window);
        if event.click_count == 2 && !event.modifiers.shift && !event.modifiers.platform {
            self.drag = None;
            cx.emit(Request::Open(vec![
                self.entries[self.order[index]].path.clone(),
            ]));
            return;
        }
        let mut collapse_to = None;
        if event.modifiers.shift {
            let anchor = self.anchor.unwrap_or(index);
            if !event.modifiers.platform {
                self.selected.0.clear();
            }
            self.selected.add(anchor.min(index)..anchor.max(index) + 1);
        } else if event.modifiers.platform {
            self.selected.toggle(index..index + 1);
            self.anchor = Some(index);
        } else if self.selected.contains(index) {
            collapse_to = Some(target.clone());
            self.anchor = Some(index);
        } else {
            self.selected.replace(index..index + 1);
            self.anchor = Some(index);
        }
        // Dragging from a row drags files; the marquee starts on blank space.
        self.drag = None;
        self.press = Some(Press {
            origin: event.position,
            collapse_to,
        });
        cx.notify();
    }

    fn press_background(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window);
        let position = self.content_point(event.position);
        let height = self.line_height(window);
        let baseline = self.selected.clone();
        if !event.modifiers.platform && !event.modifiers.shift {
            self.selected.0.clear();
            self.anchor = None;
        }
        self.drag = Some(Drag {
            origin: position,
            current: position,
            baseline,
            extend: event.modifiers.shift,
            toggle: event.modifiers.platform,
            active: false,
            hits: Selection::default(),
            last_frame: Instant::now(),
            row_height: height,
        });
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(press) = &self.press {
            if !event.dragging() {
                self.release_press(cx);
                return;
            }
            let delta = event.position - press.origin;
            let threshold = f32::from(dp(4.).to_pixels(window.rem_size()));
            if f32::from(delta.x).hypot(f32::from(delta.y)) >= threshold {
                // A drag keeps the selection as it is; nothing collapses.
                self.press = None;
                let paths = self.selected_paths(usize::MAX);
                let directories = self
                    .selected_rows()
                    .map(|row| self.entries[self.order[row]].icon.is_dir);
                if crate::drag_out::begin(window, paths.iter().zip(directories)) {
                    self.dragging_out = Some(paths);
                    cx.notify();
                }
            }
            return;
        }
        if self.drag.is_none() {
            return;
        }
        if !event.dragging() {
            self.end_drag(cx);
            return;
        }
        self.update_drag(event.position, window);
        cx.notify();
    }

    fn update_drag(&mut self, mouse: Point<Pixels>, window: &Window) {
        let position = self.content_point(mouse);
        let width = self.scroll.bounds().size.width;
        let tiles = Tiles::new(width, window);
        let Some(drag) = &mut self.drag else {
            return;
        };
        let delta = position - drag.origin;
        let threshold = f32::from(dp(4.).to_pixels(window.rem_size()));
        if !drag.active && f32::from(delta.x).hypot(f32::from(delta.y)) < threshold {
            return;
        }
        drag.active = true;
        drag.current = position;
        let inset = dp(INSET).to_pixels(window.rem_size());
        let count = self.entries.len();
        drag.hits = match self.view {
            View::List => {
                let rows = intersecting_rows(
                    drag.origin,
                    position,
                    drag.row_height,
                    count,
                    inset,
                    width - inset,
                );
                let mut hits = Selection::default();
                if !rows.is_empty() {
                    hits.add(rows);
                }
                hits
            }
            View::Tiles => intersecting_tiles(
                drag.origin - point(inset, px(0.)),
                position - point(inset, px(0.)),
                size(tiles.width, drag.row_height),
                tiles.columns,
                count,
            ),
        };
    }

    fn auto_scroll(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !window.is_window_active() {
            self.finish_drag(cx);
            return;
        }
        let line_height = self.line_height(window);
        let Some(drag) = &mut self.drag else {
            return;
        };
        if drag.row_height != line_height {
            self.finish_drag(cx);
            return;
        }
        if !drag.active {
            return;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(drag.last_frame).as_secs_f32().min(0.05);
        drag.last_frame = now;
        let mouse = window.mouse_position();
        let bounds = self.scroll.bounds();
        let scale = f32::from(dp(1.).to_pixels(window.rem_size()));
        let velocity = edge_scroll_speed(
            f32::from(mouse.y - bounds.top()) / scale,
            f32::from(bounds.size.height) / scale,
        ) * scale;
        if velocity != 0. {
            let mut offset = self.scroll.offset();
            let limit = -self.scroll.max_offset().height;
            let has_room =
                (velocity > 0. && offset.y < px(0.)) || (velocity < 0. && offset.y > limit);
            offset.y = (offset.y + px(velocity * elapsed)).clamp(limit, px(0.));
            if offset != self.scroll.offset() {
                self.scroll.set_offset(offset);
            }
            // Very short frames can round away tiny movement deep in a large
            // list. Keep ticking while there is room, but stop at scroll limits.
            if has_room {
                window.request_animation_frame();
            }
        }
        self.update_drag(mouse, window);
    }
}

fn intersecting_rows(
    origin: Point<Pixels>,
    end: Point<Pixels>,
    row_height: Pixels,
    count: usize,
    left: Pixels,
    right: Pixels,
) -> Range<usize> {
    if count == 0 || origin.x.max(end.x) < left || origin.x.min(end.x) > right {
        return 0..0;
    }
    let top = f32::from(origin.y.min(end.y)).max(0.);
    let bottom = f32::from(origin.y.max(end.y));
    let height = f32::from(row_height);
    if bottom < 0. || top >= height * count as f32 {
        return 0..0;
    }
    let first = (top / height).floor() as usize;
    let last = ((bottom.max(0.) / height).ceil() as usize)
        .max(first + 1)
        .min(count);
    first..last
}

/// The tiles a marquee from `origin` to `end` touches, with the grid's left
/// edge at x = 0: a block of columns on each line it spans.
fn intersecting_tiles(
    origin: Point<Pixels>,
    end: Point<Pixels>,
    tile: gpui::Size<Pixels>,
    columns: usize,
    count: usize,
) -> Selection {
    let mut hits = Selection::default();
    let (width, height) = (f32::from(tile.width), f32::from(tile.height));
    let left = f32::from(origin.x.min(end.x)).max(0.);
    let right = f32::from(origin.x.max(end.x));
    let top = f32::from(origin.y.min(end.y)).max(0.);
    let bottom = f32::from(origin.y.max(end.y));
    if count == 0 || right < 0. || bottom < 0. {
        return hits;
    }
    let first_column = (left / width).floor() as usize;
    let end_column = ((right / width).floor() as usize + 1).min(columns);
    let lines = count.div_ceil(columns);
    let first_line = (top / height).floor() as usize;
    let end_line = ((bottom / height).floor() as usize + 1).min(lines);
    for line in first_line..end_line {
        let start = line * columns + first_column;
        let stop = (line * columns + end_column).min(count);
        if start < stop {
            hits.add(start..stop);
        }
    }
    hits
}

// Logical points per second. Within the viewport, ease into edge scrolling;
// outside, rise gently from 500 to 800 over 160pt and stop accelerating there.
fn edge_scroll_speed(y: f32, height: f32) -> f32 {
    if height <= 0. {
        return 0.;
    }
    let edge = 28_f32.min(height / 2.);
    let (penetration, sign) = if y < edge {
        (edge - y, 1.)
    } else if y > height - edge {
        (y - height + edge, -1.)
    } else {
        return 0.;
    };
    let speed = if penetration <= edge {
        500. * (penetration / edge).powi(2)
    } else {
        500. + 300. * ((penetration - edge) / 160.).min(1.)
    };
    sign * speed
}

impl Render for FileList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.auto_scroll(window, cx);
        if self.resizing.is_some() {
            let list = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    list.update(cx, |this, cx| this.resize_columns(event, window, cx));
                }
            });
        }
        // Follow the pointer during a marquee and during a press on a row,
        // which becomes a file drag once it moves far enough.
        if self.drag.is_some() || self.press.is_some() {
            let list = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    list.update(cx, |this, cx| this.mouse_move(event, window, cx));
                }
            });
        }
        // An open Quick Look panel previews whatever is selected now.
        if crate::quick_look::is_open() {
            crate::quick_look::follow(
                self.selected_paths(crate::quick_look::LIMIT),
                cx.foreground_executor(),
            );
        }
        let marquee = self
            .drag
            .as_ref()
            .filter(|drag| drag.active)
            .map(|drag| (drag.origin, drag.current));
        let scroll = self.scroll.clone();
        self.presented = true;
        if self.view == View::List {
            self.reveal_in_view(1);
        } else {
            self.animate_tiles(window);
        }
        let tiles_amount = self.advance_view_fade(window);
        // The layout being left clears before the other appears, so the two
        // never show through each other.
        let opacity = |view| match (tiles_amount, view) {
            (Some(amount), View::List) => (1. - amount * 2.).max(0.),
            (Some(amount), View::Tiles) => (amount * 2. - 1.).max(0.),
            (None, _) => 1.,
        };
        div()
            .id("file-list")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .overflow_x_scroll()
            .track_focus(&self.focus)
            // While renaming, keys go to the name field: Space types a space
            // rather than opening Quick Look.
            .when(self.renaming.is_none(), |list| list.key_context("FileList"))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.selected.replace(0..this.entries.len());
                this.drag = None;
                cx.notify();
            }))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(|this, _: &QuickLookSelected, _, cx| {
                this.request_selected(Request::QuickLook, cx)
            }))
            .on_action(cx.listener(|this, _: &TrashSelected, _, cx| {
                this.request_selected(Request::Trash, cx)
            }))
            .on_action(cx.listener(|this, _: &CopySelectedPaths, _, cx| {
                this.request_selected(Request::CopyPath, cx)
            }))
            .on_action(cx.listener(|_, _: &NewFolder, _, cx| cx.emit(Request::NewFolder)))
            .on_action(cx.listener(|this, _: &CommitRename, window, cx| {
                this.commit_rename(cx);
                this.focus(window);
            }))
            .on_action(
                cx.listener(|this, _: &RenameSelected, window, cx| {
                    this.rename_selected(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &CancelRename, window, cx| this.cancel_rename(window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event, window, cx| {
                    this.right_mouse_down(None, event, window, cx);
                }),
            )
            // Drops on the list itself go into the folder it shows.
            .on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| {
                cx.emit(Request::Drop {
                    paths: paths.paths().to_vec(),
                    into: None,
                });
            }))
            // Up and down move a line: one row, or a row of tiles.
            .on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
                let line = this.columns(window) as isize;
                this.step_selection(-line, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                let line = this.columns(window) as isize;
                this.step_selection(line, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPrevious, window, cx| {
                let line = this.columns(window) as isize;
                this.step_selection(-line, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendNext, window, cx| {
                let line = this.columns(window) as isize;
                this.step_selection(line, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectFirst, window, cx| {
                this.step_selection(isize::MIN, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLast, window, cx| {
                this.step_selection(isize::MAX, false, window, cx)
            }))
            .when(self.view == View::Tiles, |list| {
                list.on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                    this.step_selection(-1, false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                    this.step_selection(1, false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ExtendLeft, window, cx| {
                    this.step_selection(-1, true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ExtendRight, window, cx| {
                    this.step_selection(1, true, window, cx)
                }))
            })
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                this.selected.0.clear();
                this.anchor = None;
                this.drag = None;
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press_background))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.end_drag(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.end_drag(cx);
                }),
            )
            .when_some(self.view_fade.as_ref(), |pane, fade| {
                pane.child(
                    self.content(fade.view, fade.scroll.clone(), cx)
                        .absolute()
                        .inset_0()
                        .opacity(opacity(fade.view)),
                )
            })
            .child(
                self.content(self.view, self.virtual_scroll.clone(), cx)
                    .when(self.view_fade.is_some(), |layer| {
                        layer.occlude().opacity(opacity(self.view))
                    }),
            )
            .when_some(self.search_limit, |view, limit| {
                let count = if limit == 1000 {
                    "1,000".to_owned()
                } else {
                    limit.to_string()
                };
                view.child(
                    div()
                        .flex_shrink_0()
                        .px(dp(16.))
                        .py(dp(5.))
                        .text_size(dp(text_size::DETAIL))
                        .text_color(rgb(0xaaaaaa))
                        .child(format!("Result limit reached ({count})")),
                )
            })
            .when_some(marquee, |view, (origin, end)| {
                view.child(
                    canvas(
                        |_, _, _| (),
                        move |_, _, window, _| {
                            let bounds = scroll.bounds();
                            let offset = scroll.offset();
                            let start = bounds.origin + origin + offset;
                            let end = bounds.origin + end + offset;
                            let rect = Bounds::new(
                                point(start.x.min(end.x), start.y.min(end.y)),
                                size(
                                    (end.x - start.x).abs().max(px(1.)),
                                    (end.y - start.y).abs().max(px(1.)),
                                ),
                            );
                            window.with_content_mask(
                                Some(gpui::ContentMask { bounds }),
                                |window| {
                                    window.paint_quad(quad(
                                        rect,
                                        dp(radius::SM).to_pixels(window.rem_size()),
                                        rgba(0x0a84ff25),
                                        px(1.),
                                        rgb(0x409fff),
                                        BorderStyle::Solid,
                                    ))
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            .children(
                self.tile_motion
                    .departing
                    .iter()
                    .map(|tile| tile.render(window)),
            )
            .when(self.entries.is_empty(), |view| {
                view.when_some(self.message.clone(), |view, message| {
                    view.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .px(dp(20.))
                            .text_color(rgb(0x999999))
                            .child(match message {
                                Message::Text(text) => text.into_any_element(),
                                Message::NoAccess(no_access) => no_access_view(no_access),
                            }),
                    )
                })
            })
            .when(self.show_loading, |view| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(dp(2.))
                        .overflow_hidden()
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .h_full()
                                .w(relative(0.3))
                                .rounded_full()
                                .bg(rgb(0x0a84ff))
                                .with_animation(
                                    "loading-bar",
                                    Animation::new(Duration::from_millis(1100))
                                        .repeat()
                                        .with_easing(ease_in_out),
                                    |bar, t| bar.left(relative(-0.3 + 1.3 * t)),
                                ),
                        ),
                )
            })
    }
}

fn list_name(entry: &FileEntry, searching: bool, index: usize, tags: &[Tag]) -> gpui::Div {
    let label = div().min_w_0().truncate().child(entry.name.clone());
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(dp(6.))
        .child(label)
        .when(searching, |row| {
            let parent = entry.path.parent().unwrap_or(Path::new("/"));
            let path = parent.display().to_string();
            // Preserve the distinguishing end of deep paths in narrow panes.
            let label = if path.chars().count() > 32
                && let Some(base) = parent.parent().and_then(Path::parent)
                && let Ok(tail) = parent.strip_prefix(base)
            {
                format!("…/{}", tail.display())
            } else {
                path.clone()
            };
            row.child(
                div()
                    .id(("result-folder", index))
                    .min_w_0()
                    .max_w(gpui::relative(0.5))
                    .truncate()
                    .text_size(dp(text_size::DETAIL))
                    .text_color(rgb(0xaaaaaa))
                    .tooltip(ui::tooltip(path))
                    .child(label),
            )
        })
        .when(!tags.is_empty(), |name| {
            name.child(tag_indicators(tags, index))
        })
}

fn tag_indicators(tags: &[Tag], index: usize) -> gpui::Stateful<gpui::Div> {
    const LIMIT: usize = 3;
    let names = tags
        .iter()
        .map(|tag| tag.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    div()
        .id(("file-tags", index))
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(dp(3.))
        .tooltip(ui::tooltip(names))
        .children(tags.iter().take(LIMIT).map(|tag| {
            div()
                .size(dp(9.))
                .flex_shrink_0()
                .rounded(dp(3.))
                .map(|swatch| match tag.color {
                    Some(color) => swatch.bg(rgb(color)),
                    None => swatch.border_1().border_color(rgb(0xa8a8ad)),
                })
        }))
        .when(tags.len() > LIMIT, |group| {
            group.child(
                div()
                    .text_size(dp(text_size::DETAIL))
                    .text_color(rgb(0xbbbbbb))
                    .child(format!("+{}", tags.len() - LIMIT)),
            )
        })
}

/// A protected folder: what is wrong, where to fix it, and a button there.
fn no_access_view(no_access: NoAccess) -> gpui::AnyElement {
    let setting = no_access.setting;
    div()
        .flex()
        .flex_col()
        .items_center()
        .max_w(dp(360.))
        .child(native_icons::symbol("lock", 28.))
        .child(
            div()
                .mt(dp(14.))
                .text_color(rgb(0xeeeeee))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_center()
                .child(format!("Filetree can’t open “{}”", no_access.name)),
        )
        .child(
            div()
                .mt(dp(6.))
                .text_size(dp(text_size::DETAIL))
                .text_center()
                .child(format!(
                    "Turn on Filetree in Privacy & Security › {}.",
                    setting.label()
                )),
        )
        .child(
            div()
                .id("open-privacy-settings")
                .mt(dp(16.))
                .h(dp(28.))
                .px(dp(14.))
                .flex()
                .items_center()
                .rounded(dp(radius::SM))
                .bg(rgb(0x3a3a3a))
                .hover(|button| button.bg(rgb(0x464646)))
                .active(|button| button.bg(rgb(0x505050)))
                .text_color(rgb(0xeeeeee))
                .font_weight(gpui::FontWeight::MEDIUM)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    setting.open();
                })
                .child("Open System Settings"),
        )
        .into_any_element()
}

/// The name field shown in place of a name while renaming.
fn rename_field(renaming: &Renaming) -> gpui::Div {
    div()
        .key_context("Rename")
        .h(dp(row::HEIGHT - 6.))
        .px(dp(4.))
        .flex()
        .items_center()
        .rounded(dp(radius::XS))
        .bg(rgb(0x101010))
        .border_1()
        .border_color(rgb(0x0a84ff))
        .text_color(rgb(0xeeeeee))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(renaming.editor.clone())
}

const VIEW_FADE: Duration = Duration::from_millis(240);

/// A switch between rows and tiles that is still under way.
struct ViewFade {
    /// The layout being left, and its scroll position.
    view: View,
    scroll: UniformListScrollHandle,
    /// How far the folder is into tiles: 0 as rows, 1 as tiles.
    tiles: Presence,
}

/// The grid's measurements for one frame.
#[derive(Clone, Copy)]
struct Tiles {
    columns: usize,
    width: Pixels,
    /// The room a name's text has.
    name_width: Pixels,
}

impl Tiles {
    fn new(width: Pixels, window: &Window) -> Self {
        let rem = window.rem_size();
        let available = width - dp(INSET).to_pixels(rem) * 2.;
        let minimum = dp(TILE_WIDTH).to_pixels(rem);
        let columns = ((f32::from(available) / f32::from(minimum)).floor() as usize).max(1);
        let width = (available / columns as f32).max(minimum);
        Self {
            columns,
            width,
            name_width: width - dp(TILE_NAME_MARGIN).to_pixels(rem),
        }
    }
}

#[derive(Default)]
struct TileMotion {
    viewport: Option<TileViewport>,
    previous: Option<TileSnapshot>,
    entering: HashMap<PathBuf, Presence>,
    departing: Vec<DepartingTile>,
    last_frame: Option<Instant>,
    offset: Point<Pixels>,
}

struct TileViewport {
    tiles: Tiles,
    inset: Pixels,
    height: Pixels,
    line: Pixels,
}

impl TileViewport {
    fn visible(&self, offset: Point<Pixels>, count: usize) -> Range<usize> {
        if self.height <= px(0.) {
            return 0..0;
        }
        let line = f32::from(self.line);
        let first = (-f32::from(offset.y) / line).floor().max(0.) as usize;
        let last = (f32::from(self.height - offset.y) / line).ceil().max(0.) as usize;
        (first * self.tiles.columns).min(count)..(last * self.tiles.columns).min(count)
    }

    fn position(&self, index: usize, offset: Point<Pixels>) -> Point<Pixels> {
        point(
            self.inset + self.tiles.width * (index % self.tiles.columns) as f32,
            self.line * (index / self.tiles.columns) as f32,
        ) + offset
    }
}

struct TileSnapshot {
    entries: Rc<[FileEntry]>,
    visible: Vec<DepartingTile>,
    changed: Instant,
}

struct DepartingTile {
    entry: FileEntry,
    position: Point<Pixels>,
    tiles: Tiles,
    selected: bool,
    presence: Presence,
}

impl DepartingTile {
    fn render(&self, window: &Window) -> gpui::Div {
        let amount = self.presence.value();
        let mut names = window.text_system().line_wrapper(
            window.text_style().font(),
            dp(text_size::DETAIL).to_pixels(window.rem_size()),
        );
        div()
            .absolute()
            .left(self.position.x)
            .top(self.position.y + dp(tile_travel(amount)).to_pixels(window.rem_size()))
            .w(self.tiles.width)
            .h(dp(TILE_HEIGHT))
            .flex()
            .flex_col()
            .items_center()
            .pt(dp(6.))
            .gap(dp(4.))
            .opacity(amount)
            .child(
                tile_icon()
                    .when(self.selected, |icon| icon.bg(rgb(0x303030)))
                    .child(native_icons::file_icon(self.entry.icon.clone(), TILE_ICON)),
            )
            .child(tile_name(
                &self.entry,
                self.tiles.name_width,
                &mut names,
                self.selected,
                false,
            ))
    }
}

impl FileList {
    pub(super) fn hide_motion(&mut self) {
        self.presented = false;
        self.tile_motion = TileMotion::default();
        self.view_fade = None;
    }

    fn reveal_in_view(&mut self, columns: usize) {
        if self.reveal_scroll {
            self.reveal_scroll = false;
            if let Some(row) = self.anchor {
                self.virtual_scroll
                    .scroll_to_item(row / columns, gpui::ScrollStrategy::Top);
            }
        }
    }

    /// How far a switch of view is into tiles, or `None` once it has settled.
    fn advance_view_fade(&mut self, window: &Window) -> Option<f32> {
        let fade = self.view_fade.as_mut()?;
        if fade.tiles.advance(Instant::now(), motion::reduced()) {
            window.request_animation_frame();
            Some(fade.tiles.value())
        } else {
            self.view_fade = None;
            None
        }
    }

    fn content(
        &self,
        view: View,
        scroll: UniformListScrollHandle,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let list = cx.entity();
        let active = view == self.view;
        let layer = div().size_full().flex().flex_col().overflow_hidden();
        if view == View::Tiles {
            // Only prepaint knows the real pane width. A new tab has no
            // previous scroll bounds, and resizing changes them every frame.
            return layer.child(
                canvas(
                    move |bounds, window, cx| {
                        let tiles = Tiles::new(bounds.size.width, window);
                        if active {
                            list.update(cx, |this, _| {
                                this.reveal_in_view(tiles.columns);
                                this.tile_motion.viewport = Some(TileViewport {
                                    tiles,
                                    inset: dp(INSET).to_pixels(window.rem_size()),
                                    height: bounds.size.height,
                                    line: this.line_height(window),
                                });
                            });
                        }
                        let lines = list.read(cx).entries.len().div_ceil(tiles.columns);
                        let mut grid =
                            uniform_list("tiles-scroll", lines, move |range, window, cx| {
                                if active {
                                    list.update(cx, |this, cx| {
                                        this.load_details(
                                            range.start * tiles.columns..range.end * tiles.columns,
                                            cx,
                                        )
                                    });
                                }
                                let this = list.read(cx);
                                let mut names = window.text_system().line_wrapper(
                                    window.text_style().font(),
                                    dp(text_size::DETAIL).to_pixels(window.rem_size()),
                                );
                                range
                                    .map(|line| tile_line(this, &list, line, &tiles, &mut names))
                                    .collect()
                            })
                            .size_full()
                            .track_scroll(scroll)
                            .px(dp(INSET))
                            .pb(dp(40.))
                            .into_any_element();
                        grid.prepaint_as_root(
                            bounds.origin,
                            bounds.size.map(gpui::AvailableSpace::Definite),
                            window,
                            cx,
                        );
                        grid
                    },
                    |_, mut grid, window, cx| grid.paint(window, cx),
                )
                .size_full(),
            );
        }
        let numerals = ui::tabular_font();
        layer
            .min_w(dp(160. + self.modified_width + self.size_width))
            .child(self.header(cx))
            .child(
                uniform_list("files-scroll", self.entries.len(), move |range, _, cx| {
                    if active {
                        list.update(cx, |this, cx| this.load_details(range.clone(), cx));
                    }
                    let this = list.read(cx);
                    let today = Local::now().date_naive();
                    range
                        .map(|index| {
                            let entry = &this.entries[this.order[index]];
                            let selected = this.is_selected(index);
                            let group_start =
                                selected && (index == 0 || !this.is_selected(index - 1));
                            let group_end = selected && !this.is_selected(index + 1);
                            // While dragged, the selection turns the sidebar's
                            // active gray so blue only marks where it will drop.
                            let carried = selected && this.dragging_out.is_some();
                            div()
                                .id(("file", index))
                                .on_any_mouse_down(this.item_mouse_down(index, list.clone()))
                                .when(entry.drop_target && !carried, |row| {
                                    let folder = entry.path.clone();
                                    let list = list.clone();
                                    row.drag_over::<ExternalPaths>(|row, _, _, _| {
                                        row.bg(rgb(0x1d4f7d))
                                    })
                                    .on_drop(
                                        move |paths: &ExternalPaths, _, cx| {
                                            let paths = paths.paths().to_vec();
                                            let into = Some(folder.clone());
                                            list.update(cx, |_, cx| {
                                                cx.emit(Request::Drop { paths, into })
                                            });
                                        },
                                    )
                                })
                                .w_full()
                                .flex()
                                .items_center()
                                .h(dp(row::HEIGHT))
                                .pl(dp(6.))
                                .when(!selected, |row| row.rounded(dp(radius::SM)))
                                .when(group_start, |row| row.rounded_t(dp(radius::SM)))
                                .when(group_end, |row| row.rounded_b(dp(radius::SM)))
                                .when(carried, |row| row.bg(rgb(0x303030)))
                                .when(selected && !carried, |row| {
                                    row.bg(rgb(0x174b78)).text_color(rgb(0xffffff))
                                })
                                .when(!selected, |row| row.hover(|style| style.bg(rgb(0x1b2026))))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(dp(0.))
                                        .flex()
                                        .items_center()
                                        .gap(dp(row::GAP))
                                        .child(native_icons::file_icon(this.icon(entry), row::ICON))
                                        .child(match &this.renaming {
                                            Some(renaming)
                                                if active && renaming.path == entry.path =>
                                            {
                                                rename_field(renaming).flex_1().min_w(dp(0.))
                                            }
                                            _ => list_name(
                                                entry,
                                                this.searching,
                                                index,
                                                this.details
                                                    .get(&entry.path)
                                                    .map(|(tags, _)| tags.as_slice())
                                                    .unwrap_or_default(),
                                            ),
                                        }),
                                )
                                .child(
                                    div()
                                        .w(dp(this.modified_width))
                                        .flex_shrink_0()
                                        .px(dp(8.))
                                        .text_ellipsis()
                                        .when(!selected, |cell| cell.text_color(rgb(0xaaaaaa)))
                                        .child(modified_label(entry.modified, today)),
                                )
                                .child(
                                    div()
                                        .w(dp(this.size_width))
                                        .flex_shrink_0()
                                        .px(dp(8.))
                                        .font(numerals.clone())
                                        .text_right()
                                        .text_ellipsis()
                                        .when(!selected, |cell| cell.text_color(rgb(0xaaaaaa)))
                                        .child(entry.bytes.map_or("—".into(), format_size)),
                                )
                        })
                        .collect()
                })
                .w_full()
                .flex_1()
                .min_h(dp(0.))
                .track_scroll(scroll)
                .px(dp(INSET))
                // Leave room for the background menu below the last item.
                .pb(dp(40.)),
            )
    }

    fn remember_tiles(&mut self) {
        let Some(viewport) = &self.tile_motion.viewport else {
            return;
        };
        if self.view_fade.is_some() || self.tile_motion.previous.is_some() {
            return;
        }
        let offset = self.scroll.offset();
        let visible = viewport
            .visible(offset, self.entries.len())
            .map(|index| DepartingTile {
                entry: self.entries[self.order[index]].clone(),
                position: viewport.position(index, offset),
                tiles: viewport.tiles,
                selected: self.is_selected(index),
                presence: Presence::new(true),
            })
            .collect();
        self.tile_motion.previous = Some(TileSnapshot {
            entries: self.entries.clone(),
            visible,
            changed: Instant::now(),
        });
    }

    fn animate_tiles(&mut self, window: &Window) {
        let now = Instant::now();
        let offset = self.scroll.offset();
        let motion = &mut self.tile_motion;
        if motion.previous.is_none() && motion.entering.is_empty() && motion.departing.is_empty() {
            return;
        }
        if motion
            .last_frame
            .replace(now)
            .is_some_and(|frame| now - frame >= motion::DURATION)
        {
            motion.entering.clear();
            motion.departing.clear();
        }
        if motion::reduced() {
            motion.previous = None;
            motion.entering.clear();
            motion.departing.clear();
            return;
        }
        if motion.previous.is_none() {
            for tile in &mut motion.departing {
                tile.position += offset - motion.offset;
            }
        }
        motion.offset = offset;
        if let Some(mut previous) = motion.previous.take()
            && now - previous.changed < motion::DURATION
        {
            let mut added = HashSet::new();
            let mut still_present = HashSet::new();
            if let Some(viewport) = &motion.viewport {
                added.extend(
                    viewport
                        .visible(offset, self.entries.len())
                        .map(|index| &self.entries[self.order[index]].path),
                );
                for entry in previous.entries.iter() {
                    if added.is_empty() {
                        break;
                    }
                    added.remove(&entry.path);
                }
                let mut candidates: HashSet<_> = previous
                    .visible
                    .iter()
                    .chain(&motion.departing)
                    .map(|tile| &tile.entry.path)
                    .collect();
                for entry in self.entries.iter() {
                    if candidates.is_empty() {
                        break;
                    }
                    if candidates.remove(&entry.path) {
                        still_present.insert(&entry.path);
                    }
                }
                previous
                    .visible
                    .retain(|tile| !still_present.contains(&tile.entry.path));
            }
            for mut tile in previous.visible {
                if let Some(presence) = motion.entering.remove(&tile.entry.path) {
                    tile.presence = presence;
                }
                tile.presence.set(false);
                motion.departing.push(tile);
            }
            motion.departing.retain_mut(|tile| {
                if added.remove(&tile.entry.path) {
                    let mut presence = std::mem::replace(&mut tile.presence, Presence::new(false));
                    presence.set(true);
                    motion.entering.insert(tile.entry.path.clone(), presence);
                    false
                } else {
                    !still_present.contains(&tile.entry.path)
                }
            });
            for path in added {
                motion.entering.entry(path.clone()).or_insert_with(|| {
                    let mut presence = Presence::new(false);
                    presence.set(true);
                    presence
                });
            }
        }
        motion
            .entering
            .retain(|_, presence| presence.advance(now, false));
        motion
            .departing
            .retain_mut(|tile| tile.presence.advance(now, false));
        if !motion.entering.is_empty() || !motion.departing.is_empty() {
            window.request_animation_frame();
        }
    }
}

fn tile_travel(amount: f32) -> f32 {
    6. * (1. - amount)
}

/// A name on up to two lines of `width`: broken where it would wrap, with
/// the second line cut short by an ellipsis if it still does not fit.
fn name_lines(
    name: &SharedString,
    width: Pixels,
    wrapper: &mut gpui::LineWrapper,
) -> (SharedString, Option<SharedString>) {
    let split = wrapper
        .wrap_line(&[gpui::LineFragment::text(name)], width)
        .next()
        .map(|boundary| boundary.ix)
        .filter(|ix| *ix > 0 && *ix < name.len());
    let Some(split) = split else {
        return (name.clone(), None);
    };
    let second = SharedString::from(name[split..].trim_start().to_owned());
    let second = wrapper.truncate_line(second, width, "…", &mut Vec::new());
    (name[..split].trim_end().to_owned().into(), Some(second))
}

fn tile_icon() -> gpui::Div {
    div()
        .size(dp(TILE_ICON + 10.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(dp(radius::MD))
}

fn tile_name(
    entry: &FileEntry,
    width: Pixels,
    names: &mut gpui::LineWrapper,
    selected: bool,
    carried: bool,
) -> gpui::Div {
    let (first, second) = name_lines(&entry.name, width, names);
    div()
        .flex()
        .flex_col()
        .items_center()
        .px(dp(5.))
        .rounded(dp(radius::XS))
        .text_size(dp(text_size::DETAIL))
        .whitespace_nowrap()
        .when(carried, |name| name.bg(rgb(0x303030)))
        .when(selected && !carried, |name| {
            name.bg(rgb(0x174b78)).text_color(rgb(0xffffff))
        })
        .child(first)
        .children(second)
}

/// One line of tiles: large icons or thumbnails, each named beneath. As in
/// Finder, a selected tile shades its icon and fills its name.
fn tile_line(
    this: &FileList,
    list: &Entity<FileList>,
    line: usize,
    tiles: &Tiles,
    names: &mut gpui::LineWrapper,
) -> gpui::Stateful<gpui::Div> {
    let first = line * tiles.columns;
    let last = (first + tiles.columns).min(this.entries.len());
    div()
        .id(("tiles", line))
        .flex()
        .h(dp(TILE_HEIGHT))
        .children((first..last).map(|index| {
            let entry = &this.entries[this.order[index]];
            let selected = this.is_selected(index);
            // While dragged, the selection turns gray so blue only marks
            // where it will drop.
            let carried = selected && this.dragging_out.is_some();
            div()
                .id(("tile", index))
                .when(this.searching, |tile| {
                    tile.tooltip(ui::tooltip(entry.path.display().to_string()))
                })
                .on_any_mouse_down(this.item_mouse_down(index, list.clone()))
                .group("tile")
                .flex_shrink_0()
                .w(tiles.width)
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .pt(dp(6.))
                .gap(dp(4.))
                .when_some(
                    this.tile_motion.entering.get(&entry.path),
                    |tile, presence| {
                        let amount = presence.value();
                        tile.relative().top(dp(tile_travel(amount))).opacity(amount)
                    },
                )
                .child(
                    tile_icon()
                        .id(("tile-icon", index))
                        .when(selected, |icon| icon.bg(rgb(0x303030)))
                        .when(!selected, |icon| {
                            icon.group_hover("tile", |icon| icon.bg(rgb(0x1b2026)))
                        })
                        .when(entry.drop_target && !carried, |icon| {
                            let folder = entry.path.clone();
                            let list = list.clone();
                            icon.drag_over::<ExternalPaths>(|icon, _, _, _| icon.bg(rgb(0x1d4f7d)))
                                .on_drop(move |paths: &ExternalPaths, _, cx| {
                                    let paths = paths.paths().to_vec();
                                    let into = Some(folder.clone());
                                    list.update(cx, |_, cx| cx.emit(Request::Drop { paths, into }));
                                })
                        })
                        .child(native_icons::file_icon(this.icon(entry), TILE_ICON)),
                )
                .child(match &this.renaming {
                    Some(renaming) if this.view == View::Tiles && renaming.path == entry.path => {
                        rename_field(renaming).w(tiles.name_width)
                    }
                    _ => tile_name(entry, tiles.name_width, names, selected, carried),
                })
        }))
}

/// Arrow-key selection over `len` rows: the selected range, the new anchor,
/// and the row to reveal. With nothing selected, Down starts at the first row
/// and Up at the last. Extending keeps the anchor and moves the far end.
fn arrow_selection(
    anchor: Option<usize>,
    head: Option<usize>,
    len: usize,
    step: isize,
    extend: bool,
) -> Option<(Range<usize>, usize, usize)> {
    let last = len.checked_sub(1)?;
    let target = match head {
        None if step > 0 => 0,
        None => last,
        Some(head) => head.saturating_add_signed(step).min(last),
    };
    let anchor = match (extend, anchor) {
        (true, Some(anchor)) => anchor.min(last),
        _ => target,
    };
    Some((anchor.min(target)..anchor.max(target) + 1, anchor, target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_dates_handle_out_of_range_and_pre_epoch_values() {
        use std::time::Duration;
        let epoch = SystemTime::UNIX_EPOCH;
        let distant = Duration::from_secs(10_000_000_000_000);
        for date in [epoch + distant, epoch - distant] {
            assert_eq!(
                modified_label(Some(date), Local::now().date_naive()).as_ref(),
                "—"
            );
        }
        assert_eq!(
            local_date(epoch - Duration::from_millis(1))
                .unwrap()
                .timestamp(),
            -1
        );
    }

    #[test]
    fn dotted_folders_accept_drops_and_packages_do_not() {
        let root = std::env::temp_dir().join(format!("filetree-drop-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let folder = root.join("Project 2.0");
        let package = root.join("Example.app");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&package).unwrap();
        let rows = read_directory(&root, &AtomicBool::new(false), |_| {}).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(rows.iter().any(|row| row.path == folder && row.drop_target));
        assert!(
            rows.iter()
                .any(|row| row.path == package && !row.drop_target)
        );
    }

    #[test]
    fn a_cancelled_preview_is_never_a_complete_directory() {
        let root = std::env::temp_dir().join(format!("filetree-preview-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for i in 0..300 {
            fs::write(root.join(i.to_string()), []).unwrap();
        }
        let cancelled = AtomicBool::new(false);
        let result = read_directory(&root, &cancelled, |partial| {
            assert!(!partial.is_empty() && partial.len() < 300);
            cancelled.store(true, AtomicOrdering::Relaxed);
        });
        assert!(result.is_err());
        let rows = read_directory(&root, &AtomicBool::new(false), |_| {}).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| &row.path)
                .collect::<HashSet<_>>()
                .len(),
            300
        );
        assert!(read_directory(&root, &AtomicBool::new(false), |_| {}).is_err());
    }

    #[test]
    fn a_pressed_item_follows_its_file_through_a_refresh() {
        let entries = read_entries(
            vec!["a".into(), "b".into(), "c".into()],
            &AtomicBool::new(false),
        )
        .unwrap();
        let pressed = DisplayedItem {
            row: 1,
            path: entries[1].path.clone(),
        };
        assert_eq!(pressed.resolve(&entries, &[0, 1, 2]), Some(1));
        assert_eq!(pressed.resolve(&entries, &[1, 2, 0]), Some(0));
        assert_eq!(pressed.resolve(&entries, &[0, 2]), None);
    }
}
