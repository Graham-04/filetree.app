//! Changes to files on disk: Move to Trash, Rename, creating items, and moving or
//! copying items into a folder. Each validates its input and leaves the disk
//! unchanged when it fails. Operations on several items report what they did
//! before any failure, so every change can be undone.

use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, OsStr},
    fs,
    io::{self, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, PoisonError},
};

use anyhow::{Context as _, Result, bail};
use cocoa::base::{BOOL, YES, id, nil};
use objc::{class, msg_send, rc::StrongPtr, sel, sel_impl};

use crate::transfers::{Item, Status};

/// An item moved to the Trash, and where it went there.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Trashed {
    pub original: PathBuf,
    pub in_trash: PathBuf,
}

/// Moves each path to the Trash through macOS, so Finder's Put Back works.
/// Stops at the first failure, returning the items trashed before it.
pub(super) fn trash(paths: &[PathBuf]) -> (Vec<Trashed>, Option<anyhow::Error>) {
    let mut trashed = Vec::new();
    for path in paths {
        match trash_one(path) {
            Ok(in_trash) => trashed.push(Trashed {
                original: path.clone(),
                in_trash,
            }),
            Err(error) => {
                let error = if trashed.is_empty() {
                    error
                } else {
                    error.context(format!(
                        "Moved {} of {} items to the Trash",
                        trashed.len(),
                        paths.len()
                    ))
                };
                return (trashed, Some(error));
            }
        }
    }
    (trashed, None)
}

fn trash_one(path: &Path) -> Result<PathBuf> {
    // SAFETY: Foundation file APIs are thread-safe. The pool releases the
    // autoreleased URLs and error before returning; only a copied path escapes.
    unsafe {
        let _pool = StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
        let manager: id = msg_send![class!(NSFileManager), defaultManager];
        let url = file_url(manager, path)
            .with_context(|| format!("Could not decode {}", path.display()))?;
        let mut resulting: id = nil;
        let mut error: id = nil;
        let done: bool = msg_send![manager,
            trashItemAtURL: url
            resultingItemURL: &mut resulting
            error: &mut error
        ];
        if !done {
            let message = format!("Could not move {} to the Trash", path.display());
            if let Some(detail) = crate::system::failure_detail(error) {
                return Err(anyhow::Error::msg(detail).context(message));
            }
            bail!(message);
        }
        path_of(resulting)
            .with_context(|| format!("macOS did not report where {} went", path.display()))
    }
}

/// Permanently deletes everything in `trash`, hidden items included. An item
/// that can't be deleted, such as a locked file, doesn't stop the rest.
/// Returns the items deleted and the first failure, if any.
pub(super) fn empty_trash(trash: &Path) -> (HashSet<PathBuf>, Option<anyhow::Error>) {
    let items = fs::read_dir(trash).and_then(|items| items.collect::<io::Result<Vec<_>>>());
    let items = match items {
        Ok(items) => items,
        Err(error) => {
            let error = anyhow::Error::new(error).context("Could not read the Trash");
            return (HashSet::new(), Some(error));
        }
    };
    let total = items.len();
    let mut deleted = HashSet::new();
    let mut failure = None;
    for item in items {
        let path = item.path();
        // The entry's own type: a link is deleted, never what it points to.
        let result = item.file_type().and_then(|kind| {
            if kind.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            }
        });
        match result {
            Ok(()) => {
                deleted.insert(path);
            }
            Err(error) => {
                failure.get_or_insert_with(|| {
                    anyhow::Error::new(error)
                        .context(format!("Could not delete {}", path.display()))
                });
            }
        }
    }
    let failure =
        failure.map(|error| error.context(format!("Deleted {} of {total} items", deleted.len())));
    (deleted, failure)
}

/// Moves a trashed item back where it came from. Refuses if something else
/// now has its name, rather than replacing it.
pub(super) fn put_back(item: &Trashed) -> Result<()> {
    restore_move(&item.in_trash, &item.original)
}

/// Undo and redo must preserve the exact name. For a move between disks
/// use the same verified copy as the original move, including on undo.
pub(super) fn restore_move(from: &Path, to: &Path) -> Result<()> {
    let folder = to.parent().context("Cannot restore the root directory")?;
    let source = fs::symlink_metadata(from)?;
    if source.dev() == fs::metadata(folder)?.dev() {
        return move_item(from, to);
    }
    if fs::symlink_metadata(to).is_ok() {
        bail!("{} already exists", to.display());
    }
    let item = Item::new(from.to_owned(), folder.to_owned(), Transfer::Move);
    transfer_to(&item, source, to.to_owned(), false, false, None)?.context("Move cancelled")?;
    Ok(())
}

/// Publish a staged item or move an item on the same disk.
fn move_item(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        bail!("{} already exists", to.display());
    }
    file_manager(Op::Move, from, to)
}

fn rename_with_flags(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated paths remain alive for the synchronous call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically refuse to replace an existing name on the same volume.
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    rename_with_flags(from, to, libc::RENAME_EXCL)
}

/// Renames `path` within its folder and returns the new path. Refuses empty
/// names, `/`, `.` and `..`, and names already taken by another item; a
/// change of letter case alone is allowed.
pub(super) fn rename(path: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        bail!("“{name}” is not a valid name");
    }
    let folder = path.parent().context("Cannot rename the top of the disk")?;
    let target = folder.join(name);
    if target == path {
        return Ok(target);
    }
    match rename_exclusive(path, &target) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            bail!("“{name}” already exists");
        }
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) => {
            // exFAT lacks RENAME_EXCL. FileManager refuses occupied names and
            // handles case-only changes. Serialize Filetree's fallback renames
            // because the filesystem can't make the check and move atomic.
            static RENAMES: Mutex<()> = Mutex::new(());
            let _guard = RENAMES.lock().unwrap_or_else(PoisonError::into_inner);
            file_manager(Op::Move, path, &target)?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Could not rename {}", path.display()));
        }
    }
    Ok(target)
}

pub(super) enum NewItem {
    File,
    Folder,
}

impl NewItem {
    /// Creates an empty item, numbering its default name if it is taken.
    pub(super) fn create(self, folder: &Path) -> Result<PathBuf> {
        let (name, kind) = match self {
            Self::File => ("untitled", "file"),
            Self::Folder => ("untitled folder", "folder"),
        };
        for number in 1.. {
            let path = if number == 1 {
                folder.join(name)
            } else {
                folder.join(format!("{name} {number}"))
            };
            let created = match self {
                Self::File => fs::File::create_new(&path).map(drop),
                Self::Folder => fs::create_dir(&path),
            };
            match created {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("Could not create a {kind} in {}", folder.display())
                    });
                }
            }
        }
        unreachable!("item numbers do not run out")
    }
}

/// How `transfer` decides between moving and copying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Transfer {
    /// As a Finder drop: move within a volume, copy across volumes.
    Drop,
    /// Always copy, as Option-drop, Paste, and Duplicate do.
    Copy,
    /// Always move, as Option-Command-V does.
    Move,
}

/// One item `transfer` put in place.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Placed {
    pub from: PathBuf,
    pub to: PathBuf,
    pub copied: bool,
    pub replaced: Option<Trashed>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    KeepBoth,
    Skip,
    Replace,
}

pub(super) struct Conflict {
    incoming: fs::Metadata,
    existing: fs::Metadata,
    destination: PathBuf,
}

impl Conflict {
    pub fn description(&self, item: &Item) -> String {
        fn describe(meta: &fs::Metadata, path: &Path, item: &Item) -> String {
            let size = content_size(path, meta, None, || item.is_cancelled())
                .map(crate::file_list::format_size)
                .unwrap_or_else(|_| "Size unavailable".into());
            let modified = meta
                .modified()
                .ok()
                .and_then(crate::file_list::local_date)
                .map(|date| date.format("%b %-d, %Y, %-I:%M:%S %p").to_string())
                .unwrap_or_else(|| "Date unavailable".into());
            format!("{size} · {modified}")
        }
        let warning = if self.existing.is_dir() {
            "Replace moves the entire existing folder to the Trash."
        } else {
            "Replace moves the existing item to the Trash."
        };
        format!(
            "Destination: {}\n\nExisting: {}\nIncoming: {}\n\n{warning}",
            item.folder.display(),
            describe(&self.existing, &self.destination, item),
            describe(&self.incoming, &item.source, item)
        )
    }
}

