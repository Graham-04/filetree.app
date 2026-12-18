//! Per-tab navigation memory: back and forward history, and the folder path
//! the tab has walked up from. Each history direction keeps at most `LIMIT`
//! locations; past that, the oldest are dropped.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

const LIMIT: usize = 5_000;
// Clamp snapshots before cloning paths. This does not limit the active
// selection or the number of files acted on by a command.
const SELECTION_BUDGET: usize = 100_000;
const SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

/// A saved offset restores the viewport exactly. Without one, reveal the
/// selected child when going up to a parent we haven't visited yet.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Position {
    pub offset: Option<gpui::Point<gpui::Pixels>>,
    pub selected: Vec<PathBuf>,
    pub anchor: Option<PathBuf>,
}

impl Position {
    pub(super) fn capture<'a>(
        offset: gpui::Point<gpui::Pixels>,
        paths: impl Iterator<Item = &'a Path>,
        anchor: Option<&Path>,
    ) -> Self {
        let mut remaining = SNAPSHOT_BYTES;
        let mut selected = Vec::new();
        for path in paths {
            let size = size_of::<PathBuf>() + path.as_os_str().len();
            if selected.len() == SELECTION_BUDGET || size > remaining {
                // A partial selection could cause a subsequent command to act
                // on the wrong subset. Keep only the viewport and anchor.
                selected = Vec::new();
                break;
            }
            remaining -= size;
            selected.push(path.to_owned());
        }
        Self {
            offset: Some(offset),
            selected,
            anchor: anchor.map(Path::to_owned),
        }
    }
}

struct Visit {
    folder: PathBuf,
    position: Option<Position>,
}

#[derive(Default)]
pub(super) struct History {
    back: VecDeque<Visit>,
    forward: VecDeque<Visit>,
    /// Held across a search or an unfinished folder read. Taken once the
    /// destination has real rows, never by a preview or live refresh.
    position: Option<Position>,
    /// The deepest folder on the tab's current path: going up keeps it, so
    /// the way back down is remembered; going anywhere off it replaces it.
    trail: Option<PathBuf>,
}

impl History {
    pub(super) fn remember(&mut self, position: Position) {
        self.position = Some(position);
    }

    pub(super) fn restoring(&self) -> bool {
        self.position.is_some()
    }

    pub(super) fn take_position(&mut self) -> Option<Position> {
        self.position.take()
    }

    pub(super) fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub(super) fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Moves `current` to `location`, recording where it was and clearing the
    /// forward history. Returns false when already there.
    pub(super) fn visit(&mut self, current: &mut PathBuf, location: PathBuf) -> bool {
        if *current == location {
            return false;
        }
        self.follow(current);
        // The trail includes both ancestors and the folders we came up
        // from. Recover their last visit before clearing forward history.
        let restore = if self
            .trail
            .as_ref()
            .is_some_and(|trail| trail.starts_with(&location))
        {
            self.back
                .iter()
                .rev()
                .chain(self.forward.iter().rev())
                .find(|visit| visit.folder == location)
                .and_then(|visit| visit.position.clone())
                .or_else(|| {
                    // Only an unseen parent needs to reveal the child we left.
                    let rest = current.strip_prefix(&location).ok()?;
                    Some(Position {
                        offset: None,
                        selected: vec![location.join(rest.components().next()?)],
                        anchor: None,
                    })
                })
        } else {
            None
        };
        push(
            &mut self.back,
            Visit {
                folder: std::mem::replace(current, location),
                position: std::mem::replace(&mut self.position, restore),
            },
        );
        self.forward.clear();
        self.follow(current);
        true
    }

    pub(super) fn go_back(&mut self, current: &mut PathBuf) -> bool {
        self.follow(current);
        let moved = step(
            &mut self.back,
            &mut self.forward,
            current,
            &mut self.position,
        );
        self.follow(current);
        moved
    }

    pub(super) fn go_forward(&mut self, current: &mut PathBuf) -> bool {
        self.follow(current);
        let moved = step(
            &mut self.forward,
            &mut self.back,
            current,
            &mut self.position,
        );
        self.follow(current);
        moved
    }

    /// The folders below `current` on the remembered path, nearest first:
    /// where walking back down leads.
    pub(super) fn deeper(&self, current: &Path) -> Vec<PathBuf> {
        let Some(rest) = self
            .trail
            .as_deref()
            .and_then(|trail| trail.strip_prefix(current).ok())
        else {
            return Vec::new();
        };
        let mut path = current.to_path_buf();
        rest.components()
            .map(|component| {
                path.push(component);
                path.clone()
            })
            .collect()
    }

