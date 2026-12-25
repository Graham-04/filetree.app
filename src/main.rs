use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use futures::StreamExt as _;
use gpui::{
    App, Application, Bounds, Context, Entity, ExternalPaths, FocusHandle, Focusable, IntoElement,
    KeyBinding, MouseButton, PromptLevel, Render, ScrollHandle, SharedString, TitlebarOptions,
    Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, rgb, size,
};

mod breadcrumb;
mod context_menu;
mod drag_out;
mod extraction;
mod file_list;
mod file_ops;
mod file_tags;
mod file_viewer;
mod folder_cache;
mod history;
mod native_file_menu;
mod native_icons;
mod panes;
mod path_completion;
mod quick_look;
use file_list::{FileEntry, FileList};
mod motion;
mod search_index;
mod search_input;
mod settings;
mod sidebar;
mod storage;
mod system;
mod transfers;
mod ui;
mod undo;
mod updater;
mod watcher;
mod window_chrome;

use context_menu::ContextMenu;
use ui::{chrome, dp, radius, row, text_size};

/// Titlebar search widths in unzoomed points.
/// Returns large blocks straight to the system. With macOS malloc, the
/// transient memory of an index save stayed mapped and dirty afterwards.
#[global_allocator]
static GLOBAL: fsearch::alloc::Alloc = fsearch::alloc::Alloc;

const SEARCH_CLOSED: f32 = 32.;
const SEARCH_OPEN: f32 = 260.;
/// The new-tab button, square, beside the tabs.
const NEW_TAB: f32 = 32.;
/// The tab row's right padding: the search magnifier ends on the Size
/// column's right edge, above the path bar's last button.
const TAB_ROW_END: f32 = 13.;

actions!(
    filetree,
    [
        NewTab,
        SplitRight,
        SplitDown,
        MovePaneToTab,
        CloseTab,
        ToggleSidebar,
        ToggleFavorites,
        ToggleRecent,
        ToggleLocations,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        ToggleCommandMenu,
        CloseTransfers,
        ToggleSettings,
        MakeDefaultFileManager,
        ToggleHiddenFiles,
        ToggleSounds,
        CheckForUpdates,
        ArrowKeysHistory,
        ArrowKeysFolderPath,
        ViewAsList,
        ViewAsTiles,
        GoLeft,
        GoRight,
        EditPath,
        PathEditGo,
        PathEditCancel,
        PathEditPrevious,
        PathEditNext,
        PathEditComplete,
        ToggleSearchScope,
        RunMenuCommand,
        OpenSearch,
        CloseSearch,
        ClearFileIndex,
        PreviousCommand,
        NextCommand,
        CompleteMenuPath,
        ContextMenuPrevious,
        ContextMenuNext,
        ContextMenuRun,
        ContextMenuRight,
        ContextMenuLeft,
        CloseContextMenu,
        MenuOpen,
        MenuQuickLook,
        MenuCopyPath,
        MenuTrash,
        MenuNewFolder,
        MenuRename,
        MenuDuplicate,
        MenuCopy,
        MenuPaste,
        CopyFiles,
        PasteFiles,
        PasteMoveFiles,
        DuplicateFiles,
        Undo,
        Redo,
        GoHome,
        GoDesktop,
        GoDocuments,
        GoDownloads,
        GoApplications,
        GoPictures,
        GoMusic,
        GoMovies,
        GoBack,
        GoForward,
        GoUp,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectLastTab,
        Quit
    ]
);

#[cfg(any(debug_assertions, feature = "dev-tools"))]
actions!(filetree, [SimulateFileTransfers]);

struct BrowserTab {
    id: u64,
    location: PathBuf,
    query: String,
    search_job: Option<SearchJob>,
    search_revision: u64,
    loading: bool,
    list: Entity<FileList>,
    history: history::History,
    live: LiveRefresh,
    reveal: Vec<PathBuf>,
}

impl BrowserTab {
    fn remember_position(&mut self, cx: &App) {
        if self.query.trim().is_empty()
            && let Some(position) = self.list.read(cx).position()
        {
            self.history.remember(position);
        }
    }
}

/// A tab of several panes. Its panes are tabs that left the tab bar to join
/// it, arranged by `layout`; each keeps its own folder, history, search, and
/// selection, and the focused one is the active tab.
struct Group {
    id: u64,
    layout: panes::Layout<u64>,
    /// The pane focused last, which the tab is named for and returns to.
    focus: u64,
}

/// A tab being dragged: to another place in the tab bar, or onto the files
/// to show it beside the active tab.
#[derive(Clone)]
struct DraggedTab {
    id: u64,
    title: SharedString,
}

/// What follows the pointer while a tab is dragged: a small copy of the tab.
struct DraggedTabPreview {
    title: SharedString,
    /// Where the tab was grabbed, from its corner. GPUI draws the preview that
    /// far up and left of the pointer, as if it were the whole tab.
    grabbed: gpui::Point<gpui::Pixels>,
}

impl Render for DraggedTabPreview {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // The copy is narrower than the tab, so pad it back under the pointer,
        // a little up and left of it.
        let near = dp(12.).to_pixels(window.rem_size());
        div()
            .pl((self.grabbed.x - near).max(px(0.)))
            .pt((self.grabbed.y - near).max(px(0.)))
            .child(self.chip())
    }
}

impl DraggedTabPreview {
    fn chip(&self) -> gpui::Div {
        div()
            .h(dp(28.))
            .px(dp(12.))
            .flex()
            .items_center()
            .rounded(dp(radius::MD))
            .bg(rgb(0x353535))
            .border_1()
            .border_color(rgb(0x4a4a4a))
            .shadow_lg()
            .text_size(dp(text_size::DETAIL))
            .text_color(rgb(0xeeeeee))
            .child(self.title.clone())
    }
}

/// Re-reading a tab's folder after another app changed it.
#[derive(Default)]
struct LiveRefresh {
    /// Changed while in a background tab; re-read when it is shown.
    stale: bool,
    /// When the last live re-read started, to space them out.
    last: Option<Instant>,
    /// A re-read waiting out that spacing.
    waiting: Option<gpui::Task<()>>,
}

/// Live re-reads of one folder happen at most this often.
const LIVE_SPACING: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
enum Command {
    Settings,
    HiddenFiles,
    Sounds,
    CheckForUpdates,
    ArrowsHistory,
    ArrowsFolderPath,
    ViewList,
    ViewTiles,
    SplitRight,
    SplitDown,
    MovePaneToTab,
    ResetZoom,
    ClearIndex,
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    SimulateTransfers,
}
impl Command {
    fn label(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::HiddenFiles => "Show Hidden Files",
            Self::Sounds => "Play Sounds",
            Self::CheckForUpdates => "Check for Updates",
            Self::ArrowsHistory => "⌘← ⌘→ Go Back and Forward",
            Self::ArrowsFolderPath => "⌘← ⌘→ Move Along the Folder Path",
            Self::ViewList => "View as List",
            Self::ViewTiles => "View as Tiles",
            Self::SplitRight => "Split Right",
            Self::SplitDown => "Split Down",
            Self::MovePaneToTab => "Move Pane to New Tab",
            Self::ResetZoom => "Reset to Default Zoom",
            Self::ClearIndex => "Clear File Index",
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            Self::SimulateTransfers => "Simulate 3 File Transfers",
        }
    }
    fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::Settings => Some("⌘,"),
            Self::HiddenFiles => Some("⌘⇧."),
            Self::Sounds | Self::CheckForUpdates => None,
            Self::ArrowsHistory | Self::ArrowsFolderPath => None,
            Self::ViewList | Self::ViewTiles => None,
            Self::SplitRight => Some("⌘\\"),
            Self::SplitDown | Self::MovePaneToTab => None,
            Self::ResetZoom => Some("⌘0"),
            Self::ClearIndex => None,
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            Self::SimulateTransfers => None,
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Self::Settings => "gearshape",
            Self::HiddenFiles => "eye",
            Self::Sounds => "speaker.wave.2",
            Self::CheckForUpdates => "arrow.down.circle",
            Self::ArrowsHistory => "clock.arrow.circlepath",
            Self::ArrowsFolderPath => "arrow.up.and.down.text.horizontal",
            Self::ViewList => "list.bullet.rectangle",
            Self::ViewTiles => "square.grid.3x2",
            Self::SplitRight => "rectangle.split.2x1",
            Self::SplitDown => "rectangle.split.1x2",
            Self::MovePaneToTab => "macwindow.badge.plus",
            Self::ResetZoom => "arrow.counterclockwise",
            Self::ClearIndex => "trash",
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            Self::SimulateTransfers => "arrow.up.arrow.down",
        }
    }
    fn action(self) -> Box<dyn gpui::Action> {
        match self {
            Self::Settings => Box::new(ToggleSettings),
            Self::HiddenFiles => Box::new(ToggleHiddenFiles),
            Self::Sounds => Box::new(ToggleSounds),
            Self::CheckForUpdates => Box::new(CheckForUpdates),
            Self::ArrowsHistory => Box::new(ArrowKeysHistory),
            Self::ArrowsFolderPath => Box::new(ArrowKeysFolderPath),
            Self::ViewList => Box::new(ViewAsList),
            Self::ViewTiles => Box::new(ViewAsTiles),
            Self::SplitRight => Box::new(SplitRight),
            Self::SplitDown => Box::new(SplitDown),
            Self::MovePaneToTab => Box::new(MovePaneToTab),
            Self::ResetZoom => Box::new(ResetZoom),
            Self::ClearIndex => Box::new(ClearFileIndex),
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            Self::SimulateTransfers => Box::new(SimulateFileTransfers),
        }
    }
}
#[derive(Clone)]
enum MenuItem {
    Command(Command),
    Path(path_completion::Completion),
}

/// The commands matching `query`; Check for Updates only in builds that
/// update themselves, and Move Pane to New Tab only in a tab of panes.
fn matching_commands(query: &str, updates: bool, in_panes: bool) -> Vec<Command> {
    [
        Command::Settings,
        Command::HiddenFiles,
        Command::Sounds,
        Command::CheckForUpdates,
        Command::ArrowsHistory,
        Command::ArrowsFolderPath,
        Command::ViewList,
        Command::ViewTiles,
        Command::SplitRight,
        Command::SplitDown,
        Command::MovePaneToTab,
        Command::ResetZoom,
        Command::ClearIndex,
        #[cfg(any(debug_assertions, feature = "dev-tools"))]
        Command::SimulateTransfers,
    ]
    .into_iter()
    .filter(|command| updates || !matches!(command, Command::CheckForUpdates))
    .filter(|command| in_panes || !matches!(command, Command::MovePaneToTab))
    .filter(|command| {
        let haystack = match command {
            Command::Settings => "settings preferences storage file index size disk",
            Command::HiddenFiles => "show hidden files dotfiles dot files invisible toggle",
            Command::Sounds => "play sounds sound effects audio mute volume toggle",
            Command::CheckForUpdates => "check for updates update upgrade new version release",
            Command::ArrowsHistory => "arrow keys left right back forward history navigation",
            Command::ArrowsFolderPath => {
                "arrow keys left right folder path parent up down navigation"
            }
            Command::ViewList => "view as list rows details columns layout",
            Command::ViewTiles => "view as tiles icons grid thumbnails gallery layout",
            Command::SplitRight => "split right pane side by side columns view dual",
            Command::SplitDown => "split down pane below stacked rows view",
            Command::MovePaneToTab => "move pane to new tab separate split unsplit detach",
            Command::ResetZoom => "reset to default zoom appearance 100%",
            Command::ClearIndex => "clear file index fsearch rebuild cache search",
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            Command::SimulateTransfers => {
                "simulate 3 file transfers preview demo mock copy move progress"
            }
        };
        query
            .split_whitespace()
            .all(|word| haystack.contains(&word.to_lowercase()))
    })
    .collect()
}

struct FileBrowser {
    home: PathBuf,
    index: search_index::SearchIndex,
    index_progress: search_index::Progress,
    _index_watch: gpui::Task<()>,
    /// Mounted volumes for Locations, with their system icons.
    volumes: Vec<(system::Volume, native_icons::FileIcon)>,
    _volume_observer: system::VolumeObserver,
    _volume_watch: gpui::Task<()>,
    watcher: watcher::FolderWatcher,
    _folder_watch: gpui::Task<()>,
    /// Releases search buffers a minute after the last search; replaced, and
    /// so restarted, by each search.
    search_trim: Option<gpui::Task<()>>,
    next_tab_id: u64,
    selected_command: usize,
    /// The one copy of the user's settings; the menu and panel read it here.
    settings: storage::UserSettings,
    settings_path: PathBuf,
    session_path: PathBuf,
    /// Recently opened files and folders, newest first, with their icons.
    recent: Vec<(PathBuf, native_icons::FileIcon)>,
    /// The window's latest frame, kept for saving at quit.
    window_frame: Option<storage::WindowFrame>,
    _session_hooks: Vec<gpui::Subscription>,
    folder_indexes: HashMap<PathBuf, Arc<search_index::FolderIndex>>,
    folder_builds: HashMap<PathBuf, SearchJob>,
    reads: HashMap<PathBuf, FolderRead>,
    ejecting: HashSet<PathBuf>,
    writes: HashMap<PathBuf, usize>,
    trashing: HashSet<PathBuf>,
    volume_request: u64,
    opening: Option<gpui::Task<()>>,
    /// Recent items as ⌘K rows, captured when the menu opens.
    menu_recent: Vec<path_completion::Completion>,
    folders: folder_cache::FolderCache<FileEntry>,
    /// The folder listed for ⌘K path completion, and its children.
    path_children: Option<(PathBuf, Arc<Vec<path_completion::Child>>)>,
    path_query: String,
    path_matches: Vec<path_completion::Completion>,
    path_match_task: Option<gpui::Task<()>>,
    path_read: Option<(PathBuf, SearchJob)>,
    sidebar: sidebar::Sidebar,
    zoom: ui::Zoom,
    tabs: Vec<BrowserTab>,
    active_tab: usize,
    tab_scroll: ScrollHandle,
    tab_strip: motion::TabStrip,
    presented_panes: Vec<u64>,
    /// The command menu's list, scrolled to keep the selection in view.
    command_scroll: ScrollHandle,
    /// Tabs of several panes, each shown as one tab in the tab bar.
    groups: Vec<Group>,
    /// The divider being dragged, in the active tab's layout.
    resizing_split: Option<(panes::Path, panes::Axis)>,
    /// Where each split of the active tab's layout was last drawn, to follow
    /// a dragged divider.
    split_bounds: Rc<RefCell<HashMap<panes::Path, gpui::Bounds<gpui::Pixels>>>>,
    /// The pane a dragged tab would join, and on which side.
    drop_target: Option<(u64, panes::Side)>,
    focus: FocusHandle,
    command_menu_open: bool,
    context_menu: Option<ContextMenu>,
    /// A newer release on the titlebar's Update button, and its install.
    update: Option<UpdateState>,
    /// Whether this is an official build that updates itself.
    updates_supported: bool,
    _update_checks: Option<gpui::Task<()>>,
    _update_check_now: Option<gpui::Task<()>>,
    _update_install: Option<gpui::Task<()>>,
    /// The path bar's text field, shown while typing a path.
    path_input: Entity<search_input::SearchInput>,
    path_edit: Option<PathEdit>,
    /// Undo and redo for file changes, for the session.
    undo: undo::UndoHistory,
    transfers: transfers::Transfers,
    /// An undo or redo is running; the next waits for it.
    reverting: bool,
    settings_open: bool,
    default_file_manager: file_viewer::DefaultStatus,
    /// Measured when settings opens and refreshed while it stays open.
    index_usage: Option<search_index::IndexUsage>,
    command_search: Entity<search_input::SearchInput>,
    search: ui::Reveal,
    file_search: Entity<search_input::SearchInput>,
}

