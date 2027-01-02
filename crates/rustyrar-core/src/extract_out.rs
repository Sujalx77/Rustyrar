//! The one place that writes extracted entries to disk.
//!
//! Archives are untrusted, so these rules hold for every format:
//! - A path never leaves the destination, and nothing is written through a link from the archive:
//!   links are created in `finish()`, after every file.
//! - A file is written beside its target under a temporary name and renamed when it is complete.
//! - A folder is never replaced, and no file is replaced without a decision (see `decide`). That can
//!   be old when the file is replaced, so it is confirmed then (see `ReplaceCheck` and `place`).
//! - The files that the archive is read from are never replaced (see `add_volumes`).
//! - An extraction that does not succeed removes what it made (see `clean_up`).
//! - A file of the user that cannot go back to its name is always reported (see `LeftFile`).
//! - What is made gets the "downloaded from the internet" mark of the archive (see `DownloadMark`).

// `FileId` can only be copied on some systems.
#![allow(clippy::clone_on_copy)]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use tempfile::{NamedTempFile, TempPath};

use crate::RustyRarError;
use crate::download_mark::{DownloadMark, LOST};
use crate::formats::link_notes::MAX_LINKS;
use crate::long_path::long_path;
use crate::model::{
    ArchiveFormat, ConflictChoice, ExtractedEntry, LeftFile, OperationSummary, SkippedEntry,
};
use crate::progress::{CancelToken, ProgressTracker, TrackedWriter};
use crate::security::{clean_entry_path, is_windows_reserved_name, normalize_archive_entry_path};
use crate::volume::{Reserved, reserve_and_persist};

/// Asked with the path that already exists. Only one question is open at a time.
pub type ConflictHandler<'a> = &'a (dyn Fn(&Path) -> ConflictChoice + Sync);

/// Asked immediately before the file or link at this path is replaced, which can be long after the
/// `ConflictHandler` agreed to it. `false` keeps it, and the new one gets a number. The answer must
/// come at once, without the user. Never runs at the same time as the `ConflictHandler`.
pub type ReplaceCheck<'a> = &'a (dyn Fn(&Path) -> bool + Sync);

/// File details stored in the archive. They are restored on macOS and Linux only.
#[derive(Default, Clone, Copy)]
pub struct EntryMeta {
    pub mode: Option<u32>,
    pub modified: Option<SystemTime>,
}

/// Writes the entries of one archive below one destination folder. Can be shared by threads.
///
/// When one name occurs several times, the last one to be opened wins, whatever the order of the
/// commits. So entries must be opened in archive order where that matters.
///
/// Dropping it before `finish()` has succeeded removes everything that it made.
pub struct Extractor<'a> {
    dest: PathBuf,
    /// `dest` with all links resolved.
    root: PathBuf,
    overwrite: bool,
    on_conflict: Option<ConflictHandler<'a>>,
    may_replace: Option<ReplaceCheck<'a>>,
    pub(crate) tracker: &'a ProgressTracker,
    pub(crate) cancel: &'a CancelToken,
    state: Mutex<State>,
    /// The mark for everything that is made.
    mark: OnceLock<Mark>,
    /// Set when the mark could not be read, or not be set on a folder. For files see
    /// `State::unmarked`.
    mark_lost: AtomicBool,
    /// The system keeps names like `con.txt` for devices. A field so that this can be tested on every
    /// system.
    has_device_names: bool,
    /// Set when nothing can fail any more, so that the result is kept.
    succeeded: bool,
    /// Filled by `clean_up`, for the error. Outlives this.
    left: LeftFiles,
}

type LeftFiles = Arc<Mutex<Vec<LeftFile>>>;

struct Mark {
    value: DownloadMark,
    /// The disk keeps the attributes of `x` in a file `._x`. Only on macOS.
    beside: bool,
}

#[derive(Default)]
struct State {
    next_seq: u64,
    /// Where each entry was written, by `Slot::key`.
    placed: HashMap<String, Placed>,
    /// Every file and folder made by this extraction. Tells them from what was there before.
    written: HashSet<FileId>,
    /// The files and links among them, as they were made.
    made: HashMap<FileId, Identity>,
    /// Those files and links that have a number. Such a name can also be that of another entry, which
    /// must not replace them: nobody would learn that the numbered one is gone. A hard link has the
    /// identity of its file, so then the other name of that file is protected as well.
    numbered: HashSet<FileId>,
    /// The files that the archive is read from, and links that lead to them.
    volumes: HashSet<FileId>,
    /// Why an entry will get a number, by `Slot::key`, where nobody has decided that.
    reasons: HashMap<String, &'static str>,
    /// Folders made by this extraction that have an entry of their own.
    dirs: HashMap<FileId, Dir>,
    /// Files and links to remove if the extraction fails: those that took a free name. A file
    /// that replaced an older one is not here, because its removal would leave a gap. A hard link
    /// has the identity of its file, so there can be several.
    new_files: HashMap<FileId, Vec<NewFile>>,
    /// Files that a link replaced, in that order. They go back if the extraction fails.
    set_aside: Vec<SetAside>,
    /// Files of the user that have a hidden name and should not. See `settle`.
    stranded: Vec<Stranded>,
    /// Empty files that may be left, on disks that cannot rename without replacing.
    reserved: Vec<Reserved>,
    /// All folders made, parents first, with the destination and those above it.
    new_dirs: Vec<(PathBuf, FileId)>,
    /// Decisions already made, by `Slot::key`, so nobody is asked twice.
    choices: HashMap<String, (Existing, ConflictChoice)>,
    /// How often the user was asked about an entry, by `Slot::key`.
    questions: HashMap<String, u32>,
    links: Vec<Link>,
    /// Files that should have the mark of the archive and do not.
    unmarked: HashSet<PathBuf>,
    skipped: Vec<SkippedEntry>,
    /// Set when only one entry is extracted.
    wanted: Option<Wanted>,
}

/// The one entry to extract. A folder comes with what is in it, and nothing else is given to the
/// `Extractor`.
struct Wanted {
    /// The normalized path, as in a listing.
    name: String,
    /// What became of the last entry with this name so far, by its place in the archive: where it
    /// is, or why it was skipped.
    outcome: Option<(u64, Result<PathBuf, String>)>,
    /// The folder with this name, which may have no entry of its own, or why it cannot be made.
    folder: Option<Result<PathBuf, String>>,
}

/// A folder, with the details to set at the end.
struct Dir {
    path: PathBuf,
    /// The cleaned entry path, for reports.
    name: String,
    meta: EntryMeta,
}

#[derive(Clone)]
struct NewFile {
    path: PathBuf,
    identity: Identity,
}

/// Tells whether a file is still the same one, and was not written to.
#[derive(Clone, PartialEq)]
struct Identity {
    id: FileId,
    /// These show a change by someone else, also where an identity can be used again or is only the
    /// path.
    len: u64,
    modified: Option<SystemTime>,
}

struct SetAside {
    path: PathBuf,
    /// `None` until the link is in place.
    link: Option<NewFile>,
    old: TempPath,
    /// `old` is from this extraction, so nobody misses it if the extraction fails.
    is_ours: bool,
}

struct Stranded {
    /// The entry that wanted the name.
    entry: String,
    path: PathBuf,
    hidden: PathBuf,
}

struct Placed {
    file: NewFile,
    seq: u64,
}

/// One entry and the place it asks for.
struct Slot {
    /// The name as the archive spells it, without `.` and empty parts. `a\b` and `a/b` are
    /// different names that land on one path, so the cleaned path cannot be used for this.
    key: String,
    /// The cleaned path, for reports.
    name: String,
    /// The target. No part of its folder below the destination is a link.
    path: PathBuf,
    seq: u64,
    is_link: bool,
}

struct Link {
    slot: Slot,
    target: String,
    hard: bool,
}

/// Something that already has the name an entry asks for.
#[derive(Clone, PartialEq)]
struct Existing {
    identity: Identity,
    ours: bool,
    is_dir: bool,
}

/// Two entries whose names differ only in a way that this disk ignores, or by `\` and `/`.
const TWICE: &str = "another entry of the archive has this name here";

enum Decision {
    /// The name is free.
    Place(PathBuf),
    /// Only what is there now, and nothing that takes its place.
    Replace(PathBuf, Existing),
    KeepBoth,
    Skip,
}

/// Identifies a file whatever the case or accents of the name used to reach it. A path does not
/// survive a rename, and a file that replaces another one gets the same.
#[cfg(all(unix, not(path_ids)))]
type FileId = (u64, u64);
#[cfg(any(not(unix), path_ids))]
type FileId = PathBuf;

#[cfg(all(unix, not(path_ids)))]
fn file_id(_path: &Path, meta: &fs::Metadata) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    Ok((meta.dev(), meta.ino()))
}

