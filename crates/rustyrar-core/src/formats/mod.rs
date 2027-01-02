mod add;
pub(crate) mod link_notes;
mod rar_end;
pub mod rar_fmt;
pub mod sevenz_fmt;
pub mod sevenz_plan;
mod tar_entries;
pub mod tar_fmt;
mod tar_sparse;
pub(crate) mod zip_add;
pub mod zip_fmt;
mod zip_names;
pub mod zip_utf8;
pub mod zstd_fmt;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

use crate::extract_out::Extractor;
use crate::model::{ArchiveEntry, ArchiveFormat, ArchiveListing, LinkKind, SkippedEntry};
use crate::progress::CancelToken;
use crate::security::normalize_archive_entry_path;
use crate::volume::{VolumeSet, old_archive};
use crate::RustyRarError;

/// Reported with the name of the archive.
pub(crate) const EXTRA_DATA: &str = "extra data after the end of the archive was ignored";
/// Some programs, mostly old ones, write a TAR like that, so it is no error.
pub(crate) const NO_END_MARK: &str = "the archive has no end mark; it may be cut off after this point, \
     or it was made by a program that writes none";

/// How an archive ends, where that is worth a note.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Ending {
    /// There is other data after the end.
    pub extra_data: bool,
    /// The TAR ends exactly between two entries, without the block of zeros that tells its end.
    pub no_end_mark: bool,
}

impl Ending {
    /// The notes, for an extraction and a test.
    pub fn notes(self, archive: &Path) -> Vec<SkippedEntry> {
        let notes = [(self.no_end_mark, NO_END_MARK), (self.extra_data, EXTRA_DATA)];
        notes.iter().filter(|(is_so, _)| *is_so).map(|(_, text)| archive_note(archive, text)).collect()
    }
}

/// A note about the whole archive.
pub(crate) fn archive_note(archive: &Path, reason: &str) -> SkippedEntry {
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    SkippedEntry { path: name.into_owned(), reason: reason.to_owned() }
}

/// Source item collected from disk for archiving.
#[derive(Debug, Clone)]
pub struct InputItem {
    pub disk_path: PathBuf,
    pub archive_path: String,
    pub kind: ItemKind,
    /// The Unix file type and permissions, without the set-ID and sticky bits.
    pub mode: Option<u32>,
    pub modified: Option<SystemTime>,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    File,
    Dir,
    /// A symbolic link with its target. Only on Unix, other systems pack what it points to.
    Symlink(PathBuf),
}

impl InputItem {
    pub fn is_dir(&self) -> bool {
        self.kind == ItemKind::Dir
    }

    /// `meta` must not follow a link, on Unix.
    fn new(
        disk_path: &Path,
        archive_path: String,
        meta: &fs::Metadata,
    ) -> Result<Self, RustyRarError> {
        let kind = if meta.is_dir() {
            ItemKind::Dir
        } else if cfg!(unix) && meta.is_symlink() {
            let target = fs::read_link(disk_path).map_err(|e| input_error(disk_path, e))?;
            ItemKind::Symlink(target)
        } else {
            ItemKind::File
        };
        #[cfg(unix)]
        let mode = Some(std::os::unix::fs::MetadataExt::mode(meta) & 0o170_777);
        #[cfg(not(unix))]
        let mode = None;
        Ok(Self {
            disk_path: disk_path.to_path_buf(),
            archive_path,
            size: if kind == ItemKind::File { meta.len() } else { 0 },
            kind,
            mode,
            modified: modified_as_packed(disk_path, meta),
        })
    }
}

/// The date to store. Where links are followed, it is that of the target, like the content.
fn modified_as_packed(path: &Path, meta: &fs::Metadata) -> Option<SystemTime> {
    if cfg!(not(unix)) && meta.is_symlink() {
        return fs::metadata(path).ok()?.modified().ok();
    }
    meta.modified().ok()
}

/// An error about an input, with its name.
pub(crate) fn input_error(path: &Path, error: io::Error) -> io::Error {
    let message = format!("cannot read '{}': {error}", path.display());
    io::Error::new(error.kind(), message)
}

pub(crate) fn not_a_regular_file(path: &Path) -> RustyRarError {
    RustyRarError::InvalidInput(format!("'{}' is not a regular file", path.display()))
}