impl FileBrowser {
    fn new(
        home: PathBuf,
        session: storage::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Validate restored folders through the ordinary background reader.
        let mut saved_tabs = session.tabs;
        let first_location = if saved_tabs.is_empty() {
            home.join("Desktop")
        } else {
            saved_tabs.remove(0)
        };
        let command_search = cx.new(|cx| search_input::SearchInput::new("Search commands…", cx));
        let file_search = cx.new(|cx| search_input::SearchInput::new("Search", cx));
        let path_input = cx.new(|cx| search_input::SearchInput::new("Go to folder", cx));
        cx.subscribe(&path_input, |this, _, _: &search_input::Changed, cx| {
            if let Some(edit) = &mut this.path_edit {
                edit.typed = true;
                edit.selected = None;
                let query = this.path_input.read(cx).text().to_owned();
                this.read_children_for(&query, cx);
                cx.notify();
            }
        })
        .detach();
        let file_search_focus = file_search.read(cx).focus_handle(cx);
        cx.on_blur(&file_search_focus, window, |this, _, cx| {
            if this.file_search.read(cx).text().is_empty() {
                this.search.set(false, Instant::now());
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&command_search, |this, _, _: &search_input::Changed, cx| {
            this.selected_command = 0;
            this.command_scroll.scroll_to_item(0);
            let query = this.command_search.read(cx).text().to_owned();
            this.read_children_for(&query, cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&file_search, |this, _, _: &search_input::Changed, cx| {
            let query = this.file_search.read(cx).text().to_owned();
            if query != this.tabs[this.active_tab].query {
                this.tabs[this.active_tab].remember_position(cx);
                this.tabs[this.active_tab].query = query;
                this.refresh_tab(this.active_tab, cx);
            }
        })
        .detach();
        let settings: storage::UserSettings = storage::load(&storage::settings_path(&home));
        let list = file_list_view(Rc::from([]), settings.view, window, cx);
        let index = search_index::SearchIndex::new(home.clone());
        // Subscribe before starting, so no early progress change is missed.
        let mut changes = index.changes();
        if let Err(error) = index.start() {
            eprintln!("Index startup: {error:#}");
        }
        let progress = index.progress();
        // Subscribe before listing so a mount during startup also refreshes.
        let (volume_observer, mut volumes_changed) = system::VolumeObserver::new();
        let volume_watch = cx.spawn(async move |this, cx| {
            while let Some(removed) = volumes_changed.next().await {
                if this
                    .update(cx, |this, cx| {
                        if let Some(volume) = removed {
                            this.disconnected(&volume, cx);
                        }
                        this.refresh_volumes(cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // Live changes in shown folders, with /Volumes as a sidebar fallback.
        let (watcher, mut folders_changed) = watcher::FolderWatcher::new();
        let folder_watch = cx.spawn(async move |this, cx| {
            while folders_changed.next().await.is_some() {
                if this
                    .update(cx, |this, cx| this.folders_changed(cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let watch = cx.spawn(async move |this, cx| {
            while changes.next().await.is_some() {
                let updated = this.update(cx, |this, cx| {
                    let progress = this.index.progress();
                    if progress != this.index_progress {
                        this.index_progress = progress;
                        if this.settings_open {
                            this.index_usage = this.index.usage();
                        }
                        cx.notify();
                    }
                    this.refresh_stale_searches(cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        let mut browser = Self {
            command_search,
            home: home.clone(),
            index,
            index_progress: progress,
            _index_watch: watch,
            volumes: Vec::new(),
            _volume_observer: volume_observer,
            _volume_watch: volume_watch,
            watcher,
            _folder_watch: folder_watch,
            search_trim: None,
            next_tab_id: 1,
            selected_command: 0,
            settings,
            settings_path: storage::settings_path(&home),
            session_path: storage::session_path(&home),
            recent: Vec::new(),
            window_frame: session.window,
            _session_hooks: Vec::new(),
            folder_indexes: HashMap::new(),
            folder_builds: HashMap::new(),
            reads: HashMap::new(),
            ejecting: HashSet::new(),
            writes: HashMap::new(),
            trashing: HashSet::new(),
            volume_request: 0,
            opening: None,
            menu_recent: Vec::new(),
            folders: folder_cache::FolderCache::new(),
            path_children: None,
            path_query: String::new(),
            path_matches: Vec::new(),
            path_match_task: None,
            path_read: None,
            sidebar: sidebar::Sidebar::new(session.sidebar),
            zoom: ui::Zoom::restore(session.zoom),
            tabs: vec![BrowserTab {
                id: 0,
                location: first_location,
                query: String::new(),
                search_job: None,
                search_revision: 0,
                loading: false,
                list,
                history: Default::default(),
                live: LiveRefresh::default(),
                reveal: Vec::new(),
            }],
            active_tab: 0,
            tab_scroll: ScrollHandle::new(),
            tab_strip: Default::default(),
            presented_panes: Vec::new(),
            command_scroll: ScrollHandle::new(),
            groups: Vec::new(),
            resizing_split: None,
            split_bounds: Default::default(),
            drop_target: None,
            focus: cx.focus_handle(),
            command_menu_open: false,
            context_menu: None,
            update: None,
            updates_supported: false,
            _update_checks: None,
            _update_check_now: None,
            _update_install: None,
            path_input,
            path_edit: None,
            undo: Default::default(),
            transfers: Default::default(),
            reverting: false,
            settings_open: false,
            default_file_manager: file_viewer::DefaultStatus::Unavailable,
            index_usage: None,
            search: ui::Reveal::new(false),
            file_search,
        };
        browser.refresh_volumes(cx);
        browser.recent = session
            .recent
            .into_iter()
            .take(storage::RECENT_LIMIT)
            .map(|path| {
                let icon = native_icons::FileIcon::classify(&path, None);
                (path, icon)
            })
            .collect();
        browser.refresh_recent(cx);
        browser.watch_for_updates(cx);
        for location in saved_tabs {
            let list = file_list_view(Rc::from([]), browser.settings.view, window, cx);
            browser.tabs.push(BrowserTab {
                id: browser.next_tab_id,
                location,
                query: String::new(),
                search_job: None,
                search_revision: 0,
                loading: false,
                list,
                history: Default::default(),
                live: LiveRefresh::default(),
                reveal: Vec::new(),
            });
            browser.next_tab_id += 1;
        }
        browser.active_tab = session.active_tab.min(browser.tabs.len() - 1);
        for saved in &session.groups {
            let layout = saved.map(&|position| browser.tabs.get(position).map(|tab| tab.id));
            let Some(layout) = layout else { continue };
            let panes = layout.panes();
            let distinct = panes.iter().collect::<std::collections::HashSet<_>>().len();
            if (2..=panes::LIMIT).contains(&panes.len())
                && distinct == panes.len()
                && panes.iter().all(|&pane| browser.group_of(pane).is_none())
            {
                browser.groups.push(Group {
                    id: browser.next_tab_id,
                    focus: panes[0],
                    layout,
                });
                browser.next_tab_id += 1;
            }
        }
        // Register the full restored set once. Start the active folder first.
        browser.refresh_tab(browser.active_tab, cx);
        for index in 0..browser.tabs.len() {
            if index != browser.active_tab {
                browser.refresh_tab(index, cx);
            }
        }
        browser._session_hooks = vec![
            cx.observe_window_bounds(window, |this, window, _| {
                this.window_frame = window_frame(window);
            }),
            cx.on_app_quit(|this, _| {
                this.save_session();
                async {}
            }),
        ];
        browser.window_frame = window_frame(window).or(browser.window_frame);
        // Closing the window frees the browser before the app quits, so save
        // here too; quitting with ⌘Q is covered by `on_app_quit`.
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            this.update(cx, |this, cx| {
                if !this.can_close(cx) {
                    return false;
                }
                this.save_session();
                true
            })
            .unwrap_or(true)
        });
        let this = cx.entity().downgrade();
        cx.on_quit_requested(move |cx| {
            this.update(cx, |this, cx| this.can_close(cx))
                .unwrap_or(true)
        });
        browser
    }

    // Short file operations run outside the transfers panel. Keep their
    // folders busy until the worker has finished, including on failure.
    fn begin_write(
        &mut self,
        folders: impl IntoIterator<Item = PathBuf>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<HashSet<PathBuf>> {
        let folders: HashSet<_> = folders.into_iter().collect();
        if self
            .ejecting
            .iter()
            .any(|volume| folders.iter().any(|folder| folder.starts_with(volume)))
        {
            drop(window.prompt(
                PromptLevel::Warning,
                "Disk Is Being Ejected",
                Some("Wait for the disk to finish ejecting before trying again."),
                &["OK"],
                cx,
            ));
            return None;
        }
        for path in &folders {
            *self.writes.entry(path.clone()).or_default() += 1;
        }
        Some(folders)
    }

    fn end_write(&mut self, folders: HashSet<PathBuf>) {
        for path in folders {
            if let Some(count) = self.writes.get_mut(&path) {
                *count -= 1;
                if *count == 0 {
                    self.writes.remove(&path);
                }
            }
        }
    }

    fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.reverting || !self.writes.is_empty() {
            ui::beep();
            return false;
        }
        if self.transfers.active() {
            self.transfers.open = true;
            cx.notify();
            ui::beep();
            return false;
        }
        true
    }

    fn refresh_recent(&self, cx: &mut Context<Self>) {
        for (path, _) in &self.recent {
            let path = path.clone();
            let worker = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                let (path, result) = worker
                    .spawn(async move {
                        let result = std::fs::symlink_metadata(&path)
                            .map(|meta| native_icons::FileIcon::classify(&path, Some(&meta)));
                        (path, result)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(icon) => {
                            if let Some(item) = this.recent.iter_mut().find(|(p, _)| *p == path) {
                                item.1 = icon;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            this.recent.retain(|(p, _)| *p != path)
                        }
                        Err(_) => return,
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Saves the window, tabs, zoom, sidebar, and recent items for next launch.
    fn save_session(&self) {
        let session = storage::Session {
            window: self.window_frame,
            tabs: self.tabs.iter().map(|tab| tab.location.clone()).collect(),
            active_tab: self.active_tab,
            zoom: self.zoom.saved(),
            sidebar: self.sidebar.state(),
            recent: self.recent.iter().map(|(path, _)| path.clone()).collect(),
            groups: self
                .groups
                .iter()
                .filter_map(|group| group.layout.map(&|id| self.tab_index(id)))
                .collect(),
        };
        if let Err(error) = storage::save(&self.session_path, &session) {
            eprintln!("Could not save session: {error:#}");
        }
    }

    /// Records explicitly opened items as recent. Saved at once, so recent
    /// items survive even if the app does not quit normally.
    fn remember_recent(&mut self, paths: &[PathBuf]) {
        let mut recent: Vec<PathBuf> = self.recent.iter().map(|(path, _)| path.clone()).collect();
        for path in paths.iter().rev() {
            storage::Session::remember(&mut recent, path.clone());
        }
        self.recent = recent
            .into_iter()
            .map(|path| {
                let icon = self
                    .recent
                    .iter()
                    .find(|(known, _)| *known == path)
                    .map(|(_, icon)| icon.clone())
                    .unwrap_or_else(|| native_icons::FileIcon::classify(&path, None));
                (path, icon)
            })
            .collect();
        self.save_session();
    }

    /// Opens a recent item, or drops it if it no longer exists.
    fn open_recent(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.resolve_open(vec![path], false, None, window, cx);
    }

    fn refresh_tab(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        self.refresh_tab_inner(tab_index, false, cx);
    }

    /// The rows to show for a listing under the current hidden-files setting.
    fn visible(&self, entries: Rc<[FileEntry]>, in_search: bool) -> Rc<[FileEntry]> {
        if self.settings.show_hidden_files {
            entries
        } else {
            file_list::without_hidden(entries, in_search)
        }
    }

    /// Plays a file-action sound unless the user muted them.
    fn play(&self, sound: ui::Sound) {
        if !self.settings.mute_sounds {
            ui::play(sound);
        }
    }

    /// Turns the app's sounds on or off, from ⌘K, Settings, or the sidebar.
    fn toggle_sounds(&mut self, _: &ToggleSounds, _: &mut Window, cx: &mut Context<Self>) {
        self.settings.mute_sounds = !self.settings.mute_sounds;
        if let Err(error) = storage::save(&self.settings_path, &self.settings) {
            eprintln!("Could not save settings: {error:#}");
        }
        cx.notify();
    }

    fn toggle_hidden_files(
        &mut self,
        _: &ToggleHiddenFiles,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.show_hidden_files = !self.settings.show_hidden_files;
        if self.command_menu_open || self.path_edit.is_some() {
            self.read_children_for(&self.path_query.clone(), cx);
        }
        if let Err(error) = storage::save(&self.settings_path, &self.settings) {
            eprintln!("Could not save settings: {error:#}");
        }
        for tab in 0..self.tabs.len() {
            self.refresh_tab_inner(tab, true, cx);
        }
        cx.notify();
    }

    /// Where a search from `location` runs: the saved index, limited to the
    /// folder unless searching every indexed folder, or an on-the-spot index
    /// of a folder the saved index does not cover. `None` while that one is
    /// still being built.
    fn search_source(&mut self, location: &Path, cx: &mut Context<Self>) -> Option<SearchSource> {
        if self.settings.search_scope == storage::SearchScope::Indexed {
            return Some(SearchSource::Index(self.index.clone(), None));
        }
        if self.index.covers(location) {
            return Some(SearchSource::Index(
                self.index.clone(),
                Some(location.to_path_buf()),
            ));
        }
        if let Some(index) = self.folder_indexes.get(location) {
            return Some(SearchSource::Folder(index.clone()));
        }
        self.folder_builds
            .entry(location.to_owned())
            .or_insert_with(|| {
                Self::build_folder_index(location.to_owned(), self.home.clone(), cx)
            });
        None
    }

    fn build_folder_index(folder: PathBuf, home: PathBuf, cx: &mut Context<Self>) -> SearchJob {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let worker = cx.background_executor().clone();
        let task = cx.spawn(async move |this, cx| {
            let built = worker
                .spawn(async move { search_index::FolderIndex::build(&folder, &home, &flag) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(built) = built else {
                    return;
                };
                let folder = built.folder().to_path_buf();
                this.folder_builds.remove(&folder);
                this.folder_indexes.insert(folder.clone(), Arc::new(built));
                for tab in 0..this.tabs.len() {
                    if !this.tabs[tab].query.trim().is_empty() && this.tabs[tab].location == folder
                    {
                        this.refresh_tab(tab, cx);
                    }
                }
            });
        });
        SearchJob {
            cancelled,
            _task: task,
        }
    }

    /// Drops the on-the-spot index, or stops building it, once no tab is
    /// searching that folder.
    fn release_folder_index(&mut self) {
        let in_use = |folder: &Path| {
            self.settings.search_scope == storage::SearchScope::CurrentFolder
                && self
                    .tabs
                    .iter()
                    .any(|tab| !tab.query.trim().is_empty() && tab.location == folder)
        };
        self.folder_indexes.retain(|path, _| in_use(path));
        self.folder_builds.retain(|path, _| in_use(path));
    }

    /// Switches between searching the current folder and every indexed folder.
    fn toggle_search_scope(
        &mut self,
        _: &ToggleSearchScope,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.search_scope = match self.settings.search_scope {
            storage::SearchScope::CurrentFolder => storage::SearchScope::Indexed,
            storage::SearchScope::Indexed => storage::SearchScope::CurrentFolder,
        };
        if let Err(error) = storage::save(&self.settings_path, &self.settings) {
            eprintln!("Could not save settings: {error:#}");
        }
        for tab in 0..self.tabs.len() {
            if !self.tabs[tab].query.trim().is_empty() {
                self.refresh_tab(tab, cx);
            }
        }
        cx.notify();
    }

    /// Looks for a newer release at launch and every few hours after, in
    /// release builds running from an app bundle. A debug build with
    /// `FILETREE_PREVIEW_UPDATE` set shows a pretend update instead, whose
    /// download only counts up, to preview the button.
    fn watch_for_updates(&mut self, cx: &mut Context<Self>) {
        if cfg!(debug_assertions) && std::env::var_os("FILETREE_PREVIEW_UPDATE").is_some() {
            self.update = Some(UpdateState::Available(updater::Release::preview()));
            return;
        }
        let worker = cx.background_executor().clone();
        self._update_checks = Some(cx.spawn(async move |this, cx| {
            // Only official builds, signed by the release team, update.
            if !worker.spawn(async { updater::supported() }).await {
                return;
            }
            if this
                .update(cx, |this, _| this.updates_supported = true)
                .is_err()
            {
                return;
            }
            loop {
                match worker.spawn(async { updater::check() }).await {
                    Ok(release) => {
                        let offered = this.update(cx, |this, cx| {
                            // A download or a check in progress keeps its state.
                            if matches!(this.update, None | Some(UpdateState::Available(_))) {
                                this.update = release.map(UpdateState::Available);
                                cx.notify();
                            }
                        });
                        if offered.is_err() {
                            break;
                        }
                    }
                    Err(error) => eprintln!("Update check failed: {error:#}"),
                }
                worker.timer(updater::CHECK_EVERY).await;
            }
        }));
    }

    /// Looks for a new release now, as asked from the command menu: a
    /// spinner in the Update button's place while it looks, then the button
    /// if there is a newer release, or an alert saying there is none.
    fn check_for_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.updates_supported || self.update.is_some() {
            return;
        }
        self.update = Some(UpdateState::Checking(Instant::now()));
        cx.notify();
        let worker = cx.background_executor().clone();
        self._update_check_now = Some(cx.spawn_in(window, async move |this, cx| {
            let result = worker.spawn(async { updater::check() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(this.update, Some(UpdateState::Checking(_))) {
                    return;
                }
                this.update = None;
                cx.notify();
                let (level, message, detail) = match result {
                    Ok(Some(release)) => {
                        this.update = Some(UpdateState::Available(release));
                        return;
                    }
                    Ok(None) => (
                        PromptLevel::Info,
                        "You’re up to date",
                        concat!(
                            "Filetree ",
                            env!("CARGO_PKG_VERSION"),
                            " is the latest version."
                        ),
                    ),
                    Err(error) => {
                        eprintln!("Update check failed: {error:#}");
                        (
                            PromptLevel::Warning,
                            "Couldn’t check for updates",
                            "Check your internet connection and try again.",
                        )
                    }
                };
                // Only OK to press; nothing waits on the answer.
                drop(window.prompt(level, message, Some(detail), &["OK"], cx));
            });
        }));
    }

    fn make_default_file_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use file_viewer::DefaultStatus;

        if !self.settings_open || self.default_file_manager != DefaultStatus::Other {
            return;
        }
        match file_viewer::make_default() {
            Ok(status) => self.default_file_manager = status,
            Err(error) => {
                self.default_file_manager = file_viewer::default_status();
                drop(window.prompt(
                    PromptLevel::Warning,
                    "Couldn’t make Filetree the default",
                    Some(&error.to_string()),
                    &["OK"],
                    cx,
                ));
            }
        }
        cx.notify();
    }

    /// Downloads and installs the offered update, showing progress in the
    /// button, then restarts into it. A failure leaves the app as it was and
    /// offers the update again.
    fn start_update(&mut self, cx: &mut Context<Self>) {
        let Some(UpdateState::Available(release)) = self.update.clone() else {
            return;
        };
        self.update = Some(UpdateState::Downloading(0.));
        cx.notify();
        let (report, mut reported) = futures::channel::mpsc::unbounded::<f32>();
        let worker = cx.background_executor().clone();
        let preview = release.is_preview();
        let retry = release.clone();
        let installing = worker.spawn(async move {
            if preview {
                for step in 1..=30 {
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = report.unbounded_send(step as f32 / 30.);
                }
                return Ok(());
            }
            updater::install(&release, |fraction| {
                let _ = report.unbounded_send(fraction);
            })
        });
        self._update_install = Some(cx.spawn(async move |this, cx| {
            // Progress ends when the install drops its sender.
            while let Some(fraction) = reported.next().await {
                let _ = this.update(cx, |this, cx| {
                    this.update = Some(if fraction >= 1. {
                        UpdateState::Installing
                    } else {
                        UpdateState::Downloading(fraction)
                    });
                    cx.notify();
                });
            }
            let result = installing.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) if preview => {
                    this.update = None;
                    cx.notify();
                }
                // Quitting saves the session, which the new build restores.
                Ok(()) => match updater::relaunch_after_exit() {
                    Ok(()) => cx.quit(),
                    Err(error) => {
                        eprintln!("Could not restart: {error:#}");
                        this.update = None;
                        cx.notify();
                    }
                },
                Err(error) => {
                    eprintln!("Update failed: {error:#}");
                    ui::beep();
                    this.update = Some(UpdateState::Available(retry));
                    cx.notify();
                }
            });
        }));
    }

    /// Watches the folders tabs show and /Volumes for sidebar changes.
    fn sync_watched(&mut self) {
        let folders: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter(|tab| tab.query.trim().is_empty())
            .map(|tab| tab.location.clone())
            .chain([PathBuf::from("/Volumes")])
            .collect();
        self.reads.retain(|path, _| {
            self.tabs
                .iter()
                .any(|tab| tab.location == *path && tab.query.trim().is_empty())
        });
        self.watcher.watch(
            folders
                .into_iter()
                .filter(|path| !self.ejecting.iter().any(|v| path.starts_with(v)))
                .collect(),
        );
    }

    fn refresh_volumes(&mut self, cx: &mut Context<Self>) {
        self.volume_request += 1;
        let request = self.volume_request;
        let worker = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let volumes = worker.spawn(async { listed_volumes() }).await;
            let _ = this.update(cx, |this, cx| {
                if this.volume_request != request || volumes.is_empty() {
                    return;
                }
                let removed: Vec<_> = this
                    .volumes
                    .iter()
                    .filter(|(old, _)| !volumes.iter().any(|(new, _)| old.path == new.path))
                    .map(|(old, _)| old.path.clone())
                    .collect();
                for path in removed {
                    this.disconnected(&path, cx);
                }
                this.volumes = volumes;
                cx.notify();
            });
        })
        .detach();
    }

    /// Another app changed shown folders: re-read the visible tab in place,
    /// and mark background tabs to re-read when shown.
    fn folders_changed(&mut self, cx: &mut Context<Self>) {
        let changes = self.watcher.take();
        if changes.everything || changes.folders.contains(Path::new("/Volumes")) {
            self.refresh_volumes(cx);
        }
        for index in 0..self.tabs.len() {
            let tab = &self.tabs[index];
            let changed = tab.query.trim().is_empty()
                && (changes.everything || changes.folders.contains(&tab.location));
            if !changed {
                continue;
            }
            self.folders.remove(&tab.location.clone());
            if self.shown_tabs().contains(&index) {
                self.live_refresh(index, cx);
            } else {
                self.tabs[index].live.stale = true;
            }
        }
    }

    /// Re-reads a tab's folder in place, at most once per `LIVE_SPACING`;
    /// changes arriving sooner wait for one more re-read.
    fn live_refresh(&mut self, index: usize, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[index];
        if tab.live.waiting.is_some() {
            return;
        }
        let since = tab.live.last.map_or(LIVE_SPACING, |last| last.elapsed());
        if since >= LIVE_SPACING {
            tab.live.last = Some(Instant::now());
            self.refresh_tab_inner(index, true, cx);
            return;
        }
        let id = tab.id;
        let worker = cx.background_executor().clone();
        tab.live.waiting = Some(cx.spawn(async move |this, cx| {
            worker.timer(LIVE_SPACING - since).await;
            let _ = this.update(cx, |this, cx| {
                let Some(index) = this.tabs.iter().position(|tab| tab.id == id) else {
                    return;
                };
                let tab = &mut this.tabs[index];
                tab.live.waiting = None;
                tab.live.last = Some(Instant::now());
                if tab.query.trim().is_empty() {
                    this.folders.remove(&tab.location.clone());
                    this.refresh_tab_inner(index, true, cx);
                }
            });
        }));
    }

    /// Re-runs searches made against an older index snapshot. A search still
    /// running is left alone and caught up when it finishes, so a busy folder
    /// cannot keep cancelling its own results.
    fn refresh_stale_searches(&mut self, cx: &mut Context<Self>) {
        for tab in 0..self.tabs.len() {
            let current = &self.tabs[tab];
            if !current.loading
                && !current.query.trim().is_empty()
                && (self.settings.search_scope == storage::SearchScope::Indexed
                    || self.index.covers(&current.location))
                && current.search_revision != self.index_progress.revision
            {
                self.refresh_tab_inner(tab, true, cx);
            }
        }
    }

    fn refresh_tab_inner(&mut self, index: usize, quiet: bool, cx: &mut Context<Self>) {
        self.sync_watched();
        self.release_folder_index();
        let tab = &mut self.tabs[index];
        let location = tab.location.clone();
        if self
            .ejecting
            .iter()
            .any(|volume| location.starts_with(volume))
        {
            tab.search_job = None;
            tab.list.update(cx, |list, cx| list.start_loading(cx));
            return;
        }
        let query = tab.query.clone();
        let searching = !query.trim().is_empty();
        if searching || tab.reveal.first().and_then(|path| path.parent()) != Some(&location) {
            tab.reveal.clear();
        }
        tab.search_job = None;
        tab.search_revision = self.index_progress.revision;
        let id = tab.id;
        tab.loading = true;
        if !quiet {
            tab.live = LiveRefresh::default();
            let cached = (!searching).then(|| self.folders.get(&location)).flatten();
            let entries = cached.map(|entries| self.visible(entries, false));
            let tab = &mut self.tabs[index];
            tab.list.update(cx, |list, cx| match entries {
                Some(entries) => {
                    list.set_entries(entries, cx);
                    if let Some(position) = tab.history.take_position() {
                        list.restore(position, cx);
                    }
                }
                None => list.start_loading(cx),
            });
        }
        cx.notify();
        if !searching {
            if let Some(read) = self.reads.get_mut(&location) {
                read.refresh_again |= quiet;
            } else {
                self.read_folder(location, cx);
            }
            return;
        }
        let Some(source) = self.search_source(&location, cx) else {
            return;
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let worker = cx.background_executor().clone();
        let task = cx.spawn(async move |this, cx| {
            worker.timer(Duration::from_millis(120)).await;
            let result = worker
                .spawn(async move {
                    match source {
                        SearchSource::Index(index, scope) => index.search(&query, scope.as_deref()),
                        SearchSource::Folder(index) => index.search(&query),
                    }
                    .and_then(|results| {
                        let limit = results.truncated.then_some(results.paths.len());
                        file_list::read_entries(results.paths, &flag)
                            .map(|entries| (entries, limit))
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(index) = this.tabs.iter().position(|tab| tab.id == id) else {
                    return;
                };
                let result =
                    result.map(|(entries, limit)| (this.visible(entries.into(), true), limit));
                let tab = &mut this.tabs[index];
                tab.search_job = None;
                tab.loading = false;
                tab.list.update(cx, |list, cx| match result {
                    Ok((entries, limit)) => list.show_search_results(entries, limit, quiet, cx),
                    Err(error) => list.set_error(&error, cx),
                });
                this.refresh_stale_searches(cx);
                let index = this.index.clone();
                this.search_trim = Some(cx.background_executor().spawn(async move {
                    worker.timer(Duration::from_secs(60)).await;
                    index.trim_if_idle(Duration::from_secs(30));
                }));
                cx.notify();
            });
        });
        self.tabs[index].search_job = Some(SearchJob {
            cancelled,
            _task: task,
        });
    }

    fn read_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.reads.insert(
            folder.clone(),
            FolderRead {
                cancelled: cancelled.clone(),
                refresh_again: false,
            },
        );
        let worker = cx.background_executor().clone();
        let path = folder.clone();
        let flag = cancelled.clone();
        let (send, preview) = futures::channel::oneshot::channel();
        let read = worker.spawn(async move {
            let result = file_list::read_directory(&path, &flag, |rows| {
                let _ = send.send(rows);
            });
            let nearest = result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<std::io::Error>())
                .filter(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    )
                })
                .map(|_| watcher::nearest_existing(&path))
                .filter(|nearest| *nearest != path);
            (result, nearest)
        });
        cx.spawn(async move |this, cx| {
            // Avoid flashing a partial listing when the read finishes quickly.
            let (result, nearest) = {
                let preview = async {
                    worker.timer(Duration::from_millis(150)).await;
                    if let Ok(rows) = preview.await {
                        let _ = this.update(cx, |this, cx| {
                            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            let rows = this.visible(rows.into(), false);
                            for tab in &this.tabs {
                                if tab.location == folder
                                    && tab.query.trim().is_empty()
                                    && tab.loading
                                    && !tab.history.restoring()
                                {
                                    tab.list
                                        .update(cx, |list, cx| list.preview(rows.clone(), cx));
                                }
                            }
                        });
                    }
                };
                futures::pin_mut!(preview);
                match futures::future::select(read, preview).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right(((), read)) => read.await,
                }
            };
            let _ = this.update(cx, |this, cx| {
                if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Some(read) = this.reads.remove(&folder) else {
                    return;
                };
                if result.is_err() {
                    this.folders.remove(&folder);
                }
                let result = result.map(|entries| {
                    let entries: Rc<[FileEntry]> = entries.into();
                    if !read.refresh_again {
                        this.folders.insert(folder.clone(), entries.clone());
                    }
                    this.visible(entries, false)
                });
                let mut again = false;
                for i in 0..this.tabs.len() {
                    let tab = &mut this.tabs[i];
                    if tab.location != folder || !tab.query.trim().is_empty() || !tab.loading {
                        continue;
                    }
                    if let Some(nearest) = &nearest {
                        tab.history.recover(&mut tab.location, nearest);
                        this.refresh_tab(i, cx);
                        continue;
                    }
                    tab.loading = read.refresh_again;
                    again |= read.refresh_again;
                    let reveal = std::mem::take(&mut tab.reveal);
                    let position = tab.history.take_position();
                    tab.list.update(cx, |list, cx| match &result {
                        Ok(entries) => {
                            list.reconcile_entries(entries.clone(), "This folder is empty", cx);
                            if !reveal.is_empty() {
                                list.reveal_paths(&reveal, cx);
                            } else if let Some(position) = position {
                                list.restore(position, cx);
                            }
                        }
                        Err(error) => {
                            list.set_entries(Rc::from([]), cx);
                            list.set_error(error, cx);
                        }
                    });
                }
                if again {
                    this.read_folder(folder, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_search(&mut self, cx: &mut Context<Self>) {
        let query = self.tabs[self.active_tab].query.clone();
        self.search.set(!query.is_empty(), Instant::now());
        self.file_search
            .update(cx, |input, cx| input.set_text(query, cx));
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs[self.active_tab]
            .list
            .update(cx, |list, cx| list.end_drag(cx));
        self.active_tab = index;
        let id = self.tabs[index].id;
        if let Some(group) = self.group_of(id) {
            self.groups[group].focus = id;
        }
        self.focus_list(window, cx);
        self.sync_search(cx);
        self.tab_scroll.scroll_to_item(self.bar_position(index));
        for shown in self.shown_tabs() {
            if std::mem::take(&mut self.tabs[shown].live.stale) {
                self.refresh_tab_inner(shown, true, cx);
            }
        }
        cx.notify();
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    /// Which of `groups` tab `id` is a pane of.
    fn group_of(&self, id: u64) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.layout.contains(id))
    }

    /// The tabs on screen in reading order: the active one, and the other
    /// panes of its tab.
    fn shown_tabs(&self) -> Vec<usize> {
        let active = self.tabs[self.active_tab].id;
        match self.group_of(active) {
            Some(group) => self.groups[group]
                .layout
                .panes()
                .into_iter()
                .filter_map(|id| self.tab_index(id))
                .collect(),
            None => vec![self.active_tab],
        }
    }

    /// The tab bar's items in order, as tab indices: a tab, or all the panes
    /// of one, where its first pane sits in `tabs`.
    fn bar_items(&self) -> Vec<Vec<usize>> {
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            match self.group_of(tab.id) {
                Some(group) if seen.insert(group) => items.push(
                    self.groups[group]
                        .layout
                        .panes()
                        .into_iter()
                        .filter_map(|id| self.tab_index(id))
                        .collect(),
                ),
                Some(_) => {}
                None => items.push(vec![index]),
            }
        }
        items
    }

    /// Where tab `index` sits in the tab bar.
    fn bar_position(&self, index: usize) -> usize {
        self.bar_items()
            .iter()
            .position(|item| item.contains(&index))
            .unwrap_or(0)
    }

    /// The pane a tab bar item is named for and opens to: its only tab, or
    /// the pane of it focused last.
    fn item_focus(&self, item: &[usize]) -> usize {
        let focus = self
            .group_of(self.tabs[item[0]].id)
            .map(|group| self.groups[group].focus);
        item.iter()
            .copied()
            .find(|&index| Some(self.tabs[index].id) == focus)
            .unwrap_or(item[0])
    }

    /// Shows the tab bar's `position`th item; ⌘1 to ⌘9.
    fn select_item(&mut self, position: usize, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.bar_items();
        let Some(item) = items.get(position.min(items.len().saturating_sub(1))) else {
            return;
        };
        if !item.contains(&self.active_tab) {
            let index = self.item_focus(item);
            self.select_tab(index, window, cx);
        }
    }

    /// Makes tab `new` a pane of `target`'s tab, on `side` of pane `target`,
    /// and focuses it. Only a tab of one pane can join, and a tab holds at
    /// most `panes::LIMIT`.
    fn join(
        &mut self,
        target: u64,
        new: u64,
        side: panes::Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target == new || self.group_of(new).is_some() || self.tab_index(target).is_none() {
            return;
        }
        let members = match self.group_of(target) {
            Some(group) => self.groups[group].layout.panes(),
            None => vec![target],
        };
        if members.len() >= panes::LIMIT {
            ui::beep();
            return;
        }
        // Keep a tab's panes together in `tabs`: the new one after the rest.
        let last = members
            .iter()
            .filter_map(|&id| self.tab_index(id))
            .max()
            .unwrap_or(0);
        let after = self
            .tabs
            .get(last + 1)
            .map(|tab| tab.id)
            .filter(|&id| id != new);
        if self.tab_index(new) != Some(last + 1) {
            self.move_item(new, after);
        }
        let group = match self.group_of(target) {
            Some(group) => group,
            None => {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                self.tab_strip.rekey(target, id);
                self.groups.push(Group {
                    id,
                    layout: panes::Layout::Pane(target),
                    focus: target,
                });
                self.groups.len() - 1
            }
        };
        self.groups[group].layout.insert(target, new, side);
        if let Some(index) = self.tab_index(new) {
            self.select_tab(index, window, cx);
        }
        self.save_session();
        cx.notify();
    }

    /// Takes tab `id` out of its tab's panes, giving its room to a
    /// neighbor. A tab left with one pane is an ordinary tab again.
    fn leave_group(&mut self, id: u64) {
        let Some(group) = self.group_of(id) else {
            return;
        };
        let layout = &mut self.groups[group].layout;
        layout.remove(id);
        let panes = layout.panes();
        if panes.len() < 2 {
            if let Some(&survivor) = panes.first() {
                self.tab_strip.rekey(self.groups[group].id, survivor);
            }
            self.groups.remove(group);
        } else if self.groups[group].focus == id {
            self.groups[group].focus = panes[0];
        }
    }

    /// Adds a pane showing the focused pane's folder on `side` of it.
    fn split_pane(&mut self, side: panes::Side, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_menu(cx);
        let active = self.tabs[self.active_tab].id;
        let count = self
            .group_of(active)
            .map_or(1, |group| self.groups[group].layout.panes().len());
        if count >= panes::LIMIT {
            ui::beep();
            return;
        }
        let location = self.tabs[self.active_tab].location.clone();
        self.open_tab(location, window, cx);
        let new = self.tabs[self.active_tab].id;
        self.join(active, new, side, window, cx);
    }

    /// Moves the focused pane out to a tab of its own, after its old tab.
    fn move_pane_to_tab(&mut self, _: &MovePaneToTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_menu(cx);
        let active = self.tabs[self.active_tab].id;
        let Some(group) = self.group_of(active) else {
            return;
        };
        let others: Vec<u64> = self.groups[group]
            .layout
            .panes()
            .into_iter()
            .filter(|&id| id != active)
            .collect();
        self.leave_group(active);
        let last = others
            .iter()
            .filter_map(|&id| self.tab_index(id))
            .max()
            .unwrap_or(0);
        let after = self.tabs.get(last + 1).map(|tab| tab.id);
        self.move_item(active, after);
        if let Some(index) = self.tab_index(active) {
            self.select_tab(index, window, cx);
        }
        self.save_session();
        cx.notify();
    }

    /// Moves tab `id`'s tab bar item (all its panes) to just before tab
    /// `before`, or to the end, keeping the active tab active.
    fn move_item(&mut self, id: u64, before: Option<u64>) {
        let mut ids: Vec<u64> = match self.group_of(id) {
            Some(group) => self.groups[group].layout.panes(),
            None => vec![id],
        };
        ids.sort_by_key(|&id| self.tab_index(id));
        if before.is_some_and(|before| ids.contains(&before)) {
            return;
        }
        let active = self.tabs[self.active_tab].id;
        let mut moved = Vec::new();
        for id in &ids {
            if let Some(index) = self.tab_index(*id) {
                moved.push(self.tabs.remove(index));
            }
        }
        let at = before
            .and_then(|before| self.tab_index(before))
            .unwrap_or(self.tabs.len());
        for (offset, tab) in moved.into_iter().enumerate() {
            self.tabs.insert(at + offset, tab);
        }
        self.active_tab = self.tab_index(active).unwrap_or(0);
        self.tab_scroll
            .scroll_to_item(self.bar_position(self.active_tab));
    }

    fn handle_list_request(
        &mut self,
        list: &Entity<FileList>,
        request: &file_list::Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use file_list::Request;
        match request {
            Request::Open(paths) => self.open_paths(paths, window, cx),
            Request::ExtractionFinished => self.play(ui::Sound::Move),
            Request::QuickLook(paths) => quick_look::toggle(
                paths.iter().take(quick_look::LIMIT).cloned().collect(),
                cx.foreground_executor(),
            ),
            Request::Trash(paths) => self.trash(paths.clone(), window, cx),
            Request::CopyPath(paths) => self.copy_paths(paths, cx),
            Request::NewFolder => self.create_item(list, file_ops::NewItem::Folder, window, cx),
            Request::Rename { from, name } => self.rename(from, name, window, cx),
            Request::Drop { paths, into } => {
                let tab = self.tabs.iter().find(|tab| tab.list == *list);
                let into = match (into, tab) {
                    (Some(folder), _) => Some(folder.clone()),
                    // Search results are not a folder to drop into.
                    (None, Some(tab)) if tab.query.trim().is_empty() => Some(tab.location.clone()),
                    _ => None,
                };
                match into {
                    Some(folder) => self.drop_files(paths.clone(), folder, cx),
                    None => ui::beep(),
                }
            }
            Request::DragEnded(paths) => {
                // Another app may have moved them; it finishes just after the
                // drop, so look again a moment later.
                let folders: Vec<PathBuf> = paths
                    .iter()
                    .filter_map(|path| path.parent().map(Path::to_path_buf))
                    .collect();
                let worker = cx.background_executor().clone();
                cx.spawn(async move |this, cx| {
                    worker.timer(Duration::from_millis(400)).await;
                    let _ = this.update(cx, |this, cx| this.refresh_folders(&folders, cx));
                })
                .detach();
            }
            Request::ContextMenu { position, paths } => {
                let menu = ContextMenu::new(
                    *position,
                    paths.clone(),
                    paths.len() == 1 && list.read(cx).package(&paths[0]),
                    !system::pasted_files().is_empty(),
                    self.current_folder().is_some(),
                    None,
                );
                self.show_context_menu(menu, window, cx);
            }
        }
    }

    fn run_file_action(&mut self, action: FileAction, window: &mut Window, cx: &mut Context<Self>) {
        if action.expands() {
            self.open_context_submenu(action, true, cx);
            return;
        }
        let Some(menu) = self.take_context_menu(window, cx) else {
            return;
        };
        self.focus_list(window, cx);
        let list = self.tabs[self.active_tab].list.clone();
        // Blank space acts on the folder being shown.
        let targets = if menu.paths.is_empty() {
            vec![self.tabs[self.active_tab].location.clone()]
        } else {
            menu.paths.clone()
        };
        match action {
            // A Recent item opens as a click on it does.
            FileAction::Open if menu.sidebar.is_some() => {
                if let Some(path) = menu.paths.first() {
                    self.open_recent(path.clone(), window, cx);
                }
            }
            FileAction::Open => self.open_paths(&menu.paths, window, cx),
            FileAction::ShowPackageContents => {
                if let Some(path) = menu.paths.first() {
                    self.navigate(path.clone(), window, cx);
                }
            }
            FileAction::OpenInNewTab => {
                if let Some(path) = menu.paths.first() {
                    self.open_tab(path.clone(), window, cx);
                }
            }
            FileAction::Eject => {
                if let Some(path) = menu.paths.first() {
                    self.eject(path.clone(), window, cx);
                }
            }
            FileAction::RemoveFromRecent => {
                self.recent.retain(|(path, _)| !menu.paths.contains(path));
                self.save_session();
            }
            FileAction::QuickLook => quick_look::toggle(
                menu.paths.into_iter().take(quick_look::LIMIT).collect(),
                cx.foreground_executor(),
            ),
            FileAction::Rename => {
                if let Some(path) = menu.paths.first() {
                    list.update(cx, |list, cx| list.begin_rename(path, window, cx));
                }
            }
            FileAction::Duplicate => self.duplicate(menu.paths, cx),
            FileAction::GetInfo => self.show_file_info(menu.paths, menu.package, window, cx),
            FileAction::Compress => self.create_file_outputs(
                action.label(),
                menu.paths,
                window,
                cx,
                |paths, created| file_ops::compress(paths).map(|archive| created.push(archive)),
            ),
            FileAction::MakeAlias => self.create_file_outputs(
                action.label(),
                menu.paths,
                window,
                cx,
                |paths, created| {
                    paths.iter().try_for_each(|path| {
                        file_ops::make_alias(path).map(|alias| created.push(alias))
                    })
                },
            ),
            FileAction::OpenWith
            | FileAction::Convert
            | FileAction::Share
            | FileAction::Tags
            | FileAction::QuickActions
            | FileAction::Services => unreachable!("expanded above"),
            FileAction::Copy => system::copy_files(&menu.paths),
            FileAction::CopyPath => self.copy_paths(&targets, cx),
            FileAction::Paste => self.paste(file_ops::Transfer::Copy, cx),
            FileAction::ShowEnclosingFolder => {
                if let Some(parent) = targets.first().and_then(|p| p.parent())
                    && !self.ejecting.iter().any(|v| parent.starts_with(v))
                {
                    self.navigate(parent.to_owned(), window, cx);
                    let tab = &mut self.tabs[self.active_tab];
                    tab.list
                        .update(cx, |list, cx| list.reveal_paths(&targets, cx));
                    tab.reveal = targets;
                }
            }
            FileAction::ShowInFinder => system::show_in_finder(&targets),
            FileAction::Trash => self.trash(menu.paths, window, cx),
            FileAction::NewFolder => self.create_item(&list, file_ops::NewItem::Folder, window, cx),
            FileAction::NewFile => self.create_item(&list, file_ops::NewItem::File, window, cx),
        }
        cx.notify();
    }

    fn show_file_info(
        &self,
        paths: Vec<PathBuf>,
        package: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let info = worker
                .spawn(async move { file_info(&paths, package) })
                .await;
            let _ = this.update_in(cx, |_, window, cx| match info {
                Ok(detail) => {
                    drop(window.prompt(PromptLevel::Info, "Get Info", Some(&detail), &["OK"], cx))
                }
                Err(error) => show_file_action_error("Get Info", &error, window, cx),
            });
        })
        .detach();
    }

    /// Runs `create` off the UI thread on `paths`, then shows the items it
    /// added to its list, even if it failed partway, and records them for undo.
    pub(crate) fn create_file_outputs(
        &mut self,
        title: &'static str,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
        create: impl FnOnce(&[PathBuf], &mut Vec<PathBuf>) -> anyhow::Result<()> + Send + 'static,
    ) {
        let Some(writes) = self.begin_write(
            paths
                .iter()
                .filter_map(|path| path.parent().map(Path::to_owned)),
            window,
            cx,
        ) else {
            return;
        };
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let (folders, change, error) = worker
                .spawn(async move {
                    let mut created = Vec::new();
                    let error = create(&paths, &mut created).err();
                    let folders: Vec<_> = created
                        .iter()
                        .filter_map(|path| path.parent().map(Path::to_path_buf))
                        .collect();
                    let change =
                        undo::Change::new(created.into_iter().map(undo::Step::Placed).collect());
                    (folders, change, error)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.end_write(writes);
                this.undo.record(change);
                this.refresh_folders(&folders, cx);
                if let Some(error) = error {
                    show_file_action_error(title, &error, window, cx);
                }
            });
        })
        .detach();
    }

    /// Runs `action` from its shortcut if the open menu offers it.
    fn run_shortcut(&mut self, action: FileAction, window: &mut Window, cx: &mut Context<Self>) {
        let offered = self
            .context_menu
            .as_ref()
            .is_some_and(|menu| menu.items().contains(&Some(action)));
        if offered {
            self.run_file_action(action, window, cx);
        }
    }

    fn take_context_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ContextMenu> {
        let mut menu = self.context_menu.take()?;
        menu.release_share_icons(window, cx);
        Some(menu)
    }

    fn show_context_menu(
        &mut self,
        menu: ContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        drop(self.take_context_menu(window, cx));
        self.context_menu = Some(menu);
        // The menu takes the keyboard until it closes.
        self.focus.focus(window);
        cx.notify();
    }

    fn close_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.take_context_menu(window, cx).is_some() {
            self.focus_list(window, cx);
            cx.notify();
        }
    }

    /// The right-click menu for a sidebar item at `position`.
    fn open_sidebar_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        path: PathBuf,
        place: sidebar::Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = place != sidebar::Place::Recent
            || self
                .recent
                .iter()
                .any(|(p, icon)| *p == path && icon.is_dir);
        let menu = ContextMenu::new(
            position,
            vec![path],
            false,
            false,
            false,
            Some((place, folder)),
        );
        self.show_context_menu(menu, window, cx);
    }

    fn open_with(&mut self, app: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.take_context_menu(window, cx) else {
            return;
        };
        self.focus_list(window, cx);
        self.remember_recent(&menu.paths);
        self.refresh_recent(cx);
        let worker = cx.background_executor().clone();
        cx.spawn(async move |_, _| {
            let result = worker
                .spawn(async move { system::open_with(&app, &menu.paths) })
                .await;
            if let Err(error) = result {
                eprintln!("{error:#}");
            }
        })
        .detach();
        cx.notify();
    }

    fn copy_paths(&self, paths: &[PathBuf], cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(file_ops::path_text(paths)));
    }

    /// The active list's selection, for keyboard commands.
    fn selection(&self, cx: &App) -> Vec<PathBuf> {
        self.tabs[self.active_tab]
            .list
            .read(cx)
            .selected_paths(usize::MAX)
    }

    /// The folder new items go into, or `None` while showing search results.
    fn current_folder(&self) -> Option<PathBuf> {
        let tab = &self.tabs[self.active_tab];
        (tab.query.trim().is_empty() && !self.ejecting.iter().any(|v| tab.location.starts_with(v)))
            .then(|| tab.location.clone())
    }

    /// Moves `paths` to the Trash. Their rows disappear at once; listings and
    /// searches that showed them refresh once macOS is done.
    fn trash(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        // Rows stay selectable until macOS confirms the move. Don't submit
        // the same file again while a slow disk is handling the first request.
        if paths.iter().any(|path| self.trashing.contains(path)) {
            drop(window.prompt(
                PromptLevel::Warning,
                "Move to Trash in Progress",
                Some("One or more selected items are already being moved to the Trash."),
                &["OK"],
                cx,
            ));
            return;
        }
        let Some(writes) = self.begin_write(
            paths.iter().filter_map(|p| p.parent().map(Path::to_owned)),
            window,
            cx,
        ) else {
            return;
        };
        self.trashing.extend(paths.iter().cloned());
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let (paths, removed, change, error) = worker
                .spawn(async move {
                    let (trashed, error) = file_ops::trash(&paths);
                    let removed: HashSet<_> =
                        trashed.iter().map(|item| item.original.clone()).collect();
                    (paths, removed, undo::Change::trashed(trashed), error)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                for path in paths {
                    this.trashing.remove(&path);
                }
                let folders: Vec<_> = writes.iter().cloned().collect();
                this.end_write(writes);
                if !removed.is_empty() {
                    for tab in &this.tabs {
                        tab.list
                            .update(cx, |list, cx| list.remove_paths(&removed, cx));
                    }
                    this.play(ui::Sound::Trash);
                    this.undo.record(change);
                    this.refresh_folders(&folders, cx);
                }
                if let Some(error) = error {
                    show_file_action_error("Couldn’t Move to Trash", &error, window, cx);
                }
            });
        })
        .detach();
    }

    /// The Trash the sidebar opens.
    fn trash_folder(&self) -> PathBuf {
        self.home.join(".Trash")
    }

    /// Asks first, then permanently deletes everything in the Trash.
    fn empty_trash(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Permanently delete all items in the Trash?",
            Some("You can’t undo this action."),
            &["Empty Trash", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.delete_trash_contents(window, cx)
            });
        })
        .detach();
    }

    fn delete_trash_contents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let trash = self.trash_folder();
        // An undo or a move may be taking items back out of the Trash.
        if self.reverting || !self.writes.is_empty() || self.transfers.uses_volume(&trash) {
            drop(window.prompt(
                PromptLevel::Warning,
                "Couldn’t Empty Trash",
                Some("Wait for the current file operation to finish, then try again."),
                &["OK"],
                cx,
            ));
            return;
        }
        let Some(writes) = self.begin_write([trash.clone()], window, cx) else {
            return;
        };
        cx.notify();
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let folder = trash.clone();
            let (deleted, error) = worker
                .spawn(async move { file_ops::empty_trash(&folder) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.end_write(writes);
                if !deleted.is_empty() {
                    for tab in &this.tabs {
                        tab.list
                            .update(cx, |list, cx| list.remove_paths(&deleted, cx));
                    }
                    this.play(ui::Sound::EmptyTrash);
                    this.undo.forget_deleted(&deleted);
                }
                // A folder that failed may still have lost some contents.
                this.refresh_folders(&[trash], cx);
                if let Some(error) = error {
                    show_file_action_error("Couldn’t Empty Trash", &error, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn rename(&mut self, from: &Path, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (from, name) = (from.to_owned(), name.to_owned());
        let Some(writes) = self.begin_write([from.clone()], window, cx) else {
            return;
        };
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = worker
                .spawn(async move {
                    let to = file_ops::rename(&from, &name)?;
                    let change = undo::Change::new(vec![undo::Step::Moved {
                        from: from.clone(),
                        to: to.clone(),
                    }]);
                    let entry = FileEntry::read(to);
                    anyhow::Ok((from, entry, change))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.end_write(writes);
                match result {
                    Ok((from, entry, change)) => {
                        for tab in &this.tabs {
                            tab.list
                                .update(cx, |list, cx| list.apply_rename(&from, &entry, cx));
                        }
                        this.retarget(&from, &entry.path, cx);
                        this.undo.record(change);
                        if let Some(folder) = from.parent() {
                            this.refresh_folders(&[folder.to_owned()], cx);
                        }
                    }
                    Err(error) => {
                        show_file_action_error("Couldn’t Rename Item", &error, window, cx)
                    }
                }
            });
        })
        .detach();
    }

    /// Points tabs, their history, and recent items inside `from` at `to`
    /// after a folder was renamed or moved.
    fn retarget(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        let mut changed = Vec::new();
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if let Ok(rest) = tab.location.strip_prefix(from) {
                let location = to.join(rest);
                tab.remember_position(cx);
                tab.location = location;
                changed.push(index);
            }
            tab.history.rename(from, to);
        }
        for index in changed {
            self.refresh_tab(index, cx);
        }
        for (path, icon) in &mut self.recent {
            if let Ok(rest) = path.strip_prefix(from) {
                *path = to.join(rest);
                *icon = native_icons::FileIcon::classify(path, None);
            }
        }
    }

    /// Creates an item in the list's folder and starts renaming it.
    fn create_item(
        &mut self,
        list: &Entity<FileList>,
        item: file_ops::NewItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.list == *list && tab.query.trim().is_empty())
        else {
            ui::beep();
            return;
        };
        let folder = tab.location.clone();
        let id = tab.id;
        let Some(writes) = self.begin_write([folder.clone()], window, cx) else {
            return;
        };
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = worker
                .spawn(async move {
                    let path = item.create(&folder)?;
                    let change = undo::Change::new(vec![undo::Step::Placed(path.clone())]);
                    let entry = FileEntry::read(path);
                    anyhow::Ok((folder, entry, change))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.end_write(writes);
                match result {
                    Ok((folder, entry, change)) => {
                        let tab = &this.tabs[this.active_tab];
                        if tab.id == id && tab.location == folder && tab.query.trim().is_empty() {
                            tab.list
                                .update(cx, |list, cx| list.insert_and_rename(entry, window, cx));
                        }
                        this.undo.record(change);
                        this.refresh_folders(&[folder], cx);
                    }
                    Err(error) => {
                        show_file_action_error("Couldn’t Create Item", &error, window, cx)
                    }
                }
            });
        })
        .detach();
    }

    /// Moves or copies dropped files into `folder`, as Finder would: a move on
    /// the same volume, a copy across volumes or with Option held.
    fn drop_files(&mut self, paths: Vec<PathBuf>, folder: PathBuf, cx: &mut Context<Self>) {
        let mode = if drag_out::option_held() {
            file_ops::Transfer::Copy
        } else {
            file_ops::Transfer::Drop
        };
        self.transfer(vec![(paths, folder)], mode, cx);
    }

    /// Pastes the clipboard's files into the current folder: copies with ⌘V,
    /// moves with ⌥⌘V.
    fn paste(&mut self, mode: file_ops::Transfer, cx: &mut Context<Self>) {
        let files = system::pasted_files();
        match self.current_folder() {
            Some(folder) if !files.is_empty() => self.transfer(vec![(files, folder)], mode, cx),
            _ => ui::beep(),
        }
    }

    /// Copies each item into its own folder as "name copy".
    fn duplicate(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut jobs: Vec<(Vec<PathBuf>, PathBuf)> = Vec::new();
        for path in paths {
            let Some(parent) = path.parent().map(Path::to_path_buf) else {
                continue;
            };
            match jobs.iter_mut().find(|(_, folder)| *folder == parent) {
                Some((group, _)) => group.push(path),
                None => jobs.push((vec![path], parent)),
            }
        }
        if jobs.is_empty() {
            ui::beep();
            return;
        }
        self.transfer(jobs, file_ops::Transfer::Copy, cx);
    }

    /// Moves or copies each group of paths into its folder off the UI thread,
    /// then records one undoable change, plays the move sound if anything
    /// moved, and refreshes the affected folders.
    fn transfer(
        &mut self,
        jobs: Vec<(Vec<PathBuf>, PathBuf)>,
        mode: file_ops::Transfer,
        cx: &mut Context<Self>,
    ) {
        let items: Vec<_> = jobs
            .into_iter()
            .flat_map(|(paths, folder)| {
                paths
                    .into_iter()
                    .map(move |path| Arc::new(transfers::Item::new(path, folder.clone(), mode)))
            })
            .collect();
        self.start_transfers(items, cx);
    }

    fn retry_failed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ejecting.is_empty() {
            drop(window.prompt(
                PromptLevel::Warning,
                "Disk Is Being Ejected",
                Some("Wait for the disk to finish ejecting before trying again."),
                &["OK"],
                cx,
            ));
            return;
        }
        let items = self.transfers.take_failed();
        self.start_transfers(items, cx);
    }

    fn start_transfers(&mut self, items: Vec<Arc<transfers::Item>>, cx: &mut Context<Self>) {
        if items.is_empty() {
            return;
        }
        if self.ejecting.iter().any(|volume| {
            items
                .iter()
                .any(|item| item.source.starts_with(volume) || item.folder.starts_with(volume))
        }) {
            ui::beep();
            return;
        }
        let batch = self.transfers.start(items.clone());
        cx.notify();
        let worker = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let mut task = worker.spawn(async move {
                let mut changed = HashSet::new();
                for item in &items {
                    if let Some(parent) = item.source.parent() {
                        changed.insert(parent.to_owned());
                    }
                    changed.insert(item.folder.clone());
                }
                (
                    transfers::run(items).await,
                    changed.into_iter().collect::<Vec<_>>(),
                )
            });
            let (change, changed) = loop {
                use futures::future::{Either, select};

                match select(task, worker.timer(Duration::from_millis(100))).await {
                    Either::Left((result, _)) => break result,
                    Either::Right(((), pending)) => {
                        task = pending;
                        let _ = this.update(cx, |this, cx| {
                            if this.transfers.visible() {
                                cx.notify();
                            }
                        });
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.transfers.finish(batch);
                // Nothing moved, such as a drop where the items already are,
                // stays silent.
                if let Some(change) = &change {
                    this.play(ui::Sound::Move);
                    for step in change.steps() {
                        if let undo::Step::Moved { from, to } = step {
                            this.retarget(from, to, cx);
                        }
                    }
                }
                this.undo.record(change);
                this.refresh_folders(&changed, cx);
                cx.notify();
            });
            worker.timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                this.transfers.expire(batch);
                cx.notify();
            });
        })
        .detach();
    }

    /// Undoes (or redoes) the latest file change off the UI thread. One runs
    /// at a time. An empty history uses the standard unavailable-action beep.
    fn revert(&mut self, undo: bool, window: &mut Window, cx: &mut Context<Self>) {
        let title = if undo {
            "Couldn’t Undo"
        } else {
            "Couldn’t Redo"
        };
        if self.reverting || !self.ejecting.is_empty() || !self.writes.is_empty() {
            drop(window.prompt(
                PromptLevel::Warning,
                title,
                Some("Wait for the current file operation to finish, then try again."),
                &["OK"],
                cx,
            ));
            return;
        }
        let change = if undo {
            self.undo.take_undo()
        } else {
            self.undo.take_redo()
        };
        let Some(change) = change else {
            ui::beep();
            return;
        };
        self.reverting = true;
        let mut folders = change.folders();
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let (inverse, error) = worker.spawn(async move { change.revert() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.reverting = false;
                if let Some(inverse) = &inverse {
                    folders.extend(inverse.folders());
                    let mut trashed = false;
                    for step in inverse.steps() {
                        match step {
                            // The item now at `to` came from `from`.
                            undo::Step::Moved { from, to } => this.retarget(from, to, cx),
                            undo::Step::Trashed(_) => trashed = true,
                            undo::Step::Placed(_) => {}
                        }
                    }
                    this.play(if trashed {
                        ui::Sound::Trash
                    } else {
                        ui::Sound::Move
                    });
                }
                if undo {
                    this.undo.undone(inverse);
                } else {
                    this.undo.redone(inverse);
                }
                if let Some(error) = error {
                    show_file_action_error(title, &error, window, cx);
                }
                this.refresh_folders(&folders, cx);
            });
        })
        .detach();
    }