/// Duplicating in place always creates a copy. Never offer to replace the
/// source itself through a different spelling of its parent.
pub(super) fn conflict(item: &Item) -> Result<Option<Conflict>> {
    let Some(name) = item.source.file_name() else {
        return Ok(None);
    };
    if item.source.parent() == Some(&item.folder)
        || item.source == item.folder
        || item.is_cancelled()
    {
        return Ok(None);
    }
    let destination = item.folder.join(name);
    let existing = match fs::symlink_metadata(&destination) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Could not check {}", destination.display()));
        }
    };
    let incoming = fs::symlink_metadata(&item.source)?;
    if (incoming.dev(), incoming.ino()) == (existing.dev(), existing.ino()) {
        return Ok(None);
    }
    Ok(Some(Conflict {
        incoming,
        existing,
        destination,
    }))
}

/// Exchange the names atomically. Even on process termination the destination
/// holds one complete item. Only trash the displaced item after publication.
fn publish(
    from: &Path,
    to: &Path,
    replacement: Option<&Conflict>,
    mut stage: Option<&mut StagingDir>,
) -> Result<Option<Trashed>> {
    let Some(conflict) = replacement else {
        move_item(from, to)?;
        return Ok(None);
    };
    let incoming = fs::symlink_metadata(from)?;
    anyhow::ensure!(
        conflict.destination == to
            && stamp(&fs::symlink_metadata(to)?) == stamp(&conflict.existing),
        "The destination changed before it could be replaced"
    );
    rename_with_flags(from, to, libc::RENAME_SWAP)
        .with_context(|| format!("Could not safely replace {}", to.display()))?;
    if let Some(dir) = &mut stage {
        dir.keep_contents = true;
    }
    // Swapping names changes ctime. Verify identity, size and mtime before
    // touching either path again, especially across disconnects.
    let unchanged = |path: &Path, before: &fs::Metadata| {
        fs::symlink_metadata(path).is_ok_and(|now| {
            now.dev() == before.dev()
                && now.ino() == before.ino()
                && now.len() == before.len()
                && now.mtime() == before.mtime()
                && now.mtime_nsec() == before.mtime_nsec()
        })
    };
    let verify = || unchanged(from, &conflict.existing) && unchanged(to, &incoming);
    let review = || {
        TransferReview(format!(
            "Replacement needs review. Check {} and {} before retrying",
            to.display(),
            from.display()
        ))
    };
    if !verify() {
        return Err(anyhow::Error::msg(review()));
    }
    match trash_one(from) {
        Ok(in_trash) => Ok(Some(Trashed {
            original: to.to_owned(),
            in_trash,
        })),
        Err(error) => {
            if !verify() || rename_with_flags(from, to, libc::RENAME_SWAP).is_err() {
                return Err(error.context(review()));
            }
            if let Some(dir) = stage {
                dir.keep_contents = false;
            }
            Err(error.context(
                "Could not move the previous item to the Trash. The replacement was rolled back",
            ))
        }
    }
}

/// Retrying a published transfer could create a duplicate or remove a changed item.
#[derive(Debug)]
pub(super) struct TransferReview(String);
impl std::fmt::Display for TransferReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Transfers one selected item to a free name, reporting progress for its contents.
pub(super) fn transfer(
    item: &Item,
    decision: Option<(Conflict, Choice)>,
) -> Result<Option<Placed>> {
    if item.is_cancelled() {
        return Ok(None);
    }
    let path = item.source.as_path();
    let folder = item.folder.as_path();
    let folder_device = fs::metadata(folder)
        .with_context(|| format!("Could not open {}", folder.display()))?
        .dev();
    // Dropping a folder on itself, a common slip, does nothing.
    if folder == path {
        return Ok(None);
    }
    let Some(name) = path.file_name() else {
        return Ok(None);
    };
    let source =
        fs::symlink_metadata(path).with_context(|| format!("Could not find {}", path.display()))?;
    let same_volume = source.dev() == folder_device;
    let copy = match item.mode {
        Transfer::Drop => !same_volume,
        Transfer::Copy => true,
        Transfer::Move => false,
    };
    let in_place = path.parent() == Some(folder);
    if in_place && !copy {
        return Ok(None);
    }
    if folder.starts_with(path)
        || (source.is_dir() && fs::canonicalize(folder)?.starts_with(fs::canonicalize(path)?))
    {
        bail!("Cannot put {} inside itself", path.display());
    }
    let (target, replacement) = match decision {
        Some((_, Choice::Skip)) => return Ok(None),
        Some((_, Choice::KeepBoth)) => (free_name(folder, name, false), None),
        Some((conflict, Choice::Replace)) => {
            let target = folder.join(name);
            anyhow::ensure!(
                stamp(&source) == stamp(&conflict.incoming),
                "The incoming item changed before replacement"
            );
            if conflict.existing.is_dir() {
                let existing = fs::canonicalize(&target)?;
                anyhow::ensure!(
                    !fs::canonicalize(path)?.starts_with(&existing)
                        && !fs::canonicalize(path.parent().context("Missing source folder")?)?
                            .starts_with(&existing),
                    "Cannot replace a folder containing the source"
                );
            }
            (target, Some(conflict))
        }
        None if in_place => (free_name(folder, name, true), None),
        None => (folder.join(name), None),
    };
    transfer_to(
        item,
        source,
        target,
        copy,
        same_volume,
        replacement.as_ref(),
    )
}

fn transfer_to(
    item: &Item,
    source: fs::Metadata,
    target: PathBuf,
    copy: bool,
    same_volume: bool,
    replacement: Option<&Conflict>,
) -> Result<Option<Placed>> {
    let path = item.source.as_path();
    if !item.advance(Status::Preparing { copy }) {
        return Ok(None);
    }
    let replaced;
    if !copy && same_volume {
        if !item.advance(Status::Finalizing) {
            return Ok(None);
        }
        replaced = publish(path, &target, replacement, None)?;
    } else {
        let mut snapshot = (!copy).then(HashMap::new);
        let size = content_size(path, &source, snapshot.as_mut(), || item.is_cancelled());
        let total = if copy {
            size.ok()
        } else {
            Some(size.with_context(|| format!("Could not check {}", path.display()))?)
        };
        if !item.advance(Status::Transferring { copy, total }) {
            return Ok(None);
        }
        let mut stage = StagingDir::new(&item.folder)?;
        let staged = stage
            .path
            .join(target.file_name().context("The destination has no name")?);
        if source.is_dir() || source.is_file() {
            if !copy_with_progress(item, &staged, same_volume)? {
                return Ok(None);
            }
        } else {
            file_manager(Op::Copy, path, &staged)?;
        }
        if !item.advance(Status::Finalizing) {
            return Ok(None);
        }
        replaced = publish(&staged, &target, replacement, Some(&mut stage))?;
        if !copy {
            // Validate every descendant, including entries added after their
            // parent was copied. Keep the published copy on any failure.
            let remove = || -> Result<()> {
                let published = fs::symlink_metadata(&target)?;
                let current = fs::symlink_metadata(path)?;
                let mut now = HashMap::new();
                content_size(path, &current, Some(&mut now), || false)?;
                anyhow::ensure!(
                    stamp(&source) == stamp(&current) && snapshot.as_ref() == Some(&now),
                    "The source changed during the copy"
                );
                anyhow::ensure!(
                    stamp(&published) == stamp(&fs::symlink_metadata(&target)?),
                    "The destination changed during verification"
                );
                // A writer can still race the check. Preserve the original
                // in the source volume's Trash, or leave it in place.
                trash_one(path)?;
                Ok(())
            };
            remove().context(TransferReview(
                "The copy finished, but the original could not be moved to Trash".into(),
            ))?;
        }
    }
    Ok(Some(Placed {
        from: path.to_path_buf(),
        to: target,
        copied: copy,
        replaced,
    }))
}