/// A file that is being packed. Every format reads its input through this.
///
/// It gives as many bytes as the file had when it was opened: a file that has grown is cut there,
/// and one that has become shorter is an error.
pub(crate) struct InputFile {
    data: io::Take<File>,
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

impl InputFile {
    pub fn open(path: &Path) -> Result<Self, RustyRarError> {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        // Opening a pipe would otherwise wait for a writer.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = options.open(path).map_err(|e| match fs::metadata(path) {
            // A socket cannot even be opened.
            Ok(meta) if !meta.is_file() => not_a_regular_file(path),
            _ => input_error(path, e).into(),
        })?;
        let meta = file.metadata().map_err(|e| input_error(path, e))?;
        // It may have been replaced since it was found.
        if !meta.is_file() {
            return Err(not_a_regular_file(path));
        }
        Ok(Self {
            data: file.take(meta.len()),
            path: path.to_path_buf(),
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    /// The size when the file was opened.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The date when the file was opened. It belongs to what is read, unlike that of the item.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self.data.get_ref().metadata().map_err(|e| input_error(&self.path, e))
    }

    /// Call after reading. Reports the entry `name` if the file was written to meanwhile.
    pub fn report_changes(
        &self,
        name: &str,
        skipped: &mut Vec<SkippedEntry>,
    ) -> io::Result<()> {
        let meta = self.metadata()?;
        if meta.len() != self.size || meta.modified().ok() != self.modified {
            report(skipped, name, "changed while it was being read");
        }
        Ok(())
    }
}

impl Read for InputFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = match self.data.read(buf) {
            Ok(0) if !buf.is_empty() && self.data.limit() > 0 => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "it became shorter while it was being read",
            )),
            result => result,
        };
        result.map_err(|error| input_error(&self.path, error))
    }
}

pub(crate) fn report(skipped: &mut Vec<SkippedEntry>, path: &str, reason: impl Into<String>) {
    skipped.push(SkippedEntry {
        path: path.to_owned(),
        reason: reason.into(),
    });
}

/// Seconds since 1970. Earlier dates become 1970.
pub(crate) fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The path `relative` with `/` between its parts, and whether its last part had to be altered.
///
/// A backslash separates folders in archives, so one in a name becomes `_`. Parts that are not
/// UTF-8 get the replacement character.
#[cfg(unix)]
fn archive_name(relative: &Path) -> (String, bool) {
    use std::os::unix::ffi::OsStrExt;
    let mut altered = false;
    let parts: Vec<String> = relative
        .components()
        .map(|part| {
            let bytes = part.as_os_str().as_bytes();
            // The root is kept, so that it is rejected.
            let name = match part {
                std::path::Component::RootDir => return String::new(),
                _ => String::from_utf8_lossy(bytes).replace('\\', "_"),
            };
            altered = name.as_bytes() != bytes;
            name
        })
        .collect();
    (parts.join("/"), altered)
}

#[cfg(not(unix))]
fn archive_name(relative: &Path) -> (String, bool) {
    let is_unicode = relative.file_name().is_none_or(|name| name.to_str().is_some());
    (relative.to_string_lossy().replace('\\', "/"), !is_unicode)
}

/// Whether two paths name the same file. A link at the end is not followed.
fn same_path(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            fs::canonicalize(parent).map(|parent| parent.join(name))
        }
        (Some(_), Some(name)) => fs::canonicalize(".").map(|parent| parent.join(name)),
        _ => fs::canonicalize(path),
    };
    a == b || matches!((resolve(a), resolve(b)), (Ok(a), Ok(b)) if a == b)
}

/// What `collect_input_items` found.
pub struct Inputs {
    pub items: Vec<InputItem>,
    pub total_bytes: u64,
    /// What is left out, or stored under another name.
    pub skipped: Vec<SkippedEntry>,
}

/// The inputs while they are collected.
#[derive(Default)]
struct Collector {
    items: Vec<InputItem>,
    total_bytes: u64,
    skipped: Vec<SkippedEntry>,
    /// The path on the disk of each name in the archive, and whether it is a folder.
    names: HashMap<String, (PathBuf, bool)>,
}