/// The resolved path has the name as it is on disk. A link is not followed, so its own name is
/// compared without case.
#[cfg(any(not(unix), path_ids))]
fn file_id(path: &Path, meta: &fs::Metadata) -> io::Result<FileId> {
    match path.file_name() {
        Some(name) if meta.is_symlink() => {
            Ok(fs::canonicalize(parent_of(path))?.join(name.to_string_lossy().to_lowercase()))
        }
        _ => fs::canonicalize(path),
    }
}

fn id_of(path: &Path) -> io::Result<FileId> {
    file_id(path, &fs::symlink_metadata(path)?)
}

/// The file at `path`, and every link that is passed on the way to it.
fn files_behind(path: &Path) -> Vec<FileId> {
    // More links than any system follows.
    const MAX_LINKS: usize = 40;

    let mut ids = Vec::new();
    let mut todo = vec![path.to_path_buf()];
    let mut links = 0;
    while let Some(path) = todo.pop() {
        for part in path.ancestors().filter(|part| !part.as_os_str().is_empty()) {
            let Ok(meta) = fs::symlink_metadata(part) else {
                continue;
            };
            if meta.is_symlink() {
                ids.extend(file_id(part, &meta));
                links += 1;
                if links <= MAX_LINKS
                    && let Ok(target) = fs::read_link(part)
                {
                    todo.push(parent_of(part).join(target));
                }
            } else if part == path {
                ids.extend(file_id(part, &meta));
            }
        }
    }
    ids
}

fn entry_key(raw: &str) -> String {
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    parts.join("/")
}

impl State {
    /// Entries with the same key are the same file, and the last one wins.
    fn key(&self, raw: &str) -> String {
        // A listing does not tell different spellings of one path apart, so one entry that was
        // chosen there means all of them.
        let listed = self
            .wanted
            .as_ref()
            .and_then(|_| normalize_archive_entry_path(raw).ok());
        listed.unwrap_or_else(|| entry_key(raw))
    }

    /// Note what became of an entry, if it is the one that is wanted. A later one counts more.
    fn note(&mut self, name: &str, seq: u64, outcome: Result<PathBuf, String>) {
        if let Some(wanted) = self.wanted.as_mut().filter(|wanted| wanted.name == name)
            && wanted
                .outcome
                .as_ref()
                .is_none_or(|(earlier, _)| *earlier <= seq)
        {
            wanted.outcome = Some((seq, outcome));
        }
    }

    /// Where the wanted entry is. Call when everything is in place.
    fn find_wanted(&mut self) -> Result<Option<PathBuf>, RustyRarError> {
        let Some(Wanted {
            name,
            outcome,
            folder,
        }) = self.wanted.take()
        else {
            return Ok(None);
        };
        let failed = |reason| RustyRarError::Other(format!("'{name}' was not extracted: {reason}"));
        let Some(found) = outcome.map(|(_, outcome)| outcome).or(folder) else {
            return Err(RustyRarError::EntryNotFound(name));
        };
        let path = found.map_err(failed)?;
        if let Ok(target) = fs::read_link(&path)
            && fs::metadata(&path).is_err()
        {
            let target = target.display();
            return Err(failed(format!("link to '{target}', which is not there")));
        }
        Ok(Some(path))
    }

    fn add_dir(&mut self, path: &Path) -> io::Result<()> {
        let id = id_of(path)?;
        self.written.insert(id.clone());
        self.new_dirs.push((path.to_path_buf(), id));
        Ok(())
    }

    /// Note a file or link that was put in place. `replaced` is what had the name before.
    fn add_file(&mut self, path: &Path, replaced: Option<&Existing>) -> io::Result<NewFile> {
        let file = NewFile::read(path)?;
        // The name was free before this extraction if one of its own new files was replaced.
        // That file may have had another spelling, so see which of its names leads here now.
        let id = &file.identity.id;
        let is_new = replaced.is_none_or(|old| {
            let names = self
                .new_files
                .get(&old.identity.id)
                .map_or(&[][..], Vec::as_slice);
            names
                .iter()
                .any(|f| id_of(&f.path).is_ok_and(|now| now == *id))
        });
        if is_new {
            self.new_files
                .entry(id.clone())
                .or_default()
                .push(file.clone());
        }
        self.written.insert(id.clone());
        self.made.insert(id.clone(), file.identity.clone());
        Ok(file)
    }

    /// Whether this extraction made the file, and nobody has changed or replaced it since. `ours`
    /// does not tell that.
    fn is_as_made(&self, identity: &Identity) -> bool {
        self.made.get(&identity.id) == Some(identity)
    }

    /// Report the current entry of the archive as skipped.
    fn skip(&mut self, name: &str, reason: impl Into<String>) {
        self.skip_at(name, self.next_seq, reason);
    }

    /// Like `skip`, for an entry that may have been opened before others.
    fn skip_at(&mut self, name: &str, seq: u64, reason: impl Into<String>) {
        let reason = reason.into();
        self.note(name, seq, Err(reason.clone()));
        self.report(name, reason);
    }

    /// Report something that does not say that an entry was skipped.
    fn report(&mut self, name: &str, reason: impl Into<String>) {
        self.skipped.push(SkippedEntry {
            path: name.to_owned(),
            reason: reason.into(),
        });
    }

    fn existing(&self, path: &Path) -> io::Result<Option<Existing>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let identity = Identity::of(path, &meta)?;
        Ok(Some(Existing {
            ours: self.written.contains(&identity.id),
            is_dir: meta.is_dir(),
            identity,
        }))
    }
}

impl<'a> Extractor<'a> {
    pub fn new(
        dest: &Path,
        overwrite: bool,
        on_conflict: Option<ConflictHandler<'a>>,
        tracker: &'a ProgressTracker,
        cancel: &'a CancelToken,
    ) -> Result<Self, RustyRarError> {
        let mut ex = Self {
            dest: dest.to_path_buf(),
            root: PathBuf::new(),
            overwrite,
            on_conflict,
            may_replace: None,
            tracker,
            cancel,
            state: Mutex::default(),
            mark: OnceLock::new(),
            mark_lost: AtomicBool::new(false),
            has_device_names: cfg!(windows),
            succeeded: false,
            left: LeftFiles::default(),
        };
        ex.make_dest()?;
        ex.root = fs::canonicalize(dest)?;
        Ok(ex)
    }

    /// Let `work` use up this extractor. Its error, also after a panic, names the files that could not
    /// be put back.
    pub(crate) fn run<T>(
        self,
        work: impl FnOnce(Self) -> Result<T, RustyRarError>,
    ) -> Result<T, RustyRarError> {
        let left = self.left.clone();
        // Safe: nothing that the work has touched is used after a panic, apart from the list.
        match catch_unwind(AssertUnwindSafe(|| work(self))) {
            Ok(result) => result.map_err(|e| with_left_files(e, &left)),
            Err(panic) => {
                // Without its text, as nobody knows what is in it.
                let error = "something went wrong inside of RustyRAR".to_owned();
                match with_left_files(RustyRarError::Other(error), &left) {
                    error @ RustyRarError::FilesLeft { .. } => Err(error),
                    _ => resume_unwind(panic),
                }
            }
        }
    }

    /// Ask `may_replace` before each replacement. Without it, the first answer stands.
    pub fn with_replace_check(mut self, may_replace: Option<ReplaceCheck<'a>>) -> Self {
        self.may_replace = may_replace;
        self
    }

    /// Give every file and folder that this extraction makes the quarantine mark `value`. A mark
    /// that cannot be set is reported once and fails nothing. Does nothing on other systems.
    pub fn with_quarantine(self, value: Option<Vec<u8>>) -> Self {
        if let Some(value) = value.filter(|_| cfg!(target_os = "macos")) {
            self.set_mark(DownloadMark::new(value));
        }
        self
    }

    /// Does nothing if there is a mark already.
    fn set_mark(&self, value: DownloadMark) {
        let beside = cfg!(target_os = "macos") && keeps_attributes_beside(&self.root, &value);
        if self.mark.set(Mark { value, beside }).is_ok() {
            // The destination may have been made already.
            for (path, _) in &self.lock().new_dirs {
                self.mark_dir(path);
            }
        }
    }

    /// Tell which files the archive is read from, before the first entry. They are never replaced,
    /// whoever allows it: the rest of the archive would be lost. If one of them is marked as
    /// downloaded, what is extracted gets that mark.
    pub(crate) fn add_volumes(&self, volumes: &[PathBuf]) {
        let ids: Vec<FileId> = volumes.iter().flat_map(|path| files_behind(path)).collect();
        self.lock().volumes.extend(ids);
        match DownloadMark::of_archive(volumes) {
            Ok(Some(mark)) => self.set_mark(mark),
            Ok(None) => {}
            Err(_) => self.mark_lost(),
        }
    }