#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp(meta: &fs::Metadata) -> Stamp {
    Stamp {
        device: meta.dev(),
        inode: meta.ino(),
        bytes: meta.len(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    }
}

/// Counts logical regular-file data without following symbolic links.
fn content_size(
    path: &Path,
    root: &fs::Metadata,
    mut snapshot: Option<&mut HashMap<PathBuf, Stamp>>,
    cancelled: impl Fn() -> bool,
) -> io::Result<u64> {
    if !root.is_dir() {
        return Ok(if root.is_file() { root.len() } else { 0 });
    }
    let mut bytes = 0_u64;
    let mut directories = vec![fs::read_dir(path)?];
    while let Some(entries) = directories.last_mut() {
        if cancelled() {
            return Err(ErrorKind::Interrupted.into());
        }
        let Some(entry) = entries.next() else {
            directories.pop();
            continue;
        };
        let entry = entry?;
        let metadata = entry.metadata()?;
        if let Some(snapshot) = &mut snapshot {
            if metadata.dev() != root.dev() {
                return Err(io::Error::other("The folder contains a mounted volume"));
            }
            snapshot.insert(entry.path(), stamp(&metadata));
        }
        if metadata.is_dir() {
            directories.push(fs::read_dir(entry.path())?);
        } else if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok(bytes)
}

pub(super) fn item_size(path: &Path, metadata: &fs::Metadata) -> io::Result<u64> {
    content_size(path, metadata, None, || false)
}

/// Keeps an incomplete output outside its final name, on the same volume.
struct StagingDir {
    path: PathBuf,
    keep_contents: bool,
}

impl StagingDir {
    fn new(folder: &Path) -> Result<Self> {
        let mut template =
            CString::new(folder.join(".filetree-work-XXXXXX").as_os_str().as_bytes())?
                .into_bytes_with_nul();
        // SAFETY: mkdtemp receives a writable, null-terminated template.
        let stage = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        if stage.is_null() {
            return Err(io::Error::last_os_error())
                .context("Could not prepare the destination folder");
        }
        // SAFETY: mkdtemp returned the modified template, still valid here.
        let name = unsafe { CStr::from_ptr(stage) }.to_bytes();
        Ok(Self {
            path: PathBuf::from(OsStr::from_bytes(name)),
            keep_contents: false,
        })
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let result = if self.keep_contents {
            fs::remove_dir(&self.path)
        } else {
            fs::remove_dir_all(&self.path)
        };
        if let Err(error) = result {
            eprintln!(
                "Could not remove temporary folder {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Writes an archive beside the selection and publishes it after it is complete.
pub(super) fn compress(paths: &[PathBuf]) -> Result<PathBuf> {
    let selected: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let sources: Vec<&Path> = paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| {
            !path
                .ancestors()
                .skip(1)
                .any(|parent| selected.contains(parent))
        })
        .collect();
    let first = sources.first().context("Select files to compress")?;
    let folder = first.parent().context("Cannot archive the top of a disk")?;
    let archive_name = if sources.len() == 1 {
        let mut name = first
            .file_name()
            .context("The source has no name")?
            .to_os_string();
        name.push(".zip");
        name
    } else {
        "Archive.zip".into()
    };
    let target = free_name(folder, &archive_name, false);
    let folder_real = fs::canonicalize(folder)?;
    let mut names = HashSet::new();
    for source in &sources {
        let name = source.file_name().context("The source has no name")?;
        anyhow::ensure!(
            names.insert(name),
            "Two selected items are named {}",
            name.to_string_lossy()
        );
        anyhow::ensure!(
            !fs::symlink_metadata(source)?.is_dir()
                || !folder_real.starts_with(fs::canonicalize(source)?),
            "The archive cannot be created inside a selected folder"
        );
    }
    let stage = StagingDir::new(folder)?;
    let staged = stage.path.join("archive.zip");
    let mut command;
    let first_type = fs::symlink_metadata(first)?.file_type();
    if sources.len() == 1 && !first_type.is_symlink() {
        command = Command::new("/usr/bin/ditto");
        command.args(["-c", "-k", "--sequesterRsrc"]);
        // For a single file --keepParent would also archive its parent name.
        if first_type.is_dir() {
            command.arg("--keepParent");
        }
        command.arg(first).arg(&staged);
    } else {
        command = Command::new("/usr/bin/tar");
        command
            .args(["--format", "zip", "--mac-metadata", "-cf"])
            .arg(&staged);
        for source in sources {
            let parent = source
                .parent()
                .context("Cannot archive the top of a disk")?;
            let name = Path::new(".").join(source.file_name().context("The source has no name")?);
            command.arg("-C").arg(parent).arg(name);
        }
    }
    let output = command.output().context("Could not start compression")?;
    anyhow::ensure!(
        output.status.success(),
        "Could not compress selection. {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    move_item(&staged, &target)?;
    Ok(target)
}

/// A format Convert can write, through macOS's own image I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ImageFormat {
    Jpeg,
    Png,
    Heic,
    Avif,
    Tiff,
}

impl ImageFormat {
    const ALL: [Self; 5] = [Self::Jpeg, Self::Png, Self::Heic, Self::Avif, Self::Tiff];

    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::Heic => "HEIC",
            Self::Avif => "AVIF",
            Self::Tiff => "TIFF",
        }
    }

    fn type_identifier(self) -> &'static CStr {
        match self {
            Self::Jpeg => c"public.jpeg",
            Self::Png => c"public.png",
            Self::Heic => c"public.heic",
            Self::Avif => c"public.avif",
            Self::Tiff => c"public.tiff",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Heic => "heic",
            Self::Avif => "avif",
            Self::Tiff => "tiff",
        }
    }

    fn of(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        Self::ALL.into_iter().find(|format| match format {
            Self::Jpeg => matches!(extension.as_str(), "jpg" | "jpeg"),
            Self::Tiff => matches!(extension.as_str(), "tif" | "tiff"),
            format => extension == format.extension(),
        })
    }
}

/// Whether `path` names an image macOS can read, judged by its extension so
/// the context menu can ask without touching the disk.
pub(super) fn is_convertible_image(path: &Path) -> bool {
    const READABLE: &[&str] = &[
        "jpg", "jpeg", "png", "heic", "heif", "avif", "webp", "jxl", "tif", "tiff", "gif", "bmp",
        "psd", "jp2", "tga", "exr", "dng", "cr2", "cr3", "nef", "arw", "raf", "orf", "rw2",
    ];
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            READABLE
                .iter()
                .any(|readable| extension.eq_ignore_ascii_case(readable))
        })
}

/// The formats this Mac can write, leaving out one every path is already in.
pub(super) fn image_conversions(paths: &[PathBuf]) -> Vec<ImageFormat> {
    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCopyTypeIdentifiers() -> id;
    }
    // SAFETY: the copied array is owned by the StrongPtr, which releases it;
    // the strings are autoreleased into the pool, which outlives their use.
    unsafe {
        let _pool = StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
        let writable = CGImageDestinationCopyTypeIdentifiers();
        if writable == nil {
            return Vec::new();
        }
        let writable = StrongPtr::new(writable);
        ImageFormat::ALL
            .into_iter()
            .filter(|format| {
                !paths
                    .iter()
                    .all(|path| ImageFormat::of(path) == Some(*format))
            })
            .filter(|format| {
                let identifier: id = msg_send![class!(NSString),
                    stringWithUTF8String: format.type_identifier().as_ptr()
                ];
                let contains: BOOL = msg_send![*writable, containsObject: identifier];
                contains == YES
            })
            .collect()
    }
}