impl Collector {
    /// Add `path`, found at `relative` below the folder of its input.
    fn add(
        &mut self,
        path: &Path,
        relative: &Path,
        meta: &fs::Metadata,
    ) -> Result<(), RustyRarError> {
        let (name, altered) = archive_name(relative);
        let archive_path = normalize_archive_entry_path(&name)?;
        if archive_path.is_empty() {
            return Ok(());
        }
        if cfg!(unix) && !(meta.is_file() || meta.is_dir() || meta.is_symlink()) {
            report(&mut self.skipped, &archive_path, "not a regular file");
            return Ok(());
        }
        if let Some((first, is_dir)) = self.names.get(&archive_path) {
            // Two folders become one, with the details of the first.
            if same_path(first, path) {
                return Ok(());
            }
            if *is_dir && meta.is_dir() {
                if altered {
                    let original = relative.to_string_lossy();
                    report(&mut self.skipped, &original, format!("stored as \"{archive_path}\""));
                }
                return Ok(());
            }
            return Err(RustyRarError::InvalidInput(format!(
                "'{}' and '{}' would both be stored as '{archive_path}'",
                first.display(),
                path.display()
            )));
        }
        self.names.insert(archive_path.clone(), (path.to_path_buf(), meta.is_dir()));
        if altered {
            let original = relative.to_string_lossy();
            report(&mut self.skipped, &original, format!("stored as \"{archive_path}\""));
        }
        let item = InputItem::new(path, archive_path, meta)?;
        self.total_bytes = self.total_bytes.saturating_add(item.size);
        self.items.push(item);
        Ok(())
    }
}

/// Recursively scan input paths with `walkdir` into clean relative archive entries.
///
/// Links are not followed, also when one is an input itself.
///
/// An older archive at `output_path`, or its volumes with `split`, is skipped when it is inside one
/// of the input folders, so it is not packed into the archive that replaces it.
///
/// A link that leads to nothing in the new archive is in it, but gets a note.
pub fn collect_input_items(
    inputs: &[PathBuf],
    output_path: &Path,
    split: bool,
) -> Result<Inputs, RustyRarError> {
    let mut found = find_items(inputs, output_path, split)?;
    link_notes::report_links(&found.items, &mut found.skipped);
    Ok(found)
}

/// Like `collect_input_items`, but without notes about links: they can lead to what an archive has
/// already.
fn find_items(
    inputs: &[PathBuf],
    output_path: &Path,
    split: bool,
) -> Result<Inputs, RustyRarError> {
    if inputs.is_empty() {
        return Err(RustyRarError::InvalidInput(
            "at least one input file or folder is required".to_owned(),
        ));
    }

    let old: HashSet<PathBuf> =
        old_archive(output_path, split)?.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
    let old_names: HashSet<&OsStr> = old.iter().filter_map(|path| path.file_name()).collect();
    let mut found = Collector::default();

    for raw_input in inputs {
        let meta = if cfg!(unix) {
            fs::symlink_metadata(raw_input)
        } else {
            fs::metadata(raw_input)
        };
        let meta = meta.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => RustyRarError::InvalidInput(format!(
                "input path does not exist: {}",
                raw_input.display()
            )),
            _ => input_error(raw_input, e).into(),
        })?;

        let base_parent = raw_input.parent().unwrap_or_else(|| Path::new(""));
        if !meta.is_dir() {
            if inputs.len() == 1 && !(meta.is_file() || meta.is_symlink()) {
                return Err(not_a_regular_file(raw_input));
            }
            let file_name = raw_input
                .file_name()
                .ok_or_else(|| RustyRarError::InvalidInput("invalid input filename".to_owned()))?;
            found.add(raw_input, Path::new(file_name), &meta)?;
            continue;
        }

        // Directory: walk recursively including the root folder name.
        let is_of_finder = |e: &walkdir::DirEntry| {
            cfg!(unix) && e.depth() > 0 && e.file_type().is_file() && e.file_name() == ".DS_Store"
        };
        let walk = WalkDir::new(raw_input)
            .follow_links(false)
            .into_iter()
            // The files the Finder leaves in folders, unless one is an input itself.
            .filter_entry(|e| !is_of_finder(e));
        for entry_res in walk {
            let entry = entry_res.map_err(|e| RustyRarError::Io(e.into()))?;
            // The name is compared first because resolving the path of every file is slow.
            if old_names.contains(entry.file_name())
                && entry.file_type().is_file()
                && fs::canonicalize(entry.path()).is_ok_and(|p| old.contains(&p))
            {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(base_parent)
                .unwrap_or(entry.path());
            // Where links are followed, the input itself can be one.
            if entry.depth() == 0 {
                found.add(entry.path(), relative, &meta)?;
                continue;
            }
            let meta = entry.metadata().map_err(|e| RustyRarError::Io(e.into()))?;
            found.add(entry.path(), relative, &meta)?;
        }
    }

    if found.items.is_empty() {
        let mut message = "there is nothing to store".to_owned();
        if let Some(first) = found.skipped.first() {
            message += &format!(": '{}' was left out, {}", first.path, first.reason);
            if found.skipped.len() > 1 {
                message += &format!(", and {} more", found.skipped.len() - 1);
            }
        }
        return Err(RustyRarError::InvalidInput(message));
    }

    Ok(Inputs {
        items: found.items,
        total_bytes: found.total_bytes,
        skipped: found.skipped,
    })
}

