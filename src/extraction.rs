//! Keep a newly expanded ZIP beside its archive in the originating folder view.
//! macOS still chooses the opener, extracts the files and owns their metadata.

use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use crate::file_list::FileEntry;

/// The ZIP directory is read on the open worker. Reserve the actual filename
/// in the list just before dispatch, since several opens can finish together.
pub(super) struct Zip {
    archive: PathBuf,
    name: String,
    directory: bool,
    first_free: usize,
}

impl Zip {
    pub(super) fn read(archive: &Path) -> Option<Self> {
        if !archive.extension()?.eq_ignore_ascii_case("zip") || !archive.is_file() {
            return None;
        }
        let (name, directory) = zip_root(archive)?;
        let mut zip = Self {
            archive: archive.to_owned(),
            name,
            directory,
            first_free: 1,
        };
        // Use the disk, not a possibly stale or filtered folder listing.
        while std::fs::symlink_metadata(zip.output(zip.first_free)).is_ok() {
            zip.first_free += 1;
        }
        Some(zip)
    }

    fn output(&self, number: usize) -> PathBuf {
        if number == 1 {
            return self.archive.with_file_name(&self.name);
        }
        // Archive Utility numbers dotted folders after the entire name.
        if !self.directory
            && let Some((stem, ext)) = self.name.rsplit_once('.')
            && !stem.is_empty()
        {
            return self
                .archive
                .with_file_name(format!("{stem} {number}.{ext}"));
        }
        self.archive
            .with_file_name(format!("{} {number}", self.name))
    }
}

struct Extraction {
    archive: PathBuf,
    output: PathBuf,
    started: Instant,
    completed: Option<Instant>,
    revealed: bool,
}

impl Extraction {
    fn expired(&self) -> bool {
        self.completed.is_none() && self.started.elapsed() > Duration::from_secs(120)
    }
}

#[derive(Default)]
pub(super) struct Extractions(Vec<Extraction>);

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Arrivals {
    pub count: usize,
    pub select: Option<usize>,
}

impl Extractions {
    pub(super) fn expect(&mut self, zip: Zip, entries: &[FileEntry]) {
        self.0.retain(|item| !item.expired());
        let mut number = zip.first_free;
        let mut output = zip.output(number);
        // A second request can claim a later number while the first is
        // still pending. Skip existing copies beyond gaps in the numbering.
        while self.0.iter().any(|item| item.output == output)
            || (number > zip.first_free && entries.iter().any(|entry| entry.path == output))
        {
            number += 1;
            output = zip.output(number);
        }
        self.0.push(Extraction {
            archive: zip.archive,
            output,
            started: Instant::now(),
            completed: None,
            revealed: false,
        });
    }

    /// Archive Utility's reveal and the watcher can arrive in either order.
    /// Let the list alone decide selection for this one automatic reveal.
    pub(super) fn consume_reveal(&mut self, path: &Path) -> bool {
        let Some(item) = self.0.iter_mut().find(|item| {
            item.output == path
                && !item.revealed
                && !item.expired()
                && item
                    .completed
                    .is_none_or(|time| time.elapsed() < Duration::from_secs(3))
        }) else {
            return false;
        };
        item.revealed = true;
        true
    }

    pub(super) fn remove(&mut self, paths: &HashSet<PathBuf>) {
        self.0
            .retain(|item| !paths.contains(&item.archive) && !paths.contains(&item.output));
    }

    /// Keep completed pairs together until a new sort or listing. Save the
    /// entry index to select, since a later placement can change its row.
    pub(super) fn arrange(
        &mut self,
        entries: &[FileEntry],
        order: &mut [usize],
        selected: &HashSet<&Path>,
    ) -> Arrivals {
        let mut count = 0;
        let mut select = None;
        self.0.retain_mut(|item| {
            if item.expired() {
                return false;
            }
            let row = |path: &Path| order.iter().position(|&i| entries[i].path == path);
            let Some(source) = row(&item.archive) else {
                return false;
            };
            let Some(output) = row(&item.output) else {
                return item.completed.is_none();
            };
            if item.completed.is_none() {
                item.completed = Some(Instant::now());
                count += 1;
                if selected.len() == 1 && selected.contains(item.archive.as_path()) {
                    select = Some(order[output]);
                }
            }
            if output < source {
                order[output..=source].rotate_left(1);
            } else {
                order[source + 1..=output].rotate_right(1);
            }
            true
        });
        Arrivals {
            count,
            select: select.and_then(|entry| order.iter().position(|&i| i == entry)),
        }
    }
}

/// Archive Utility uses the single top-level item's own name, or wraps
/// several items in a folder named after the ZIP. Stream names only.
fn zip_root(archive: &Path) -> Option<(String, bool)> {
    let mut child = Command::new("/usr/bin/zipinfo")
        .arg("-1")
        .arg(archive)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut root = None;
    for line in BufReader::new(child.stdout.take()?).lines() {
        let Ok(line) = line else {
            root = None;
            break;
        };
        let path = line.trim_start_matches("./");
        let (name, directory) = path
            .split_once('/')
            .map_or((path, false), |(name, _)| (name, true));
        if matches!(name, "" | "." | "__MACOSX") {
            continue;
        }
        if name == ".." {
            root = None;
            break;
        }
        if let Some((first, _)) = &root {
            if name != first {
                // No need to enumerate the rest of a large archive.
                let _ = child.kill();
                let _ = child.wait();
                return Some((archive.file_stem()?.to_str()?.to_owned(), true));
            }
        } else {
            root = Some((name.to_owned(), directory));
        }
    }
    if child.wait().ok()?.success() {
        root
    } else {
        None
    }
}