    /// Extract only the entry with this normalized path, and use `finish_entry()` at the end.
    /// Entries that are neither that nor below it must not be given.
    pub(crate) fn for_entry(self, name: String) -> Self {
        self.lock().wanted = Some(Wanted {
            name,
            outcome: None,
            folder: None,
        });
        self
    }

    /// Entries with the same key are the same file, and the last one wins.
    pub(crate) fn key(&self, raw: &str) -> String {
        self.lock().key(raw)
    }

    /// The archive is marked, or may be, and what is extracted will not be.
    fn mark_lost(&self) {
        self.mark_lost.store(true, Ordering::Relaxed);
    }

    /// Mark a file that has no name of its own yet. False if that is not possible.
    fn mark_file(&self, file: &NamedTempFile) -> bool {
        self.mark
            .get()
            .is_none_or(|mark| mark.value.set_on(file.as_file(), file.path()).is_ok())
    }

    /// Never follows a link.
    fn mark_dir(&self, path: &Path) {
        if self
            .mark
            .get()
            .is_some_and(|mark| mark.value.set_on_dir(path).is_err())
        {
            self.mark_lost();
        }
    }

    /// Look for the mark on a file that was just put in place. `is_set` tells whether it could be set
    /// before.
    fn check_mark(&self, state: &mut State, path: &Path, is_set: bool) {
        // A mode can forbid reading it, which does not say that it is gone.
        if self
            .mark
            .get()
            .is_some_and(|mark| !mark.value.is_on(path).unwrap_or(is_set))
        {
            state.unmarked.insert(path.to_path_buf());
        }
    }

    /// Tell how many files are there without the mark, also after an error or a cancel: a file that has
    /// replaced an older one stays. Call when everything is in place, or removed.
    fn count_unmarked(&self, state: &State, is_reached: impl Fn(&Path) -> bool) -> u64 {
        let is_there = |path: &&PathBuf| is_reached(path) && fs::symlink_metadata(path).is_ok();
        let count = state.unmarked.iter().filter(is_there).count() as u64;
        self.tracker.set_unmarked_files(count);
        count
    }

    fn attributes_beside(&self) -> bool {
        self.mark.get().is_some_and(|mark| mark.beside)
    }

    /// Reports an entry with a name that cannot be used here, and says whether it is one. That can
    /// also be the name of a folder on the way to it.
    /// - Where the disk keeps attributes beside files, `._x` could change or remove the mark.
    /// - On Windows, `con.txt` is not a file but a device.
    fn refuses(&self, state: &mut State, name: &str) -> bool {
        let mut parts = name.split('/');
        let reason = if self.attributes_beside() && parts.clone().any(|p| p.starts_with("._")) {
            "not extracted: this disk keeps file attributes in '._' files".to_owned()
        } else if self.has_device_names
            && let Some(part) = parts.find(|part| is_windows_reserved_name(part))
        {
            format!("not extracted: Windows keeps the name '{part}' for a device")
        } else {
            return false;
        };
        state.skip(name, reason);
        true
    }

    /// Like `create_dir_all`, but notes which folders are new.
    fn make_dest(&self) -> io::Result<()> {
        let mut state = self.lock();
        let missing: Vec<&Path> = self
            .dest
            .ancestors()
            .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
            .collect();
        for path in missing.into_iter().rev() {
            match fs::create_dir(path) {
                Ok(()) => state.add_dir(path)?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        // Reports it if the destination is not a folder.
        fs::create_dir_all(&self.dest)
    }

    /// Create a folder. Its details are set in `finish()`, and only if this extraction made it.
    pub fn dir(&self, raw: &str, meta: EntryMeta) -> Result<(), RustyRarError> {
        self.cancel.check()?;
        let name = clean_entry_path(raw)?;
        let mut state = self.lock();
        if self.refuses(&mut state, &name) {
            return Ok(());
        }
        if let Some(path) = self.enter(&mut state, &name, &name)? {
            let seq = state.next_seq;
            state.note(&name, seq, Ok(path.clone()));
            let id = id_of(&path)?;
            if state.written.contains(&id) {
                state.dirs.insert(id, Dir { path, name, meta });
            }
        }
        Ok(())
    }

    /// Report an entry that a format cannot extract.
    pub(crate) fn skip(&self, raw: &str, reason: &str) -> Result<(), RustyRarError> {
        let name = clean_entry_path(raw)?;
        self.lock().skip(&name, reason);
        Ok(())
    }

    /// Add notes that do not say that an entry was skipped, such as those about the whole archive.
    pub(crate) fn add_notes(&self, notes: Vec<SkippedEntry>) {
        self.lock().skipped.extend(notes);
    }

    /// Open a file for writing. `None` means that the entry is skipped, and already reported.
    pub fn file(&self, raw: &str, meta: EntryMeta) -> Result<Option<OutFile<'_>>, RustyRarError> {
        self.cancel.check()?;
        let name = clean_entry_path(raw)?;
        self.tracker.set_current_file(name.as_str());
        let Some(slot) = self.reserve(&mut self.lock(), raw, name, false)? else {
            return Ok(None);
        };

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = temp_builder();
        // Temporary files are private by default. A file that gets a mode of its own stays so
        // until then.
        #[cfg(unix)]
        if meta.mode.is_none() {
            builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
        }
        let temp = builder.tempfile_in(long_path(parent_of(&slot.path))?)?;
        Ok(Some(OutFile {
            extractor: self,
            slot,
            meta,
            out: TrackedWriter::new(BufWriter::new(temp), self.tracker, self.cancel),
        }))
    }

    /// Add a symbolic link, which is created in `finish()` if it stays inside the destination.
    pub fn symlink(&self, raw: &str, target: &str) -> Result<(), RustyRarError> {
        self.link(raw, target, false)
    }

    /// Add a second name for the extracted entry `target`. It is created in `finish()`.
    pub fn hardlink(&self, raw: &str, target: &str) -> Result<(), RustyRarError> {
        self.link(raw, target, true)
    }

    fn link(&self, raw: &str, target: &str, hard: bool) -> Result<(), RustyRarError> {
        self.cancel.check()?;
        let name = clean_entry_path(raw)?;
        let mut state = self.lock();
        if cfg!(not(unix)) {
            state.skip(&name, "links are not created on this system");
            return Ok(());
        }
        if hard && clean_entry_path(target).is_err() {
            state.skip(
                &name,
                format!("link to '{target}' leads outside the destination"),
            );
            return Ok(());
        }
        let Some(slot) = self.reserve(&mut state, raw, name, true)? else {
            return Ok(());
        };
        if !hard {
            let end = match target {
                "" => End::Outside,
                _ => self.follow(parent_of(&slot.path), target),
            };
            if end != End::Inside {
                let reason = format!("link to '{target}' {}", end.text());
                state.skip_at(&slot.name, slot.seq, reason);
                return Ok(());
            }
        }
        state.links.push(Link {
            slot,
            target: target.to_owned(),
            hard,
        });
        Ok(())
    }

    /// Create the links, set the folder details and report the result.
    pub fn finish(
        self,
        format: ArchiveFormat,
        volume_count: usize,
    ) -> Result<OperationSummary, RustyRarError> {
        let (tracker, output_path) = (self.tracker, self.dest.clone());
        let (skipped, _) = self.complete()?;
        let snap = tracker.snapshot();
        Ok(OperationSummary {
            output_path,
            format,
            files_processed: snap.files_done,
            bytes_processed: snap.bytes_done,
            elapsed_ms: snap.elapsed_ms,
            average_speed_mb_s: snap.speed_mb_s,
            volume_count,
            skipped,
            unmarked_files: tracker.unmarked_files(),
        })
    }

    /// Like `finish()`, for the entry given to `for_entry()`. It is an error if it was
    /// skipped or not found.
    pub(crate) fn finish_entry(self) -> Result<ExtractedEntry, RustyRarError> {
        let (skipped, path) = self.complete()?;
        let path = path.ok_or_else(|| RustyRarError::Other("no entry was chosen".to_owned()))?;
        Ok(ExtractedEntry { path, skipped })
    }

    fn complete(self) -> Result<(Vec<SkippedEntry>, Option<PathBuf>), RustyRarError> {
        let left = self.left.clone();
        self.try_complete().map_err(|e| with_left_files(e, &left))
    }

    fn try_complete(mut self) -> Result<(Vec<SkippedEntry>, Option<PathBuf>), RustyRarError> {
        self.cancel.check()?;
        let mut state = self.lock();
        self.create_links(&mut state)?;
        let path = state.find_wanted()?;
        // Nothing can fail from here on. This changes folder dates, so it comes before those.
        let is_reached = self.reach();
        let mut left = self.delete_replaced(&mut state, &is_reached);
        left.extend(settle(&mut state, &is_reached));
        for (entry, file) in left {
            state.report(&entry, file.to_string());
        }
        let unmarked = self.count_unmarked(&state, &is_reached);
        drop(is_reached);
        restore_dirs(&mut state);
        // The apps for Windows show the number of files.
        if cfg!(not(windows)) && (unmarked > 0 || self.mark_lost.load(Ordering::Relaxed)) {
            let dest = self.dest.display().to_string();
            state.report(&dest, LOST);
        }
        let skipped = std::mem::take(&mut state.skipped);
        drop(state);
        self.succeeded = true;

        self.tracker.finish();
        Ok((skipped, path))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make the folder of an entry and decide about a conflict before anything is written.
    fn reserve(
        &self,
        state: &mut State,
        raw: &str,
        name: String,
        is_link: bool,
    ) -> Result<Option<Slot>, RustyRarError> {
        if self.refuses(state, &name) {
            return Ok(None);
        }
        let (folder, leaf) = name.rsplit_once('/').unwrap_or(("", &name));
        let Some(folder) = self.enter(state, folder, &name)? else {
            return Ok(None);
        };
        let slot = Slot {
            key: state.key(raw),
            path: folder.join(leaf),
            seq: state.next_seq,
            is_link,
            name,
        };
        state.next_seq += 1;
        match self.decide(state, &slot)? {
            Decision::Skip => Ok(None),
            _ => Ok(Some(slot)),
        }
    }

    /// Go into `folder` below the destination, making what is missing, and return its path. That
    /// always starts with `dest`, and the rest has its links resolved. A link that was there
    /// before may be followed if it stays inside.
    /// `None` means that something else has the name of a folder; then `entry` is reported.
    fn enter(
        &self,
        state: &mut State,
        folder: &str,
        entry: &str,
    ) -> Result<Option<PathBuf>, RustyRarError> {
        let mut path = self.dest.clone();
        let mut entered = String::new();
        for part in folder.split('/').filter(|p| !p.is_empty()) {
            path.push(part);
            let is_dir = match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_symlink() => match fs::canonicalize(&path) {
                    Ok(real) => {
                        let Ok(inside) = real.strip_prefix(&self.root) else {
                            let reason =
                                format!("'{}' leads outside the destination", path.display());
                            return Err(RustyRarError::UnsafePath {
                                entry: entry.to_owned(),
                                reason,
                            });
                        };
                        path = self.dest.join(inside);
                        path.is_dir()
                    }
                    Err(_) => false,
                },
                Ok(meta) => meta.is_dir(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&path)?;
                    state.add_dir(&path)?;
                    self.mark_dir(&path);
                    true
                }
                Err(e) => return Err(e.into()),
            };
            let reason = || format!("'{}' exists and is not a folder", path.display());
            if let Some(wanted) = &mut state.wanted {
                entered = if entered.is_empty() {
                    part.to_owned()
                } else {
                    entered + "/" + part
                };
                if is_dir && entered == wanted.name {
                    wanted.folder = Some(Ok(path.clone()));
                } else if !is_dir && Path::new(&wanted.name).starts_with(&entered) {
                    wanted.folder = Some(Err(reason()));
                }
            }
            if !is_dir {
                // A file of the archive itself is no reason to fail.
                let is_ours = Identity::read(&path).is_ok_and(|now| state.is_as_made(&now));
                if !self.overwrite && self.on_conflict.is_none() && !is_ours {
                    return Err(RustyRarError::AlreadyExists(path.display().to_string()));
                }
                state.skip(entry, reason());
                return Ok(None);
            }
        }
        Ok(Some(path))
    }