/// Writes a copy of the image at `path` in `format` beside it, numbered if
/// the name is taken, and returns where it went.
pub(super) fn convert_image(path: &Path, format: ImageFormat) -> Result<PathBuf> {
    let folder = path.parent().context("Cannot convert the top of a disk")?;
    let mut name = path
        .file_stem()
        .context("The source has no name")?
        .to_os_string();
    name.push(".");
    name.push(format.extension());
    let target = free_name(folder, &name, false);
    let stage = StagingDir::new(folder)?;
    let staged = stage
        .path
        .join(Path::new("converted").with_extension(format.extension()));
    let output = Command::new("/usr/bin/sips")
        .arg("-s")
        .arg("format")
        .arg(OsStr::from_bytes(format.type_identifier().to_bytes()))
        .arg(path)
        .arg("--out")
        .arg(&staged)
        .output()
        .context("Could not start the image converter")?;
    // sips can report a failure on stdout and still exit successfully.
    if !output.status.success() || fs::symlink_metadata(&staged).is_err() {
        let mut detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if detail.is_empty() {
            detail = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        }
        bail!(
            "Could not convert {} to {}. {detail}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            format.label()
        );
    }
    move_item(&staged, &target)?;
    Ok(target)
}

/// Creates a Finder alias, using a bookmark so it can follow a renamed target.
pub(super) fn make_alias(path: &Path) -> Result<PathBuf> {
    let folder = path
        .parent()
        .context("Cannot create an alias beside the top of a disk")?;
    let mut name = path
        .file_name()
        .context("The source has no name")?
        .to_os_string();
    name.push(" alias.alias");
    let target = free_name(folder, &name, false);
    let stage = StagingDir::new(folder)?;
    let staged = stage.path.join("bookmark.alias");
    // SAFETY: Foundation owns the temporary objects until the pool drains.
    unsafe {
        const SUITABLE_FOR_BOOKMARK_FILE: usize = 1 << 10;
        let _pool = StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
        let manager: id = msg_send![class!(NSFileManager), defaultManager];
        let source = file_url(manager, path).context("Could not read the source path")?;
        let destination = file_url(manager, &staged).context("Could not read the alias path")?;
        let mut error: id = nil;
        let bookmark: id = msg_send![source,
            bookmarkDataWithOptions: SUITABLE_FOR_BOOKMARK_FILE
            includingResourceValuesForKeys: nil relativeToURL: nil error: &mut error
        ];
        if bookmark == nil {
            bail!("Could not create an alias for {}", path.display());
        }
        let written: BOOL = msg_send![class!(NSURL),
            writeBookmarkData: bookmark toURL: destination options: 0_usize error: &mut error
        ];
        if written != YES {
            bail!("Could not write the alias for {}", path.display());
        }
    }
    move_item(&staged, &target)?;
    Ok(target)
}

/// Writes to a temporary path. The caller owns publication and cleanup.
fn copy_with_progress(item: &Item, staged: &Path, same_volume: bool) -> Result<bool> {
    if item.is_cancelled() {
        return Ok(false);
    }
    let source = CString::new(item.source.as_os_str().as_bytes())?;
    let destination = CString::new(staged.as_os_str().as_bytes())?;
    let mut context = CopyProgress {
        item,
        finished: 0,
        error: None,
    };
    let mut flags = libc::COPYFILE_METADATA
        | libc::COPYFILE_DATA
        | libc::COPYFILE_RECURSIVE
        | libc::COPYFILE_NOFOLLOW
        | libc::COPYFILE_EXCL
        | libc::COPYFILE_DATA_SPARSE;
    if same_volume {
        flags |= libc::COPYFILE_CLONE;
    }
    // SAFETY: The paths and callback context live until the synchronous
    // copy returns. Each state is released here, after reading errno.
    unsafe {
        let state = libc::copyfile_state_alloc();
        if state.is_null() {
            return Err(io::Error::last_os_error()).context("Could not prepare the copy");
        }
        let setup = libc::copyfile_state_set(
            state,
            libc::COPYFILE_STATE_STATUS_CB as u32,
            (copy_progress as *const ()).cast(),
        );
        let status = if setup == 0 {
            libc::copyfile_state_set(
                state,
                libc::COPYFILE_STATE_STATUS_CTX as u32,
                std::ptr::from_mut(&mut context).cast(),
            )
        } else {
            setup
        };
        let status = if status == 0 {
            libc::copyfile(source.as_ptr(), destination.as_ptr(), state, flags)
        } else {
            status
        };
        let error = context.error.unwrap_or_else(io::Error::last_os_error);
        libc::copyfile_state_free(state);
        if status != 0 {
            if item.is_cancelled() {
                return Ok(false);
            }
            return Err(error).with_context(|| format!("Could not copy {}", item.name()));
        }
    }
    Ok(true)
}

struct CopyProgress<'a> {
    item: &'a Item,
    finished: u64,
    error: Option<io::Error>,
}

unsafe extern "C" fn copy_progress(
    event: libc::c_int,
    stage: libc::c_int,
    state: libc::copyfile_state_t,
    source: *const libc::c_char,
    _: *const libc::c_char,
    context: *mut libc::c_void,
) -> libc::c_int {
    // SAFETY: copyfile calls back synchronously with the context and a live
    // per-file state. The source string is valid for the callback.
    unsafe {
        let context = &mut *context.cast::<CopyProgress<'_>>();
        if context.item.is_cancelled() {
            return libc::COPYFILE_QUIT;
        }
        match (event, stage) {
            (_, libc::COPYFILE_ERR) => {
                // Continuing a recursive error can turn a partial copy into
                // a successful return.
                context.error = Some(io::Error::last_os_error());
                return libc::COPYFILE_QUIT;
            }
            (libc::COPYFILE_COPY_DATA, libc::COPYFILE_PROGRESS) => {
                let mut bytes: libc::off_t = 0;
                if libc::copyfile_state_get(
                    state,
                    libc::COPYFILE_STATE_COPIED as u32,
                    std::ptr::from_mut(&mut bytes).cast(),
                ) == 0
                {
                    context
                        .item
                        .set_bytes(context.finished.saturating_add(bytes.max(0) as u64));
                }
            }
            (libc::COPYFILE_RECURSE_FILE, libc::COPYFILE_FINISH) if !source.is_null() => {
                // Count a whole file once, including clones and sparse regions.
                let source = Path::new(OsStr::from_bytes(CStr::from_ptr(source).to_bytes()));
                if let Ok(metadata) = fs::symlink_metadata(source)
                    && metadata.is_file()
                {
                    context.finished = context.finished.saturating_add(metadata.len());
                    context.item.set_bytes(context.finished);
                }
            }
            _ => {}
        }
    }
    libc::COPYFILE_CONTINUE
}

/// `name` in `folder`, numbered until unused; `duplicate` adds " copy" first.
fn free_name(folder: &Path, name: &std::ffi::OsStr, duplicate: bool) -> PathBuf {
    let name = Path::new(name);
    let stem = name
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = name
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let base = if duplicate {
        format!("{stem} copy")
    } else {
        stem
    };
    let first = if duplicate {
        folder.join(format!("{base}{extension}"))
    } else {
        folder.join(name)
    };
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    (2..)
        .map(|number| folder.join(format!("{base} {number}{extension}")))
        .find(|candidate| fs::symlink_metadata(candidate).is_err())
        .expect("numbers do not run out")
}

enum Op {
    Move,
    Copy,
}

/// An autoreleased file URL for `path`, decoded by Foundation so names that
/// are not UTF-8 work. Call inside an autorelease pool.
pub(super) unsafe fn file_url(manager: id, path: &Path) -> Option<id> {
    // SAFETY: the caller holds an autorelease pool.
    unsafe { file_url_with_type(manager, path, None) }
}

pub(super) unsafe fn file_url_with_type(
    manager: id,
    path: &Path,
    directory: Option<bool>,
) -> Option<id> {
    // URLs identify the item by its path. Avoid NSURL's implicit file
    // type lookup on the caller's thread, including clipboard and drag.
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: the caller holds an autorelease pool; both objects are autoreleased.
    unsafe {
        let string: id = msg_send![manager,
            stringWithFileSystemRepresentation: bytes.as_ptr().cast::<std::ffi::c_char>()
            length: bytes.len()
        ];
        (string != nil).then(|| match directory {
            Some(directory) => {
                msg_send![class!(NSURL), fileURLWithPath: string isDirectory: directory as BOOL]
            }
            None => msg_send![class!(NSURL), fileURLWithPath: string],
        })
    }
}

