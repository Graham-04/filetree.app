//! Live folder changes: one FSEvents stream over exactly the folders the app
//! shows, reporting which of them changed. macOS reports changes anywhere
//! below a watched folder; only the folder itself counts here, so watching
//! Home ignores churn deep inside ~/Library. Changes collect in one set while
//! the UI catches up, so a burst of thousands of events wakes it once.

use std::{
    collections::{HashMap, HashSet},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, mpsc},
};

use fsearch::fsevents::{self, Event};

/// How long macOS gathers events before reporting them.
const LATENCY: f64 = 0.3;

/// What changed since the last `take`.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Changes {
    /// Watched folders, as the app named them, whose contents changed or
    /// which were moved or deleted.
    pub folders: HashSet<PathBuf>,
    /// macOS dropped events; every watched folder may have changed.
    pub everything: bool,
}

#[derive(Default)]
struct Pending {
    /// The real paths watched now. Events for anything else are dropped on
    /// the watch thread, so activity deep inside a watched folder never wakes
    /// the UI and the set below stays as small as the watched set.
    interest: HashMap<PathBuf, Vec<PathBuf>>,
    /// Changed paths as named by the tabs.
    folders: HashSet<PathBuf>,
    everything: bool,
}

pub(super) struct FolderWatcher {
    requested: Vec<PathBuf>,
    configure: mpsc::Sender<Vec<PathBuf>>,
    pending: Arc<Mutex<Pending>>,
}

impl FolderWatcher {
    /// A watcher with nothing watched yet, and a channel that wakes once
    /// whenever changes are waiting to be taken.
    pub(super) fn new() -> (Self, futures::channel::mpsc::Receiver<()>) {
        let (events, received) = mpsc::channel::<Vec<Event>>();
        let (mut wake, woken) = futures::channel::mpsc::channel(0);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let collected = pending.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("folder-watch".into())
            .spawn(move || {
                // Ends when the watcher, which owns the last sender, is dropped.
                while let Ok(batch) = received.recv() {
                    let relevant = {
                        let mut pending = collected.lock().unwrap_or_else(PoisonError::into_inner);
                        let mut relevant = false;
                        for event in batch {
                            relevant |= record(&mut pending, event);
                        }
                        relevant
                    };
                    // A full channel already means "look again"; that is enough.
                    if relevant {
                        let _ = wake.try_send(());
                    }
                }
            })
        {
            eprintln!("Could not start folder watcher: {error}");
        }
        // Registration may wait on a disconnected filesystem. Keep it off
        // both the UI and the event collector. Never hold Pending during I/O.
        let (configure, requests) = mpsc::channel::<Vec<PathBuf>>();
        let state = pending.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("folder-registration".into())
            .spawn(move || {
                let mut stream = None;
                let mut retry = None;
                loop {
                    let mut folders = if let Some(previous) = retry.take() {
                        match requests.recv_timeout(std::time::Duration::from_secs(3)) {
                            Ok(next) => next,
                            Err(mpsc::RecvTimeoutError::Timeout) => previous,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else if let Ok(folders) = requests.recv() {
                        folders
                    } else {
                        break;
                    };
                    for newer in requests.try_iter() {
                        folders = newer;
                    }
                    let since = fsevents::current_id();
                    let mut interest = HashMap::<PathBuf, Vec<PathBuf>>::new();
                    for folder in &folders {
                        if let Ok(real) = std::fs::canonicalize(folder) {
                            interest.entry(real).or_default().push(folder.clone());
                        }
                    }
                    let paths: Vec<_> = interest.keys().map(|p| p.as_os_str().as_bytes()).collect();
                    let next = if paths.is_empty() {
                        None
                    } else {
                        match fsevents::watch_folders(&paths, since, LATENCY, events.clone(), 0) {
                            Ok(next) => Some(next),
                            Err(error) => {
                                eprintln!("Folder watch: {error}");
                                retry = Some(folders);
                                continue;
                            }
                        }
                    };
                    state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .interest = interest;
                    drop(std::mem::replace(&mut stream, next));
                }
            })
        {
            eprintln!("Could not start folder registration: {error}");
        }
        (
            Self {
                requested: Vec::new(),
                configure,
                pending,
            },
            woken,
        )
    }

    pub(super) fn watch(&mut self, mut folders: Vec<PathBuf>) {
        folders.sort_unstable();
        folders.dedup();
        if self.requested != folders {
            self.requested = folders;
            let _ = self.configure.send(self.requested.clone());
        }
    }

    pub(super) fn take(&self) -> Changes {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        Changes {
            folders: std::mem::take(&mut pending.folders),
            everything: std::mem::take(&mut pending.everything),
        }
    }
}

/// Notes `event` if it concerns a watched folder (or dropped events), and
/// returns whether it did.
fn record(pending: &mut Pending, event: Event) -> bool {
    if event.flags & (fsevents::USER_DROPPED | fsevents::KERNEL_DROPPED) != 0 {
        pending.everything = true;
        return true;
    }
    if event.flags & fsevents::HISTORY_DONE != 0 {
        return false;
    }
    // FSEvents names folders with a trailing slash.
    let mut path = event.path;
    while path.len() > 1 && path.ends_with(b"/") {
        path.pop();
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(path));
    let Some(names) = pending.interest.get(&path) else {
        return false;
    };
    pending.folders.extend(names.iter().cloned());
    true
}

/// The nearest folder at or above `path` that still exists, for a tab whose
/// folder was moved or deleted.
pub(super) fn nearest_existing(path: &Path) -> PathBuf {
    path.ancestors()
        .find(|ancestor| ancestor.is_dir())
        .unwrap_or(Path::new("/"))
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_reaches_tabs_using_either_name_of_the_same_folder() {
        let root = std::env::temp_dir().join(format!("filetree-events-{}", std::process::id()));
        let folder = root.join("folder");
        let alias = root.join("alias");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::os::unix::fs::symlink(&folder, &alias).unwrap();
        let (mut watcher, _wake) = FolderWatcher::new();
        watcher.watch(vec![folder.clone(), alias.clone()]);
        let mut notified = false;
        // Registration is asynchronous and FSEvents coalesces on its own schedule.
        for i in 0..50 {
            std::fs::write(folder.join(i.to_string()), []).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            let changes = watcher.take();
            if changes.folders.contains(&folder) && changes.folders.contains(&alias) {
                notified = true;
                break;
            }
        }
        drop(watcher);
        std::fs::remove_dir_all(root).unwrap();
        assert!(notified, "No change arrived through the two watched names");
    }
}