    /// Decide what happens to an entry. Called when it is opened and again when it is put in
    /// place, because another entry or program may have taken the name in between.
    fn decide(&self, state: &mut State, slot: &Slot) -> Result<Decision, RustyRarError> {
        // The same name again: the last one wins. But if the first one is no longer there, what is
        // there now was not made by this extraction.
        if let Some(placed) = state.placed.get(&slot.key) {
            let NewFile { path, identity } = &placed.file;
            match state.existing(path)? {
                None => return Ok(Decision::Place(path.clone())),
                Some(now) if now.identity == *identity => {
                    return Ok(Decision::Replace(path.clone(), now));
                }
                Some(_) => {}
            }
        }
        let earlier = state.choices.get(&slot.key);
        match earlier {
            Some((_, ConflictChoice::KeepBoth)) => return Ok(Decision::KeepBoth),
            Some((_, ConflictChoice::Skip)) => return Ok(Decision::Skip),
            _ => {}
        }
        let Some(existing) = state.existing(&slot.path)? else {
            return Ok(Decision::Place(slot.path.clone()));
        };
        // It belongs to its own entry, and that was handled above.
        if state.numbered.contains(&existing.identity.id) {
            if self.on_conflict.is_none() {
                state.reasons.insert(slot.key.clone(), TWICE);
            }
            return Ok(Decision::KeepBoth);
        }
        // Permission to replace one file does not cover another one that took its place.
        match earlier {
            Some((agreed, _)) if *agreed == existing => {
                return Ok(Decision::Replace(slot.path.clone(), existing));
            }
            Some(_) if self.may_replace.is_some() => return Ok(Decision::KeepBoth),
            _ => {}
        }

        let (mut choice, reason) = if slot.is_link && existing.ours && existing.is_dir {
            (
                ConflictChoice::Skip,
                "the archive also has a folder with this name",
            )
        } else if let Some(ask) = self.on_conflict {
            // A file that keeps changing would lead to one question after the other.
            let questions = state.questions.entry(slot.key.clone()).or_default();
            *questions += 1;
            if *questions > 2 {
                return Ok(Decision::KeepBoth);
            }
            let choice = ask(&slot.path);
            self.cancel.check()?;
            (choice, "a file with this name already exists")
        } else if existing.ours && (existing.is_dir || state.is_as_made(&existing.identity)) {
            state.reasons.insert(slot.key.clone(), TWICE);
            (ConflictChoice::KeepBoth, "")
        } else if !self.overwrite {
            return Err(RustyRarError::AlreadyExists(
                slot.path.display().to_string(),
            ));
        } else {
            (ConflictChoice::Replace, "")
        };
        if choice == ConflictChoice::Replace && state.volumes.contains(&existing.identity.id) {
            state.reasons.insert(
                slot.key.clone(),
                "the archive itself is read from the file with its name",
            );
            choice = ConflictChoice::KeepBoth;
        }
        if existing.is_dir && choice == ConflictChoice::Replace {
            choice = ConflictChoice::KeepBoth;
        }
        state
            .choices
            .insert(slot.key.clone(), (existing.clone(), choice));
        Ok(match choice {
            ConflictChoice::Replace => Decision::Replace(slot.path.clone(), existing),
            ConflictChoice::KeepBoth => Decision::KeepBoth,
            ConflictChoice::Skip => {
                state.skip_at(&slot.name, slot.seq, reason);
                Decision::Skip
            }
        })
    }

    /// The last question before `path` is replaced.
    fn may_replace(&self, path: &Path) -> Result<bool, RustyRarError> {
        let Some(ask) = self.may_replace else {
            return Ok(true);
        };
        // A pause has to come before the question: the answer holds only for a moment.
        self.cancel.check()?;
        let allowed = ask(path);
        if self.cancel.is_cancelled() {
            Err(RustyRarError::Cancelled)
        } else {
            Ok(allowed)
        }
    }