/// The filesystem path of a file URL, copied out of Foundation.
pub(super) unsafe fn path_of(url: id) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    if url == nil {
        return None;
    }
    // SAFETY: `url` is a live NSURL; the C string is copied before returning.
    unsafe {
        let bytes: *const std::ffi::c_char = msg_send![url, fileSystemRepresentation];
        if bytes.is_null() {
            return None;
        }
        let bytes = std::ffi::CStr::from_ptr(bytes).to_bytes().to_vec();
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
}

/// Moves or copies one item with NSFileManager, which keeps metadata and
/// extended attributes, copies folders whole, and moves across volumes.
fn file_manager(op: Op, from: &Path, to: &Path) -> Result<()> {
    // SAFETY: Foundation file APIs are thread-safe. The pool releases the
    // autoreleased URLs and error before returning.
    unsafe {
        let _pool = StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
        let manager: id = msg_send![class!(NSFileManager), defaultManager];
        let (Some(source), Some(target)) = (file_url(manager, from), file_url(manager, to)) else {
            bail!("Could not decode {}", from.display());
        };
        let mut error: id = nil;
        let done: bool = match op {
            Op::Move => msg_send![manager, moveItemAtURL: source toURL: target error: &mut error],
            Op::Copy => msg_send![manager, copyItemAtURL: source toURL: target error: &mut error],
        };
        if !done {
            let action = match op {
                Op::Move => "move",
                Op::Copy => "copy",
            };
            let message = format!("Could not {action} {} to {}", from.display(), to.display());
            if let Some(detail) = crate::system::failure_detail(error) {
                return Err(anyhow::Error::msg(detail).context(message));
            }
            bail!(message);
        }
    }
    Ok(())
}