    fn suspend_volume(&mut self, volume: &Path, cx: &mut Context<Self>) {
        self.opening = None;
        self.menu_recent
            .retain(|entry| !entry.path.starts_with(volume));
        self.reads.retain(|path, _| !path.starts_with(volume));
        self.folder_builds
            .retain(|path, _| !path.starts_with(volume));
        self.folder_indexes
            .retain(|path, _| !path.starts_with(volume));
        self.folders.forget_volume(volume);
        if path_completion::folder(&self.path_query, &self.home)
            .is_some_and(|folder| folder.starts_with(volume))
        {
            self.clear_path_completions(cx);
        }
        self.context_menu
            .take_if(|menu| menu.paths.iter().any(|p| p.starts_with(volume)));
        for tab in &mut self.tabs {
            if tab.location.starts_with(volume) {
                tab.remember_position(cx);
                tab.search_job = None;
                tab.live = LiveRefresh::default();
                tab.reveal.clear();
                tab.list.update(cx, |list, cx| list.start_loading(cx));
            }
        }
        quick_look::close_volume(volume, cx.foreground_executor());
        native_icons::forget_volume(volume, cx);
    }

    fn disconnected(&mut self, volume: &Path, cx: &mut Context<Self>) {
        if volume == Path::new("/") || !volume.is_absolute() {
            return;
        }
        self.ejecting.remove(volume);
        self.volumes.retain(|(v, _)| v.path != volume);
        self.transfers.disconnected(volume);
        self.suspend_volume(volume, cx);
        self.undo.forget_volume(volume);
        self.recent.retain(|(path, _)| !path.starts_with(volume));
        let mut moved = Vec::new();
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            tab.history.forget_subtree(volume);
            if tab.location.starts_with(volume) {
                tab.history.take_position();
                tab.location = self.home.join("Desktop");
                tab.query.clear();
                moved.push(index);
            }
        }
        if moved.contains(&self.active_tab) {
            self.sync_search(cx);
        }
        for index in moved {
            self.refresh_tab(index, cx);
        }
        self.sync_watched();
        cx.notify();
    }

    fn eject(&mut self, volume: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.ejecting.contains(&volume)
            || !self
                .volumes
                .iter()
                .any(|(v, _)| v.path == volume && v.ejectable)
        {
            return;
        }
        if self.transfers.uses_volume(&volume)
            || self.reverting
            || self.writes.keys().any(|path| path.starts_with(&volume))
        {
            drop(window.prompt(
                PromptLevel::Warning,
                "Disk in Use",
                Some("Wait for file operations to finish before ejecting this disk."),
                &["OK"],
                cx,
            ));
            return;
        }
        self.ejecting.insert(volume.clone());
        self.suspend_volume(&volume, cx);
        self.sync_watched();
        cx.notify();
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let path = volume.clone();
            let result = worker.spawn(async move { system::eject(&path) }).await;
            let prompt = this.update_in(cx, |this, window, cx| {
                // The unmount notification may have already cleaned up.
                if !this.ejecting.remove(&volume) {
                    return None;
                }
                this.refresh_volumes(cx);
                match result {
                    Ok(()) => {
                        this.disconnected(&volume, cx);
                        None
                    }
                    Err(error) => {
                        this.sync_watched();
                        for index in 0..this.tabs.len() {
                            if this.tabs[index].location.starts_with(&volume) {
                                this.refresh_tab(index, cx);
                            }
                        }
                        cx.notify();
                        Some(window.prompt(
                            PromptLevel::Warning,
                            "Couldn’t Eject Disk",
                            Some(&error.to_string()),
                            &["Retry", "Cancel"],
                            cx,
                        ))
                    }
                }
            });
            if let Ok(Some(prompt)) = prompt
                && prompt.await == Ok(0)
            {
                let _ = this.update_in(cx, |this, window, cx| this.eject(volume, window, cx));
            }
        })
        .detach();
    }

    /// Re-reads `folders` and refreshes, in place, the tabs listing them.
    /// Searches of indexed folders already show the change and refresh when
    /// the index sees it; an on-the-spot folder index is not watched, so a
    /// change inside it rebuilds it.
    fn refresh_folders(&mut self, folders: &[PathBuf], cx: &mut Context<Self>) {
        for folder in folders {
            // A read started before the write could put removed rows back.
            self.reads.remove(folder);
            self.folders.remove(folder);
        }
        let stale = |root: &Path| folders.iter().any(|folder| folder.starts_with(root));
        self.folder_indexes.retain(|path, _| !stale(path));
        self.folder_builds.retain(|path, _| !stale(path));
        for tab in 0..self.tabs.len() {
            let current = &self.tabs[tab];
            let searching = !current.query.trim().is_empty();
            if (!searching && folders.contains(&current.location))
                || (searching && stale(&current.location) && !self.index.covers(&current.location))
            {
                self.refresh_tab_inner(tab, true, cx);
            }
        }
    }

    /// Tag changes affect folder listings and any search that shows the files.
    fn refresh_tagged_items(&mut self, changed: &[PathBuf], cx: &mut Context<Self>) {
        let folders: std::collections::HashSet<_> =
            changed.iter().filter_map(|path| path.parent()).collect();
        for folder in &folders {
            self.folders.remove(folder);
        }
        let paths = changed.iter().map(PathBuf::as_path).collect();
        for index in 0..self.tabs.len() {
            let tab = &self.tabs[index];
            let affected = if tab.query.trim().is_empty() {
                folders.contains(tab.location.as_path())
            } else {
                tab.loading || tab.list.read(cx).contains_paths(&paths)
            };
            if affected {
                self.refresh_tab_inner(index, true, cx);
            }
        }
    }

    /// Keyboard focus belongs to the active file list so its shortcuts work.
    fn focus_list(&self, window: &mut Window, cx: &App) {
        self.tabs[self.active_tab].list.read(cx).focus(window);
    }

    /// Goes to `location` in the active tab, recording it in the tab's history.
    fn navigate(&mut self, location: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.ejecting.iter().any(|v| location.starts_with(v)) {
            return;
        }
        let tab = &mut self.tabs[self.active_tab];
        tab.remember_position(cx);
        tab.history.visit(&mut tab.location, location);
        self.show_location(window, cx);
    }

    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active_tab];
        if !tab.history.can_go_back() {
            return;
        }
        tab.remember_position(cx);
        if tab.history.go_back(&mut tab.location) {
            self.show_location(window, cx);
        }
    }

    fn go_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active_tab];
        if !tab.history.can_go_forward() {
            return;
        }
        tab.remember_position(cx);
        if tab.history.go_forward(&mut tab.location) {
            self.show_location(window, cx);
        }
    }

    /// ⌘←: back through history, or up to the parent, per the setting.
    fn go_left(&mut self, _: &GoLeft, window: &mut Window, cx: &mut Context<Self>) {
        match self.settings.arrow_keys {
            storage::ArrowKeys::History => self.go_back(&GoBack, window, cx),
            storage::ArrowKeys::FolderPath => self.go_up(&GoUp, window, cx),
        }
    }

    /// ⌘→: forward through history, or back down the folder path the tab
    /// came up, per the setting. With nowhere to go it plays the alert.
    fn go_right(&mut self, _: &GoRight, window: &mut Window, cx: &mut Context<Self>) {
        match self.settings.arrow_keys {
            storage::ArrowKeys::History => self.go_forward(&GoForward, window, cx),
            storage::ArrowKeys::FolderPath => {
                let tab = &self.tabs[self.active_tab];
                match tab.history.deeper(&tab.location).into_iter().next() {
                    Some(folder) => self.navigate(folder, window, cx),
                    None => ui::beep(),
                }
            }
        }
    }

    fn set_arrow_keys(&mut self, arrow_keys: storage::ArrowKeys, cx: &mut Context<Self>) {
        self.settings.arrow_keys = arrow_keys;
        if let Err(error) = storage::save(&self.settings_path, &self.settings) {
            eprintln!("Could not save settings: {error:#}");
        }
        cx.notify();
    }

    /// Shows every tab's folder as rows or tiles, and remembers the choice.
    fn set_view(&mut self, view: storage::View, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_menu(cx);
        self.settings.view = view;
        if let Err(error) = storage::save(&self.settings_path, &self.settings) {
            eprintln!("Could not save settings: {error:#}");
        }
        for tab in &self.tabs {
            tab.list.update(cx, |list, cx| list.set_view(view, cx));
        }
        self.focus_list(window, cx);
        cx.notify();
    }

    fn go_up(&mut self, _: &GoUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = self.tabs[self.active_tab].location.parent() {
            self.navigate(parent.to_path_buf(), window, cx);
        }
    }

    /// Shows the active tab's location, leaving any search.
    fn show_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active_tab];
        tab.list.update(cx, |list, cx| list.end_drag(cx));
        tab.query.clear();
        tab.reveal.clear();
        self.sync_search(cx);
        self.refresh_tab(self.active_tab, cx);
        self.focus_list(window, cx);
        cx.notify();
    }

    /// Browses into the first folder and opens files and packages in their apps.
    fn open_paths(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        self.resolve_open(paths.to_vec(), true, None, window, cx);
    }

    fn open_from_macos(
        &mut self,
        request: file_viewer::Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (paths, reveal) = match request {
            file_viewer::Request::Open(paths) => (paths, false),
            file_viewer::Request::Reveal(mut paths) => {
                // A matching ZIP result is already handled by its originating
                // list. Do not focus a different tab or queue a second selection.
                let mut refresh = HashSet::new();
                paths.retain(|path| {
                    let matched = self.tabs.iter().any(|tab| {
                        path.parent() == Some(&tab.location)
                            && tab
                                .list
                                .update(cx, |list, _| list.consume_extraction_reveal(path))
                    });
                    if matched && let Some(folder) = path.parent() {
                        refresh.insert(folder.to_path_buf());
                    }
                    !matched
                });
                if !refresh.is_empty() {
                    self.refresh_folders(&refresh.into_iter().collect::<Vec<_>>(), cx);
                }
                if paths.is_empty() {
                    return;
                }
                (paths, true)
            }
        };
        let worker = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let (folders, failure) = worker
                .spawn(async move {
                    let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
                    let mut failure = None;
                    for path in paths {
                        let open_folder = if reveal {
                            false
                        } else {
                            match file_list::opens_as_folder(&path) {
                                Ok(folder) => folder,
                                Err(error) => {
                                    failure.get_or_insert(error);
                                    continue;
                                }
                            }
                        };
                        let folder = if open_folder {
                            path.as_path()
                        } else if let Some(parent) = path.parent() {
                            parent
                        } else {
                            continue;
                        };
                        if let Some((_, selection)) =
                            folders.iter_mut().find(|(key, _)| key == folder)
                        {
                            if !open_folder {
                                selection.push(path);
                            }
                        } else {
                            folders.push((
                                folder.to_owned(),
                                (!open_folder).then_some(path).into_iter().collect(),
                            ));
                        }
                    }
                    (folders, failure)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(error) = failure {
                    show_file_action_error("Couldn’t Open Item", &error, window, cx);
                }
                for (index, (folder, selection)) in folders.into_iter().enumerate() {
                    if this.ejecting.iter().any(|v| folder.starts_with(v)) {
                        continue;
                    }
                    let active = &this.tabs[this.active_tab];
                    if index == 0 && active.location == folder && active.query.trim().is_empty() {
                        this.refresh_folders(&[folder], cx);
                        this.focus_list(window, cx);
                    } else if index == 0 {
                        this.navigate(folder, window, cx);
                    } else {
                        this.open_tab(folder, window, cx);
                    }
                    this.tabs[this.active_tab].reveal = selection;
                }
                window.activate_window();
                cx.activate(true);
            });
        })
        .detach();
    }

    // A slow package or symlink lookup must not navigate a different tab
    // after the user moves on. ZIP opens in the current list can overlap.
    fn resolve_open(
        &mut self,
        paths: Vec<PathBuf>,
        remember: bool,
        fallback: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worker = cx.background_executor().clone();
        let active = &self.tabs[self.active_tab];
        let (id, location, query) = (active.id, active.location.clone(), active.query.clone());
        let opening_zips = query.trim().is_empty()
            && fallback.is_none()
            && paths.iter().all(|path| {
                path.parent() == Some(&location)
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            });
        let task = cx.spawn_in(window, async move |this, cx| {
            let (resolved, missing, failure, archives) = worker
                .spawn(async move {
                    let mut missing = Vec::new();
                    let mut resolved = Vec::new();
                    let mut failure = None;
                    let is_missing = |error: &anyhow::Error| {
                        error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    };
                    for mut path in paths {
                        let mut result = file_list::opens_as_folder(&path);
                        if result.as_ref().is_err_and(is_missing)
                            && let Some(other) = &fallback
                        {
                            path = other.clone();
                            result = file_list::opens_as_folder(&path);
                        }
                        match result {
                            Ok(folder) => {
                                let icon = classify(&path);
                                resolved.push((path, folder, icon));
                            }
                            Err(error) => {
                                if is_missing(&error) {
                                    missing.push(path);
                                }
                                failure.get_or_insert(error);
                            }
                        }
                    }
                    let archives = if opening_zips {
                        resolved
                            .iter()
                            .filter_map(|(path, _, _)| extraction::Zip::read(path))
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    };
                    (resolved, missing, failure, archives)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let tab = &this.tabs[this.active_tab];
                if tab.id != id
                    || tab.location != location
                    || tab.query != query
                    || this.ejecting.iter().any(|v| location.starts_with(v))
                {
                    return;
                }
                if !missing.is_empty() {
                    this.recent.retain(|(path, _)| !missing.contains(path));
                    this.save_session();
                }
                if let Some(error) = failure {
                    show_file_action_error("Couldn’t Open Item", &error, window, cx);
                }
                if resolved.is_empty() {
                    cx.notify();
                    return;
                }
                if remember {
                    this.remember_recent(
                        &resolved
                            .iter()
                            .map(|(path, _, _)| path.clone())
                            .collect::<Vec<_>>(),
                    );
                }
                if !archives.is_empty() {
                    this.tabs[this.active_tab].list.update(cx, |list, _| {
                        list.expect_extractions(archives);
                    });
                }
                let mut folder = None;
                for (path, is_folder, icon) in resolved {
                    if let Some(item) = this.recent.iter_mut().find(|(p, _)| *p == path) {
                        item.1 = icon;
                    }
                    if is_folder {
                        folder.get_or_insert(path);
                    } else {
                        cx.open_with_system(&path);
                    }
                }
                if let Some(folder) = folder {
                    this.navigate(folder, window, cx);
                }
                cx.notify();
            });
        });
        self.opening = if opening_zips {
            task.detach();
            None
        } else {
            Some(task)
        };
    }

    /// Turns the path bar into a text field holding the current path, all
    /// selected so typing replaces it.
    fn begin_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_menu_open || self.settings_open || self.path_edit.is_some() {
            return;
        }
        let text = path_completion::display(&self.tabs[self.active_tab].location, &self.home);
        let length = text.len();
        self.path_input
            .update(cx, |input, cx| input.edit(text, 0..length, window, cx));
        let focus = self.path_input.read(cx).focus_handle(cx);
        let blur = cx.on_blur(&focus, window, |this, window, cx| {
            this.end_path_edit(window, cx)
        });
        self.path_edit = Some(PathEdit {
            typed: false,
            selected: None,
            _blur: blur,
        });
        cx.notify();
    }

    fn end_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path_edit.take().is_some() {
            if !self.command_menu_open {
                self.clear_path_completions(cx);
            }
            self.focus_list(window, cx);
            cx.notify();
        }
    }

    /// Completions for the typed path, as in ⌘K.
    fn path_suggestions(&self, cx: &App) -> Vec<path_completion::Completion> {
        if !self.path_edit.as_ref().is_some_and(|edit| edit.typed) {
            return Vec::new();
        }
        let query = self.path_input.read(cx).text();
        self.matches_for(query)
    }

    fn matches_for(&self, query: &str) -> Vec<path_completion::Completion> {
        if self.path_query == query {
            self.path_matches.clone()
        } else {
            Vec::new()
        }
    }

    /// Enter: the highlighted suggestion, else the typed path if it exists,
    /// else the first suggestion. Folders open in the tab, files in their app.
    fn commit_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path_input.read(cx).composing() {
            return;
        }
        let suggestions = self.path_suggestions(cx);
        let selected = self.path_edit.as_ref().and_then(|edit| edit.selected);
        let typed = path_completion::resolve(self.path_input.read(cx).text(), &self.home);
        let target = match selected {
            Some(index) => suggestions.get(index).map(|item| item.path.clone()),
            None => typed.or_else(|| suggestions.first().map(|item| item.path.clone())),
        };
        let Some(target) = target else {
            ui::beep();
            return;
        };
        self.end_path_edit(window, cx);
        let fallback = if selected.is_none() {
            suggestions.first().map(|item| item.path.clone())
        } else {
            None
        };
        self.resolve_open(vec![target], true, fallback, window, cx);
    }

    fn move_path_selection(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.path_suggestions(cx).len();
        let Some(edit) = &mut self.path_edit else {
            return;
        };
        if count == 0 {
            return;
        }
        edit.selected = Some(match edit.selected {
            None if step > 0 => 0,
            None => count - 1,
            Some(index) => index.saturating_add_signed(step).min(count - 1),
        });
        cx.notify();
    }

    /// Tab: fills in the highlighted (or first) suggestion and keeps typing.
    fn complete_path_edit(&mut self, cx: &mut Context<Self>) {
        let suggestions = self.path_suggestions(cx);
        let index = self
            .path_edit
            .as_ref()
            .and_then(|edit| edit.selected)
            .unwrap_or(0);
        let Some(item) = suggestions.get(index) else {
            return;
        };
        let query = self.path_input.read(cx).text().to_owned();
        let text = path_completion::completed_text(&query, &self.home, item);
        self.path_input
            .update(cx, |input, cx| input.set_text(text.clone(), cx));
        if let Some(edit) = &mut self.path_edit {
            edit.selected = None;
            edit.typed = true;
        }
        self.read_children_for(&text, cx);
        cx.notify();
    }

    /// The path bar's text field and, once typing, its suggestions below.
    fn path_editor(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let suggestions = self.path_suggestions(cx);
        let selected = self.path_edit.as_ref().and_then(|edit| edit.selected);
        div()
            .id("path-editor")
            .key_context("PathEdit")
            .relative()
            .flex_1()
            .min_w(dp(0.))
            .ml(dp(6.))
            .h(dp(26.))
            .px(dp(8.))
            .flex()
            .items_center()
            .rounded(dp(radius::SM))
            .bg(rgb(0x101010))
            .border_1()
            .border_color(rgb(0x0a84ff))
            .line_height(dp(20.))
            .child(self.path_input.clone())
            .when(!suggestions.is_empty(), |editor| {
                editor.child(gpui::deferred(
                    div()
                        .id("path-suggestions")
                        .absolute()
                        .top(dp(30.))
                        .left(dp(-1.))
                        .right(dp(-1.))
                        .p(dp(4.))
                        .rounded(dp(radius::MD))
                        .bg(rgb(0x222222))
                        .shadow_lg()
                        .occlude()
                        .children(suggestions.into_iter().enumerate().map(|(index, item)| {
                            let path = item.path.clone();
                            div()
                                .id(("path-suggestion", index))
                                .h(dp(row::HEIGHT))
                                .px(dp(8.))
                                .flex()
                                .items_center()
                                .gap(dp(row::GAP))
                                .rounded(dp(radius::SM))
                                .when(selected == Some(index), |row| row.bg(rgb(0x303840)))
                                .hover(|row| row.bg(rgb(0x303840)))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.end_path_edit(window, cx);
                                    this.open_paths(std::slice::from_ref(&path), window, cx);
                                }))
                                .child(native_icons::file_icon(item.icon.clone(), row::ICON))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(dp(0.))
                                        .text_ellipsis()
                                        .child(item.label.clone()),
                                )
                        })),
                ))
            })
    }

    /// The active tab's files, or all of its panes as arranged, each with its
    /// own path bar. Clicking a pane focuses it; dragging a line between panes
    /// resizes them; dragging a tab over a pane offers to add it there, on
    /// the side nearest the pointer.
    fn panes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.tabs[self.active_tab].id;
        let group = self.group_of(active);
        let layout = match group {
            Some(group) => self.groups[group].layout.clone(),
            None => panes::Layout::Pane(active),
        };
        let shown = layout.panes();
        for &id in &self.presented_panes {
            if !shown.contains(&id)
                && let Some(index) = self.tab_index(id)
            {
                self.tabs[index].list.update(cx, |list, cx| {
                    list.hide_motion();
                    cx.notify();
                });
            }
        }
        self.presented_panes = shown;
        if let Some((path, axis)) = self.resizing_split.clone() {
            let browser = cx.entity();
            window.on_mouse_event({
                let browser = browser.clone();
                move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble {
                        return;
                    }
                    browser.update(cx, |this, cx| {
                        let Some(bounds) = this.split_bounds.borrow().get(&path).copied() else {
                            return;
                        };
                        let share = match axis {
                            panes::Axis::Row => {
                                f32::from(event.position.x - bounds.origin.x)
                                    / f32::from(bounds.size.width).max(1.)
                            }
                            panes::Axis::Column => {
                                f32::from(event.position.y - bounds.origin.y)
                                    / f32::from(bounds.size.height).max(1.)
                            }
                        };
                        let active = this.tabs[this.active_tab].id;
                        if let Some(group) = this.group_of(active) {
                            this.groups[group].layout.resize(&path, share);
                            cx.notify();
                        }
                    });
                }
            });
            window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Bubble {
                    browser.update(cx, |this, cx| {
                        this.resizing_split = None;
                        this.save_session();
                        cx.notify();
                    });
                }
            });
        }
        // A dragged tab can join: a tab of one pane, into a tab with room.
        let droppable = cx.active_drag_value::<DraggedTab>().is_some_and(|dragged| {
            !layout.contains(dragged.id)
                && self.group_of(dragged.id).is_none()
                && layout.panes().len() < panes::LIMIT
        });
        let top_right = layout.top_right();
        div()
            .id("panes")
            .flex()
            .flex_1()
            .min_h(dp(0.))
            .min_w(dp(0.))
            .child(self.layout_view(&layout, Vec::new(), top_right, droppable, cx))
    }

    /// One part of the active tab's layout: a pane, or a split of two parts
    /// with the line between them.
    fn layout_view(
        &self,
        layout: &panes::Layout<u64>,
        path: panes::Path,
        top_right: u64,
        droppable: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match layout {
            panes::Layout::Pane(id) => self.pane_view(*id, top_right, droppable, cx),
            panes::Layout::Split {
                axis,
                share,
                first,
                second,
            } => {
                let (axis, share) = (*axis, *share);
                let row = axis == panes::Axis::Row;
                let mut part = |part: &panes::Layout<u64>, in_second: bool| {
                    let mut path = path.clone();
                    path.push(in_second);
                    div()
                        .flex()
                        .min_w(dp(0.))
                        .min_h(dp(0.))
                        .child(self.layout_view(part, path, top_right, droppable, cx))
                };
                let bounds = self.split_bounds.clone();
                let key = path.clone();
                let divider_path = path.clone();
                div()
                    .id((
                        "split",
                        path.iter()
                            .fold(1_u64, |id, &in_second| id * 2 + in_second as u64),
                    ))
                    .relative()
                    .flex()
                    .when(!row, |split| split.flex_col())
                    .flex_1()
                    .min_w(dp(0.))
                    .min_h(dp(0.))
                    .child(
                        gpui::canvas(
                            move |area, _, _| {
                                bounds.borrow_mut().insert(key.clone(), area);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        part(first, false)
                            .flex_shrink_0()
                            .border_color(rgb(0x262626))
                            .map(|part| {
                                if row {
                                    part.w(gpui::relative(share)).border_r_1()
                                } else {
                                    part.h(gpui::relative(share)).border_b_1()
                                }
                            }),
                    )
                    .child(part(second, true).flex_1())
                    // Over the parts, so its grab area reaches into both.
                    .child(
                        div()
                            .id("divider")
                            .absolute()
                            .map(|divider| {
                                if row {
                                    divider
                                        .top_0()
                                        .bottom_0()
                                        .left(gpui::relative(share))
                                        .ml(dp(-4.))
                                        .w(dp(8.))
                                        .cursor(gpui::CursorStyle::ResizeLeftRight)
                                } else {
                                    divider
                                        .left_0()
                                        .right_0()
                                        .top(gpui::relative(share))
                                        .mt(dp(-4.))
                                        .h(dp(8.))
                                        .cursor(gpui::CursorStyle::ResizeUpDown)
                                }
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.resizing_split = Some((divider_path.clone(), axis));
                                    cx.notify();
                                }),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    /// One pane: its path bar and files, focused by any click in it. While a
    /// tab that can join is dragged over it, the half nearest the pointer
    /// lights up where the tab would go.
    fn pane_view(
        &self,
        id: u64,
        top_right: u64,
        droppable: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(index) = self.tab_index(id) else {
            return div().into_any_element();
        };
        let target = self.drop_target.filter(|(pane, _)| *pane == id);
        div()
            .id(("pane", id))
            .relative()
            .flex_1()
            .min_w(dp(0.))
            .min_h(dp(0.))
            .flex()
            .flex_col()
            // Focus first, so the click then acts in this pane.
            .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                if this.active_tab != index {
                    this.select_tab(index, window, cx);
                }
            }))
            .child(self.path_bar(index, id == top_right, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(dp(0.))
                    .child(self.tabs[index].list.clone()),
            )
            .when(droppable, |pane| {
                pane.child(
                    div()
                        .id("pane-drop")
                        .absolute()
                        .inset_0()
                        .on_drag_move::<DraggedTab>(cx.listener(
                            move |this, event: &gpui::DragMoveEvent<DraggedTab>, _, cx| {
                                let bounds = event.bounds;
                                let position = event.event.position;
                                let next = if bounds.contains(&position) {
                                    let x = f32::from(position.x - bounds.origin.x)
                                        / f32::from(bounds.size.width).max(1.);
                                    let y = f32::from(position.y - bounds.origin.y)
                                        / f32::from(bounds.size.height).max(1.);
                                    Some((id, panes::Side::nearest(x, y)))
                                } else if this.drop_target.is_some_and(|(pane, _)| pane == id) {
                                    None
                                } else {
                                    this.drop_target
                                };
                                if this.drop_target != next {
                                    this.drop_target = next;
                                    cx.notify();
                                }
                            },
                        ))
                        .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                            let side = this
                                .drop_target
                                .take()
                                .filter(|(pane, _)| *pane == id)
                                .map_or(panes::Side::Right, |(_, side)| side);
                            this.join(id, dragged.id, side, window, cx);
                        }))
                        .when_some(target, |zone, (_, side)| {
                            let half = div()
                                .absolute()
                                .rounded(dp(radius::MD))
                                .bg(gpui::rgba(0x0a84ff2e))
                                .border_2()
                                .border_color(rgb(0x0a84ff));
                            zone.child(match side {
                                panes::Side::Left => {
                                    half.top_0().bottom_0().left_0().w(gpui::relative(0.5))
                                }
                                panes::Side::Right => {
                                    half.top_0().bottom_0().right_0().w(gpui::relative(0.5))
                                }
                                panes::Side::Top => {
                                    half.left_0().right_0().top_0().h(gpui::relative(0.5))
                                }
                                panes::Side::Bottom => {
                                    half.left_0().right_0().bottom_0().h(gpui::relative(0.5))
                                }
                            })
                        }),
                )
            })
            .into_any_element()
    }

    /// `tab_index`'s path bar. `controls` adds the view and split buttons, on
    /// the rightmost pane only.
    fn path_bar(
        &self,
        tab_index: usize,
        controls: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tab = &self.tabs[tab_index];
        // Beside a split pane, the focused one's folder reads brighter.
        let focused = tab_index == self.active_tab;
        let mut segments = path_segments(&tab.location, &self.home);
        let last = segments.len().saturating_sub(1);
        // With the arrows following the folder path, the folders ⌘→ returns
        // to show after the current one, dimmed.
        if self.settings.arrow_keys == storage::ArrowKeys::FolderPath {
            segments.extend(tab.history.deeper(&tab.location).into_iter().map(|path| {
                let label = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (label, path)
            }));
        }
        let editing = focused && self.path_edit.is_some();
        div()
            .id("path-bar")
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(dp(chrome::PATH_BAR))
            // Clicking the bar outside its segments types a path instead.
            .when(!editing, |bar| {
                bar.cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx)))
            })
            // The back chevron's glyph starts on the file icons' column, and
            // the last button's ends on the Size column's right edge.
            .pl(dp(12.))
            .pr(dp(16.))
            .gap(dp(2.))
            .bg(rgb(0x181818))
            .border_b_1()
            .border_color(rgb(0x262626))
            .child(history_button(
                "go-back",
                "chevron.left",
                tab.history.can_go_back(),
                || Box::new(GoBack),
            ))
            .child(history_button(
                "go-forward",
                "chevron.right",
                tab.history.can_go_forward(),
                || Box::new(GoForward),
            ))
            .when(editing, |bar| bar.child(self.path_editor(cx)))
            .when(!editing, |bar| {
                bar.child(breadcrumb::Breadcrumb::new(
                    segments,
                    last,
                    focused,
                    tab.id,
                    cx.weak_entity(),
                ))
            })
            .when(tab.location == self.trash_folder(), |bar| {
                bar.child(self.empty_trash_button(tab_index, cx))
            })
            .when(controls, |bar| bar.child(self.view_toggle(cx)))
            .child(self.pane_controls(tab_index, cx))
    }

    /// In the path bar of a pane showing the Trash.
    fn empty_trash_button(&self, tab_index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[tab_index];
        let enabled = !tab.list.read(cx).is_empty() && !self.writes.contains_key(&tab.location);
        div()
            .id("empty-trash")
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(dp(24.))
            .px(dp(8.))
            .ml(dp(8.))
            .rounded(dp(radius::SM))
            .bg(rgb(0x303030))
            .text_size(dp(text_size::DETAIL))
            .child("Empty Trash")
            // Even dimmed, a click here is not one on the path bar.
            .cursor_default()
            .when(!enabled, |button| {
                button
                    .opacity(0.35)
                    .on_click(|_, _, cx| cx.stop_propagation())
            })
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(rgb(0x424242)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.empty_trash(window, cx);
                    }))
            })
    }

    /// Rows or tiles, at the right end of the top right pane's path bar.
    fn view_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = |view: storage::View, symbol: &'static str, tip: &'static str| {
            path_bar_button(
                tip,
                native_icons::symbol(symbol, 14.),
                self.settings.view == view,
                true,
            )
            .tooltip(ui::tooltip(tip))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.set_view(view, window, cx);
            }))
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(dp(2.))
            .ml(dp(8.))
            .child(view(storage::View::List, "list.bullet", "View as List"))
            .child(view(
                storage::View::Tiles,
                "rectangle.grid.2x2",
                "View as Tiles",
            ))
            .child(div().w(px(1.)).h(dp(14.)).mx(dp(4.)).bg(rgb(0x333333)))
    }

    /// Every pane's own corner controls: split it right or down, and, in a
    /// tab of several panes, close it.
    fn pane_controls(&self, tab_index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.tabs[tab_index].id;
        let group = self.group_of(id);
        let room = group.is_none_or(|group| self.groups[group].layout.panes().len() < panes::LIMIT);
        let split = |tip: &'static str, symbol: &'static str, side: panes::Side| {
            path_bar_button(tip, native_icons::symbol(symbol, 14.), false, room)
                .tooltip(ui::tooltip(tip))
                .when(room, |button| {
                    button.on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.split_pane(side, window, cx);
                    }))
                })
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(dp(2.))
            .ml(dp(4.))
            .child(split(
                "Split Right",
                "rectangle.split.2x1",
                panes::Side::Right,
            ))
            .child(split(
                "Split Down",
                "rectangle.split.1x2",
                panes::Side::Bottom,
            ))
            .when(group.is_some(), |controls| {
                controls.child(
                    path_bar_button("Close Pane", ui::close_icon(10.), false, true).on_click(
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(tab_index, window, cx);
                        }),
                    ),
                )
            })
    }

    fn open_search(&mut self, _: &OpenSearch, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_menu_open || self.settings_open {
            return;
        }
        if !self.search.is_open() {
            self.search.set(true, Instant::now());
        }
        self.file_search.read(cx).focus_handle(cx).focus(window);
        cx.notify();
    }

    fn close_search(&mut self, _: &CloseSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs[self.active_tab].remember_position(cx);
        self.tabs[self.active_tab].query.clear();
        self.sync_search(cx);
        self.refresh_tab(self.active_tab, cx);
        self.focus_list(window, cx);
        cx.notify();
    }

    /// Collapses to a 32-point icon button; expands into a field when opened.
    fn search_field(&self, amount: f32, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("file-search")
            .key_context("FileSearch")
            .flex_shrink_0()
            .w(dp(SEARCH_CLOSED + (SEARCH_OPEN - SEARCH_CLOSED) * amount))
            .h(dp(32.))
            .flex()
            .items_center()
            .overflow_hidden()
            .rounded(dp(radius::MD))
            .bg(gpui::Hsla::from(rgb(0x222222)).opacity(amount))
            .cursor_pointer()
            .when(!self.search.is_open(), |field| {
                field.hover(|field| field.bg(rgb(0x353535)))
            })
            .on_click(|_, window, cx| {
                cx.stop_propagation();
                window.dispatch_action(Box::new(OpenSearch), cx);
            })
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if this.search.is_open() && this.file_search.read(cx).text().is_empty() {
                    this.close_search(&CloseSearch, window, cx);
                }
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .size(dp(SEARCH_CLOSED))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(native_icons::symbol("magnifyingglass", row::ICON)),
            )
            .when(amount > 0., |field| {
                field
                    .child(
                        div()
                            .flex_1()
                            .min_w(dp(0.))
                            .pr(dp(8.))
                            .opacity(amount)
                            .line_height(dp(20.))
                            .child(self.file_search.clone()),
                    )
                    .child(self.search_scope_toggle(amount))
            })
    }

    /// The search field's scope: the current folder's name, or All for every
    /// indexed folder. Clicking switches between them.
    fn search_scope_toggle(&self, amount: f32) -> impl IntoElement {
        let label: SharedString = match self.settings.search_scope {
            storage::SearchScope::Indexed => "All".into(),
            storage::SearchScope::CurrentFolder => {
                let location = &self.tabs[self.active_tab].location;
                location
                    .file_name()
                    .map_or("Macintosh HD".into(), |name| {
                        name.to_string_lossy().into_owned()
                    })
                    .into()
            }
        };
        div()
            .id("search-scope")
            .flex_shrink_0()
            .max_w(dp(96.))
            .h(dp(22.))
            .mr(dp(5.))
            .px(dp(8.))
            .flex()
            .items_center()
            .rounded(dp(radius::SM))
            .bg(rgb(0x2e2e2e))
            .hover(|pill| pill.bg(rgb(0x383838)))
            .text_size(dp(text_size::DETAIL))
            .text_color(rgb(0xbbbbbb))
            .opacity(amount)
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, window, cx| {
                cx.stop_propagation();
                window.dispatch_action(Box::new(ToggleSearchScope), cx);
            })
            .child(div().min_w(dp(0.)).text_ellipsis().child(label))
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        let location = self.tabs[self.active_tab].location.clone();
        self.open_tab(location, window, cx);
    }

    /// Opens `location` in a new tab after the others and switches to it.
    fn open_tab(&mut self, location: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs[self.active_tab]
            .list
            .update(cx, |list, cx| list.end_drag(cx));
        if self.ejecting.iter().any(|v| location.starts_with(v)) {
            return;
        }
        let list = file_list_view(Rc::from([]), self.settings.view, window, cx);
        self.tabs.push(BrowserTab {
            id: self.next_tab_id,
            location,
            query: String::new(),
            search_job: None,
            search_revision: 0,
            loading: false,
            list,
            history: Default::default(),
            live: LiveRefresh::default(),
            reveal: Vec::new(),
        });
        self.next_tab_id += 1;
        self.active_tab = self.tabs.len() - 1;
        self.sync_search(cx);
        self.refresh_tab(self.active_tab, cx);
        self.focus_list(window, cx);
        self.tab_scroll
            .scroll_to_item(self.bar_position(self.active_tab));
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs[self.active_tab]
            .list
            .update(cx, |list, cx| list.end_drag(cx));
        if self.tabs.len() == 1 {
            if !self.can_close(cx) {
                return;
            }
            self.save_session();
            window.remove_window();
            return;
        }
        // The focused list may belong to the tab being removed. Restore a
        // surviving focus target before detaching it from GPUI's dispatch tree,
        // otherwise subsequent window shortcuts can lose their action route.
        self.close_command_menu(cx);
        self.settings_open = false;
        self.focus.focus(window);
        let closed = self.tabs[index].id;
        let active = self.tabs[self.active_tab].id;
        // Closing the focused pane of a tab focuses another of its panes.
        let sibling = self.group_of(closed).and_then(|group| {
            self.groups[group]
                .layout
                .panes()
                .into_iter()
                .find(|&id| id != closed)
        });
        self.leave_group(closed);
        self.tabs.remove(index);
        self.release_folder_index();
        self.sync_watched();
        let next = if closed == active {
            sibling
        } else {
            Some(active)
        };
        match next.and_then(|id| self.tab_index(id)) {
            Some(next) => self.active_tab = next,
            None if index < self.active_tab || self.active_tab == self.tabs.len() => {
                self.active_tab -= 1;
            }
            None => {}
        }
        if let Some(group) = self.group_of(self.tabs[self.active_tab].id) {
            self.groups[group].focus = self.tabs[self.active_tab].id;
        }
        self.focus_list(window, cx);
        self.sync_search(cx);
        self.tab_scroll
            .scroll_to_item(self.bar_position(self.active_tab));
        cx.notify();
    }

    /// Closes the tab bar item, including every pane of a split tab.
    fn close_tab_item(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let panes = self
            .group_of(id)
            .map_or_else(|| vec![id], |group| self.groups[group].layout.panes());
        for id in panes.into_iter().rev() {
            if let Some(index) = self.tab_index(id) {
                self.close_tab(index, window, cx);
            }
        }
    }

    /// The tab bar's label for a tab, or for a search in it.
    fn tab_title(&self, index: usize) -> String {
        let tab = &self.tabs[index];
        if tab.query.is_empty() {
            tab.location
                .file_name()
                .unwrap_or(tab.location.as_os_str())
                .to_string_lossy()
                .into_owned()
        } else {
            format!("Search: {}", tab.query)
        }
    }

    /// One tab in the tab bar, named for its pane, or for a split's focused
    /// pane. `next` is the first tab of the item after it, for a drop on this
    /// one's right half; `dragging` the tab being dragged. A lone tab has
    /// nowhere to move and nothing to join, so it does not drag.
    fn tab_item(
        &self,
        item: &[usize],
        next: Option<u64>,
        width: f32,
        dragging: Option<u64>,
        draggable: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let first = self.tabs[item[0]].id;
        let index = self.item_focus(item);
        let active = item.contains(&self.active_tab);
        let show_close = width >= 100. || active;
        let title = self.tab_title(index);
        let target = self.tabs[index].location.clone();
        let dragged = DraggedTab {
            id: first,
            title: title.clone().into(),
        };
        tab_chip(width)
            .id(("tab", first))
            .cursor_pointer()
            .drag_over::<ExternalPaths>(|tab, _, _, _| tab.bg(rgb(0x1d4f7d)))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                this.drop_files(paths.paths().to_vec(), target.clone(), cx)
            }))
            .when(draggable, |tab| {
                tab.on_drag(dragged, |tab, grabbed, _, cx| {
                    cx.new(|_| DraggedTabPreview {
                        title: tab.title.clone(),
                        grabbed,
                    })
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_tab(index, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_tab_item(first, window, cx);
                }),
            )
            .when(width >= 70., |tab| tab.child(tab_text(title)))
            .when(width < 70. && !show_close, |tab| tab.child(tab_dot()))
            .when(show_close, |tab| {
                tab.child(
                    ui::close_button(("close-tab", first))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab_item(first, window, cx);
                        })),
                )
            })
            // While another tab is dragged: drop on this one's left half to
            // put it before, on the right half to put it after.
            .when(
                dragging.is_some_and(|dragged| {
                    item.iter().all(|&index| self.tabs[index].id != dragged)
                }),
                |tab| {
                    let half = |id: &'static str, right: bool| {
                        let before = if right { next } else { Some(first) };
                        div()
                            .id(id)
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .w(gpui::relative(0.5))
                            .map(|zone| if right { zone.right_0() } else { zone.left_0() })
                            .drag_over::<DraggedTab>(move |zone, _, _, _| {
                                let zone = zone.border_color(rgb(0x0a84ff));
                                if right {
                                    zone.border_r_2()
                                } else {
                                    zone.border_l_2()
                                }
                            })
                            .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                                this.move_item(dragged.id, before);
                                this.save_session();
                                cx.notify();
                            }))
                    };
                    tab.child(half("drop-before", false))
                        .child(half("drop-after", true))
                },
            )
    }

    fn tab_row(
        &mut self,
        window: &Window,
        sidebar_width: f32,
        titlebar: &window_chrome::Titlebar,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let controls_width = f32::from(titlebar.controls_width);
        let scale = f32::from(dp(1.).to_pixels(window.rem_size()));
        let search_amount = self.search.amount(window);
        let search_width = SEARCH_CLOSED + (SEARCH_OPEN - SEARCH_CLOSED) * search_amount;
        let transfers = self.transfers.visible();
        let transfers_width = if transfers {
            transfers::BUTTON_WIDTH + 4.
        } else {
            0.
        };
        let available = f32::from(window.viewport_size().width)
            - sidebar_width.max(controls_width)
            - (NEW_TAB + search_width + transfers_width + 8. + TAB_ROW_END) * scale;
        let items = self.bar_items();
        let labels = items
            .iter()
            .map(|item| {
                let first = self.tabs[item[0]].id;
                motion::TabLabel {
                    id: self
                        .group_of(first)
                        .map_or(first, |group| self.groups[group].id),
                    title: self.tab_title(self.item_focus(item)),
                    active: item.contains(&self.active_tab),
                }
            })
            .collect();
        let moving = self
            .tab_strip
            .update(labels, Instant::now(), motion::reduced());
        if moving {
            window.request_animation_frame();
        }
        let mut filled = 0.0_f32;
        let slots: Vec<_> = self
            .tab_strip
            .slots()
            .map(|tab| {
                let gap = 4. * tab.presence * filled.min(1.);
                filled += tab.presence;
                (tab, gap)
            })
            .collect();
        let gaps = slots.iter().map(|slot| slot.1).sum::<f32>();
        let width = ((available / scale - gaps) / filled.max(1.)).max(36.);
        if let Some(position) = slots.iter().find_map(|(tab, _)| {
            tab.position
                .filter(|_| tab.label.active && tab.presence < 1.)
        }) {
            // A tab entering at the far end of an overflowing strip keeps
            // itself in view as its slot opens.
            self.tab_scroll.scroll_to_item(position);
        }
        // While a tab is dragged, every other item offers its edges (move
        // there) and, if it is a single tab, its middle (split with it).
        let dragging = cx
            .active_drag_value::<DraggedTab>()
            .map(|dragged| dragged.id);
        let firsts: Vec<u64> = items.iter().map(|item| self.tabs[item[0]].id).collect();
        let mut children = Vec::with_capacity(items.len() + 1);
        let mut leading = div().flex().flex_shrink_0().h_full();
        let mut has_departing = false;
        for (tab, gap) in slots {
            let (label, presence) = (tab.label, tab.presence);
            // The slot is the tab's face: a solid pill that opens and closes
            // around contents which stay full size and centered. Nothing
            // fades, so the strip never dims or blinks as a tab arrives.
            let slot = div()
                .relative()
                .flex_shrink_0()
                .h_full()
                .w(dp(width * presence))
                .ml(dp(gap))
                .overflow_hidden()
                .rounded(dp(radius::MD))
                .bg(mix(0x222222, 0x353535, tab.highlight));
            if let Some(position) = tab.position {
                let next = firsts.get(position + 1).copied();
                let item =
                    self.tab_item(&items[position], next, width, dragging, items.len() > 1, cx);
                children.push(leading.child(slot.child(tab_contents(item, width, &tab))));
                leading = div().flex().flex_shrink_0().h_full();
                has_departing = false;
            } else {
                has_departing = true;
                let show_close = width >= 100. || label.active;
                let snapshot = tab_chip(width)
                    .when(width >= 70., |tab| tab.child(tab_text(label.title.clone())))
                    .when(width < 70. && !show_close, |tab| tab.child(tab_dot()))
                    .when(show_close, |tab| {
                        tab.child(
                            div()
                                .size(dp(ui::CLOSE_BUTTON_SIZE))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(ui::close_icon(10.)),
                        )
                    });
                leading = leading.child(slot.child(tab_contents(snapshot, width, &tab)));
            }
        }
        if has_departing {
            children.push(leading);
        }
        let tabs = div()
            .id("tabs")
            .text_size(dp(text_size::DETAIL))
            .flex()
            .flex_1()
            .min_w(dp(0.))
            .h_full()
            .py(dp(4.))
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            .children(children);
        div()
            .ml(px((controls_width - sidebar_width).max(0.)))
            // Tabs, the new-tab button, and search take presses here.
            .occlude()
            .flex()
            .items_center()
            .h(titlebar.height)
            .flex_shrink_0()
            .gap(dp(4.))
            .pr(dp(TAB_ROW_END))
            .child(tabs)
            .child(
                div()
                    .id("new-tab")
                    .flex_shrink_0()
                    .size(dp(NEW_TAB))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(dp(radius::MD))
                    .cursor_pointer()
                    .hover(|button| button.bg(rgb(0x353535)))
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(NewTab), cx);
                    })
                    .child(native_icons::symbol("plus", row::ICON)),
            )
            .when(transfers, |row| row.child(self.transfers.button(cx)))
            .child(self.search_field(search_amount, cx))
    }

    /// Commands, or path completions once the query starts with `/` or `~`.
    fn menu_items(&self, cx: &App) -> Vec<MenuItem> {
        let query = self.command_search.read(cx).text();
        match path_completion::folder(query, &self.home) {
            Some(_) => self
                .matches_for(query)
                .into_iter()
                .map(MenuItem::Path)
                .collect(),
            // Recent files and folders matching the query first, then commands.
            None => path_completion::matching_recent(query, &self.menu_recent)
                .into_iter()
                .map(MenuItem::Path)
                .chain(
                    matching_commands(
                        query,
                        self.updates_supported,
                        self.group_of(self.tabs[self.active_tab].id).is_some(),
                    )
                    .into_iter()
                    .map(MenuItem::Command),
                )
                .collect(),
        }
    }

    fn close_command_menu(&mut self, cx: &mut Context<Self>) {
        if self.command_menu_open {
            self.command_menu_open = false;
            self.clear_path_completions(cx);
        }
    }

    fn clear_path_completions(&mut self, cx: &mut Context<Self>) {
        self.path_read = None;
        self.path_match_task = None;
        self.path_matches.clear();
        self.path_query.clear();
        if let Some(children) = self.path_children.take() {
            cx.background_executor()
                .spawn(async move { drop(children) })
                .detach();
        }
    }

    /// Lists the folder `query` is typing into for completions, off the UI
    /// thread and once per folder; shared by ⌘K and the path bar.
    fn read_children_for(&mut self, query: &str, cx: &mut Context<Self>) {
        let Some(folder) = path_completion::folder(query, &self.home) else {
            self.clear_path_completions(cx);
            return;
        };
        self.path_query = query.to_owned();
        self.path_match_task = None;
        self.path_matches.clear();
        if let Some((listed, children)) = &self.path_children
            && *listed == folder
        {
            self.path_read = None;
            self.match_paths(children.clone(), cx);
            return;
        }
        if self
            .path_read
            .as_ref()
            .is_some_and(|(reading, _)| *reading == folder)
        {
            // Finish the current scan, then match only the most recent prefix.
            return;
        }
        let worker = cx.background_executor().clone();
        let key = folder.clone();
        let previous = self.path_children.take();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let task = cx.spawn(async move |this, cx| {
            let path = folder.clone();
            let children = worker
                .spawn(async move {
                    drop(previous);
                    Arc::new(path_completion::read_children(&path, &stop))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if path_completion::folder(&this.path_query, &this.home).as_ref() != Some(&folder) {
                    return;
                }
                this.path_read = None;
                this.path_children = Some((folder, children.clone()));
                this.match_paths(children, cx);
            });
        });
        self.path_read = Some((
            key,
            SearchJob {
                cancelled,
                _task: task,
            },
        ));
    }

    fn match_paths(&mut self, children: Arc<Vec<path_completion::Child>>, cx: &mut Context<Self>) {
        let query = self.path_query.clone();
        let home = self.home.clone();
        let hidden = self.settings.show_hidden_files;
        let worker = cx.background_executor().clone();
        self.path_match_task = Some(cx.spawn(async move |this, cx| {
            let matches = worker
                .spawn(
                    async move { path_completion::completions(&query, &home, &children, hidden) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                this.path_matches = matches;
                cx.notify();
            });
        }));
    }

    fn run_menu_item(&mut self, item: MenuItem, window: &mut Window, cx: &mut Context<Self>) {
        match item {
            MenuItem::Command(command) => window.dispatch_action(command.action(), cx),
            MenuItem::Path(completion) => {
                self.close_command_menu(cx);
                self.focus_list(window, cx);
                self.open_paths(&[completion.path], window, cx);
                cx.notify();
            }
        }
    }

    fn command_menu(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = dp(560.)
            .to_pixels(window.rem_size())
            .min((window.viewport_size().width - dp(32.).to_pixels(window.rem_size())).max(px(0.)));
        let items = self.menu_items(cx);
        let is_path =
            path_completion::folder(self.command_search.read(cx).text(), &self.home).is_some();
        let has_match = !items.is_empty();
        div()
            .id("command-menu-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui::rgba(0x00000055))
            .flex()
            .justify_center()
            .items_start()
            .pt(dp(64.))
            // The same margin below, so a short window scrolls the list
            // instead of cutting it off.
            .pb(dp(24.))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                cx.stop_propagation();
                window.dispatch_action(Box::new(ToggleCommandMenu), cx);
            })
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("command-menu")
                    .w(width)
                    .max_h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(dp(radius::LG))
                    .bg(rgb(0x222222))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex_shrink_0()
                            .h(dp(52.))
                            .px(dp(16.))
                            .flex()
                            .items_center()
                            .gap(dp(10.))
                            .child(native_icons::symbol("magnifyingglass", row::ICON))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(dp(0.))
                                    .text_size(dp(text_size::INPUT))
                                    .line_height(dp(22.))
                                    .child(self.command_search.clone()),
                            ),
                    )
                    .when(!has_match, |panel| {
                        panel.child(
                            div()
                                .px(dp(16.))
                                .pb(dp(16.))
                                .text_color(rgb(0x999999))
                                .child(if is_path {
                                    "No matching files"
                                } else {
                                    "No matching commands"
                                }),
                        )
                    })
                    .when(has_match, |panel| {
                        // A gap sets commands apart from the recent items above.
                        let commands_start = items
                            .iter()
                            .position(|item| matches!(item, MenuItem::Command(_)))
                            .filter(|&position| position > 0);
                        panel.child(
                            div()
                                .id("command-list")
                                .flex_1()
                                .min_h(dp(0.))
                                .overflow_y_scroll()
                                .track_scroll(&self.command_scroll)
                                .p(dp(8.))
                                .pt(dp(0.))
                                .children(items.into_iter().enumerate().map(
                                    move |(position, item)| {
                                        div()
                                            .id(("command", position))
                                            .when(Some(position) == commands_start, |row| {
                                                row.mt(dp(8.))
                                            })
                                            .h(dp(40.))
                                            .px(dp(8.))
                                            .flex()
                                            .items_center()
                                            .gap(dp(10.))
                                            .rounded(dp(radius::SM))
                                            // Hover stays quieter than the keyboard selection.
                                            .when(position == self.selected_command, |row| {
                                                row.bg(rgb(0x303840))
                                            })
                                            .when(position != self.selected_command, |row| {
                                                row.hover(|row| row.bg(rgb(0x2a2e33)))
                                            })
                                            .cursor_pointer()
                                            .on_click({
                                                let item = item.clone();
                                                cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.run_menu_item(item.clone(), window, cx);
                                                })
                                            })
                                            .child(match &item {
                                                MenuItem::Command(command) => {
                                                    native_icons::symbol(command.icon(), row::ICON)
                                                }
                                                MenuItem::Path(completion) => {
                                                    native_icons::file_icon(
                                                        completion.icon.clone(),
                                                        row::ICON,
                                                    )
                                                }
                                            })
                                            .child(
                                                div().flex_1().min_w(dp(0.)).text_ellipsis().child(
                                                    match &item {
                                                        MenuItem::Command(command) => {
                                                            command.label().to_owned()
                                                        }
                                                        MenuItem::Path(completion) => {
                                                            completion.label.clone()
                                                        }
                                                    },
                                                ),
                                            )
                                            .children(
                                                match &item {
                                                    MenuItem::Command(command) => {
                                                        command.shortcut()
                                                    }
                                                    MenuItem::Path(_) => None,
                                                }
                                                .map(|shortcut| {
                                                    div()
                                                        .text_size(dp(text_size::DETAIL))
                                                        .text_color(rgb(0xaaaaaa))
                                                        .child(shortcut)
                                                }),
                                            )
                                            .children(match &item {
                                                MenuItem::Command(Command::HiddenFiles) => Some(
                                                    ui::checkbox(self.settings.show_hidden_files),
                                                ),
                                                MenuItem::Command(Command::Sounds) => {
                                                    Some(ui::checkbox(!self.settings.mute_sounds))
                                                }
                                                MenuItem::Command(Command::ArrowsHistory) => {
                                                    Some(ui::checkbox(
                                                        self.settings.arrow_keys
                                                            == storage::ArrowKeys::History,
                                                    ))
                                                }
                                                MenuItem::Command(Command::ArrowsFolderPath) => {
                                                    Some(ui::checkbox(
                                                        self.settings.arrow_keys
                                                            == storage::ArrowKeys::FolderPath,
                                                    ))
                                                }
                                                MenuItem::Command(Command::ViewList) => {
                                                    Some(ui::checkbox(
                                                        self.settings.view == storage::View::List,
                                                    ))
                                                }
                                                MenuItem::Command(Command::ViewTiles) => {
                                                    Some(ui::checkbox(
                                                        self.settings.view == storage::View::Tiles,
                                                    ))
                                                }
                                                _ => None,
                                            })
                                    },
                                )),
                        )
                    }),
            )
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.zoom.apply(window);
        native_icons::release_stale_rasters(window, cx);
        let sidebar_width = self.sidebar.width(window);
        let index_amount = self
            .sidebar
            .index_amount(!self.index_progress.ready, window);
        let sidebar_reveal = (sidebar_width
            / f32::from(dp(sidebar::WIDTH).to_pixels(window.rem_size())))
        .clamp(0., 1.);
        let titlebar = window_chrome::Titlebar::layout(window, sidebar_width);
        div()
            .relative()
            .track_focus(&self.focus)
            .when(self.transfers.open, |view| view.key_context("Transfers"))
            .on_action(cx.listener(|this, _: &CloseTransfers, _, cx| {
                this.transfers.close();
                cx.notify();
            }))
            .when(self.context_menu.is_some(), |view| {
                view.key_context("ContextMenu")
            })
            // The menu's own shortcuts work while it is open, as in a native
            // menu: they run that item and close the menu.
            .on_action(cx.listener(|this, _: &MenuOpen, window, cx| {
                this.run_shortcut(FileAction::Open, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuQuickLook, window, cx| {
                this.run_shortcut(FileAction::QuickLook, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuCopyPath, window, cx| {
                this.run_shortcut(FileAction::CopyPath, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuTrash, window, cx| {
                this.run_shortcut(FileAction::Trash, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuNewFolder, window, cx| {
                this.run_shortcut(FileAction::NewFolder, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuRename, window, cx| {
                this.run_shortcut(FileAction::Rename, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuDuplicate, window, cx| {
                this.run_shortcut(FileAction::Duplicate, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuCopy, window, cx| {
                this.run_shortcut(FileAction::Copy, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MenuPaste, window, cx| {
                this.run_shortcut(FileAction::Paste, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CopyFiles, _, cx| {
                let paths = this.selection(cx);
                if paths.is_empty() {
                    ui::beep();
                } else {
                    system::copy_files(&paths);
                }
            }))
            .on_action(
                cx.listener(|this, _: &PasteFiles, _, cx| this.paste(file_ops::Transfer::Copy, cx)),
            )
            .on_action(cx.listener(|this, _: &PasteMoveFiles, _, cx| {
                this.paste(file_ops::Transfer::Move, cx)
            }))
            .on_action(cx.listener(|this, _: &DuplicateFiles, _, cx| {
                let paths = this.selection(cx);
                this.duplicate(paths, cx)
            }))
            .on_action(cx.listener(|this, _: &Undo, window, cx| this.revert(true, window, cx)))
            .on_action(cx.listener(|this, _: &Redo, window, cx| this.revert(false, window, cx)))
            .on_action(cx.listener(|this, _: &CloseContextMenu, window, cx| {
                if !this.dismiss_context_submenu(cx) {
                    this.close_context_menu(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ContextMenuLeft, _, cx| {
                this.dismiss_context_submenu(cx);
            }))
            .on_action(cx.listener(|this, _: &ContextMenuRight, _, cx| {
                this.context_menu_right(cx);
            }))
            .on_action(cx.listener(|this, _: &ContextMenuPrevious, _, cx| {
                this.move_context_selection(-1, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ContextMenuNext, _, cx| this.move_context_selection(1, cx)),
            )
            .on_action(cx.listener(|this, _: &ContextMenuRun, window, cx| {
                this.run_context_selection(window, cx);
            }))
            .when(self.command_menu_open, |view| {
                view.key_context("CommandMenu")
            })
            .when(self.settings_open, |view| view.key_context("Settings"))
            .on_action(cx.listener(|this, _: &ToggleSettings, window, cx| {
                this.settings_open = !this.settings_open;
                if this.settings_open {
                    this.close_command_menu(cx);
                    this.default_file_manager = file_viewer::default_status();
                    this.tabs[this.active_tab]
                        .list
                        .update(cx, |list, cx| list.end_drag(cx));
                    this.index_usage = this.index.usage();
                    // Keep keys away from the list behind the panel.
                    this.focus.focus(window);
                } else {
                    this.focus_list(window, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &MakeDefaultFileManager, window, cx| {
                this.make_default_file_manager(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCommandMenu, window, cx| {
                this.settings_open = false;
                if this.command_menu_open {
                    this.close_command_menu(cx);
                    this.focus_list(window, cx);
                } else {
                    this.command_menu_open = true;
                    this.tabs[this.active_tab]
                        .list
                        .update(cx, |list, cx| list.end_drag(cx));
                    this.menu_recent = path_completion::recent(&this.recent, &this.home);
                    this.command_search
                        .update(cx, |input, cx| input.open(window, cx));
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &RunMenuCommand, window, cx| {
                if this.command_search.read(cx).composing() {
                    return;
                }
                if let Some(item) = this.menu_items(cx).into_iter().nth(this.selected_command) {
                    this.run_menu_item(item, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CompleteMenuPath, _, cx| {
                let Some(MenuItem::Path(completion)) =
                    this.menu_items(cx).into_iter().nth(this.selected_command)
                else {
                    return;
                };
                let query = this.command_search.read(cx).text().to_owned();
                let text = path_completion::completed_text(&query, &this.home, &completion);
                this.command_search
                    .update(cx, |input, cx| input.set_text(text, cx));
                this.selected_command = 0;
                this.command_scroll.scroll_to_item(0);
                let query = this.command_search.read(cx).text().to_owned();
                this.read_children_for(&query, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PreviousCommand, _, cx| {
                this.selected_command = this.selected_command.saturating_sub(1);
                this.command_scroll.scroll_to_item(this.selected_command);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextCommand, _, cx| {
                let count = this.menu_items(cx).len();
                this.selected_command = (this.selected_command + 1).min(count.saturating_sub(1));
                this.command_scroll.scroll_to_item(this.selected_command);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                this.close_command_menu(cx);
                this.focus_list(window, cx);
                this.check_for_updates(window, cx);
            }))
            .map(|view| {
                #[cfg(any(debug_assertions, feature = "dev-tools"))]
                let view =
                    view.on_action(cx.listener(|this, _: &SimulateFileTransfers, window, cx| {
                        this.close_command_menu(cx);
                        this.focus_list(window, cx);
                        this.transfers.simulate(cx);
                    }));
                view
            })
            .on_action(cx.listener(|this, _: &ClearFileIndex, window, cx| {
                this.close_command_menu(cx);
                this.focus_list(window, cx);
                this.index_progress.label = "Clearing".into();
                this.index_progress.percent = 0.;
                this.index_progress.ready = false;
                for tab in &mut this.tabs {
                    if !tab.query.trim().is_empty()
                        && (this.settings.search_scope == storage::SearchScope::Indexed
                            || this.index.covers(&tab.location))
                    {
                        tab.search_job = None;
                        tab.loading = false;
                        tab.list.update(cx, |list, cx| {
                            list.start_loading(cx);
                        });
                    }
                }
                let index = this.index.clone();
                cx.background_executor()
                    .spawn(async move {
                        if let Err(error) = index.clear_and_rebuild() {
                            eprintln!("Clear file index: {error:#}");
                        }
                    })
                    .detach();
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &SelectTab1, window, cx| this.select_item(0, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab2, window, cx| this.select_item(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab3, window, cx| this.select_item(2, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab4, window, cx| this.select_item(3, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab5, window, cx| this.select_item(4, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab6, window, cx| this.select_item(5, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab7, window, cx| this.select_item(6, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectTab8, window, cx| this.select_item(7, window, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectLastTab, window, cx| {
                this.select_item(usize::MAX, window, cx)
            }))
            .on_action(cx.listener(Self::toggle_hidden_files))
            .on_action(cx.listener(Self::toggle_sounds))
            .on_action(
                cx.listener(|this, _: &EditPath, window, cx| this.begin_path_edit(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PathEditGo, window, cx| this.commit_path_edit(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PathEditCancel, window, cx| this.end_path_edit(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PathEditPrevious, _, cx| this.move_path_selection(-1, cx)),
            )
            .on_action(cx.listener(|this, _: &PathEditNext, _, cx| this.move_path_selection(1, cx)))
            .on_action(cx.listener(|this, _: &PathEditComplete, _, cx| this.complete_path_edit(cx)))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_pane(panes::Side::Right, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_pane(panes::Side::Bottom, window, cx)
            }))
            .on_action(cx.listener(Self::move_pane_to_tab))
            .on_action(cx.listener(Self::go_left))
            .on_action(cx.listener(Self::go_right))
            .on_action(cx.listener(|this, _: &ArrowKeysHistory, _, cx| {
                this.set_arrow_keys(storage::ArrowKeys::History, cx)
            }))
            .on_action(cx.listener(|this, _: &ArrowKeysFolderPath, _, cx| {
                this.set_arrow_keys(storage::ArrowKeys::FolderPath, cx)
            }))
            .on_action(cx.listener(|this, _: &ViewAsList, window, cx| {
                this.set_view(storage::View::List, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ViewAsTiles, window, cx| {
                this.set_view(storage::View::Tiles, window, cx)
            }))
            .on_action(cx.listener(Self::toggle_search_scope))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::go_up))
            .on_action(cx.listener(|this, _: &GoHome, window, cx| {
                this.navigate(this.home.clone(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoDesktop, window, cx| {
                this.navigate(this.home.join("Desktop"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoDocuments, window, cx| {
                this.navigate(this.home.join("Documents"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoDownloads, window, cx| {
                this.navigate(this.home.join("Downloads"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoApplications, window, cx| {
                this.navigate(PathBuf::from("/Applications"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoPictures, window, cx| {
                this.navigate(this.home.join("Pictures"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoMusic, window, cx| {
                this.navigate(this.home.join("Music"), window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoMovies, window, cx| {
                this.navigate(this.home.join("Movies"), window, cx)
            }))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::open_search))
            .on_action(cx.listener(Self::close_search))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.zoom.change(1.);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.zoom.change(-1.);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ResetZoom, window, cx| {
                this.zoom.reset();
                this.close_command_menu(cx);
                this.focus_list(window, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleFavorites, _, cx| {
                this.sidebar.toggle_favorites();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleRecent, _, cx| {
                this.sidebar.toggle_recent();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleLocations, _, cx| {
                this.sidebar.toggle_locations();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar.toggle(Instant::now());
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.close_tab(this.active_tab, window, cx);
            }))
            .size_full()
            .flex()
            .bg(rgb(0x101010))
            .text_color(rgb(0xeeeeee))
            .font_family(".SystemUIFont")
            .text_size(dp(text_size::BODY))
            // Under everything: the titlebar's empty parts move the window and
            // zoom it on double-click, as a native titlebar does. Controls in
            // the titlebar block it.
            .when(!window.is_fullscreen(), |view| {
                view.child(
                    div()
                        .id("titlebar-drag")
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(titlebar.height)
                        .on_mouse_down(MouseButton::Left, |event, window, _| {
                            if event.click_count == 2 {
                                window.titlebar_double_click();
                            } else {
                                window.start_window_move();
                            }
                        }),
                )
            })
            .child(self.sidebar.render(sidebar::SidebarView {
                width: sidebar_width,
                header_height: titlebar.sidebar_top,
                progress: &self.index_progress,
                index_amount,
                home: &self.home,
                location: &self.tabs[self.active_tab].location,
                recent: &self.recent,
                open_recent: {
                    let browser = cx.entity().downgrade();
                    Rc::new(move |path, window: &mut Window, cx: &mut App| {
                        let _ = browser.update(cx, |this, cx| this.open_recent(path, window, cx));
                    })
                },
                sounds_muted: self.settings.mute_sounds,
                volumes: &self.volumes,
                trash: &self.trash_folder(),
                context_menu: {
                    let browser = cx.entity().downgrade();
                    Rc::new(
                        move |position, path, place, window: &mut Window, cx: &mut App| {
                            let _ = browser.update(cx, |this, cx| {
                                this.open_sidebar_menu(position, path, place, window, cx)
                            });
                        },
                    )
                },
                go_to: {
                    let browser = cx.entity().downgrade();
                    Rc::new(move |path, window: &mut Window, cx: &mut App| {
                        let _ = browser.update(cx, |this, cx| this.navigate(path, window, cx));
                    })
                },
                ejecting: &self.ejecting,
                eject: {
                    let browser = cx.entity().downgrade();
                    Rc::new(move |path, window: &mut Window, cx: &mut App| {
                        let _ = browser.update(cx, |this, cx| this.eject(path, window, cx));
                    })
                },
                trash_files: {
                    let browser = cx.entity().downgrade();
                    Rc::new(move |paths, window, cx: &mut App| {
                        let _ = browser.update(cx, |this, cx| this.trash(paths, window, cx));
                    })
                },
                drop_into: {
                    let browser = cx.entity().downgrade();
                    Rc::new(move |paths, folder, cx: &mut App| {
                        let _ = browser.update(cx, |this, cx| this.drop_files(paths, folder, cx));
                    })
                },
            }))
            .when(sidebar_reveal > 0., |view| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(sidebar_width))
                        .right_0()
                        .h(titlebar.height)
                        .bg(gpui::Hsla::from(rgb(0x181818)).opacity(sidebar_reveal)),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    .min_w(dp(0.))
                    .min_h(dp(0.))
                    .child(self.tab_row(window, sidebar_width, &titlebar, cx))
                    .child(self.panes(window, cx)),
            )
            .child(
                div()
                    .id("toggle-sidebar")
                    .occlude()
                    .absolute()
                    .left(titlebar.toggle_left)
                    .top(titlebar.toggle_top)
                    .size(titlebar.toggle_size)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(dp(radius::SM))
                    .cursor_pointer()
                    .hover(|button| button.bg(rgb(0x353535)))
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(ToggleSidebar), cx);
                    })
                    .child(native_icons::symbol("square.leftthird.inset.filled", 22.)),
            )
            .when_some(
                titlebar.update_left.filter(|_| self.update.is_some()),
                |view, left| {
                    let progress = match &self.update {
                        Some(UpdateState::Downloading(fraction)) => Some(*fraction),
                        Some(UpdateState::Installing) => Some(1.),
                        _ => None,
                    };
                    view.child(
                        div()
                            .id("update")
                            .occlude()
                            .absolute()
                            .left(left)
                            .top(titlebar.update_top)
                            .w(titlebar.update_width)
                            .h(titlebar.update_height)
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(dp(4.))
                            .overflow_hidden()
                            .rounded(dp(radius::SM))
                            .text_size(dp(text_size::DETAIL))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(rgb(0xffffff))
                            .map(|button| match (&self.update, progress) {
                                // Checking: a spinner beside the sidebar toggle.
                                (Some(UpdateState::Checking(started)), _) => {
                                    button.justify_end().child(ui::spinner(*started, 14.))
                                }
                                // Offered: a solid accent button.
                                (_, None) => button
                                    .bg(rgb(0x0a84ff))
                                    .hover(|button| button.bg(rgb(0x2a94ff)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.start_update(cx);
                                    }))
                                    .child(native_icons::symbol_on_accent("arrow.down.circle", 12.))
                                    .child("Update"),
                                // Installing: the accent fills the button as the
                                // download arrives, behind the label.
                                (_, Some(fraction)) => button
                                    .bg(rgb(0x1d3a5c))
                                    .child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .left_0()
                                            .w(gpui::relative(fraction.clamp(0., 1.)))
                                            // Clipping is square, so the fill
                                            // carries the button's corners: the
                                            // left always, the right once full.
                                            .rounded_l(dp(radius::SM))
                                            .when(fraction >= 1., |fill| {
                                                fill.rounded_r(dp(radius::SM))
                                            })
                                            .bg(rgb(0x0a84ff)),
                                    )
                                    .child(div().relative().child(if fraction >= 1. {
                                        "Installing"
                                    } else {
                                        "Updating"
                                    })),
                            }),
                    )
                },
            )
            .when(self.transfers.open, |view| {
                view.child(self.transfers.popover(
                    window,
                    titlebar.height,
                    self.search.amount(window),
                    cx,
                ))
            })
            .when(self.command_menu_open, |view| {
                view.child(self.command_menu(window, cx))
            })
            .when(self.settings_open, |view| {
                view.child(settings::render(
                    self.index_usage.as_ref(),
                    &self.settings,
                    self.default_file_manager,
                ))
            })
            .when_some(self.context_menu.as_ref(), |view, menu| {
                view.child(context_menu::render(menu, window, cx))
            })
    }
}

/// A tab's contents at its full `width`; the slot around it paints the face.
fn tab_chip(width: f32) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_shrink_0()
        .w(dp(width))
        .px(dp(4.))
        .h_full()
        .items_center()
        .justify_center()
        .rounded(dp(radius::MD))
}

/// Colors a tab's contents for its slot and, while the slot opens or closes,
/// keeps them centered in it, so the slot's edges uncover the label from its
/// middle outward.
fn tab_contents<T: Styled>(chip: T, width: f32, tab: &motion::ShownTab) -> T {
    let chip = chip.text_color(mix(0xaaaaaa, 0xeeeeee, tab.highlight));
    if tab.presence >= 1. {
        return chip;
    }
    chip.absolute()
        .top_0()
        .left(dp(width * (tab.presence - 1.) / 2.))
}

/// The opaque color `amount` of the way from one to another.
fn mix(from: u32, to: u32, amount: f32) -> gpui::Rgba {
    let (from, to) = (rgb(from), rgb(to));
    let channel = |from: f32, to: f32| from + (to - from) * amount;
    gpui::Rgba {
        r: channel(from.r, to.r),
        g: channel(from.g, to.g),
        b: channel(from.b, to.b),
        a: 1.,
    }
}

fn tab_text(title: String) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .text_center()
        .text_ellipsis()
        .child(title)
}

fn tab_dot() -> gpui::Div {
    div().size(dp(8.)).rounded_full().bg(rgb(0x0a84ff))
}

/// A small icon button at a path bar's right end: shaded while `chosen`,
/// dimmed and inert unless `enabled`.
fn path_bar_button(
    id: &'static str,
    icon: impl IntoElement,
    chosen: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_shrink_0()
        .size(dp(24.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(dp(radius::SM))
        .when(chosen, |button| button.bg(rgb(0x303030)))
        .when(enabled && !chosen, |button| {
            button
                .cursor_pointer()
                .hover(|button| button.bg(rgb(0x252525)))
        })
        .when(!enabled, |button| button.opacity(0.35))
        .child(icon)
}

fn file_list_view(
    entries: Rc<[FileEntry]>,
    view: storage::View,
    window: &mut Window,
    cx: &mut Context<FileBrowser>,
) -> Entity<FileList> {
    let list = cx.new(|cx| FileList::new(entries, view, cx));
    cx.subscribe_in(&list, window, |this, list, request, window, cx| {
        this.handle_list_request(list, request, window, cx)
    })
    .detach();
    list
}

/// One command in the right-click menu.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FileAction {
    Open,
    OpenInNewTab,
    OpenWith,
    ShowPackageContents,
    QuickLook,
    GetInfo,
    Rename,
    Duplicate,
    Compress,
    Convert,
    MakeAlias,
    Copy,
    CopyPath,
    Paste,
    ShowEnclosingFolder,
    ShowInFinder,
    Trash,
    NewFolder,
    NewFile,
    Eject,
    RemoveFromRecent,
    Share,
    Tags,
    QuickActions,
    Services,
}

impl FileAction {
    fn expands(self) -> bool {
        matches!(
            self,
            Self::OpenWith
                | Self::Convert
                | Self::Share
                | Self::Tags
                | Self::QuickActions
                | Self::Services
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::OpenInNewTab => "Open in New Tab",
            Self::OpenWith => "Open With",
            Self::ShowPackageContents => "Show Package Contents",
            Self::QuickLook => "Quick Look",
            Self::GetInfo => "Get Info",
            Self::Rename => "Rename",
            Self::Duplicate => "Duplicate",
            Self::Compress => "Compress",
            Self::Convert => "Convert",
            Self::MakeAlias => "Make Alias",
            Self::Copy => "Copy",
            Self::CopyPath => "Copy Path",
            Self::Paste => "Paste",
            Self::ShowEnclosingFolder => "Show in Enclosing Folder",
            Self::ShowInFinder => "Show in Finder",
            Self::Trash => "Move to Trash",
            Self::NewFolder => "New Folder",
            Self::NewFile => "New File",
            Self::Eject => "Eject",
            Self::RemoveFromRecent => "Remove from Recent",
            Self::Share => "Share",
            Self::Tags => "Tags",
            Self::QuickActions => "Quick Actions",
            Self::Services => "Services",
        }
    }

    fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::Open => Some("⌘↓"),
            Self::QuickLook => Some("Space"),
            Self::Rename => Some("R"),
            Self::Duplicate => Some("⌘D"),
            Self::Copy => Some("⌘C"),
            Self::CopyPath => Some("⌥⌘C"),
            Self::Paste => Some("⌘V"),
            Self::Trash => Some("⌘⌫"),
            Self::NewFolder => Some("⇧⌘N"),
            _ => None,
        }
    }

    /// The menu for a sidebar item, `None` marking separators. `folder` is
    /// whether a Recent item is a folder, which opens in a new tab rather
    /// than with its app.
    fn sidebar_menu(place: sidebar::Place, folder: bool) -> Vec<Option<Self>> {
        let open = match place {
            sidebar::Place::Recent if !folder => Self::Open,
            _ => Self::OpenInNewTab,
        };
        let mut items = vec![
            Some(open),
            None,
            Some(Self::ShowInFinder),
            Some(Self::CopyPath),
        ];
        match place {
            sidebar::Place::Recent => items.extend([None, Some(Self::RemoveFromRecent)]),
            sidebar::Place::Volume { ejectable: true } => items.extend([None, Some(Self::Eject)]),
            sidebar::Place::Folder | sidebar::Place::Volume { ejectable: false } => {}
        }
        items
    }

    /// The menu for `paths`, `None` marking separators. Blank space (no
    /// paths) offers the current folder's actions. Paste appears only when
    /// the clipboard holds files.
    fn menu(
        paths: &[PathBuf],
        can_paste: bool,
        can_create: bool,
        package: bool,
    ) -> Vec<Option<Self>> {
        let mut folder_actions = Vec::new();
        if can_create {
            folder_actions.extend([Some(Self::NewFolder), Some(Self::NewFile)]);
        }
        if can_paste {
            folder_actions.push(Some(Self::Paste));
        }
        if paths.is_empty() {
            if !folder_actions.is_empty() {
                folder_actions.push(None);
            }
            folder_actions.extend([Some(Self::CopyPath), Some(Self::ShowInFinder)]);
            return folder_actions;
        }
        let mut items = vec![Some(Self::Open), Some(Self::OpenWith)];
        if !can_create && paths.iter().all(|p| p.parent() == paths[0].parent()) {
            items.push(Some(Self::ShowEnclosingFolder));
        }
        if package {
            items.push(Some(Self::ShowPackageContents));
        }
        items.extend([Some(Self::QuickLook), None, Some(Self::GetInfo)]);
        if paths.len() == 1 {
            items.push(Some(Self::Rename));
        }
        items.extend([Some(Self::Duplicate), Some(Self::Compress)]);
        if paths
            .iter()
            .all(|path| file_ops::is_convertible_image(path))
        {
            items.push(Some(Self::Convert));
        }
        items.extend([
            Some(Self::MakeAlias),
            Some(Self::Copy),
            Some(Self::CopyPath),
            None,
            Some(Self::ShowInFinder),
            Some(Self::Share),
            Some(Self::Tags),
            None,
            Some(Self::Trash),
        ]);
        if !folder_actions.is_empty() {
            items.push(None);
            items.extend(folder_actions);
        }
        items.extend([None, Some(Self::QuickActions), Some(Self::Services)]);
        items
    }
}

/// The Update button's state.
#[derive(Clone, Debug, PartialEq)]
enum UpdateState {
    Available(updater::Release),
    /// The fraction downloaded, from 0 to 1.
    Downloading(f32),
    /// Verifying and swapping in the new build, then restarting.
    Installing,
    /// Looking for a release because the user asked, since the instant
    /// given (the spinner's start).
    Checking(Instant),
}

/// Typing a path in the path bar.
struct PathEdit {
    /// Suggestions show once the user types, not for the path as it opened.
    typed: bool,
    /// The highlighted suggestion, once the keyboard has moved.
    selected: Option<usize>,
    _blur: gpui::Subscription,
}

fn show_file_action_error(title: &str, error: &anyhow::Error, window: &mut Window, cx: &mut App) {
    let detail = format!("{error:#}");
    drop(window.prompt(PromptLevel::Warning, title, Some(&detail), &["OK"], cx));
}

fn file_info(paths: &[PathBuf], package: bool) -> anyhow::Result<String> {
    use anyhow::Context as _;
    use std::fmt::Write as _;

    let [path] = paths else {
        let files = paths.iter().filter(|path| path.is_file()).count();
        return Ok(format!(
            "{} items selected\n{files} regular files",
            paths.len()
        ));
    };
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("Could not read {}", path.display()))?;
    let kind = if metadata.is_symlink() {
        "Symbolic link"
    } else if metadata.is_dir() && package {
        "Package"
    } else if metadata.is_dir() {
        "Folder"
    } else {
        "File"
    };
    let mut info = format!("{}\n{kind}", path.display());
    if (metadata.is_file() || metadata.is_dir())
        && let Ok(bytes) = file_ops::item_size(path, &metadata)
    {
        let _ = write!(info, "\n{}", file_list::format_size(bytes));
    }
    if metadata.is_symlink()
        && let Ok(target) = std::fs::read_link(path)
    {
        let _ = write!(info, "\nLinks to {}", target.display());
    }
    for (label, time) in [
        ("Created", metadata.created()),
        ("Modified", metadata.modified()),
    ] {
        if let Some(time) = time.ok().and_then(file_list::local_date) {
            let _ = write!(info, "\n{label} {}", time.format("%b %-d, %Y at %-I:%M %p"));
        }
    }
    Ok(info)
}

/// Clickable path components: from the home folder when inside it,
/// otherwise from the startup disk.
fn path_segments(location: &std::path::Path, home: &std::path::Path) -> Vec<(String, PathBuf)> {
    let (mut path, rest, first) = match location.strip_prefix(home) {
        Ok(rest) => (
            home.to_path_buf(),
            rest,
            home.file_name()
                .unwrap_or(home.as_os_str())
                .to_string_lossy()
                .into_owned(),
        ),
        Err(_) => (
            PathBuf::from("/"),
            location.strip_prefix("/").unwrap_or(location),
            "Macintosh HD".to_owned(),
        ),
    };
    let mut segments = vec![(first, path.clone())];
    for component in rest.components() {
        path.push(component);
        segments.push((
            component.as_os_str().to_string_lossy().into_owned(),
            path.clone(),
        ));
    }
    segments
}

fn history_button(
    id: &'static str,
    symbol: &'static str,
    enabled: bool,
    action: fn() -> Box<dyn gpui::Action>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .size(dp(28.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(dp(radius::SM))
        .when(!enabled, |button| button.opacity(0.35))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|button| button.bg(rgb(0x252525)))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    window.dispatch_action(action(), cx);
                })
        })
        .child(native_icons::symbol(symbol, 14.))
}

/// Where one search runs (see `FileBrowser::search_source`).
enum SearchSource {
    Index(search_index::SearchIndex, Option<PathBuf>),
    Folder(Arc<search_index::FolderIndex>),
}

/// One shared directory read for all tabs at this path. A change during
/// the scan schedules one follow-up instead of superseding every result.
struct FolderRead {
    cancelled: Arc<AtomicBool>,
    refresh_again: bool,
}

impl Drop for FolderRead {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Dropping a build or query cancels its UI delivery and stops further disk reads.
struct SearchJob {
    cancelled: Arc<AtomicBool>,
    _task: gpui::Task<()>,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Mounted volumes with their system icons, for Locations.
fn listed_volumes() -> Vec<(system::Volume, native_icons::FileIcon)> {
    system::volumes()
        .into_iter()
        .map(|volume| {
            let icon = classify(&volume.path);
            (volume, icon)
        })
        .collect()
}

fn classify(path: &std::path::Path) -> native_icons::FileIcon {
    native_icons::FileIcon::classify(path, std::fs::symlink_metadata(path).ok().as_ref())
}

/// The window's restorable frame; fullscreen restores to its windowed frame.
fn window_frame(window: &Window) -> Option<storage::WindowFrame> {
    let (bounds, maximized) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) | WindowBounds::Fullscreen(bounds) => (bounds, false),
        WindowBounds::Maximized(bounds) => (bounds, true),
    };
    (bounds.size.width > px(0.) && bounds.size.height > px(0.)).then(|| storage::WindowFrame {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
        maximized,
    })
}

/// The saved frame if it still lands on a connected display, else centered.
fn initial_bounds(frame: Option<storage::WindowFrame>, cx: &App) -> WindowBounds {
    let default = WindowBounds::Windowed(Bounds::centered(None, size(px(960.), px(640.)), cx));
    let Some(frame) = frame else {
        return default;
    };
    let bounds = Bounds::new(
        gpui::point(px(frame.x), px(frame.y)),
        size(px(frame.width.max(480.)), px(frame.height.max(320.))),
    );
    let visible = cx.displays().iter().any(|display| {
        let overlap = display.bounds().intersect(&bounds);
        overlap.size.width >= px(100.) && overlap.size.height >= px(100.)
    });
    match (visible, frame.maximized) {
        (false, _) => default,
        (true, true) => WindowBounds::Maximized(bounds),
        (true, false) => WindowBounds::Windowed(bounds),
    }
}

fn main() {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        eprintln!("A valid HOME directory is required");
        return;
    };
    let app = Application::new();
    let (_reveal_handler, mut file_viewer_requests) = file_viewer::RevealHandler::listen(&app);
    app.run(move |cx: &mut App| {
        search_input::init(cx);
        file_list::init(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-t", NewTab, None),
            KeyBinding::new("cmd-\\", SplitRight, None),
            KeyBinding::new("cmd-1", SelectTab1, None),
            KeyBinding::new("cmd-2", SelectTab2, None),
            KeyBinding::new("cmd-3", SelectTab3, None),
            KeyBinding::new("cmd-4", SelectTab4, None),
            KeyBinding::new("cmd-5", SelectTab5, None),
            KeyBinding::new("cmd-6", SelectTab6, None),
            KeyBinding::new("cmd-7", SelectTab7, None),
            KeyBinding::new("cmd-8", SelectTab8, None),
            KeyBinding::new("cmd-9", SelectLastTab, None),
            KeyBinding::new("cmd-r", ToggleSidebar, None),
            KeyBinding::new("cmd-w", CloseTab, None),
            KeyBinding::new("cmd--", ZoomOut, None),
            KeyBinding::new("cmd-=", ZoomIn, None),
            KeyBinding::new("cmd-+", ZoomIn, None),
            KeyBinding::new("cmd-0", ResetZoom, None),
            KeyBinding::new("cmd-k", ToggleCommandMenu, None),
            #[cfg(any(debug_assertions, feature = "dev-tools"))]
            KeyBinding::new("cmd-p", ToggleCommandMenu, None),
            KeyBinding::new("cmd-,", ToggleSettings, None),
            // macOS reports shifted punctuation as its shifted character.
            KeyBinding::new("cmd->", ToggleHiddenFiles, None),
            KeyBinding::new("cmd-f", OpenSearch, None),
            KeyBinding::new("cmd-[", GoBack, None),
            KeyBinding::new("cmd-]", GoForward, None),
            // Scoped to the list so text fields keep ⌘←/⌘→ for line start and end.
            KeyBinding::new("shift-cmd-g", EditPath, None),
            KeyBinding::new("cmd-l", EditPath, None),
            KeyBinding::new("enter", PathEditGo, Some("PathEdit")),
            KeyBinding::new("escape", PathEditCancel, Some("PathEdit")),
            KeyBinding::new("up", PathEditPrevious, Some("PathEdit")),
            KeyBinding::new("down", PathEditNext, Some("PathEdit")),
            KeyBinding::new("tab", PathEditComplete, Some("PathEdit")),
            KeyBinding::new("cmd-left", GoLeft, Some("FileList")),
            KeyBinding::new("cmd-right", GoRight, Some("FileList")),
            KeyBinding::new("cmd-up", GoUp, None),
            KeyBinding::new("escape", CloseSearch, Some("FileSearch")),
            KeyBinding::new("escape", ToggleCommandMenu, Some("CommandMenu")),
            KeyBinding::new("escape", CloseTransfers, Some("Transfers")),
            KeyBinding::new("escape", ToggleSettings, Some("Settings")),
            KeyBinding::new("enter", RunMenuCommand, Some("CommandMenu")),
            KeyBinding::new("up", PreviousCommand, Some("CommandMenu")),
            KeyBinding::new("down", NextCommand, Some("CommandMenu")),
            KeyBinding::new("tab", CompleteMenuPath, Some("CommandMenu")),
            KeyBinding::new("up", ContextMenuPrevious, Some("ContextMenu")),
            KeyBinding::new("down", ContextMenuNext, Some("ContextMenu")),
            KeyBinding::new("enter", ContextMenuRun, Some("ContextMenu")),
            KeyBinding::new("left", ContextMenuLeft, Some("ContextMenu")),
            KeyBinding::new("right", ContextMenuRight, Some("ContextMenu")),
            KeyBinding::new("escape", CloseContextMenu, Some("ContextMenu")),
            KeyBinding::new("cmd-down", MenuOpen, Some("ContextMenu")),
            KeyBinding::new("space", MenuQuickLook, Some("ContextMenu")),
            KeyBinding::new("alt-cmd-c", MenuCopyPath, Some("ContextMenu")),
            KeyBinding::new("cmd-backspace", MenuTrash, Some("ContextMenu")),
            KeyBinding::new("shift-cmd-n", MenuNewFolder, Some("ContextMenu")),
            KeyBinding::new("r", MenuRename, Some("ContextMenu")),
            KeyBinding::new("cmd-d", MenuDuplicate, Some("ContextMenu")),
            KeyBinding::new("cmd-c", MenuCopy, Some("ContextMenu")),
            KeyBinding::new("cmd-v", MenuPaste, Some("ContextMenu")),
            // File commands act on the list, so text fields keep their own
            // copy, paste, and undo.
            KeyBinding::new("cmd-c", CopyFiles, Some("FileList")),
            KeyBinding::new("cmd-v", PasteFiles, Some("FileList")),
            KeyBinding::new("alt-cmd-v", PasteMoveFiles, Some("FileList")),
            KeyBinding::new("cmd-d", DuplicateFiles, Some("FileList")),
            KeyBinding::new("cmd-z", Undo, Some("FileList")),
            KeyBinding::new("shift-cmd-z", Redo, Some("FileList")),
        ]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let session: storage::Session = storage::load(&storage::session_path(&home));
        let bounds = initial_bounds(session.window, cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(bounds),
                // Extend the content underneath the native title bar and traffic lights.
                titlebar: Some(TitlebarOptions {
                    appears_transparent: true,
                    ..Default::default()
                }),
                // The tab bar lives in the titlebar. AppKit would otherwise
                // move the window on any press there, so tabs could not be
                // dragged; the app moves it from the titlebar's empty parts.
                app_owns_titlebar_drag: true,
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title("Filetree");
                cx.new(|cx| {
                    let browser = FileBrowser::new(home.clone(), session.clone(), window, cx);
                    browser.focus_list(window, cx);
                    browser
                })
            },
        );
        let window = match window {
            Ok(window) => window,
            Err(error) => {
                eprintln!("Could not open Filetree window: {error:#}");
                cx.quit();
                return;
            }
        };
        cx.spawn(async move |cx| {
            while let Some(request) = file_viewer_requests.next().await {
                if window
                    .update(cx, |browser, window, cx| {
                        browser.open_from_macos(request, window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.activate(true);
    });
}