    /// Give a finished temporary file its real name. `None` means that it was not needed, or that
    /// it is skipped, and already reported.
    fn place(
        &self,
        state: &mut State,
        slot: &Slot,
        mut temp: TempPath,
    ) -> Result<Option<NewFile>, RustyRarError> {
        if state
            .placed
            .get(&slot.key)
            .is_some_and(|p| p.seq > slot.seq)
        {
            return Ok(None);
        }
        // The system moves the attributes with a file, but leaves them behind if it cannot.
        let beside = self.attributes_beside().then(|| attributes_file(&temp));
        let mut replaced = None;
        let mut refused = false;
        let path = loop {
            let decision = if refused {
                Decision::KeepBoth
            } else {
                self.decide(state, slot)?
            };
            let path = match decision {
                Decision::Skip => return Ok(None),
                Decision::Replace(path, agreed) => {
                    if !self.may_replace(&path)? {
                        refused = true;
                        continue;
                    }
                    // Any question takes time, so look again, and decide again if it is not the
                    // same file. Nothing slow may come between this and the replacement.
                    if state.existing(&path)?.is_none_or(|now| now != agreed) {
                        continue;
                    }
                    if slot.is_link {
                        if let Some(back) = replace_with_link(state, slot, temp, &path, &agreed)? {
                            // Not again, so that this ends whatever the other program does.
                            temp = back;
                            refused = true;
                            continue;
                        }
                    } else {
                        temp.persist(long_path(&path)?).map_err(|e| e.error)?;
                    }
                    if agreed.ours && !state.placed.contains_key(&slot.key) {
                        // The entry with the other name has lost its file.
                        state
                            .placed
                            .retain(|_, p| p.file.identity.id != agreed.identity.id);
                    }
                    replaced = Some(agreed);
                    break path;
                }
                Decision::Place(path) => path,
                Decision::KeepBoth => match self.free_name(&slot.path) {
                    // The name has no room for a number.
                    Err(RustyRarError::Io(e)) if e.kind() == io::ErrorKind::InvalidFilename => {
                        let reason = format!("the name is taken, and a number does not fit: {e}");
                        state.skip_at(&slot.name, slot.seq, reason);
                        return Ok(None);
                    }
                    name => name?,
                },
            };
            match persist_new(temp, &path, &mut state.reserved)? {
                None => break path,
                Some(back) => temp = back,
            }
        };
        if let Some(beside) = beside {
            let _ = fs::remove_file(beside);
        }
        // Another file may have had this name.
        state.unmarked.remove(&path);
        let landed = state.add_file(&path, replaced.as_ref())?;
        if slot.is_link
            && replaced.is_some()
            && let Some(set_aside) = state.set_aside.last_mut()
        {
            set_aside.link = Some(landed.clone());
        }
        if path != slot.path {
            state.numbered.insert(landed.identity.id.clone());
            if let Some(reason) = state.reasons.remove(&slot.key) {
                let now = path.file_name().unwrap_or_default().to_string_lossy();
                state.report(&slot.name, format!("extracted as '{now}': {reason}"));
            }
        }
        state.note(&slot.name, slot.seq, Ok(path));
        let placed = Placed {
            file: landed.clone(),
            seq: slot.seq,
        };
        state.placed.insert(slot.key.clone(), placed);
        Ok(Some(landed))
    }

    /// Undo this extraction: put back what links replaced, then remove the new files and links,
    /// then the new folders that are empty, the deepest first. Only things that are still as they
    /// were made are replaced or removed, and only through real folders. Errors are ignored, since
    /// the extraction has its own to report, but files of the user that cannot go back are noted.
    fn clean_up(&self) {
        let mut state = self.lock();
        let new_files = std::mem::take(&mut state.new_files);
        let new_dirs = std::mem::take(&mut state.new_dirs);
        let set_aside = std::mem::take(&mut state.set_aside);

        let is_reached = self.reach();
        // A link can have replaced an earlier link, so the last one goes first.
        for SetAside {
            path,
            link,
            mut old,
            is_ours,
        } in set_aside.into_iter().rev()
        {
            old.disable_cleanup(!is_ours);
            let hidden = old.to_path_buf();
            let is_back = is_reached(&path)
                && link.is_some_and(|l| l.is_unchanged())
                && old.persist(&path).is_ok();
            if !is_back && !is_ours {
                state.stranded.push(Stranded {
                    entry: String::new(),
                    path,
                    hidden,
                });
            }
        }
        for file in new_files.into_values().flatten() {
            if is_reached(&file.path) && file.is_unchanged() {
                let _ = fs::remove_file(&file.path);
            }
        }
        // Now all names are free that this extraction had taken.
        let left = settle(&mut state, &is_reached)
            .into_iter()
            .map(|(_, file)| file);
        self.left
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(left);
        self.count_unmarked(&state, &is_reached);
        // Parents are made before what is in them.
        for (path, id) in new_dirs.into_iter().rev() {
            if is_reached(&path) && id_of(&path).is_ok_and(|now| now == id) {
                let _ = fs::remove_dir(&path);
            }
        }
    }

    /// Delete the files of the user that links have replaced, now that nothing can fail any more.
    /// Returns those that are still there, with the entry that replaced them.
    fn delete_replaced(
        &self,
        state: &mut State,
        is_reached: impl Fn(&Path) -> bool,
    ) -> Vec<(String, LeftFile)> {
        let mut left = Vec::new();
        for SetAside {
            path,
            mut old,
            is_ours,
            ..
        } in std::mem::take(&mut state.set_aside)
        {
            if is_ours {
                continue; // Dropping it is enough.
            }
            old.disable_cleanup(true);
            let problem = if !is_reached(&path) {
                "its folder was moved or replaced, and it is there with this name".to_owned()
            } else {
                match fs::remove_file(&old) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => e.to_string(),
                    _ => continue,
                }
            };
            let entry = path
                .strip_prefix(&self.dest)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let reason = format!("it was replaced, but could not be deleted: {problem}");
            left.push((
                entry,
                LeftFile {
                    path,
                    now: Some(old.to_path_buf()),
                    reason,
                },
            ));
        }
        left
    }

    /// Tells whether a path of this extraction still leads where it did, and not through a folder
    /// that was moved or replaced by a link.
    fn reach(&self) -> impl Fn(&Path) -> bool {
        let dest_moved = !fs::canonicalize(&self.dest).is_ok_and(|now| now == self.root);
        move |path| match path.strip_prefix(&self.dest) {
            Ok(inside) if inside.as_os_str().is_empty() => true,
            Ok(inside) => !dest_moved && !self.passes_a_link(parent_of(inside)),
            Err(_) => true, // A folder above the destination.
        }
    }

    /// Whether any part of `folder`, a path below the destination, is a link or is missing.
    fn passes_a_link(&self, folder: &Path) -> bool {
        let mut path = self.dest.clone();
        folder.components().any(|part| {
            path.push(part);
            fs::symlink_metadata(&path).map_or(true, |meta| meta.is_symlink())
        })
    }

    /// "name 2.ext", "name 3.ext" and so on.
    fn free_name(&self, path: &Path) -> Result<PathBuf, RustyRarError> {
        let mut number = 2;
        loop {
            self.cancel.check()?;
            let candidate = numbered(path, number);
            if !exists(&candidate)? {
                return Ok(candidate);
            }
            number += 1;
        }
    }

    /// Create the hard links, then the symbolic links, then check where the latter really lead.
    fn create_links(&self, state: &mut State) -> Result<(), RustyRarError> {
        let links = std::mem::take(&mut state.links);
        let last: HashMap<&str, u64> = links
            .iter()
            .map(|l| (l.slot.key.as_str(), l.slot.seq))
            .collect();
        let (hard, soft): (Vec<&Link>, Vec<&Link>) = links
            .iter()
            .filter(|l| last[l.slot.key.as_str()] == l.slot.seq)
            .partition(|l| l.hard);

        for link in hard {
            self.cancel.check()?;
            self.create_hardlink(state, link)?;
        }

        let mut created = Vec::new();
        for link in soft {
            self.cancel.check()?;
            created.extend(
                self.create_symlink(state, link)?
                    .map(|landed| (link, landed)),
            );
        }

        // A link can lead out through another one that was created after it, so check them all
        // at the end. Every step of a link must stay inside, so a link that passes does not
        // depend on one that is removed. But removing a link can bring back what it had replaced,
        // an earlier link among them, so check again until nothing is removed.
        loop {
            let (mut escaping, mut safe) = (Vec::new(), Vec::new());
            for (link, landed) in created {
                match self.end_of(link, &landed) {
                    End::Inside => safe.push((link, landed)),
                    end => escaping.push((link, landed, end)),
                }
            }
            created = safe;
            if escaping.is_empty() {
                break;
            }
            for (link, landed, end) in escaping.into_iter().rev() {
                // The last one, since several links can have had this path.
                match state.set_aside.iter().rposition(|s| s.path == landed.path) {
                    Some(i) => {
                        let mut aside = state.set_aside.remove(i);
                        if let Err(e) = aside.old.persist(&landed.path) {
                            // The link is still there. `clean_up` tries again, and tells.
                            aside.old = e.path;
                            state.set_aside.push(aside);
                            return Err(e.error.into());
                        }
                    }
                    None => fs::remove_file(&landed.path)?,
                }
                let reason = format!("link to '{}' {}", link.target, end.text());
                state.skip_at(&link.slot.name, link.slot.seq, reason);
            }
        }
        self.tracker.inc_files(created.len() as u64);
        Ok(())
    }

    /// Where a created link leads. `Inside` for one that a later link has replaced. Where the
    /// identity is a path, only the target tells those two apart.
    fn end_of(&self, link: &Link, landed: &NewFile) -> End {
        if !id_of(&landed.path).is_ok_and(|id| id == landed.identity.id) {
            return End::Inside;
        }
        fs::read_link(&landed.path).map_or(End::Outside, |target| {
            // An inode identity has settled that this is the same link.
            let is_same = cfg!(all(unix, not(path_ids))) || target == Path::new(&link.target);
            if is_same { self.follow(parent_of(&landed.path), target) } else { End::Inside }
        })
    }

    fn create_hardlink(&self, state: &mut State, link: &Link) -> Result<(), RustyRarError> {
        let slot = &link.slot;
        // Only files from this archive: never one that was here before.
        let Some(source) = state.placed.get(&state.key(&link.target)) else {
            let reason = format!("link to '{}', which was not extracted", link.target);
            state.skip_at(&slot.name, slot.seq, reason);
            return Ok(());
        };
        // Already the same file. Renaming one name of a file over another does nothing.
        let NewFile {
            path: source,
            identity,
        } = source.file.clone();
        let current = state
            .placed
            .get(&slot.key)
            .map_or(&slot.path, |p| &p.file.path);
        if state
            .existing(current)?
            .is_some_and(|e| e.identity.id == identity.id)
        {
            return Ok(());
        }
        let temp = temp_builder().make_in(parent_of(&slot.path), |p| fs::hard_link(&source, p));
        match temp {
            // Looked at only now, so that nothing can change in between.
            Ok(temp) if !identity.has_hard_link(temp.path())? => {
                let target = &link.target;
                let reason = format!("link to '{target}', which was changed by another program");
                state.skip_at(&slot.name, slot.seq, reason);
            }
            Ok(temp) => {
                if let Some(landed) = self.place(state, slot, temp.into_temp_path())? {
                    self.check_mark(state, &landed.path, true);
                    self.tracker.inc_files(1);
                }
            }
            Err(e) => {
                let reason = format!("the link could not be created: {e}");
                state.skip_at(&slot.name, slot.seq, reason);
            }
        }
        Ok(())
    }

    fn create_symlink(
        &self,
        state: &mut State,
        link: &Link,
    ) -> Result<Option<NewFile>, RustyRarError> {
        let folder = parent_of(&link.slot.path);
        match temp_builder().make_in(folder, |p| make_symlink(&link.target, p)) {
            Ok(temp) => self.place(state, &link.slot, temp.into_temp_path()),
            Err(e) => {
                let reason = format!("the link could not be created: {e}");
                state.skip_at(&link.slot.name, link.slot.seq, reason);
                Ok(None)
            }
        }
    }

    /// Follow a link in `folder` step by step, as the system would. Unlike `fs::canonicalize`
    /// this also works when the end does not exist yet. Every step has to stay in the destination.
    fn follow(&self, folder: &Path, target: impl AsRef<Path>) -> End {
        /// The parts of a relative path, last one first.
        fn steps(path: &Path) -> Option<Vec<PathBuf>> {
            path.components()
                .rev()
                .map(|c| match c {
                    Component::RootDir | Component::Prefix(_) => None,
                    _ => Some(PathBuf::from(c.as_os_str())),
                })
                .collect()
        }

        let Ok(mut at) = fs::canonicalize(folder) else {
            return End::Outside;
        };
        let Some(mut todo) = steps(target.as_ref()) else {
            return End::Outside;
        };
        let mut links = 0;
        let mut seen: HashSet<PathBuf> = HashSet::new();
        while let Some(step) = todo.pop() {
            if step == Path::new("..") {
                at.pop();
            } else if step != Path::new(".") {
                at.push(step);
                if let Ok(next) = fs::read_link(&at) {
                    // The same link again on the way to the end.
                    if !seen.insert(at.clone()) {
                        return End::Circle;
                    }
                    links += 1;
                    if links > MAX_LINKS {
                        return End::Deep;
                    }
                    let Some(next) = steps(&next) else {
                        return End::Outside;
                    };
                    at.pop();
                    todo.extend(next);
                }
            }
            if !at.starts_with(&self.root) {
                return End::Outside;
            }
        }
        End::Inside
    }
}

