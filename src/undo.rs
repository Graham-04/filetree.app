//! Undo and redo for file changes, app-wide as in Finder. Each change is a
//! list of steps that one ⌘Z reverts together; the last `LIMIT` changes are
//! kept for the session. Reverting never replaces anything: if a file has
//! since taken a name a step needs, that step fails and the rest still run.

use std::{
    collections::{HashSet, VecDeque},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use crate::file_ops::{self, Placed, Trashed};

const LIMIT: usize = 100;

/// One reversible effect on disk.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Step {
    /// An item moved or renamed from `from` to `to`.
    Moved { from: PathBuf, to: PathBuf },
    /// An item moved to the Trash.
    Trashed(Trashed),
    /// An item that appeared: a copy, a new folder, or one put back from the
    /// Trash. Reverting it moves it to the Trash, as Finder does.
    Placed(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Change(Vec<(Step, Identity)>);

#[derive(Clone, Debug, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
    created: Option<std::time::SystemTime>,
    destination_device: Option<u64>,
}

impl Step {
    fn current_path(&self) -> &Path {
        match self {
            Self::Placed(path) => path,
            Self::Trashed(item) => &item.in_trash,
            Self::Moved { to, .. } => to,
        }
    }

    // Only called on workers. Protect both ends of moves across mounts.
    fn identity(&self) -> std::io::Result<Identity> {
        let destination = match self {
            Self::Placed(_) => None,
            Self::Trashed(item) => item.original.parent(),
            Self::Moved { from, .. } => from.parent(),
        };
        let meta = std::fs::symlink_metadata(self.current_path())?;
        Ok(Identity {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created().ok(),
            destination_device: destination
                .map(std::fs::metadata)
                .transpose()?
                .map(|m| m.dev()),
        })
    }

    fn touches(&self, volume: &Path) -> bool {
        match self {
            Self::Placed(path) => path.starts_with(volume),
            Self::Trashed(item) => {
                item.original.starts_with(volume) || item.in_trash.starts_with(volume)
            }
            Self::Moved { from, to } => from.starts_with(volume) || to.starts_with(volume),
        }
    }
}

impl Change {
    /// `None` when nothing happened, so empty changes are never recorded.
    pub(super) fn new(steps: Vec<Step>) -> Option<Self> {
        let steps: Vec<_> = steps
            .into_iter()
            .filter_map(|step| {
                let identity = step.identity().ok()?;
                Some((step, identity))
            })
            .collect();
        (!steps.is_empty()).then_some(Self(steps))
    }

    pub(super) fn trashed(items: Vec<Trashed>) -> Option<Self> {
        Self::new(items.into_iter().map(Step::Trashed).collect())
    }

    pub(super) fn transferred(placed: Vec<Placed>) -> Option<Self> {
        let mut steps = Vec::with_capacity(placed.len());
        for placed in placed {
            if let Some(previous) = placed.replaced {
                steps.push(Step::Trashed(previous));
            }
            steps.push(if placed.copied {
                Step::Placed(placed.to)
            } else {
                Step::Moved {
                    from: placed.from,
                    to: placed.to,
                }
            });
        }
        Self::new(steps)
    }

    pub(super) fn steps(&self) -> impl Iterator<Item = &Step> {
        self.0.iter().map(|(step, _)| step)
    }

    /// The folders whose listings this change affects.
    pub(super) fn folders(&self) -> Vec<PathBuf> {
        let mut folders = Vec::new();
        let mut add = |path: &PathBuf| {
            if let Some(parent) = path.parent()
                && !folders.iter().any(|folder| folder == parent)
            {
                folders.push(parent.to_path_buf());
            }
        };
        for step in self.steps() {
            match step {
                Step::Moved { from, to } => {
                    add(from);
                    add(to);
                }
                Step::Trashed(item) => add(&item.original),
                Step::Placed(path) => add(path),
            }
        }
        folders
    }

    /// Undoes this change on disk, newest step first; call off the UI thread.
    /// Returns the change that redoes whatever was reverted, and the first
    /// failure, if any.
    pub(super) fn revert(self) -> (Option<Change>, Option<anyhow::Error>) {
        let total = self.0.len();
        let mut inverse = Vec::new();
        let mut failure = None;
        for (step, expected) in self.0.into_iter().rev() {
            match step.identity() {
                Ok(identity) if identity == expected => {}
                result => {
                    failure.get_or_insert_with(|| {
                        let path = step.current_path().display();
                        match result {
                            Ok(_) => anyhow::anyhow!("The item at {path} or its disk has changed."),
                            Err(error) => anyhow::Error::new(error)
                                .context(format!("Could not verify {path} or its destination")),
                        }
                    });
                    continue;
                }
            }
            let reverted = match step {
                Step::Moved { from, to } => {
                    file_ops::restore_move(&to, &from).map(|()| Step::Moved { from: to, to: from })
                }
                Step::Trashed(item) => {
                    file_ops::put_back(&item).map(|()| Step::Placed(item.original))
                }
                Step::Placed(path) => match file_ops::trash(&[path]) {
                    (mut trashed, None) if trashed.len() == 1 => {
                        Ok(Step::Trashed(trashed.remove(0)))
                    }
                    (_, error) => Err(error.unwrap_or_else(|| anyhow::anyhow!("Trash failed"))),
                },
            };
            match reverted {
                Ok(step) => inverse.push(step),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if total > 1 {
            failure = failure.map(|error| {
                error.context(format!("Completed {} of {total} changes", inverse.len()))
            });
        }
        // The inverse runs in reverse, restoring the original order.
        (Change::new(inverse), failure)
    }
}

#[derive(Default)]
pub(super) struct UndoHistory {
    undo: VecDeque<Change>,
    redo: Vec<Change>,
}

impl UndoHistory {
    pub(super) fn forget_volume(&mut self, volume: &Path) {
        self.forget(|step| step.touches(volume));
    }

    /// Drops the steps whose item is in `deleted`, or inside a folder there.
    pub(super) fn forget_deleted(&mut self, deleted: &HashSet<PathBuf>) {
        self.forget(|step| {
            step.current_path()
                .ancestors()
                .any(|path| deleted.contains(path))
        });
    }

    fn forget(&mut self, gone: impl Fn(&Step) -> bool) {
        let retain = |change: &mut Change| {
            change.0.retain(|(step, _)| !gone(step));
            !change.0.is_empty()
        };
        self.undo.retain_mut(retain);
        self.redo.retain_mut(retain);
    }

    /// Records a change the user just made; a new change clears redo.
    pub(super) fn record(&mut self, change: Option<Change>) {
        let Some(change) = change else {
            return;
        };
        if self.undo.len() == LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(change);
        self.redo.clear();
    }

    pub(super) fn take_undo(&mut self) -> Option<Change> {
        self.undo.pop_back()
    }

    pub(super) fn take_redo(&mut self) -> Option<Change> {
        self.redo.pop()
    }

    /// Stores what redoes an undo that just ran.
    pub(super) fn undone(&mut self, inverse: Option<Change>) {
        self.redo.extend(inverse);
    }

    /// Stores what undoes a redo that just ran, keeping the rest of redo.
    pub(super) fn redone(&mut self, inverse: Option<Change>) {
        if let Some(change) = inverse {
            if self.undo.len() == LIMIT {
                self.undo.pop_front();
            }
            self.undo.push_back(change);
        }
    }
}