/// Build an `ArchiveEntry` cleanly from normalized metadata.
pub fn make_entry(
    raw_path: &str,
    is_dir: bool,
    size: u64,
    compressed_size: Option<u64>,
    modified: Option<String>,
    encrypted: bool,
    method: Option<String>,
    crc32: Option<u32>,
) -> Result<ArchiveEntry, RustyRarError> {
    let norm = normalize_archive_entry_path(raw_path)?;
    let (parent, name) = split_parent_name(&norm);
    let ratio = match (is_dir, size, compressed_size) {
        (false, s, Some(c)) if s > 0 => {
            let pct = (1.0 - (c as f64 / s as f64)) * 100.0;
            Some((pct * 10.0).round() / 10.0)
        }
        (false, 0, Some(0)) => Some(0.0),
        _ => None,
    };

    Ok(ArchiveEntry {
        path: norm,
        name,
        parent,
        is_dir,
        size,
        compressed_size,
        ratio,
        modified,
        encrypted,
        method,
        crc32,
        size_unknown: false,
        link_kind: None,
        link_target: None,
    })
}

pub fn split_parent_name(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((parent, name)) => (parent.to_owned(), name.to_owned()),
        None => (String::new(), path.to_owned()),
    }
}

pub fn build_listing(
    archive_path: &Path,
    format: ArchiveFormat,
    entries: Vec<ArchiveEntry>,
) -> Result<ArchiveListing, RustyRarError> {
    let vol_set = crate::volume::resolve_volume_set(archive_path)?;
    build_listing_from_volumes(&vol_set, format, entries)
}

pub fn build_listing_from_volumes(
    vol_set: &VolumeSet,
    format: ArchiveFormat,
    entries: Vec<ArchiveEntry>,
) -> Result<ArchiveListing, RustyRarError> {
    let archive_size = vol_set.total_size;
    let volume_count = vol_set.volume_count();
    let mut total_uncompressed = 0u64;
    let mut total_compressed = 0u64;
    let mut folder_count = 0usize;
    let mut has_encrypted_entries = false;
    let mut sizes_incomplete = false;

    for e in &entries {
        sizes_incomplete |= e.size_unknown;
        if e.is_dir {
            folder_count += 1;
        } else {
            total_uncompressed = total_uncompressed.saturating_add(e.size);
            total_compressed = total_compressed.saturating_add(e.compressed_size.unwrap_or(0));
        }
        if e.encrypted {
            has_encrypted_entries = true;
        }
    }

    if total_compressed == 0 && !entries.is_empty() {
        total_compressed = archive_size;
    }

    let entry_count = entries.len().saturating_sub(folder_count);
    let format_label = if volume_count > 1 {
        format!("{} • {} vol", format.label(), volume_count)
    } else {
        format.label().to_owned()
    };

    Ok(ArchiveListing {
        archive_path: vol_set.first_volume.clone(),
        format,
        format_label,
        archive_size,
        volume_count,
        total_uncompressed,
        total_compressed,
        entry_count,
        folder_count,
        has_encrypted_entries,
        entries,
        sizes_incomplete,
        unsafe_entries: Vec::new(),
        unsafe_entry_count: 0,
        size_hint: None,
        name_encoding: None,
    })
}