/// Where a symbolic link leads. Only one that stays inside the destination is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Inside,
    Outside,
    Circle,
    Deep,
}

impl End {
    fn text(self) -> &'static str {
        match self {
            Self::Inside => "stays inside the destination",
            Self::Outside => "leads outside the destination",
            Self::Circle => "leads in a circle",
            Self::Deep => "leads through too many links",
        }
    }
}

impl Drop for Extractor<'_> {
    /// Also runs after a panic, in this thread or in one that worked for it.
    fn drop(&mut self) {
        if !self.succeeded {
            self.clean_up();
        }
    }
}

impl NewFile {
    fn read(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            identity: Identity::read(path)?,
        })
    }

    fn is_unchanged(&self) -> bool {
        Identity::read(&self.path).is_ok_and(|now| now == self.identity)
    }
}

impl Identity {
    fn read(path: &Path) -> io::Result<Self> {
        Self::of(path, &fs::symlink_metadata(path)?)
    }

    fn of(path: &Path, meta: &fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            id: file_id(path, meta)?,
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    /// Whether `path` is a second name of this file, which was not written to.
    fn has_hard_link(&self, path: &Path) -> io::Result<bool> {
        let now = Self::read(path)?;
        // Otherwise the identity is only the first name.
        let is_same = cfg!(any(not(unix), path_ids)) || now.id == self.id;
        Ok(is_same && self.fits(&now))
    }

    /// Like `==` for a file that was renamed. Some disks give it another number then, so only the
    /// length and the date count.
    fn fits(&self, renamed: &Self) -> bool {
        self.len == renamed.len && self.modified == renamed.modified
    }
}

/// A file being extracted. Dropping it without `commit()` leaves the target as it was.
pub struct OutFile<'a> {
    extractor: &'a Extractor<'a>,
    slot: Slot,
    meta: EntryMeta,
    out: TrackedWriter<'a, BufWriter<NamedTempFile>>,
}

impl Write for OutFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

impl OutFile<'_> {
    /// Set the file's details and give it its real name.
    pub fn commit(self) -> Result<(), RustyRarError> {
        let extractor = self.extractor;
        extractor.cancel.check()?;
        let temp = self
            .out
            .into_inner()
            .into_inner()
            .map_err(|e| e.into_error())?;
        // Before the mode, which may forbid it, and before the file has its name.
        let is_marked = extractor.mark_file(&temp);
        let details = set_details(temp.as_file(), self.meta);
        // Closes the file: Windows cannot rename an open one.
        let temp = temp.into_temp_path();

        let mut state = extractor.lock();
        let Some(landed) = extractor.place(&mut state, &self.slot, temp)? else {
            return Ok(());
        };
        extractor.check_mark(&mut state, &landed.path, is_marked);
        if let Err(e) = details {
            report_details(&mut state, &self.slot.name, &e);
        }
        drop(state);
        extractor.tracker.inc_files(1);
        Ok(())
    }
}

fn parent_of(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

fn temp_builder() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".rustyrar-").suffix(".tmp");
    builder
}

/// The file that holds the attributes of `path` on a disk that cannot hold them itself.
fn attributes_file(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from("._");
    name.push(path.file_name().unwrap_or_default());
    path.with_file_name(name)
}

/// Whether macOS keeps the attributes of files in `folder` in files beside them, found by marking
/// a temporary file there. Nothing is left behind.
fn keeps_attributes_beside(folder: &Path, value: &DownloadMark) -> bool {
    let Ok(probe) = temp_builder().tempfile_in(folder) else {
        return false;
    };
    value.set_on(probe.as_file(), probe.path()).is_ok() && attributes_file(probe.path()).is_file()
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn numbered(path: &Path, number: u64) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    path.with_file_name(format!("{stem} {number}{ext}"))
}

fn with_left_files(error: RustyRarError, left: &LeftFiles) -> RustyRarError {
    let files = std::mem::take(&mut *left.lock().unwrap_or_else(|e| e.into_inner()));
    if files.is_empty() {
        return error;
    }
    RustyRarError::FilesLeft {
        error: Box::new(error),
        files,
    }
}

/// Rename to a name that must be free. Returns the file if it is not. An empty file that may be left
/// is added to `left`.
fn persist_new(
    temp: TempPath,
    path: &Path,
    left: &mut Vec<Reserved>,
) -> Result<Option<TempPath>, RustyRarError> {
    let Err(e) = temp.persist_noclobber(long_path(path)?) else {
        return Ok(None);
    };
    if exists(path)? {
        return Ok(Some(e.path));
    }
    // Some file systems, such as exFAT, cannot rename without replacing.
    reserve_and_persist(e.path, path).map_err(|e| {
        left.extend(e.reserved);
        e.error
    })
}