/// The text Copy Path puts on the clipboard: one path per line.
pub(super) fn path_text(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        extraction::{Arrivals, Extractions, Zip},
        file_list::FileEntry,
    };

    #[test]
    fn folder_rename_preserves_contents_and_refuses_an_occupied_name() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = NewItem::Folder.create(&scratch.path).unwrap();
        fs::write(folder.join("note"), "keep").unwrap();
        let occupied = scratch.path.join("occupied");
        fs::create_dir(&occupied).unwrap();

        assert!(rename(&folder, "occupied").is_err());
        assert!(occupied.is_dir());
        let renamed = rename(&folder, "photos").unwrap();
        assert!(!folder.exists());
        assert_eq!(fs::read_to_string(renamed.join("note")).unwrap(), "keep");
    }

    #[test]
    fn simultaneous_renames_preserve_both_files() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let a = scratch.path.join("left");
        let b = scratch.path.join("right");
        let start = std::sync::Barrier::new(2);
        for _ in 0..100 {
            fs::write(&a, "a").unwrap();
            fs::write(&b, "b").unwrap();
            let (left, right) = std::thread::scope(|scope| {
                let left = scope.spawn(|| {
                    start.wait();
                    rename(&a, "result")
                });
                start.wait();
                let right = rename(&b, "result");
                (left.join().unwrap(), right)
            });
            let (result, expected, original, other) = match (left, right) {
                (Ok(path), Err(_)) => (path, "a", &b, "b"),
                (Err(_), Ok(path)) => (path, "b", &a, "a"),
                pair => panic!("expected exactly one successful rename: {pair:?}"),
            };
            assert_eq!(fs::read_to_string(&result).unwrap(), expected);
            assert_eq!(fs::read_to_string(original).unwrap(), other);
            fs::remove_file(result).unwrap();
        }
    }

    #[test]
    fn case_only_rename_changes_the_name_on_disk() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let path = scratch.path.join("file.txt");
        fs::write(&path, "a").unwrap();
        let renamed = rename(&path, "File.txt").unwrap();
        assert_eq!(fs::read_to_string(renamed).unwrap(), "a");
        assert!(
            fs::read_dir(&scratch.path)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == "File.txt")
        );
    }

    #[test]
    fn copy_replacement_preserves_both_versions_and_cleans_up() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = scratch.path.join("destination");
        fs::create_dir(&folder).unwrap();
        let name = format!("filetree-copy-{}.txt", std::process::id());
        let source = scratch.path.join(&name);
        let target = folder.join(&name);
        fs::write(&source, "new").unwrap();
        fs::write(&target, "previous").unwrap();
        let item = Item::new(source.clone(), folder.clone(), Transfer::Copy);
        let decision = (conflict(&item).unwrap().unwrap(), Choice::Replace);
        let placed = transfer(&item, Some(decision)).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), "new");
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        fs::rename(&target, scratch.path.join("saved")).unwrap();
        put_back(&placed.replaced.unwrap()).unwrap();
        assert_eq!(fs::read_to_string(target).unwrap(), "previous");
    }

    #[test]
    fn invalid_settings_are_preserved_across_repeated_loads() {
        use crate::storage::{self, UserSettings};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let path = scratch.path.join("settings.json");
        fs::write(&path, b"{").unwrap();
        assert_eq!(
            storage::load::<UserSettings>(&path),
            UserSettings::default()
        );
        fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            storage::load::<UserSettings>(&path),
            UserSettings::default()
        );
        let settings = UserSettings {
            mute_sounds: true,
            ..Default::default()
        };
        storage::save(&path, &settings).unwrap();
        assert_eq!(storage::load::<UserSettings>(&path), settings);
        assert_eq!(fs::read(path.with_extension("invalid.json")).unwrap(), b"{");
        assert_eq!(
            fs::read(path.with_extension("invalid-2.json")).unwrap(),
            [0xff]
        );
    }

    #[test]
    fn path_suggestions_prioritize_exact_then_prefix_then_substring() {
        use crate::path_completion::{completions, read_children};
        use std::sync::atomic::AtomicBool;
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let home = &scratch.path;
        for name in ["arch", "archive", "march", ".arch", "archer"] {
            fs::write(home.join(name), "").unwrap();
        }
        for n in 0..20 {
            fs::write(home.join(format!("other-{n}")), "").unwrap();
        }
        let children = read_children(home, &AtomicBool::new(false));
        let labels = |query, hidden| {
            completions(query, home, &children, hidden)
                .into_iter()
                .map(|row| row.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels("~/arch", false),
            ["~/arch", "~/archer", "~/archive", "~/march"]
        );
        assert_eq!(labels("~/.ar", false), ["~/.arch"]);
        assert_eq!(labels("~/ARCH", true).len(), 5);
        assert_eq!(labels("~/", false).len(), 8);
        assert!(read_children(home, &AtomicBool::new(true)).is_empty());
    }

    #[test]
    fn converts_a_copy_beside_the_original_without_overwriting() {
        // A 1×1 PNG.
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let source = scratch.path.join("Photo.PNG");
        let taken = scratch.path.join("Photo.jpg");
        fs::write(&source, PNG).unwrap();
        fs::write(&taken, "keep this").unwrap();

        let offered = image_conversions(std::slice::from_ref(&source));
        assert!(offered.contains(&ImageFormat::Jpeg));
        assert!(!offered.contains(&ImageFormat::Png));

        let converted = convert_image(&source, ImageFormat::Jpeg).unwrap();

        assert_eq!(converted, scratch.path.join("Photo 2.jpg"));
        assert!(
            fs::read(&converted)
                .unwrap()
                .starts_with(&[0xff, 0xd8, 0xff])
        );
        assert_eq!(fs::read(&source).unwrap(), PNG);
        assert_eq!(fs::read_to_string(&taken).unwrap(), "keep this");
        assert!(convert_image(&taken, ImageFormat::Png).is_err());
        assert_eq!(fs::read_dir(&scratch.path).unwrap().count(), 3);
    }

    #[test]
    fn new_file_skips_taken_names_without_overwriting_them() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let existing = scratch.path.join("untitled");
        let existing_folder = scratch.path.join("untitled 2");
        fs::write(&existing, "keep this").unwrap();
        fs::create_dir(&existing_folder).unwrap();

        let created = NewItem::File.create(&scratch.path).unwrap();

        assert_eq!(created, scratch.path.join("untitled 3"));
        assert!(fs::read(created).unwrap().is_empty());
        assert_eq!(fs::read_to_string(existing).unwrap(), "keep this");
        assert!(existing_folder.is_dir());
    }

    #[test]
    fn reads_finder_tags_and_keeps_custom_colors_through_edits() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let path = scratch.path.join("Tagged.txt");
        fs::write(&path, "fixture").unwrap();
        let paths = std::slice::from_ref(&path);
        assert!(crate::file_tags::read(&path).unwrap().is_empty());
        let fixture = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><array>{}<string>Workshop&#10;4</string><string>Note&#10;0</string><string>Green&#10;2</string></array></plist>",
            " ".repeat(600),
        );
        let native_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path and byte buffer are live and belong to this fixture.
        assert_eq!(
            unsafe {
                libc::setxattr(
                    native_path.as_ptr(),
                    c"com.apple.metadata:_kMDItemUserTags".as_ptr(),
                    fixture.as_ptr().cast(),
                    fixture.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            },
            0
        );

        let tags = crate::file_tags::read(&path).unwrap();
        assert_eq!(tags[0].name, "Workshop");
        assert!(tags[0].color.is_some());
        assert_eq!(tags[1].name, "Note");
        assert!(tags[1].color.is_none());
        assert_eq!(tags[2].name, "Green");
        assert_ne!(tags[0].color, tags[2].color);

        crate::file_tags::set(paths, "Red", true).unwrap();
        crate::file_tags::set(paths, "Green", false).unwrap();
        let updated = crate::file_tags::read(&path).unwrap();
        assert_eq!(&updated[..2], &tags[..2]);
        assert_eq!(updated[2].name, "Red");
        assert!(updated[2].color.is_some());
        assert!(
            crate::file_tags::choices(paths)
                .unwrap()
                .iter()
                .any(|(tag, checked)| *tag == tags[0] && *checked)
        );
    }

    #[test]
    fn trash_reports_the_failed_path_and_leaves_later_items_alone() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let missing = scratch.path.join("missing");
        let later = scratch.path.join("later");
        fs::write(&later, "untouched").unwrap();
        let (removed, error) = trash(&[missing.clone(), later.clone()]);
        assert!(removed.is_empty());
        assert!(format!("{:#}", error.unwrap()).contains(&missing.display().to_string()));
        assert_eq!(fs::read_to_string(later).unwrap(), "untouched");
    }

    #[test]
    fn emptying_the_trash_spares_link_targets_and_continues_past_failures() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let outside = scratch.path.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "kept").unwrap();
        let trash = scratch.path.join("trash");
        let stuck = trash.join("stuck");
        fs::create_dir_all(&stuck).unwrap();
        fs::write(stuck.join("file"), "").unwrap();
        fs::create_dir_all(trash.join("folder/nested")).unwrap();
        fs::write(trash.join(".hidden"), "").unwrap();
        symlink(&outside, trash.join("link")).unwrap();
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o500)).unwrap();

        let (deleted, error) = empty_trash(&trash);
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            deleted,
            ["folder", ".hidden", "link"]
                .map(|name| trash.join(name))
                .into()
        );
        assert!(format!("{:#}", error.unwrap()).contains(&stuck.display().to_string()));
        assert_eq!(fs::read_dir(&trash).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "kept");

        let (deleted, error) = empty_trash(&trash);
        assert!(error.is_none());
        assert_eq!(deleted, [stuck].into());
    }

    #[test]
    fn emptying_the_trash_forgets_only_the_undo_of_deleted_items() {
        use crate::undo::{Change, Step, UndoHistory};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let trash = scratch.path.join("trash");
        fs::create_dir(&trash).unwrap();
        let in_trash = trash.join("deleted");
        let taken_out = scratch.path.join("taken out");
        fs::write(&in_trash, "").unwrap();
        fs::write(&taken_out, "").unwrap();
        let moved = Step::Moved {
            from: trash.join("taken out"),
            to: taken_out,
        };
        let mut history = UndoHistory::default();
        history.record(Change::new(vec![moved.clone()]));
        history.record(Change::trashed(vec![Trashed {
            original: scratch.path.join("deleted"),
            in_trash,
        }]));
        let (deleted, _) = empty_trash(&trash);
        history.forget_deleted(&deleted);
        assert!(history.take_undo().unwrap().steps().eq([&moved]));
        assert!(history.take_undo().is_none());
    }

    #[test]
    fn partial_undo_reports_the_conflict_and_redoes_only_the_success() {
        use crate::undo::{Change, Step};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let before = scratch.path.join("before");
        let after = scratch.path.join("after");
        let occupied = scratch.path.join("occupied");
        let other = scratch.path.join("other");
        fs::write(&after, "first").unwrap();
        fs::write(&other, "second").unwrap();
        let change = Change::new(vec![
            Step::Moved {
                from: before.clone(),
                to: after.clone(),
            },
            Step::Moved {
                from: occupied.clone(),
                to: other.clone(),
            },
        ])
        .unwrap();
        fs::write(&occupied, "unrelated").unwrap();
        let (redo, error) = change.revert();
        let detail = format!("{:#}", error.unwrap());
        assert!(detail.contains("1 of 2"));
        assert!(detail.contains(&occupied.display().to_string()));
        assert_eq!(fs::read_to_string(&before).unwrap(), "first");
        assert!(!after.exists());
        let (_, error) = redo.unwrap().revert();
        assert!(error.is_none());
        assert_eq!(fs::read_to_string(after).unwrap(), "first");
        assert!(!before.exists());
        assert_eq!(fs::read_to_string(other).unwrap(), "second");
        assert_eq!(fs::read_to_string(occupied).unwrap(), "unrelated");
    }

    #[test]
    fn undo_refuses_a_replacement_at_the_same_path() {
        use crate::undo::{Change, Step};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let current = scratch.path.join("current");
        let original = scratch.path.join("original");
        fs::write(&current, "original contents").unwrap();
        let change = Change::new(vec![Step::Moved {
            from: original.clone(),
            to: current.clone(),
        }])
        .unwrap();
        fs::rename(&current, scratch.path.join("elsewhere")).unwrap();
        fs::write(&current, "different file").unwrap();
        let (inverse, error) = change.revert();
        assert!(error.is_some() && inverse.is_none());
        assert!(!original.exists());
        assert_eq!(fs::read_to_string(&current).unwrap(), "different file");
    }

    #[test]
    fn disconnect_forgets_both_ends_of_a_move_but_keeps_unrelated_undo() {
        use crate::undo::{Change, Step, UndoHistory};
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let volume = scratch.path.join("Drive");
        fs::create_dir(&volume).unwrap();
        let local = scratch.path.join("local");
        let moved = scratch.path.join("moved");
        fs::write(&local, "").unwrap();
        fs::write(&moved, "").unwrap();
        let mut history = UndoHistory::default();
        history.record(Change::new(vec![
            Step::Placed(local.clone()),
            Step::Moved {
                from: volume.join("moved"),
                to: moved,
            },
        ]));
        history.undone(Change::new(vec![Step::Placed(volume.clone())]));
        history.forget_volume(&volume);
        assert!(history.take_redo().is_none());
        assert!(
            history
                .take_undo()
                .unwrap()
                .steps()
                .eq([&Step::Placed(local)])
        );
    }

    #[test]
    fn changing_nested_contents_invalidates_a_move() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let dir = scratch.path.join("folder");
        fs::create_dir(&dir).unwrap();
        let child = dir.join("file");
        fs::write(&child, "before").unwrap();
        let snapshot = || {
            let mut tree = HashMap::new();
            content_size(
                &scratch.path,
                &fs::metadata(&scratch.path).unwrap(),
                Some(&mut tree),
                || false,
            )
            .unwrap();
            tree
        };
        let before = snapshot();
        assert!(before == snapshot());
        fs::write(child, "an edit during copying").unwrap();
        assert!(before != snapshot());
    }

    #[test]
    fn conflict_choices_preserve_the_original_until_a_verified_replace() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = scratch.path.join("destination");
        fs::create_dir(&folder).unwrap();
        let path = scratch.path.join("sample.txt");
        let existing = folder.join("sample.txt");
        fs::write(&path, "incoming").unwrap();
        fs::write(&existing, "old").unwrap();
        let item = Item::new(path.clone(), folder.clone(), Transfer::Copy);
        let collision = || conflict(&item).unwrap().unwrap();
        let detail = collision().description(&item);
        assert!(detail.contains("8 B") && detail.contains("3 B"));
        assert!(
            transfer(&item, Some((collision(), Choice::Skip)))
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        let both = transfer(&item, Some((collision(), Choice::KeepBoth)))
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&both.to).unwrap(), "incoming");
        assert_eq!(fs::read_to_string(&existing).unwrap(), "old");
        let decision = (collision(), Choice::Replace);
        fs::write(&existing, "changed while deciding").unwrap();
        assert!(transfer(&item, Some(decision)).is_err());
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "changed while deciding"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "incoming");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    }

    #[test]
    fn replacing_a_file_by_moving_can_be_undone() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = scratch.path.join("destination");
        fs::create_dir(&folder).unwrap();
        let name = format!("filetree-test-{}.txt", std::process::id());
        let source = scratch.path.join(&name);
        let target = folder.join(&name);
        fs::write(&source, "new").unwrap();
        fs::write(&target, "previous").unwrap();
        let item = Item::new(source.clone(), folder, Transfer::Move);
        let decision = (conflict(&item).unwrap().unwrap(), Choice::Replace);
        let placed = transfer(&item, Some(decision)).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(!source.exists());
        let undo = crate::undo::Change::transferred(vec![placed]).unwrap();
        let (_, error) = undo.revert();
        assert!(error.is_none(), "{error:?}");
        assert_eq!(fs::read_to_string(&source).unwrap(), "new");
        assert_eq!(fs::read_to_string(&target).unwrap(), "previous");
    }

    #[test]
    fn retry_moves_only_the_failed_item_and_leaves_cancelled_files_alone() {
        use crate::transfers::{self, Transfers};
        use futures::FutureExt;
        use std::sync::Arc;
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = scratch.path.join("destination");
        fs::create_dir(&folder).unwrap();
        let missing = scratch.path.join("missing");
        let good = scratch.path.join("good");
        let cancelled = scratch.path.join("cancelled");
        fs::write(&good, "ready").unwrap();
        fs::write(&cancelled, "untouched").unwrap();
        let items: Vec<_> = [&missing, &good, &cancelled]
            .into_iter()
            .map(|path| Arc::new(Item::new(path.clone(), folder.clone(), Transfer::Move)))
            .collect();
        let mut panel = Transfers::default();
        let batch = panel.start(items.clone());
        items[2].cancel();
        let change = transfers::run(items).now_or_never().unwrap().unwrap();
        assert_eq!(change.steps().count(), 1);
        panel.finish(batch);
        assert_eq!(fs::read_to_string(folder.join("good")).unwrap(), "ready");
        fs::write(&missing, "recovered").unwrap();
        let failed = panel.take_failed();
        assert_eq!(failed.len(), 1);
        transfers::run(failed).now_or_never().unwrap().unwrap();
        assert!(!missing.exists());
        assert_eq!(fs::read_to_string(cancelled).unwrap(), "untouched");
        assert_eq!(
            fs::read_to_string(folder.join("missing")).unwrap(),
            "recovered"
        );
        assert_eq!(fs::read_dir(folder).unwrap().count(), 2);
    }

    #[test]
    fn search_distinguishes_a_full_page_from_more_matches() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let root = scratch.path.join("search");
        fs::create_dir(&root).unwrap();
        for name in ["pattern-a.txt", "pattern-b.txt", "pattern-c.txt"] {
            fs::write(root.join(name), "").unwrap();
        }
        let index = crate::search_index::FolderIndex::build(
            &root,
            &scratch.path,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        let exact = index.search("pattern limit:3").unwrap();
        assert_eq!(exact.paths.len(), 3);
        assert!(!exact.truncated);
        let limited = index.search("pattern limit:2").unwrap();
        assert_eq!(limited.paths.len(), 2);
        assert!(limited.truncated);
    }

    #[test]
    fn archives_multiple_items_without_replacing_an_existing_archive() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let first = scratch.path.join("first.txt");
        let second = scratch.path.join("second.txt");
        let existing = scratch.path.join("Archive.zip");
        fs::write(&first, "first input").unwrap();
        fs::write(&second, "second input").unwrap();
        fs::write(&existing, "keep this").unwrap();

        let archive = compress(&[first, second]).unwrap();
        assert_eq!(archive.file_name().unwrap(), "Archive 2.zip");
        assert_eq!(fs::read_to_string(existing).unwrap(), "keep this");
        let listing = Command::new("/usr/bin/tar")
            .arg("-tf")
            .arg(archive)
            .output()
            .unwrap();
        assert!(listing.status.success());
        let entries = String::from_utf8(listing.stdout).unwrap();
        assert!(entries.lines().any(|name| name.ends_with("first.txt")));
        assert!(entries.lines().any(|name| name.ends_with("second.txt")));
    }

    #[test]
    fn single_file_zip_extracts_without_its_parent_folder() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let source = scratch.path.join("notes.txt");
        fs::write(&source, "original").unwrap();
        let archive = compress(&[source]).unwrap();
        let destination = scratch.path.join("expanded");
        assert!(
            Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(archive)
                .arg(&destination)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::read_to_string(destination.join("notes.txt")).unwrap(),
            "original"
        );
    }

    #[test]
    fn expanded_folder_follows_its_zip_even_with_an_older_date_and_a_different_name() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let folder = scratch.path.join("typeface-v1.000");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("font.otf"), "font").unwrap();
        let archive = scratch.path.join("typeface-v1.0.zip");
        fs::rename(compress(std::slice::from_ref(&folder)).unwrap(), &archive).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        let mut extractions = Extractions::default();
        let other = scratch.path.join("unrelated");
        fs::write(&other, "other").unwrap();
        let selected = HashSet::from([archive.as_path()]);
        let mut entries = vec![
            FileEntry::read(archive.clone()),
            FileEntry::read(other.clone()),
        ];
        extractions.expect(Zip::read(&archive).unwrap(), &entries);
        let mut order = vec![0, 1];
        assert_eq!(
            extractions.arrange(&entries, &mut order, &selected),
            Arrivals::default()
        );
        assert_eq!(order, [0, 1]);

        assert!(
            Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(&archive)
                .arg(&scratch.path)
                .status()
                .unwrap()
                .success()
        );
        assert!(folder.join("font.otf").is_file());
        entries.push(FileEntry::read(folder.clone()));
        order.push(2);
        assert_eq!(
            extractions.arrange(&entries, &mut order, &selected),
            Arrivals {
                count: 1,
                select: Some(1)
            }
        );
        assert_eq!(order, [0, 2, 1]);

        // Re-reading after another change must not reselect the result.
        let mut refreshed = [2, 1, 0];
        assert_eq!(
            extractions.arrange(&entries, &mut refreshed, &selected),
            Arrivals::default()
        );
        assert_eq!(refreshed, [1, 0, 2]);

        extractions.expect(Zip::read(&archive).unwrap(), &entries);
        let copy = scratch.path.join("typeface-v1.000 2");
        fs::create_dir(&copy).unwrap();
        entries.push(FileEntry::read(copy));
        let mut order = [0, 1, 2, 3];
        let changed_selection = HashSet::from([other.as_path()]);
        assert_eq!(
            extractions.arrange(&entries, &mut order, &changed_selection),
            Arrivals {
                count: 1,
                select: None
            }
        );
        assert_eq!(order, [0, 3, 2, 1]);
        assert_eq!(
            extractions.arrange(&entries, &mut order, &changed_selection),
            Arrivals::default()
        );
    }

    #[test]
    fn multi_item_zip_expands_into_a_folder_named_after_the_archive() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let a = scratch.path.join("one");
        let b = scratch.path.join("two");
        fs::write(&a, []).unwrap();
        fs::write(&b, []).unwrap();
        let archive = compress(&[a, b]).unwrap();
        let mut extractions = Extractions::default();
        extractions.expect(
            Zip::read(&archive).unwrap(),
            &[FileEntry::read(archive.clone())],
        );
        let folder = scratch.path.join("Archive");
        fs::create_dir(&folder).unwrap();
        let entries = [FileEntry::read(folder), FileEntry::read(archive.clone())];
        let mut order = [0, 1];
        let selected = HashSet::from([archive.as_path()]);
        assert_eq!(
            extractions.arrange(&entries, &mut order, &selected),
            Arrivals {
                count: 1,
                select: Some(1)
            }
        );
        assert_eq!(order, [1, 0]);
    }

    #[test]
    fn automatic_reveal_preserves_a_new_selection_in_either_event_order() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let output = scratch.path.join("notes.txt");
        let other = scratch.path.join("other.txt");
        fs::write(&output, "notes").unwrap();
        fs::write(&other, "other").unwrap();
        let archive = compress(std::slice::from_ref(&output)).unwrap();
        fs::remove_file(&output).unwrap();
        for reveal_first in [true, false] {
            let mut extractions = Extractions::default();
            let mut entries = vec![
                FileEntry::read(archive.clone()),
                FileEntry::read(other.clone()),
            ];
            extractions.expect(Zip::read(&archive).unwrap(), &entries);
            assert!(!extractions.consume_reveal(&other));
            fs::write(&output, "notes").unwrap();
            entries.push(FileEntry::read(output.clone()));
            if reveal_first {
                assert!(extractions.consume_reveal(&output));
            }
            let mut order = [0, 1, 2];
            let selected = HashSet::from([other.as_path()]);
            assert_eq!(
                extractions.arrange(&entries, &mut order, &selected),
                Arrivals {
                    count: 1,
                    select: None
                }
            );
            assert_eq!(order, [0, 2, 1]);
            if !reveal_first {
                assert!(extractions.consume_reveal(&output));
            }
            // A subsequent explicit Show in Finder must still work.
            assert!(!extractions.consume_reveal(&output));
            fs::remove_file(&output).unwrap();
        }
    }

    #[test]
    fn overlapping_zips_keep_both_results_and_select_the_final_row() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let mut entries = Vec::new();
        let mut outputs = Vec::new();
        for name in ["first", "second"] {
            let path = scratch.path.join(name);
            fs::write(&path, name).unwrap();
            entries.push(FileEntry::read(
                compress(std::slice::from_ref(&path)).unwrap(),
            ));
            fs::remove_file(&path).unwrap();
            outputs.push(path);
        }
        let mut extractions = Extractions::default();
        for entry in &entries {
            extractions.expect(Zip::read(&entry.path).unwrap(), &entries);
        }
        let archive = entries[0].path.clone();
        let selected = HashSet::from([archive.as_path()]);
        for path in outputs {
            fs::write(&path, "expanded").unwrap();
            entries.push(FileEntry::read(path));
        }
        // The second output moves from above the first ZIP to below it.
        let mut order = [3, 0, 1, 2];
        assert_eq!(
            extractions.arrange(&entries, &mut order, &selected),
            Arrivals {
                count: 2,
                select: Some(1)
            }
        );
        assert_eq!(order, [0, 2, 1, 3]);
        let mut refreshed = [1, 0, 3, 2];
        assert_eq!(
            extractions.arrange(&entries, &mut refreshed, &selected),
            Arrivals::default()
        );
        assert_eq!(refreshed, [1, 3, 0, 2]);
    }

    #[test]
    fn overlapping_opens_of_one_zip_reserve_numbered_results() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let file = scratch.path.join("notes.txt");
        fs::write(&file, "original").unwrap();
        let archive = compress(std::slice::from_ref(&file)).unwrap();
        let existing = scratch.path.join("notes 3.txt");
        fs::write(&existing, "existing").unwrap();
        let mut entries = vec![
            FileEntry::read(archive.clone()),
            FileEntry::read(file),
            FileEntry::read(existing),
        ];
        let mut extractions = Extractions::default();
        for _ in 0..2 {
            extractions.expect(Zip::read(&archive).unwrap(), &entries);
        }
        let mut order = vec![0, 1, 2];
        for number in [4, 2] {
            let copy = scratch.path.join(format!("notes {number}.txt"));
            fs::write(&copy, "copy").unwrap();
            assert!(extractions.consume_reveal(&copy));
            order.push(entries.len());
            entries.push(FileEntry::read(copy));
            assert_eq!(
                extractions.arrange(&entries, &mut order, &HashSet::new()),
                Arrivals {
                    count: 1,
                    select: None
                }
            );
        }
        assert_eq!(order, [0, 3, 4, 1, 2]);
    }

    #[test]
    fn makes_finder_alias_that_resolves_to_the_original() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let source = scratch.path.join("Example.txt");
        fs::write(&source, "hello").unwrap();
        let alias = make_alias(&source).unwrap();
        assert_ne!(alias, source);
        assert!(alias.is_file());
        // SAFETY: Foundation URLs and the resolved bookmark remain in the pool.
        unsafe {
            let _pool = StrongPtr::new(msg_send![class!(NSAutoreleasePool), new]);
            let manager: id = msg_send![class!(NSFileManager), defaultManager];
            let url = file_url(manager, &alias).unwrap();
            let resolved: id = msg_send![class!(NSURL),
                URLByResolvingAliasFileAtURL: url options: (1_usize << 8) error: nil
            ];
            assert_eq!(
                path_of(resolved).unwrap().canonicalize().unwrap(),
                source.canonicalize().unwrap()
            );
        }
    }

    #[test]
    fn finds_installed_workflows_that_accept_the_selection_type() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let workflow = scratch
            .path
            .join("Library/Services/Example.workflow/Contents");
        fs::create_dir_all(&workflow).unwrap();
        fs::write(workflow.join("Info.plist"), r#"
<plist version="1.0"><dict><key>NSServices</key><array><dict>
<key>NSMenuItem</key><dict><key>default</key><string>Filetree Example</string></dict>
<key>NSSendFileTypes</key><array><string>public.text</string></array>
<key>NSRequiredContext</key><dict><key>NSApplicationIdentifier</key><string>com.apple.finder</string></dict>
</dict></array></dict></plist>"#).unwrap();
        let text_file = scratch.path.join("example.txt");
        fs::write(&text_file, "fixture").unwrap();
        let text_actions = crate::native_file_menu::workflows(&scratch.path, &[text_file]);
        assert!(
            text_actions
                .iter()
                .any(|action| action.path.starts_with(&scratch.path))
        );

        let selected_folder = scratch.path.join("Folder");
        fs::create_dir(&selected_folder).unwrap();
        let folder_actions = crate::native_file_menu::workflows(&scratch.path, &[selected_folder]);
        assert!(
            !folder_actions
                .iter()
                .any(|action| action.path.starts_with(&scratch.path))
        );
    }

    #[test]
    fn finds_file_input_services_from_app_manifests() {
        let scratch = StagingDir::new(&std::env::temp_dir()).unwrap();
        let app = scratch
            .path
            .join("Applications/Utilities/Example.app/Contents");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("Info.plist"), r#"
<plist version="1.0"><dict><key>NSServices</key><array>
<dict><key>NSMenuItem</key><dict><key>default</key><string>Filetree Fixture Service</string></dict>
<key>NSSendFileTypes</key><array><string>public.folder</string></array></dict>
<dict><key>NSMenuItem</key><dict><key>default</key><string>Filetree Text Only Fixture</string></dict>
<key>NSSendTypes</key><array><string>public.utf8-plain-text</string></array></dict>
</array></dict></plist>"#).unwrap();
        let services =
            crate::native_file_menu::services(&scratch.path, std::slice::from_ref(&scratch.path));
        assert!(
            services
                .iter()
                .any(|name| name == "Filetree Fixture Service")
        );
        assert!(
            !services
                .iter()
                .any(|name| name == "Filetree Text Only Fixture")
        );
    }
}