/// The name of the only file in the archive at `path`, which stores none: that of the archive without
/// one of these endings, in any case. If it has none of them, or nothing else, it gets another one.
pub(crate) fn name_without_ending(path: &Path, endings: &[&str]) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let rest = endings.iter().find_map(|ending| {
        let at = name.len().checked_sub(ending.len() + 1).filter(|at| *at > 0)?;
        let (rest, end) = name.split_at_checked(at)?;
        (end.starts_with('.') && end[1..].eq_ignore_ascii_case(ending)).then_some(rest)
    });
    rest.map_or_else(|| format!("{name}.out"), str::to_owned)
}

/// The longest path or link target that is accepted, where the names in an archive are not simply as
/// long as they are in the file: they are compressed, or used several times. No system allows more.
pub(crate) const MAX_NAME: usize = 64 * 1024;

/// Counts all paths and link targets that are read in one run.
pub(crate) struct Names {
    format: ArchiveFormat,
    /// `None` if the run keeps none of them.
    left: Option<usize>,
}

impl Names {
    /// Enough for a million entries with paths of 100 bytes. They are kept up to four times.
    const MAX_TOTAL: usize = 128 << 20;

    /// For a run that keeps the names in memory, like a listing. Any other run only has the limit for
    /// each of them, so that it can extract or test an archive of any size.
    pub fn new(format: ArchiveFormat, are_kept: bool) -> Self {
        Self { format, left: are_kept.then_some(Self::MAX_TOTAL) }
    }

    /// Count one before it is kept.
    pub fn add(&mut self, len: usize) -> Result<(), RustyRarError> {
        if len > MAX_NAME {
            return Err(Self::too_long(self.format));
        }
        let Some(left) = &mut self.left else { return Ok(()) };
        *left = left.checked_sub(len).ok_or_else(|| {
            let (label, most) = (self.format.label(), Self::MAX_TOTAL >> 20);
            RustyRarError::UnsupportedFormat(format!("{label} with more than {most} MB of names"))
        })?;
        Ok(())
    }

    pub fn too_long(format: ArchiveFormat) -> RustyRarError {
        let (label, most) = (format.label(), MAX_NAME >> 10);
        RustyRarError::UnsupportedFormat(format!(
            "{label} with a path or link target of more than {most} KB"
        ))
    }
}

/// Longer than any system allows for the target of a link.
pub(crate) const MAX_LINK_TARGET: usize = 64 * 1024;

/// What kind of link an entry is, and where it leads, if that is known.
pub(crate) type Link = (LinkKind, Option<String>);

/// What may still be spent in one listing on link targets that are stored as content. An archive can
/// make each of them expensive, also with entries that share their data.
pub(crate) struct TargetBudget {
    /// In bytes, about as many as are unpacked. Mostly this decides, so that the result is always the
    /// same.
    work: u64,
    /// Only for slow disks and strange archives.
    time: Duration,
}

impl TargetBudget {
    /// This takes a fraction of a second, if more is spent for packed data that takes longer than its
    /// content: small blocks of Zstandard with their own tables would take 3 s.
    const WORK: u64 = 32 << 20;
    const TIME: Duration = Duration::from_secs(10);
    /// What some decoders do to give even one byte: BZip2 unpacks a block of up to 900,000 bytes, and
    /// PPMd fills its memory, for which the archive names the size.
    pub const SLOW_START: u64 = 1 << 20;

    pub fn new() -> Self {
        Self { work: Self::WORK, time: Self::TIME }
    }

    /// How much work can still be done.
    pub fn left(&self) -> u64 {
        if self.time.is_zero() { 0 } else { self.work }
    }

    pub fn spend(&mut self, work: u64) {
        self.work = self.work.saturating_sub(work);
    }

    /// Do something, and count the time that it takes.
    pub fn time<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = work();
        self.time = self.time.saturating_sub(started.elapsed());
        result
    }
}

/// Collects the entries of a listing, and apart from them the unsafe paths.
#[derive(Default)]
pub(crate) struct Listed {
    entries: Vec<ArchiveEntry>,
    unsafe_entries: Vec<String>,
    unsafe_entry_count: usize,
    /// The length of all link targets.
    targets_len: usize,
    /// Whether they have become too long together. Then all others are left out.
    has_all_targets: bool,
}