/// Put a link in the place of the file `agreed` at `path`, which is kept until the end. Returns the
/// link if there is something else, and that stays.
fn replace_with_link(
    state: &mut State,
    slot: &Slot,
    link: TempPath,
    path: &Path,
    agreed: &Existing,
) -> Result<Option<TempPath>, RustyRarError> {
    let old = move_aside(path)?;
    // Unlike `path`, nobody else knows this name, so the answer stays true.
    if !Identity::read(&old).is_ok_and(|now| agreed.identity.fits(&now)) {
        put_back(state, slot, old, path);
        return Ok(Some(link));
    }
    let is_ours = agreed.ours
        && state
            .placed
            .values()
            .any(|p| p.file.identity == agreed.identity);
    // From here on it goes back if the extraction fails.
    state.set_aside.push(SetAside {
        path: path.to_path_buf(),
        link: None,
        old,
        is_ours,
    });
    let back = persist_new(link, path, &mut state.reserved)?;
    if back.is_some()
        && let Some(SetAside {
            old,
            is_ours: false,
            ..
        }) = state.set_aside.pop()
    {
        // Another file has taken the name just now, so this one was not replaced by the link. An
        // earlier version from the archive can go.
        put_back(state, slot, old, path);
    }
    Ok(back)
}

/// Give a file that was moved aside its name again. If that is not possible now, `settle` tries again.
fn put_back(state: &mut State, slot: &Slot, old: TempPath, path: &Path) {
    let hidden = old.to_path_buf();
    if !matches!(give_name(old, path, &mut state.reserved), Ok(true)) {
        let entry = slot.name.clone();
        state.stranded.push(Stranded {
            entry,
            path: path.to_path_buf(),
            hidden,
        });
    }
}

/// Rename a file of the user, which is never deleted. False if the name is taken.
fn give_name(
    mut hidden: TempPath,
    path: &Path,
    left: &mut Vec<Reserved>,
) -> Result<bool, RustyRarError> {
    hidden.disable_cleanup(true);
    Ok(persist_new(hidden, path, left)?.is_none())
}

/// At the end: try once more to give the files of the user their names, or else a number, as a visible
/// file is better than a hidden one. Returns those that are not back, with the entry that wanted the
/// name. `is_reached` tells whether a path still leads where it did.
fn settle(state: &mut State, is_reached: impl Fn(&Path) -> bool) -> Vec<(String, LeftFile)> {
    /// Enough to find a free one, and it has an end.
    const NUMBERS: std::ops::Range<u64> = 2..1000;

    let mut files = Vec::new();
    // They can be in the way of the others.
    state.reserved.retain(|reserved| reserved.remove().is_err());
    for Stranded {
        entry,
        path,
        hidden,
    } in std::mem::take(&mut state.stranded)
    {
        let mut rename = |path: &Path| {
            let file = TempPath::try_from_path(&hidden)?;
            give_name(file, path, &mut state.reserved)
        };
        let taken = || "another file has its name".to_owned();
        let (now, reason) = if !is_reached(&path) {
            let reason = "its folder was moved or replaced, and it is there with this name";
            (hidden.clone(), reason.to_owned())
        } else {
            match rename(&path) {
                Ok(true) => continue,
                Err(e) => (hidden.clone(), e.to_string()),
                Ok(false) => {
                    let mut names = NUMBERS.map(|number| numbered(&path, number));
                    let found = names.find_map(|name| match rename(&name) {
                        Ok(false) => None,
                        Ok(true) => Some((name, taken())),
                        Err(e) => Some((hidden.clone(), format!("{}, and {e}", taken()))),
                    });
                    found.unwrap_or_else(|| (hidden.clone(), taken()))
                }
            }
        };
        files.push((
            entry,
            LeftFile {
                path,
                now: Some(now),
                reason,
            },
        ));
    }
    for reserved in std::mem::take(&mut state.reserved) {
        if let Err(e) = reserved.remove() {
            let path = reserved.path;
            let entry = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            files.push((
                entry,
                LeftFile {
                    path,
                    now: None,
                    reason: e.to_string(),
                },
            ));
        }
    }
    files
}

/// Rename a file that a link will replace, so that it can be put back.
fn move_aside(path: &Path) -> io::Result<TempPath> {
    let moved = temp_builder().make_in(parent_of(path), |p| fs::rename(path, p))?;
    Ok(moved.into_temp_path())
}

#[cfg(unix)]
fn make_symlink(target: &str, path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(not(unix))]
fn make_symlink(_target: &str, _path: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Set the modes and dates of the new folders, the deepest first: a mode may close a folder.
fn restore_dirs(state: &mut State) {
    let mut dirs: Vec<Dir> = std::mem::take(&mut state.dirs).into_values().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.path.components().count()));
    for dir in dirs {
        if let Err(e) = set_dir_details(&dir.path, dir.meta) {
            report_details(state, &dir.name, &e);
        }
    }
}

fn report_details(state: &mut State, name: &str, error: &io::Error) {
    state.report(
        name,
        format!("extracted, but its permissions or date were not set: {error}"),
    );
}

#[cfg(unix)]
fn set_dir_details(path: &Path, meta: EntryMeta) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // Not through a link that has taken the place of the folder.
    let flags = libc::O_NOFOLLOW | libc::O_DIRECTORY;
    let dir = File::options().read(true).custom_flags(flags).open(path)?;
    set_details(&dir, meta)
}

#[cfg(not(unix))]
fn set_dir_details(_path: &Path, _meta: EntryMeta) -> io::Result<()> {
    Ok(())
}

/// The permissions that the user does not want new files to have. It is read once and without setting
/// it, as `umask()` does: other threads would make files without it at that moment.
#[cfg(unix)]
fn umask() -> u32 {
    static UMASK: OnceLock<u32> = OnceLock::new();
    *UMASK.get_or_init(|| {
        umask_of_system()
            .or_else(umask_of_new_file)
            .unwrap_or(0o022)
    })
}

/// Linux tells it.
#[cfg(unix)]
fn umask_of_system() -> Option<u32> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(value.trim(), 8).ok()
}

/// See what a new file gets that asks for everything.
#[cfg(unix)]
fn umask_of_new_file() -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mut builder = temp_builder();
    let file = builder
        .permissions(fs::Permissions::from_mode(0o777))
        .tempfile()
        .ok()?;
    let mode = file.as_file().metadata().ok()?.permissions().mode();
    Some(!mode & 0o777)
}