    /// A deleted folder must not become the next Back destination.
    /// Consume adjacent visits to the fallback and preserve the way forward.
    pub(super) fn recover(&mut self, current: &mut PathBuf, nearest: &Path) {
        self.forget_subtree(current);
        self.position = None;
        for stack in [&mut self.back, &mut self.forward] {
            while stack.back().is_some_and(|visit| visit.folder == nearest) {
                let position = stack.pop_back().and_then(|visit| visit.position);
                self.position = self.position.take().or(position);
            }
        }
        *current = nearest.to_owned();
        self.follow(current);
    }

    pub(super) fn forget_subtree(&mut self, root: &Path) {
        self.back.retain(|visit| !visit.folder.starts_with(root));
        self.forward.retain(|visit| !visit.folder.starts_with(root));
        self.trail.take_if(|p| p.starts_with(root));
        for place in self.positions_mut() {
            place.selected.retain(|p| !p.starts_with(root));
            place.anchor.take_if(|p| p.starts_with(root));
        }
    }

    /// Points remembered locations at a folder's new name.
    pub(super) fn rename(&mut self, from: &Path, to: &Path) {
        let moved = |path: &mut PathBuf| {
            if let Ok(rest) = path.strip_prefix(from) {
                *path = to.join(rest);
            }
        };
        for visit in self.back.iter_mut().chain(&mut self.forward) {
            moved(&mut visit.folder);
        }
        for place in self.positions_mut() {
            place.selected.iter_mut().for_each(moved);
            place.anchor.iter_mut().for_each(moved);
        }
        self.trail.iter_mut().for_each(moved);
    }

    fn positions_mut(&mut self) -> impl Iterator<Item = &mut Position> {
        self.back
            .iter_mut()
            .chain(&mut self.forward)
            .filter_map(|visit| visit.position.as_mut())
            .chain(&mut self.position)
    }

    /// Keeps the trail if `current` is on it, else starts a new one there.
    /// Called before and after every move, so the folder a tab started in
    /// counts too.
    fn follow(&mut self, current: &Path) {
        if !self
            .trail
            .as_deref()
            .is_some_and(|trail| trail.starts_with(current))
        {
            self.trail = Some(current.to_path_buf());
        }
    }
}

fn step(
    from: &mut VecDeque<Visit>,
    to: &mut VecDeque<Visit>,
    current: &mut PathBuf,
    position: &mut Option<Position>,
) -> bool {
    let Some(location) = from.pop_back() else {
        return false;
    };
    push(
        to,
        Visit {
            folder: std::mem::replace(current, location.folder),
            position: std::mem::replace(position, location.position),
        },
    );
    true
}