impl Listed {
    /// The clean path of an entry. `None` if it is not to be listed: the path is empty, or unsafe,
    /// which is noted.
    pub fn path(&mut self, raw: &str) -> Option<String> {
        const MAX_PATHS: usize = 1000;
        if let Ok(path) = normalize_archive_entry_path(raw) {
            return Some(path).filter(|path| !path.is_empty());
        }
        if self.unsafe_entries.len() < MAX_PATHS {
            self.unsafe_entries.push(shortened(raw));
        }
        self.unsafe_entry_count += 1;
        None
    }

    /// Whether the target of another link would be kept.
    pub fn takes_targets(&self) -> bool {
        !self.has_all_targets
    }

    pub fn push(&mut self, mut entry: ArchiveEntry, size_unknown: bool, link: Option<Link>) {
        // Enough for 100,000 links with ordinary targets.
        const MAX_TARGETS: usize = 16 << 20;
        entry.size_unknown = size_unknown;
        if size_unknown {
            entry.ratio = None;
        }
        if let Some((kind, target)) = link {
            entry.link_kind = Some(kind);
            let target = target.filter(|to| !to.is_empty() && to.len() <= MAX_LINK_TARGET);
            if let Some(target) = target {
                self.has_all_targets |= self.targets_len + target.len() > MAX_TARGETS;
                if self.takes_targets() {
                    self.targets_len += target.len();
                    entry.link_target = Some(target);
                }
            }
        }
        self.entries.push(entry);
    }

    pub fn finish(
        self,
        vol_set: &VolumeSet,
        format: ArchiveFormat,
    ) -> Result<ArchiveListing, RustyRarError> {
        Ok(ArchiveListing {
            unsafe_entries: self.unsafe_entries,
            unsafe_entry_count: self.unsafe_entry_count,
            ..build_listing_from_volumes(vol_set, format, self.entries)?
        })
    }
}

/// A path to show. A very long one, which a TAR can have, loses its middle.
fn shortened(path: &str) -> String {
    /// How much is kept at each end.
    const PART: usize = 512;
    if path.len() <= 2 * PART {
        return path.to_owned();
    }
    let start = path.floor_char_boundary(PART);
    let end = path.ceil_char_boundary(path.len() - PART);
    format!("{}…{}", &path[..start], &path[end..])
}

/// Check if an entry path matches any selected entry or folder prefix.
pub fn matches_selection(entry_path: &str, selected: &[String]) -> bool {
    if selected.is_empty() {
        return true;
    }
    selected.iter().any(|sel| {
        let sel_trim = sel.trim_end_matches('/');
        entry_path == sel_trim || entry_path.starts_with(&format!("{sel_trim}/"))
    })
}

pub fn format_unix_timestamp(secs: u64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
}

/// What an I/O error from reading an archive means.
pub(crate) enum ReadProblem {
    /// The content of the archive is broken.
    Damage,
    /// The archive needs more than there is here. The text says what.
    Unsupported(String),
    /// A file or disk cannot be read.
    Disk,
}

/// The decoders report damage as I/O errors too, but of a few kinds, and without a code of the
/// system.
pub(crate) fn read_problem(error: &io::Error) -> ReadProblem {
    use io::ErrorKind::{InvalidData, InvalidInput, Other, OutOfMemory, UnexpectedEof, Unsupported};
    use zstd::zstd_safe::zstd_sys::ZSTD_ErrorCode;

    let mut error = error;
    loop {
        if error.raw_os_error().is_some() {
            return ReadProblem::Disk;
        }
        let Some(inner) = error.get_ref() else { break };
        if let Some(e) = inner.downcast_ref::<zstd::Error>()
            && e.is(ZSTD_ErrorCode::ZSTD_error_frameParameter_windowTooLarge)
        {
            let text = "Zstandard that needs more than 128 MB of memory";
            return ReadProblem::Unsupported(text.to_owned());
        }
        // The `tar` crate puts its own error around that of the reader below.
        match inner.source().and_then(|e| e.downcast_ref()) {
            Some(cause) => error = cause,
            None => break,
        }
    }
    match error.kind() {
        OutOfMemory => ReadProblem::Unsupported("it needs more memory than is available".to_owned()),
        Unsupported => ReadProblem::Unsupported(error.to_string()),
        InvalidData | InvalidInput | Other | UnexpectedEof => ReadProblem::Damage,
        _ => ReadProblem::Disk,
    }
}