/// The mode is limited by the umask, as with `tar`. Never restores the set-user-ID, set-group-ID and
/// sticky bits.
#[cfg(unix)]
fn set_details(file: &File, meta: EntryMeta) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = meta.mode {
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777 & !umask()))?;
    }
    if let Some(modified) = meta.modified {
        file.set_modified(modified)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_details(_file: &File, _meta: EntryMeta) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn slot(path: &Path) -> Slot {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        Slot {
            key: name.clone(),
            name,
            path: path.into(),
            seq: 0,
            is_link: true,
        }
    }

    fn link_in(folder: &Path) -> TempPath {
        let made = temp_builder().make_in(folder, |p| make_symlink("t", p));
        made.unwrap().into_temp_path()
    }

    /// On Windows. Only that entry is left out.
    #[test]
    fn names_of_devices_are_skipped_where_they_are_not_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
        let mut ex = Extractor::new(tmp.path(), false, None, &tracker, &cancel).unwrap();
        ex.has_device_names = true;
        let meta = EntryMeta::default();
        for name in ["aux.c", "dir/NUL.txt", "con/a", "Com1 .log"] {
            assert!(ex.file(name, meta).unwrap().is_none(), "{name}");
        }
        ex.dir("prn", meta).unwrap();
        ex.symlink("lpt9", "a").unwrap();
        ex.file("console", meta).unwrap().unwrap().commit().unwrap();
        assert!(matches!(
            ex.file("../a", meta),
            Err(RustyRarError::UnsafePath { .. })
        ));
        let summary = ex.finish(ArchiveFormat::Zip, 1).unwrap();
        let skipped: Vec<_> = summary.skipped.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            skipped,
            ["aux.c", "dir/NUL.txt", "con/a", "Com1 .log", "prn", "lpt9"]
        );
        assert!(
            summary.skipped[1].reason.contains("'NUL.txt'"),
            "{:?}",
            summary.skipped
        );
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["console"]);
    }

    /// Another program puts its file there after the last look at the path.
    #[test]
    fn a_link_puts_back_a_file_that_is_not_the_agreed_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        let mut state = State::default();
        fs::write(&path, "agreed").unwrap();
        let agreed = state.existing(&path).unwrap().unwrap();
        fs::write(tmp.path().join("saved"), "the user's").unwrap();
        fs::rename(tmp.path().join("saved"), &path).unwrap();
        let link = link_in(tmp.path());
        let back = replace_with_link(&mut state, &slot(&path), link, &path, &agreed).unwrap();
        assert!(back.is_some_and(|link| link.is_symlink()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "the user's");
        assert!(state.set_aside.is_empty() && state.skipped.is_empty());

        // The agreed one is replaced, and kept for a failure.
        let agreed = state.existing(&path).unwrap().unwrap();
        let link = link_in(tmp.path());
        let back = replace_with_link(&mut state, &slot(&path), link, &path, &agreed).unwrap();
        assert!(back.is_none() && path.is_symlink());
        assert_eq!(
            fs::read_to_string(&state.set_aside[0].old).unwrap(),
            "the user's"
        );
    }

    #[test]
    fn a_file_that_cannot_go_back_stays_and_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        fs::write(&path, "old").unwrap();
        let old = move_aside(&path).unwrap();
        let hidden = old.to_path_buf();
        fs::write(&path, "the user's").unwrap();
        let mut state = State::default();
        put_back(&mut state, &slot(&path), old, &path);
        assert_eq!(fs::read_to_string(&hidden).unwrap(), "old");
        assert_eq!(state.stranded.len(), 1);

        // The name is still taken at the end, and so is the first number.
        fs::write(tmp.path().join("a 2"), "the user's too").unwrap();
        let files = settle(&mut state, |_| true);
        let now = tmp.path().join("a 3");
        assert_eq!(
            (&files[0].1.path, files[0].1.now.as_ref()),
            (&path, Some(&now))
        );
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read_to_string(&now).unwrap(), "old");
        assert_eq!(fs::read_to_string(&path).unwrap(), "the user's");
        assert!(!hidden.exists() && state.stranded.is_empty());
    }

    /// The name was taken in the middle, and the extraction ends in one way or the other.
    #[test]
    fn a_file_that_was_not_put_back_is_told_however_it_ends() {
        for (cancels, is_free) in [(false, false), (true, false), (false, true), (true, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("a");
            fs::write(&path, "old").unwrap();
            let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
            let ex = Extractor::new(tmp.path(), true, None, &tracker, &cancel).unwrap();
            let old = move_aside(&path).unwrap();
            fs::write(&path, "the user's").unwrap();
            put_back(&mut ex.lock(), &slot(&path), old, &path);
            if is_free {
                fs::remove_file(&path).unwrap();
            }
            if cancels {
                cancel.cancel();
            }
            let result = ex.finish(ArchiveFormat::Tar, 1);
            let now = tmp.path().join(if is_free { "a" } else { "a 2" });
            assert_eq!(fs::read_to_string(&now).unwrap(), "old");
            let told = format!("is now '{}'", now.display());
            match result {
                Ok(summary) if is_free => assert!(!cancels && summary.skipped.is_empty()),
                Ok(summary) => {
                    assert!(!cancels);
                    assert_eq!(summary.skipped[0].path, "a");
                    assert!(
                        summary.skipped[0].reason.contains(&told),
                        "{:?}",
                        summary.skipped
                    );
                }
                Err(RustyRarError::Cancelled) => assert!(cancels && is_free),
                Err(e) => {
                    assert!(cancels && !is_free);
                    let RustyRarError::FilesLeft { error, files } = &e else {
                        panic!("{e}")
                    };
                    assert!(matches!(**error, RustyRarError::Cancelled));
                    assert_eq!((files.len(), files[0].now.as_ref()), (1, Some(&now)));
                    assert!(e.to_string().contains(&told), "{e}");
                }
            }
        }
    }

    /// The link that took the place of the folder leads outside, to a file with the same hidden name.
    #[test]
    fn nothing_is_renamed_through_a_swapped_folder() {
        for cancels in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (dest, outside) = (tmp.path().join("dest"), tmp.path().join("outside"));
            fs::create_dir_all(dest.join("d")).unwrap();
            fs::create_dir(&outside).unwrap();
            let path = dest.join("d/a");
            fs::write(&path, "old").unwrap();
            let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
            let ex = Extractor::new(&dest, true, None, &tracker, &cancel).unwrap();
            let old = move_aside(&path).unwrap();
            let name = old.file_name().unwrap().to_owned();
            fs::write(&path, "the user's").unwrap();
            put_back(&mut ex.lock(), &slot(&path), old, &path);
            fs::rename(dest.join("d"), tmp.path().join("moved")).unwrap();
            make_symlink("../outside", &dest.join("d")).unwrap();
            fs::write(outside.join(&name), "other").unwrap();
            if cancels {
                cancel.cancel();
            }
            let told = match ex.finish(ArchiveFormat::Tar, 1) {
                Ok(summary) => summary.skipped[0].reason.clone(),
                Err(e) => e.to_string(),
            };
            assert!(told.contains("moved or replaced"), "{told}");
            let names: Vec<_> = fs::read_dir(&outside)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, [name], "cancels {cancels}");
        }
    }

    /// As on disks that cannot rename without replacing, when the rename fails after that.
    #[test]
    fn an_empty_file_of_our_own_does_not_keep_a_file_from_going_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        for is_ours in [true, false] {
            fs::write(&path, "old").unwrap();
            let hidden = move_aside(&path).unwrap().keep().unwrap();
            let mut state = State::default();
            state.reserved.push(Reserved::new(&path).unwrap());
            if !is_ours {
                // Another empty file, and the first one still has its number.
                fs::rename(&path, tmp.path().join("first")).unwrap();
                fs::write(&path, "").unwrap();
            }
            let entry = "a".to_owned();
            state.stranded.push(Stranded {
                entry,
                path: path.clone(),
                hidden,
            });
            let files: Vec<_> = settle(&mut state, |_| true)
                .into_iter()
                .map(|(_, f)| f)
                .collect();
            if is_ours {
                assert!(files.is_empty());
                assert_eq!(fs::read_to_string(&path).unwrap(), "old");
            } else {
                assert_eq!(fs::read_to_string(tmp.path().join("a 2")).unwrap(), "old");
                let now: Vec<_> = files.iter().map(|f| f.now.clone()).collect();
                assert_eq!(now, [Some(tmp.path().join("a 2")), None]);
                assert!(files.iter().all(|f| f.path == path));
            }
        }
    }

    #[test]
    fn many_files_are_named_and_the_rest_is_counted() {
        let file = |i| LeftFile {
            path: format!("/d/{i}").into(),
            now: Some(format!("/d/{i} 2").into()),
            reason: "taken".to_owned(),
        };
        let error = || Box::new(RustyRarError::Cancelled);
        let few = RustyRarError::FilesLeft {
            error: error(),
            files: (1..=2).map(file).collect(),
        };
        assert_eq!(
            few.to_string(),
            "operation cancelled by user (the old '/d/1' is now '/d/1 2': taken; \
             the old '/d/2' is now '/d/2 2': taken)"
        );
        let many = RustyRarError::FilesLeft {
            error: error(),
            files: (1..=25).map(file).collect(),
        };
        let text = many.to_string();
        assert!(
            text.contains("'/d/20'") && !text.contains("'/d/21'"),
            "{text}"
        );
        assert!(text.ends_with("; and 5 more files)"), "{text}");
    }

    /// The answer would be old when the job goes on.
    #[test]
    fn nobody_is_asked_about_a_replacement_during_a_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a");
        fs::write(&path, "old").unwrap();
        let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
        let (resumed, asked) = (AtomicBool::new(false), AtomicBool::new(false));
        let check = |_: &Path| {
            assert!(resumed.load(Ordering::SeqCst), "asked during the pause");
            asked.store(true, Ordering::SeqCst);
            true
        };
        let ex = Extractor::new(tmp.path(), true, None, &tracker, &cancel).unwrap();
        let ex = ex.with_replace_check(Some(&check));
        let link = link_in(tmp.path());
        cancel.pause();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| ex.place(&mut ex.lock(), &slot(&path), link).map(drop));
            // Time for a mistake to show. The test is right without it too.
            std::thread::sleep(std::time::Duration::from_millis(100));
            resumed.store(true, Ordering::SeqCst);
            cancel.resume();
            work.join().unwrap().unwrap();
        });
        assert!(asked.load(Ordering::SeqCst) && path.is_symlink());
    }

    /// The system may store a target in another form than the one asked for. An inode identity
    /// still says that this is the link, so it must be checked where it really leads.
    #[test]
    fn a_link_stored_with_another_target_is_judged_by_that_one() {
        let tmp = tempfile::tempdir().unwrap();
        let tracker = ProgressTracker::noop("extract");
        let cancel = CancelToken::new();
        let ex = Extractor::new(tmp.path(), false, None, &tracker, &cancel).unwrap();
        let path = tmp.path().join("y");
        make_symlink("..", &path).unwrap();
        let link = Link {
            slot: slot(&path),
            target: "asked for".into(),
            hard: false,
        };
        let landed = NewFile::read(&path).unwrap();
        // A path identity cannot tell this from a later link, which is checked on its own.
        assert_eq!(ex.end_of(&link, &landed) == End::Outside, cfg!(not(path_ids)));
    }
}