fn push(stack: &mut VecDeque<Visit>, location: Visit) {
    if stack.len() == LIMIT {
        stack.pop_front();
    }
    let mut remaining =
        SELECTION_BUDGET.saturating_sub(location.position.as_ref().map_or(0, |p| p.selected.len()));
    for position in stack.iter_mut().rev().filter_map(|v| v.position.as_mut()) {
        if position.selected.len() > remaining {
            position.selected = Vec::new();
            position.anchor = None;
        } else {
            remaining -= position.selected.len();
        }
    }
    stack.push_back(location);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    #[test]
    fn oversized_selection_restores_viewport_without_a_partial_selection() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/work");
        let offset = point(px(0.), px(-450.));
        let anchor = Path::new("/work/last");
        let long = folder.join("x".repeat(200));
        let paths = std::iter::repeat_n(long.as_path(), 1_000_000);
        history.remember(Position::capture(offset, paths, Some(anchor)));
        history.visit(&mut folder, "/other".into());
        assert!(history.go_back(&mut folder));
        let restored = history.take_position().unwrap();
        assert_eq!(restored.offset, Some(offset));
        assert_eq!(restored.anchor.as_deref(), Some(anchor));
        assert!(restored.selected.is_empty());
    }

    #[test]
    fn back_and_forward_restore_each_visit_even_before_a_read_finishes() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/work");
        let first = Position::capture(
            point(px(0.), px(-1543.5)),
            [Path::new("/work/a"), Path::new("/work/b")].into_iter(),
            Some(Path::new("/work/b")),
        );
        let second = Position {
            offset: Some(point(px(0.), px(-32.))),
            selected: vec![],
            anchor: None,
        };
        history.remember(first);
        history.visit(&mut folder, "/other".into());
        history.visit(&mut folder, "/work".into());
        history.remember(second.clone());
        assert!(history.go_back(&mut folder));
        assert!(history.go_back(&mut folder));
        assert_eq!(folder, Path::new("/work"));
        // Reverse course while the original folder is still loading.
        assert!(history.go_forward(&mut folder));
        assert!(history.go_forward(&mut folder));
        assert_eq!(history.take_position(), Some(second));
        assert!(history.go_back(&mut folder));
        assert!(history.go_back(&mut folder));
        let restored = history.take_position().unwrap();
        assert_eq!(
            restored.selected,
            [Path::new("/work/a"), Path::new("/work/b")]
        );
        assert_eq!(restored.anchor.as_deref(), Some(Path::new("/work/b")));
        assert_eq!(restored.offset, Some(point(px(0.), px(-1543.5))));
    }

    #[test]
    fn folder_path_restores_each_level_on_the_way_down() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/work/photos/trip");
        let trip = Position::capture(
            point(px(0.), px(-971.5)),
            [
                Path::new("/work/photos/trip/one.jpg"),
                Path::new("/work/photos/trip/two.jpg"),
            ]
            .into_iter(),
            Some(Path::new("/work/photos/trip/two.jpg")),
        );
        history.remember(trip.clone());
        history.visit(&mut folder, "/work/photos".into());
        let photos = Position::capture(point(px(0.), px(-350.)), std::iter::empty(), None);
        history.remember(photos.clone());
        history.visit(&mut folder, "/work".into());

        let next = history.deeper(&folder).into_iter().next().unwrap();
        history.visit(&mut folder, next);
        let restored = history.take_position().unwrap();
        assert_eq!(restored, photos);
        history.remember(restored);
        let next = history.deeper(&folder).into_iter().next().unwrap();
        history.visit(&mut folder, next);
        assert_eq!(history.take_position(), Some(trip));

        history.visit(&mut folder, "/work/photos/trip/new".into());
        assert!(history.take_position().is_none());
    }

    #[test]
    fn up_restores_the_parent_selection_after_a_rename() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/work");
        let offset = Some(point(px(0.), px(-630.)));
        history.remember(Position {
            offset,
            selected: vec!["/work/a".into(), "/work/b".into()],
            anchor: Some("/work/a".into()),
        });
        history.visit(&mut folder, "/work/b".into());
        history.rename(Path::new("/work/a"), Path::new("/work/renamed"));
        history.visit(&mut folder, "/work".into());
        let restored = history.take_position().unwrap();
        assert_eq!(restored.offset, offset);
        assert_eq!(
            restored.selected,
            [Path::new("/work/renamed"), Path::new("/work/b")]
        );
        assert_eq!(restored.anchor.as_deref(), Some(Path::new("/work/renamed")));
        assert_eq!(history.deeper(&folder), [Path::new("/work/b")]);
    }

    #[test]
    fn a_missing_folder_does_not_trap_back_or_erase_forward() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/start");
        history.visit(&mut folder, "/work".into());
        history.remember(Position {
            offset: Some(point(px(0.), px(-525.))),
            selected: vec!["/work/removed".into()],
            anchor: Some("/work/removed".into()),
        });
        history.visit(&mut folder, "/work/removed".into());
        history.visit(&mut folder, "/other".into());
        assert!(history.go_back(&mut folder));
        history.recover(&mut folder, Path::new("/work"));
        let restored = history.take_position().unwrap();
        assert_eq!(restored.offset.unwrap().y, px(-525.));
        assert!(restored.selected.is_empty());
        assert!(restored.anchor.is_none());
        assert!(history.go_back(&mut folder));
        assert_eq!(folder, Path::new("/start"));
        assert!(history.go_forward(&mut folder));
        assert!(history.go_forward(&mut folder));
        assert_eq!(folder, Path::new("/other"));
    }

    #[test]
    fn up_to_an_unseen_parent_reveals_the_direct_child() {
        let mut history = History::default();
        let mut folder = PathBuf::from("/Volumes/Disk/photos/trip");
        history.visit(&mut folder, "/Volumes".into());
        let position = history.take_position().unwrap();
        assert_eq!(position.selected, [Path::new("/Volumes/Disk")]);
        assert!(position.offset.is_none());
        history.remember(position);
        history.visit(&mut folder, "/work".into());
        history.forget_subtree(Path::new("/Volumes/Disk"));
        assert!(history.go_back(&mut folder));
        assert!(history.take_position().unwrap().selected.is_empty());
        assert!(!history.can_go_back());
    }
}