/// Turn an I/O error from reading an archive into ours. Not for errors from writing the output,
/// which can look the same.
pub(crate) fn reading_error(error: io::Error) -> RustyRarError {
    match from_io(error) {
        RustyRarError::Io(e) => match read_problem(&e) {
            ReadProblem::Damage => RustyRarError::Damaged(RustyRarError::Io(e).to_string()),
            ReadProblem::Unsupported(what) => RustyRarError::UnsupportedFormat(what),
            ReadProblem::Disk => RustyRarError::Io(e),
        },
        other => other,
    }
}

/// Take back the error that a reader below passed on as an I/O error.
pub(crate) fn from_io(error: io::Error) -> RustyRarError {
    error.downcast::<RustyRarError>().unwrap_or_else(RustyRarError::from)
}

/// Data from an archive, to be copied to an output. Its errors are those of `reading_error`, and
/// `from_io` takes them back.
pub(crate) struct ArchiveData<R>(pub R);

impl<R: Read> Read for ArchiveData<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|e| match e.kind() {
            io::ErrorKind::Interrupted => e,
            _ => io::Error::other(reading_error(e)),
        })
    }
}

/// Fails once the operation is cancelled, and waits while it is paused. `from_io` takes the error
/// back.
pub(crate) struct Cancellable<'a, R> {
    inner: R,
    cancel: &'a CancelToken,
}

impl<'a, R> Cancellable<'a, R> {
    pub fn new(inner: R, cancel: &'a CancelToken) -> Self {
        Self { inner, cancel }
    }
}

impl<R: Read> Read for Cancellable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.cancel.check().map_err(io::Error::other)?;
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for Cancellable<'_, R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

/// Reads the data of an entry and fails if it ends before `left` bytes. Some libraries take an
/// archive that is cut off for the end of the entry.
pub(crate) struct WholeEntry<R> {
    inner: R,
    left: u64,
}

impl<R> WholeEntry<R> {
    pub fn new(inner: R, size: u64) -> Self {
        Self { inner, left: size }
    }
}

impl<R: Read> Read for WholeEntry<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 && !buf.is_empty() && self.left > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left = self.left.saturating_sub(n as u64);
        Ok(n)
    }
}

/// Whether to make a link of an entry with this Unix mode. ZIP and 7Z store the target of a link
/// as its content, and other systems get that content as a file.
pub(crate) fn is_symlink_mode(mode: Option<u32>) -> bool {
    cfg!(unix) && mode.is_some_and(|m| m & 0o170000 == 0o120000)
}

/// The content of a symbolic link entry: its target. `None` if it cannot be one.
pub(crate) fn read_link_target(mut reader: impl Read) -> io::Result<Option<String>> {
    let mut target = Vec::new();
    reader.by_ref().take(MAX_LINK_TARGET as u64 + 1).read_to_end(&mut target)?;
    if target.len() > MAX_LINK_TARGET {
        return Ok(None);
    }
    Ok(String::from_utf8(target).ok())
}

/// Add a symbolic link with the result of `read_link_target`.
pub(crate) fn add_symlink(
    ex: &Extractor<'_>,
    raw: &str,
    target: Option<String>,
) -> Result<(), RustyRarError> {
    match target {
        Some(target) => ex.symlink(raw, &target),
        None => ex.skip(raw, "its link target is not a valid path"),
    }
}

/// How much content has to match its checksums to show that a password is right. The checksum of
/// a single byte matches by chance for one wrong password in 256.
pub(crate) const PASSWORD_CHECK_LEN: u64 = 8;

/// An entry can have another password than the rest. So when one refuses the password, other
/// requested ones can still prove it. This many refusals are paid for, as mostly the password is
/// just wrong. Only those count that cost something: content that was read, or a key that was made
/// for it. A refusal that the format gives for nearly nothing, like a ZIP when an entry is opened,
/// never counts, so there every requested entry is asked.
pub(crate) const MAX_REFUSALS: usize = 8;

/// The rule for an entry that refuses the password. `proved` tells how much content of entries in
/// the same request has matched its checksums. If that proves the password, another one would not
/// help the whole request, and it is the error of `entry_refused`. Else the user is asked again.
pub(crate) fn refusal(format: &str, proved: u64) -> RustyRarError {
    if proved >= PASSWORD_CHECK_LEN {
        entry_refused(format)
    } else {
        RustyRarError::InvalidPassword
    }
}

/// For an entry that refuses a password that others in the same request have proved. This is no
/// `InvalidPassword`, see `refusal`.
pub(crate) fn entry_refused(format: &str) -> RustyRarError {
    RustyRarError::Damaged(format!(
        "{format} archive error: an encrypted entry is damaged, or has another password"
    ))
}

/// 7Z and RAR count time in steps of 100 ns since 1601.
pub(crate) fn from_windows_time(ticks: u64) -> Option<SystemTime> {
    const UNIX_EPOCH_SECS: u64 = 11_644_473_600;
    let since_1601 = Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
    SystemTime::UNIX_EPOCH
        .checked_sub(Duration::from_secs(UNIX_EPOCH_SECS))?
        .checked_add(since_1601)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn names_have_a_limit() {
        let mut names = Names::new(ArchiveFormat::SevenZ, true);
        // An honest archive with a million entries, and then as much as is left.
        (0..1_000_000).for_each(|_| names.add(100).unwrap());
        (0..522).for_each(|_| names.add(MAX_NAME).unwrap());
        let left = names.left.unwrap();
        assert!(left < MAX_NAME && names.add(left + 1).is_err());
        assert!(names.add(left).is_ok() && names.add(0).is_ok());
        assert!(names.add(1).unwrap_err().to_string().contains("7Z with more than 128 MB of names"));
        assert!(Names::new(ArchiveFormat::Tar, true).add(MAX_NAME + 1).is_err());

        // What is not kept has no limit, but each one still has.
        let mut names = Names::new(ArchiveFormat::Tar, false);
        (0..3000).for_each(|_| names.add(MAX_NAME).unwrap());
        assert!(names.add(MAX_NAME + 1).unwrap_err().to_string().contains("more than 64 KB"));
    }

    /// An opened file with 100 bytes, and its path to write to.
    fn input() -> (tempfile::TempDir, PathBuf, InputFile) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, [1; 100]).unwrap();
        let input = InputFile::open(&path).unwrap();
        (dir, path, input)
    }

    fn read(input: &mut InputFile) -> (io::Result<usize>, Vec<SkippedEntry>) {
        let result = input.read_to_end(&mut Vec::new());
        let mut skipped = Vec::new();
        input.report_changes("a", &mut skipped).unwrap();
        (result, skipped)
    }

    #[test]
    fn a_shorter_input_is_an_error() {
        let (_dir, path, mut input) = input();
        fs::write(&path, [1; 10]).unwrap();
        let error = read(&mut input).0.unwrap_err();
        assert!(error.to_string().contains("became shorter"), "{error}");
    }

    #[test]
    fn a_longer_input_is_cut_and_reported() {
        let (_dir, path, mut input) = input();
        File::options().append(true).open(path).unwrap().write_all(b"more").unwrap();
        let (result, skipped) = read(&mut input);
        assert_eq!(result.unwrap(), 100);
        assert_eq!(skipped[0].reason, "changed while it was being read");
    }

    #[test]
    fn an_unchanged_input_is_not_reported() {
        let (_dir, _path, mut input) = input();
        let (result, skipped) = read(&mut input);
        assert_eq!(result.unwrap(), 100);
        assert!(skipped.is_empty());
    }

    /// Not every file system takes such names, so this is tested without one.
    #[test]
    fn names_are_made_fit_for_an_archive() {
        let name = |bytes| archive_name(Path::new(OsStr::from_bytes(bytes)));
        assert_eq!(name(b"a/b"), ("a/b".to_owned(), false));
        assert_eq!(name(b"a/b\\c"), ("a/b_c".to_owned(), true));
        assert_eq!(name(b"a/\xffb"), ("a/\u{fffd}b".to_owned(), true));
        // Only the altered part itself counts, not what is in an altered folder.
        assert_eq!(name(b"a\\b/c"), ("a_b/c".to_owned(), false));
    }
}
