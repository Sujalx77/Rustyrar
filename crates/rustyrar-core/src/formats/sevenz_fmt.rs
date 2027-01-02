use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{
    Archive, ArchiveEntry as Entry, ArchiveWriter, BlockDecoder, EncoderConfiguration,
    EncoderMethod, Error as LibError, NtTime, Password, PreparedBlock, SourceReader, prepare_block,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::{RustyRarError, THREAD_NAME};
use crate::extract_out::{EntryMeta, Extractor};
use crate::formats::add::{
    create_sink, encrypted, new_items, not_kept, not_read_back, not_the_same, pass_on_mark,
};
use crate::formats::sevenz_plan::{
    Block, Order, blocks_at_once, check_advanced, physical_memory, plan_blocks, settings,
};
use crate::formats::{
    Cancellable, InputFile, InputItem, Inputs, ItemKind, Listed, MAX_REFUSALS, Names,
    PASSWORD_CHECK_LEN,
    ReadProblem, TargetBudget,
    add_symlink, collect_input_items, refusal, report,
    format_unix_timestamp, from_windows_time,
    is_symlink_mode, make_entry, matches_selection, read_link_target, read_problem, unix_seconds,
};
use crate::model::{
    ArchiveFormat, ArchiveListing, CompressionLevel, LinkKind, OperationSummary, PreviewContent,
    SevenZAdvanced, SkippedEntry, TestSummary,
};
use crate::preview::{
    MAX_PASSWORD_CHECK_BYTES, build_preview, max_preview_bytes_for_entry, password_unchecked,
};
use crate::progress::{
    CancelToken, ProgressPhase, ProgressTracker, TrackedReader, TrackedWriter,
};
use crate::security::normalize_archive_entry_path;
use crate::volume::{ArchiveSink, MultiVolumeReader, Unchanged, VolumeSet, resolve_volume_set};

/// 7-Zip on Unix sets this attribute and puts the mode in the high half.
const UNIX_MODE: u32 = 0x8000;
/// The most memory for the list of files. It is compressed as a whole, so a small archive can ask for
/// much more, and the library says no only when it has used this much. A million entries with
/// paths of 100 letters need 400 MB, and the 128 MB of names that are allowed 384 MB.
const MAX_HEADER_KB: usize = 640 << 10;

// ---- Reading ----

/// An open archive.
struct Reader<R> {
    archive: Archive,
    source: R,
    password: Password,
    /// The limit for the memory of the library while it reads the list of files.
    header_kb: usize,
    /// How much content of wanted entries has shown that the password is right.
    verified: u64,
}

fn open(
    vol_set: &VolumeSet,
    password: Option<&str>,
) -> Result<Reader<MultiVolumeReader>, RustyRarError> {
    let source = MultiVolumeReader::open(vol_set)?;
    // The header and each decoder may use this much, so that an archive cannot take all of the
    // memory by naming a huge dictionary.
    Reader::new(source, password, physical_memory() / 4)
}

impl<R: Read + Seek> Reader<R> {
    fn new(
        mut source: R,
        password: Option<&str>,
        memory_limit: u64,
    ) -> Result<Self, RustyRarError> {
        let limit_kb = usize::try_from(memory_limit / 1024).unwrap_or(usize::MAX);
        let password = password.map(Password::from).unwrap_or_else(Password::empty);
        let mut read = |limit_kb| Archive::read_with_memory_limit(&mut source, &password, limit_kb);
        let header_kb = limit_kb.min(MAX_HEADER_KB);
        let archive = match read(header_kb) {
            Ok(archive) => {
                let mut names = Names::new(ArchiveFormat::SevenZ, true);
                archive.files.iter().try_for_each(|entry| names.add(entry.name().len()))?;
                // The library keeps this limit for the decoders, and has no other way to change it.
                // The list is read again, so the first one has to go before: both would be there
                // at the same time.
                if header_kb < limit_kb && needs_more(&archive, header_kb) {
                    drop(archive);
                    read(limit_kb)
                } else {
                    Ok(archive)
                }
            }
            error => error,
        };
        let archive = archive.map_err(|e| {
            // With a password, the library reports any damage as a wrong one.
            let encrypted = !password.is_empty() && has_encrypted_header(&mut source, header_kb);
            if encrypted && is_damage(&e) {
                RustyRarError::InvalidPassword
            } else {
                reading_error(&e, None)
            }
        })?;
        Ok(Self { archive, source, password, header_kb, verified: 0 })
    }

    /// Give the entries that `wanted` accepts to `each`, which returns whether to go on. What it
    /// leaves of the data is skipped. Blocks without a wanted entry are not read.
    fn for_each(
        &mut self,
        cancel: &CancelToken,
        wanted: impl Fn(&Entry) -> bool,
        each: impl FnMut(&Entry, &mut dyn Read) -> Result<bool, EachError>,
    ) -> Result<(), RustyRarError> {
        match self.for_each_wanted(cancel, &wanted, each) {
            // Another entry can come later that proves the password.
            Err(RustyRarError::InvalidPassword) if self.verified < PASSWORD_CHECK_LEN => {
                let tracker = ProgressTracker::noop("check");
                self.check_password(&tracker, cancel, MAX_PASSWORD_CHECK_BYTES, wanted)?;
                Err(self.refused())
            }
            Err(RustyRarError::InvalidPassword) => Err(self.refused()),
            result => result,
        }
    }

    /// What it means that an entry refuses the password.
    fn refused(&self) -> RustyRarError {
        refusal("7z", self.verified)
    }

    fn for_each_wanted(
        &mut self,
        cancel: &CancelToken,
        wanted: impl Fn(&Entry) -> bool,
        mut each: impl FnMut(&Entry, &mut dyn Read) -> Result<bool, EachError>,
    ) -> Result<(), RustyRarError> {
        let mut next = 0;
        for index in 0..=self.archive.blocks.len() {
            let archive = &self.archive;
            // Folders and empty files are in no block. They are handled in the order of the
            // archive, as the last entry of a name has to win. A block without files can name an
            // earlier place.
            let first = match archive.stream_map.block_first_file_index.get(index) {
                Some(first) => *first,
                None => archive.files.len(),
            };
            for i in next..first {
                let entry = &archive.files[i];
                if archive.stream_map.file_block_index[i].is_some() || !wanted(entry) {
                    continue;
                }
                cancel.check()?;
                match each(entry, &mut io::empty()) {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(EachError::Reading(e)) => return Err(e.into()),
                    Err(EachError::Other(e)) => return Err(e),
                }
            }
            next = next.max(first);
            if index == archive.blocks.len() {
                break;
            }

            cancel.check()?;
            let entries = self.block_entries(index);
            let Some(last) = entries.iter().rposition(&wanted) else {
                continue;
            };
            let first_wanted = entries.iter().position(&wanted).unwrap_or(last);
            let count = entries.len();
            let mut stopped = false;
            let is_encrypted = is_encrypted(&self.archive.blocks[index]);
            let mut verified = 0u64;
            let result = self.read_block(index, first_wanted, |position, entry, data| {
                cancel.check()?;
                if wanted(entry) {
                    if !each(entry, data)? {
                        stopped = true;
                        return Ok(false);
                    }
                    // The checksum is compared at the end.
                    skip(data, cancel)?;
                    if is_encrypted {
                        verified = verified.saturating_add(checked_len(entry));
                    }
                }
                // The rest of the block is not needed. If this is its end, the library checks
                // that.
                if position >= last && position + 1 < count {
                    return Ok(false);
                }
                // The next entry starts where this one ends.
                skip(data, cancel)?;
                Ok(true)
            });
            self.verified = self.verified.saturating_add(verified);
            result?;
            if stopped {
                return Ok(());
            }
        }
        Ok(())
    }

    fn block_entries(&self, index: usize) -> &[Entry] {
        let map = &self.archive.stream_map;
        let first = map.block_first_file_index[index];
        let of_block = map.file_block_index[first..].iter().take_while(|b| **b == Some(index));
        &self.archive.files[first..first + of_block.count()]
    }

    /// Give the entries of a block with their position to `each`, until it returns `false`. If
    /// the decoder fails before the first one, the error names the entry at `first_wanted`.
    fn read_block(
        &mut self,
        index: usize,
        first_wanted: usize,
        mut each: impl FnMut(usize, &Entry, &mut dyn Read) -> Result<bool, EachError>,
    ) -> Result<(), RustyRarError> {
        let Self { archive, source, password, .. } = self;
        let block = BlockDecoder::new(1, index, archive, password, source);
        // The library takes only its own error type, and with a password it reports every I/O
        // error as a wrong password. So errors that do not come from reading the archive are kept
        // here.
        let mut failed = None;
        let mut current = None;
        let result = block.for_each_entries(&mut |entry, data| {
            let position = current.map_or(0, |i| i + 1);
            current = Some(position);
            each(position, entry, data).map_err(|e| match e {
                EachError::Reading(e) => e.into(),
                EachError::Other(e) => {
                    failed = Some(e);
                    io::Error::other("stopped").into()
                }
            })
        });
        if let Some(e) = failed {
            return Err(e);
        }
        result.map(drop).map_err(|e| {
            // The wrong password gives garbage, which looks like damage.
            if is_encrypted(&archive.blocks[index]) && !password.is_empty() && is_damage(&e) {
                return RustyRarError::InvalidPassword;
            }
            let first = archive.stream_map.block_first_file_index[index];
            let name = archive.files[first + current.unwrap_or(first_wanted)].name();
            reading_error(&e, Some(name))
        })
    }

    /// Find a missing or wrong password without giving out any entry. This reads the start of the
    /// encrypted block with a wanted entry where the least has to be read to be sure, or of
    /// several if each holds only a few bytes. Nothing after the last wanted entry is read.
    ///
    /// If blocks refuse the password, and other wanted entries prove it, the error is that of
    /// `entry_refused`. Only a few more are read to find that out.
    ///
    /// Returns false, and does not know, if that is more than `limit` bytes.
    fn check_password(
        &mut self,
        tracker: &ProgressTracker,
        cancel: &CancelToken,
        limit: u64,
        wanted: impl Fn(&Entry) -> bool,
    ) -> Result<bool, RustyRarError> {
        // Whether the block is too short, how much to read, its index, and its last wanted entry.
        let mut checks: Vec<(bool, u64, usize, usize)> = Vec::new();
        for (index, block) in self.archive.blocks.iter().enumerate() {
            let entries = self.block_entries(index);
            let Some(last) = entries.iter().rposition(&wanted) else {
                continue;
            };
            if !is_encrypted(block) {
                continue;
            }
            if self.password.is_empty() {
                return Err(RustyRarError::PasswordRequired);
            }
            let (mut checked, mut read) = (0u64, 0u64);
            for entry in &entries[..=last] {
                if checked >= PASSWORD_CHECK_LEN {
                    break;
                }
                read = read.saturating_add(entry.size);
                checked = checked.saturating_add(checked_len(entry));
            }
            checks.push((checked < PASSWORD_CHECK_LEN, read, index, last));
        }
        if checks.is_empty() {
            return Ok(true);
        }
        // Then opening the archive has already proved the password, as the names could be read.
        if has_encrypted_header(&mut self.source, self.header_kb) {
            self.verified = PASSWORD_CHECK_LEN;
            return Ok(true);
        }
        let _phase = tracker.enter_phase(ProgressPhase::CheckingPassword);
        checks.sort_unstable();

        // All that matched, and what of it was wanted.
        let (mut checked, mut proof) = (0u64, 0u64);
        let (mut total, mut refusals) = (0u64, 0);
        for (_, read, index, last) in checks {
            if checked >= PASSWORD_CHECK_LEN || refusals >= MAX_REFUSALS {
                break;
            }
            total = total.saturating_add(read);
            if refusals > 0 && total > MAX_PASSWORD_CHECK_BYTES {
                break;
            }
            if total > limit {
                return Ok(false);
            }
            let result = self.read_block(index, 0, |position, entry, data| {
                skip(data, cancel)?;
                checked = checked.saturating_add(checked_len(entry));
                if wanted(entry) {
                    proof = proof.saturating_add(checked_len(entry));
                }
                Ok(checked < PASSWORD_CHECK_LEN && position < last)
            });
            match result {
                Err(RustyRarError::InvalidPassword) => refusals += 1,
                result => result?,
            }
        }
        self.verified = self.verified.max(proof);
        if refusals > 0 { Err(self.refused()) } else { Ok(true) }
    }

    /// Where the symbolic links lead, by the index of the entry. A target is stored like the content
    /// of a file, after everything before it in the block. So those are left out that would take
    /// too long, and those that cannot be read, also for lack of the right password.
    fn link_targets(
        &mut self,
        cancel: &CancelToken,
    ) -> Result<HashMap<usize, String>, RustyRarError> {
        /// What it costs to start with a block.
        const START: u64 = 8 << 10;

        let mut targets = HashMap::new();
        let mut budget = TargetBudget::new();
        for index in 0..self.archive.blocks.len() {
            cancel.check()?;
            let entries = self.block_entries(index);
            let Some(first_link) = entries.iter().position(is_link) else {
                continue;
            };
            let block = &self.archive.blocks[index];
            let is_encrypted = is_encrypted(block);
            if is_encrypted && self.password.is_empty() {
                continue;
            }
            let mut cost = START;
            for (i, coder) in block.coders.iter().enumerate() {
                let method = coder.encoder_method_id();
                if method == EncoderMethod::ID_BZIP2 || method == EncoderMethod::ID_PPMD {
                    cost = cost.saturating_add(TargetBudget::SLOW_START);
                }
                // A coder can give the next one more than comes out at the end.
                let size = block.get_unpack_size_at_index(i);
                cost = cost.saturating_add(size.saturating_sub(block.get_unpack_size()));
            }
            // Go as far as the budget allows.
            let mut last = None;
            for (position, entry) in entries.iter().enumerate() {
                cost = cost.saturating_add(entry.size);
                if cost > budget.left() {
                    break;
                }
                if is_link(entry) {
                    last = Some((position, cost));
                }
            }
            let Some((last, cost)) = last else {
                continue;
            };
            budget.spend(cost);
            let first = self.archive.stream_map.block_first_file_index[index];
            // What was read before a failure is still good, as each entry has its own checksum.
            let _ = budget.time(|| self.read_block(index, first_link, |position, entry, data| {
                if is_link(entry) {
                    let target = read_link_target(&mut *data).map_err(EachError::Reading)?;
                    // Without a checksum, a wrong password would give any text.
                    if let Some(target) = target.filter(|_| entry.has_crc || !is_encrypted) {
                        targets.insert(first + position, target);
                    }
                }
                skip(data, cancel)?;
                Ok(position < last)
            }));
        }
        cancel.check()?;
        Ok(targets)
    }

    /// Fail if the name of any entry is unsafe.
    fn check_names(&self) -> Result<(), RustyRarError> {
        for entry in &self.archive.files {
            normalize_archive_entry_path(entry.name())?;
        }
        Ok(())
    }
}

/// Whether a decoder can need more memory than this. The properties have the size of the dictionary, or
/// for PPMd that of the model.
fn needs_more(archive: &Archive, limit_kb: usize) -> bool {
    archive.blocks.iter().flat_map(|block| &block.coders).any(|coder| {
        let size = match (coder.encoder_method_id(), coder.properties()) {
            (EncoderMethod::ID_LZMA2, [size @ 0..=40]) => u64::from(2 | (size & 1)) << (size / 2 + 11),
            (EncoderMethod::ID_LZMA | EncoderMethod::ID_PPMD, [_, a, b, c, d]) => {
                u32::from_le_bytes([*a, *b, *c, *d]).into()
            }
            _ => return false,
        };
        // It needs a little more than that.
        size / 1024 >= limit_kb as u64 / 2
    })
}

/// Whether the list of files needs a password. The library tells that only without one.
fn has_encrypted_header<R: Read + Seek>(source: &mut R, limit_kb: usize) -> bool {
    let result = Archive::read_with_memory_limit(source, &Password::empty(), limit_kb);
    matches!(result, Err(LibError::PasswordRequired))
}

/// Why the work on an entry failed.
enum EachError {
    /// Its data could not be read from the archive.
    Reading(io::Error),
    Other(RustyRarError),
}

impl From<RustyRarError> for EachError {
    fn from(error: RustyRarError) -> Self {
        Self::Other(error)
    }
}

/// Read to the end. In a solid block that can take a while.
fn skip(data: &mut dyn Read, cancel: &CancelToken) -> Result<(), EachError> {
    copy(data, |_| cancel.check())
}

/// Give all the data to `write` in pieces.
fn copy(
    data: &mut dyn Read,
    mut write: impl FnMut(&[u8]) -> Result<(), RustyRarError>,
) -> Result<(), EachError> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match data.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => write(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(EachError::Reading(e)),
        }
    }
}

/// Whether this is an "anti-item" of 7-Zip, which tells it to delete something.
///
/// RustyRAR up to 0.3.1 set the same mark on every normal folder by mistake, but with a date, which
/// 7-Zip leaves out.
fn is_delete_mark(entry: &Entry) -> bool {
    entry.is_anti_item() && !(entry.is_directory() && entry.has_last_modified_date)
}

/// How much of the entry is covered by a checksum.
fn checked_len(entry: &Entry) -> u64 {
    if entry.has_crc { entry.size } else { 0 }
}

fn is_encrypted(block: &sevenz_rust2::Block) -> bool {
    block.coders.iter().any(|c| c.encoder_method_id() == EncoderMethod::ID_AES256_SHA256)
}

/// The names of the methods of a block, without the encryption.
fn method_names(block: &sevenz_rust2::Block) -> String {
    let names: Vec<_> = block
        .coders
        .iter()
        .map(|coder| coder.encoder_method_id())
        .filter(|id| *id != EncoderMethod::ID_AES256_SHA256)
        .map(|id| EncoderMethod::by_id(id).map_or("unknown", |method| method.name()))
        .collect();
    format!("7z/{}", names.join("+"))
}

pub fn list_7z(
    path: &Path,
    password: Option<&str>,
    cancel: &CancelToken,
) -> Result<ArchiveListing, RustyRarError> {
    cancel.check()?;
    let vol_set = resolve_volume_set(path)?;
    let source = Cancellable::new(MultiVolumeReader::open(&vol_set)?, cancel);
    let mut reader = Reader::new(source, password, physical_memory() / 4)?;
    let mut targets = reader.link_targets(cancel)?;
    let mut archive = reader.archive;
    let archive_encrypted = archive.blocks.iter().any(is_encrypted);
    let methods: Vec<String> = archive.blocks.iter().map(method_names).collect();
    let mut listed = Listed::default();

    // Each entry of the library is given free when it is in the listing, so that its name is not
    // there twice for longer.
    let files = std::mem::take(&mut archive.files);
    for (i, (f, block)) in files.into_iter().zip(&archive.stream_map.file_block_index).enumerate() {
        let f = &f;
        cancel.check()?;
        let Some(norm) = listed.path(f.name()) else {
            continue;
        };
        if is_delete_mark(f) {
            continue;
        }
        let entry = make_entry(
            &norm,
            f.is_directory(),
            f.size,
            None,
            modified(f).and_then(|time| format_unix_timestamp(unix_seconds(time))),
            archive_encrypted && !f.is_directory(),
            block.map(|block| methods[block].clone()),
            f.has_crc.then_some(f.crc as u32),
        )?;
        let link = is_link(f).then(|| (LinkKind::Symbolic, targets.remove(&i)));
        listed.push(entry, false, link);
    }

    listed.finish(&vol_set, ArchiveFormat::SevenZ)
}

/// Whether an entry is extracted as a symbolic link.
fn is_link(entry: &Entry) -> bool {
    !entry.is_directory() && !is_delete_mark(entry) && is_symlink_mode(entry_meta(entry).mode)
}

fn modified(entry: &Entry) -> Option<std::time::SystemTime> {
    entry
        .has_last_modified_date
        .then(|| from_windows_time(entry.last_modified_date().into()))
        .flatten()
}

fn entry_meta(entry: &Entry) -> EntryMeta {
    let attributes = entry.windows_attributes();
    EntryMeta {
        mode: (entry.has_windows_attributes && attributes & UNIX_MODE != 0)
            .then_some(attributes >> 16),
        modified: modified(entry),
    }
}

pub fn extract_7z(
    archive_path: &Path,
    password: Option<&str>,
    selected: &[String],
    ex: &Extractor<'_>,
) -> Result<(), RustyRarError> {
    let vol_set = resolve_volume_set(archive_path)?;
    let reader = open(&vol_set, password)?;
    extract_entries(reader, selected, ex)
}

fn extract_entries<R: Read + Seek>(
    mut reader: Reader<R>,
    selected: &[String],
    ex: &Extractor<'_>,
) -> Result<(), RustyRarError> {
    reader.check_names()?;
    let wanted = |entry: &Entry| {
        normalize_archive_entry_path(entry.name())
            .is_ok_and(|norm| !norm.is_empty() && matches_selection(&norm, selected))
    };
    // Nothing may be written, replaced or asked before a password error.
    reader.check_password(ex.tracker, ex.cancel, u64::MAX, wanted)?;
    let is_file = |f: &&Entry| !f.is_directory() && !is_delete_mark(f) && wanted(f);
    let files = || reader.archive.files.iter().filter(is_file);
    let total_bytes = files().fold(0u64, |sum, f| sum.saturating_add(f.size));
    ex.tracker.set_totals(files().count() as u64, total_bytes);

    reader.for_each(ex.cancel, wanted, |entry, mut data| {
        let raw_name = entry.name();
        let meta = entry_meta(entry);
        if is_delete_mark(entry) {
            // 7-Zip would delete the file, and it looks like an empty one.
            ex.skip(raw_name, "it only marks something to delete, and nothing is deleted")?;
        } else if entry.is_directory() {
            ex.dir(raw_name, meta)?;
        } else if is_symlink_mode(meta.mode) {
            let target = read_link_target(&mut data).map_err(EachError::Reading)?;
            add_symlink(ex, raw_name, target)?;
        } else if let Some(mut out) = ex.file(raw_name, meta)? {
            // The checksum is checked by the read that finds the end.
            copy(data, |piece| Ok(out.write_all(piece)?))?;
            out.commit()?;
        }
        Ok(true)
    })
}

pub fn test_7z(
    archive_path: &Path,
    password: Option<&str>,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<TestSummary, RustyRarError> {
    cancel.check()?;
    let vol_set = resolve_volume_set(archive_path)?;
    let mut reader = open(&vol_set, password)?;
    reader.check_names()?;
    let mut tested = 0u64;
    let mut bytes = 0u64;

    reader.for_each(cancel, |_| true, |entry, data| {
        tracker.set_current_file(entry.name());
        if !entry.is_directory() && !is_delete_mark(entry) {
            let mut sink = TrackedWriter::new(io::sink(), tracker, cancel);
            copy(data, |piece| {
                bytes = bytes.saturating_add(piece.len() as u64);
                Ok(sink.write_all(piece)?)
            })?;
            tested += 1;
            tracker.inc_files(1);
        }
        Ok(true)
    })?;

    tracker.finish();
    Ok(TestSummary {
        archive_path: vol_set.first_volume,
        format: ArchiveFormat::SevenZ,
        files_tested: tested,
        bytes_verified: bytes,
        elapsed_ms: tracker.elapsed().as_millis() as u64,
        ok: true,
        skipped: Vec::new(),
    })
}

pub fn preview_7z(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<PreviewContent, RustyRarError> {
    let target_norm = normalize_archive_entry_path(entry_path)?;
    let max_bytes = max_preview_bytes_for_entry(&target_norm);
    let vol_set = resolve_volume_set(archive_path)?;
    let mut reader = open(&vol_set, password)?;
    let mut found: Option<PreviewContent> = None;

    let wanted = |entry: &Entry| {
        !entry.is_directory()
            && !is_delete_mark(entry)
            && normalize_archive_entry_path(entry.name()).is_ok_and(|norm| norm == target_norm)
    };
    // Like when extracting, the last entry of a name wins.
    let mut left = reader.archive.files.iter().filter(|f| wanted(f)).count();
    let mut is_cut = false;
    reader.for_each(&CancelToken::new(), wanted, |entry, data| {
        left -= 1;
        if left > 0 {
            return Ok(true);
        }
        let mut buf = Vec::new();
        data.take((max_bytes + 1) as u64).read_to_end(&mut buf).map_err(EachError::Reading)?;
        is_cut = buf.len() > max_bytes;
        found = Some(build_preview(&target_norm, &buf, entry.size));
        Ok(false)
    })?;
    // The checksum is at the end, and a wrong password gives noise. LZMA2 would have refused that.
    let shows_noise = |index: usize| {
        let block = &reader.archive.blocks[index];
        is_encrypted(block)
            && !block.coders.iter().any(|c| c.encoder_method_id() == EncoderMethod::ID_LZMA2)
            && reader.block_entries(index).iter().any(wanted)
    };
    if is_cut && (0..reader.archive.blocks.len()).any(shows_noise) {
        let (tracker, cancel) = (ProgressTracker::noop("preview"), CancelToken::new());
        if !reader.check_password(&tracker, &cancel, MAX_PASSWORD_CHECK_BYTES, wanted)? {
            return Err(password_unchecked(entry_path));
        }
    }

    found.ok_or_else(|| RustyRarError::EntryNotFound(entry_path.to_owned()))
}

const UNREADABLE_LIST: &str = "the archive is damaged: its list of files cannot be read";

/// Whether the content of the archive is wrong, and not only impossible to read here.
fn is_damage(err: &LibError) -> bool {
    match err {
        LibError::Io(e, _) | LibError::MaybeBadPassword(e) => e.raw_os_error().is_none(),
        LibError::MaxMemLimited { .. }
        | LibError::PasswordRequired
        | LibError::Unsupported(_)
        | LibError::UnsupportedCompressionMethod(_)
        | LibError::UnsupportedVersion { .. }
        | LibError::ExternalUnsupported => false,
        _ => true,
    }
}

/// Describe an error from reading the entry `name`, or the list of files.
fn reading_error(err: &LibError, name: Option<&str>) -> RustyRarError {
    let place = name.map_or("the archive".to_owned(), |name| format!("'{name}'"));
    let unsupported = |what: String| RustyRarError::UnsupportedFormat(format!("7z {what}"));
    let text = match err {
        LibError::PasswordRequired => return RustyRarError::PasswordRequired,
        LibError::MaxMemLimited { max_kb, actaul_kb } => {
            return unsupported(format!(
                "that needs {} MiB of memory to open, more than the {} MiB it may use on this \
                 computer",
                actaul_kb.div_ceil(1024),
                max_kb / 1024
            ));
        }
        LibError::UnsupportedCompressionMethod(method) => {
            return unsupported(format!("with the compression method {method}"));
        }
        LibError::UnsupportedVersion { major, minor } => {
            return unsupported(format!("of version {major}.{minor}"));
        }
        LibError::Unsupported(feature) => {
            return unsupported(format!("where {place} cannot be read: {feature}"));
        }
        LibError::ExternalUnsupported => {
            return unsupported("with a header that is stored in an unusual way".to_owned());
        }
        LibError::Io(e, _) | LibError::MaybeBadPassword(e) => match read_problem(e) {
            ReadProblem::Disk => {
                return io::Error::new(e.kind(), format!("cannot read {place}: {e}")).into();
            }
            ReadProblem::Unsupported(what) => {
                return unsupported(format!("where {place} cannot be read: {what}"));
            }
            ReadProblem::Damage if name.is_some() => format!("{place} is damaged: {}", damage(e)),
            ReadProblem::Damage => UNREADABLE_LIST.to_owned(),
        },
        LibError::BadSignature(_) => "this is not a 7z archive".to_owned(),
        _ if name.is_none() => UNREADABLE_LIST.to_owned(),
        _ => format!("{place} is damaged: its data cannot be decoded"),
    };
    RustyRarError::Damaged(format!("7z archive error: {text}"))
}

/// What is wrong with the data of an entry.
fn damage(err: &io::Error) -> &'static str {
    let inner = err.get_ref().and_then(|e| e.downcast_ref::<LibError>());
    if matches!(inner, Some(LibError::ChecksumVerificationFailed)) {
        "its content does not match its checksum"
    } else if err.kind() == io::ErrorKind::UnexpectedEof {
        "its data ends too early"
    } else if err.to_string() == "decoded data exceeds declared size" {
        "it has more data than the archive says"
    } else {
        "its data cannot be decoded"
    }
}

// ---- Creating ----

#[allow(clippy::too_many_arguments)]
pub fn create_7z(
    inputs: &[PathBuf],
    output_path: &Path,
    level: CompressionLevel,
    advanced: Option<&SevenZAdvanced>,
    password: Option<&str>,
    threads: usize,
    volume_size: Option<u64>,
    overwrite: bool,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    cancel.check()?;
    if let Some(advanced) = advanced {
        check_advanced(level, advanced)?;
    }

    let Inputs { items, total_bytes, mut skipped } = collect_input_items(inputs, output_path, volume_size.is_some())?;
    let file_count = items.iter().filter(|i| !i.is_dir()).count() as u64;
    tracker.set_totals(file_count, total_bytes);

    let sink = CancelSink { inner: ArchiveSink::create(output_path, volume_size, overwrite)?, cancel };
    let mut writer = ArchiveWriter::new(sink).map_err(writing_error)?;
    let settings = settings(level, advanced, total_bytes);
    write_items(
        &mut writer, items, total_bytes, level, &settings, password, threads, tracker, cancel,
        &mut skipped,
    )?;

    let sink = writer.finish()?;
    let (final_path, volume_count) = sink.inner.commit(cancel, &mut skipped)?;
    tracker.finish();
    let snap = tracker.snapshot();
    Ok(OperationSummary {
        output_path: final_path,
        format: ArchiveFormat::SevenZ,
        files_processed: snap.files_done,
        bytes_processed: snap.bytes_done,
        elapsed_ms: snap.elapsed_ms,
        average_speed_mb_s: snap.speed_mb_s,
        volume_count,
        skipped,
        unmarked_files: 0,
    })
}

/// Compress the items and write them after what is there.
#[allow(clippy::too_many_arguments)]
fn write_items(
    writer: &mut ArchiveWriter<CancelSink<'_>>,
    mut items: Vec<InputItem>,
    total_bytes: u64,
    level: CompressionLevel,
    settings: &SevenZAdvanced,
    password: Option<&str>,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
    skipped: &mut Vec<SkippedEntry>,
) -> Result<(), RustyRarError> {
    // The order in which the disk lists them must not matter.
    items.sort_by(|a, b| a.archive_path.cmp(&b.archive_path));
    let encryption = password.map(|pw| AesEncoderOptions::new(Password::from(pw)));
    let methods = |x86_filter: bool| {
        let mut methods: Vec<EncoderConfiguration> = Vec::new();
        if let Some(options) = &encryption {
            methods.push(options.clone().into());
        }
        if level == CompressionLevel::Store {
            methods.push(EncoderMethod::COPY.into());
            return methods;
        }
        let mut lzma = Lzma2Options::from_level(level.sevenz_level());
        lzma.set_dictionary_size(settings.dictionary_size);
        lzma.set_nice_len(settings.word_size);
        methods.push(lzma.into());
        if x86_filter {
            methods.push(EncoderMethod::BCJ_X86_FILTER.into());
        }
        methods
    };

    // Also for the header, if there is no block.
    writer.set_content_methods(methods(false));
    writer.set_encrypt_header(settings.encrypt_names);

    let mut packed = Vec::new();
    for item in items {
        cancel.check()?;
        let modified = match item.kind {
            ItemKind::Dir => item.modified,
            // It may have been written to since it was found.
            ItemKind::File if item.size == 0 => {
                let input = InputFile::open(&item.disk_path)?;
                if input.size() > 0 {
                    packed.push(item);
                    continue;
                }
                input.modified()
            }
            ItemKind::File | ItemKind::Symlink(_) => {
                packed.push(item);
                continue;
            }
        };
        tracker.set_current_file(&item.archive_path);
        writer
            .push_archive_entry::<File>(archive_entry(&item, modified), None)
            .map_err(writing_error)?;
        if !item.is_dir() {
            tracker.inc_files(1);
        }
    }

    let job = Job {
        tracker,
        cancel,
        skipped: Mutex::new(std::mem::take(skipped)),
        stopped: AtomicBool::new(false),
        error: Mutex::new(None),
    };
    let order = Order::of(level, total_bytes, settings.dictionary_size);
    // Without compression there is no use for the filter.
    let find_programs = level != CompressionLevel::Store;
    let blocks = plan_blocks(packed, settings.solid_block_size, order, find_programs, cancel)?;
    let threads = thread_count(threads, level);
    let mut rest = blocks.as_slice();
    while !rest.is_empty() {
        cancel.check()?;
        let sizes = rest.iter().map(Block::size);
        let count = blocks_at_once(sizes, threads, settings.dictionary_size, physical_memory());
        let (now, later) = rest.split_at(count);
        rest = later;
        let result = match now {
            [block] => {
                writer.set_content_methods(methods(block.x86_filter));
                let (entries, sources) = job.open(block);
                writer.push_archive_entries(entries, sources).map(drop)
            }
            _ => job.compress(now, &methods).and_then(|done| {
                done.into_iter().try_for_each(|block| writer.push_prepared_block(block).map(drop))
            }),
        };
        job.take_error()?;
        result.map_err(writing_error)?;
    }
    *skipped = job.skipped.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(())
}

/// Add entries to an archive. The blocks with the data of the old ones are copied as they are, and
/// the list of all entries is written again with the same details, which is checked. The new entries
/// are read back.
pub fn add_to_7z(
    path: &Path,
    inputs: &[PathBuf],
    level: CompressionLevel,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    let unchanged = Unchanged::of(path)?;
    check_end(path)?;
    let vol_set = resolve_volume_set(path)?;
    let Reader { archive: old, mut source, .. } =
        open(&vol_set, None).map_err(|e| match e {
            RustyRarError::PasswordRequired => encrypted(),
            e => e,
        })?;
    if old.blocks.iter().any(is_encrypted) {
        return Err(encrypted());
    }
    if old.files.iter().any(|entry| entry.has_stream() && !entry.has_crc) {
        return Err(not_kept("an entry without a checksum"));
    }

    // A mark that something is to be deleted is not a file, but must keep its meaning.
    let known = old.files.iter().map(|entry| (entry.name(), entry.is_directory()));
    let Inputs { items, total_bytes, mut skipped } = new_items(path, inputs, known)?;
    let new_count = items.len();
    let file_count = items.iter().filter(|item| !item.is_dir()).count() as u64;
    let old_bytes = old.pack_sizes().iter().fold(0u64, |sum, size| sum.saturating_add(*size));
    // What is new is read back at the end.
    tracker.set_totals(file_count, total_bytes.saturating_mul(2).saturating_add(old_bytes));
    // None of these names is that of an old entry.
    let added: HashSet<String> = items.iter().map(|item| item.archive_path.clone()).collect();

    let sink = CancelSink { inner: create_sink(path, unchanged)?, cancel };
    let mut writer = ArchiveWriter::new(sink).map_err(writing_error)?;
    copy_entries(&old, &mut RawData { inner: &mut source, tracker, cancel }, &mut writer)?;
    let settings = settings(level, None, total_bytes);
    write_items(
        &mut writer, items, total_bytes, level, &settings, None, 0, tracker, cancel, &mut skipped,
    )?;
    let mut sink = writer.finish()?.inner;
    pass_on_mark(&vol_set.volumes, &mut sink, path, tracker, &mut skipped)?;

    let written = Cancellable::new(BufReader::new(sink.temp()?.reopen()?), cancel);
    let mut new = Reader::new(written, None, physical_memory() / 4)?;
    let count = new.archive.files.len();
    if count != old.files.len() + new_count || !has_same_entries(&old, &new.archive) {
        return Err(not_the_same());
    }
    let bytes_processed = tracker.bytes_done();
    let mut name = String::new();
    // The library compares the checksums. Blocks with only old entries are not read.
    new.for_each(cancel, |entry| added.contains(entry.name()), |entry, data| {
        name.clear();
        name.push_str(entry.name());
        tracker.set_current_file(entry.name());
        let mut sink = TrackedWriter::new(io::sink(), tracker, cancel);
        copy(data, |piece| Ok(sink.write_all(piece)?))?;
        Ok(true)
    })
    .map_err(|e| not_read_back(&name, e))?;
    drop((old, new, source));

    let (output_path, volume_count) = sink.commit(cancel, &mut skipped)?;
    tracker.finish();
    let snap = tracker.snapshot();
    Ok(OperationSummary {
        output_path,
        format: ArchiveFormat::SevenZ,
        files_processed: snap.files_done,
        bytes_processed,
        elapsed_ms: snap.elapsed_ms,
        average_speed_mb_s: snap.speed_mb_s,
        volume_count,
        skipped,
        unmarked_files: tracker.unmarked_files(),
    })
}

/// Look whether the archive ends with its list of entries. Anything after that would be lost.
fn check_end(path: &Path) -> Result<(), RustyRarError> {
    let mut file = File::open(path)?;
    let mut start = [0u8; 32];
    file.read_exact(&mut start)
        .map_err(|_| RustyRarError::Damaged("the archive is too short".to_owned()))?;
    let number = |at: usize| u64::from_le_bytes(start[at..at + 8].try_into().expect("8 bytes"));
    let end = number(12).checked_add(number(20)).and_then(|end| end.checked_add(32));
    match end {
        Some(end) if end < file.metadata()?.len() => Err(not_kept("data after its end")),
        // The reader finds what is missing.
        _ => Ok(()),
    }
}

/// Copy the entries in their order, as far as empty ones are not between those of one block. They
/// belong to none.
fn copy_entries(
    old: &Archive,
    source: &mut (impl Read + Seek),
    writer: &mut ArchiveWriter<CancelSink<'_>>,
) -> Result<(), RustyRarError> {
    let mut next_block = 0;
    let mut copy_blocks = |writer: &mut ArchiveWriter<_>, end: usize| {
        while next_block < end {
            writer
                .push_raw_block(old, next_block, source, |entry| entry.name().to_owned())
                .map_err(writing_error)?;
            next_block += 1;
        }
        Ok::<_, RustyRarError>(())
    };
    for (entry, block) in old.files.iter().zip(&old.stream_map.file_block_index) {
        match block {
            Some(block) if entry.has_stream() => copy_blocks(writer, block + 1)?,
            _ => {
                writer
                    .push_archive_entry::<File>(entry.clone(), None)
                    .map_err(writing_error)?;
            }
        }
    }
    copy_blocks(writer, old.blocks.len())
}

/// Whether the new archive has every entry of the old one, with the same details. Entries of the same
/// path must have the same order, as the last one wins.
fn has_same_entries(old: &Archive, new: &Archive) -> bool {
    let details = |entry: &Entry| {
        let dates = (
            entry.has_last_modified_date.then(|| u64::from(entry.last_modified_date)),
            entry.has_creation_date.then(|| u64::from(entry.creation_date)),
            entry.has_access_date.then(|| u64::from(entry.access_date)),
        );
        let attributes = entry.has_windows_attributes.then_some(entry.windows_attributes);
        let kind = (entry.has_stream, entry.is_directory, entry.is_anti_item);
        (entry.name.clone(), kind, dates, attributes, entry.size, entry.has_crc.then_some(entry.crc))
    };
    let path = |entry: &Entry| {
        normalize_archive_entry_path(entry.name()).unwrap_or_else(|_| entry.name().to_owned())
    };
    let mut wanted: HashMap<String, Vec<_>> = HashMap::new();
    for entry in &old.files {
        wanted.entry(path(entry)).or_default().push(details(entry));
    }
    let mut found: HashMap<String, Vec<_>> = HashMap::new();
    for entry in &new.files {
        let path = path(entry);
        if wanted.contains_key(&path) {
            found.entry(path).or_default().push(details(entry));
        }
    }
    wanted == found
}

/// The packed data of the old entries, which counts as progress.
struct RawData<'a, R> {
    inner: R,
    tracker: &'a ProgressTracker,
    cancel: &'a CancelToken,
}

impl<R: Read> Read for RawData<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        TrackedReader::new(&mut self.inner, self.tracker, self.cancel).read(buf)
    }
}

impl<R: Seek> Seek for RawData<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn writing_error(err: LibError) -> RustyRarError {
    match err {
        LibError::Io(e, _) => RustyRarError::Io(e),
        err => RustyRarError::SevenZ(err.to_string()),
    }
}

/// How many blocks to compress at the same time, if there is enough memory.
fn thread_count(requested: usize, level: CompressionLevel) -> usize {
    let available = std::thread::available_parallelism().map_or(1, |n| n.get());
    match (level, requested) {
        // Only reads and writes.
        (CompressionLevel::Store, _) => 1,
        (CompressionLevel::Ultra, 0) => 1,
        (_, 0) => available,
        (_, n) => n.min(available),
    }
}

/// The entry with its details, but without its data.
fn archive_entry(item: &InputItem, modified: Option<SystemTime>) -> Entry {
    let name = item.archive_path.clone();
    let mut entry = match item.kind {
        // This would follow the link.
        ItemKind::Symlink(_) => Entry::new_file(&name),
        // It adds the dates of creation and of the last access.
        _ => Entry::from_path(&item.disk_path, name),
    };
    entry.is_directory = item.is_dir();
    entry.has_stream = !item.is_dir();
    let modified = modified.and_then(|time| NtTime::try_from(time).ok());
    entry.has_last_modified_date = modified.is_some();
    entry.last_modified_date = modified.unwrap_or_default();
    if let Some(mode) = item.mode {
        // The attributes for a folder and for any other file.
        let kind = if item.is_dir() { 0x10 } else { 0x20 };
        entry.has_windows_attributes = true;
        entry.windows_attributes = kind | UNIX_MODE | mode << 16;
    }
    entry
}

/// What the threads that compress blocks share.
struct Job<'a> {
    tracker: &'a ProgressTracker,
    cancel: &'a CancelToken,
    skipped: Mutex<Vec<SkippedEntry>>,
    /// Set by the first error, to stop the other threads.
    stopped: AtomicBool,
    /// The first error. The library would keep only its text.
    error: Mutex<Option<RustyRarError>>,
}

impl Job<'_> {
    /// The entries of the block and where to read them.
    ///
    /// The library wants all entries first, but only so many files can be open. So the dates are
    /// looked up here, and a file that has another one when it is read is reported.
    fn open<'j>(&'j self, block: &'j Block) -> (Vec<Entry>, Vec<SourceReader<BlockFile<'j>>>) {
        let open = |item: &'j InputItem| {
            let modified = match item.kind {
                // If this fails, so does reading it.
                ItemKind::File => {
                    fs::metadata(&item.disk_path).and_then(|meta| meta.modified()).ok()
                }
                _ => item.modified,
            };
            let source = BlockFile { job: self, item, modified, state: FileState::New };
            (archive_entry(item, modified), source.into())
        };
        block.items.iter().map(open).unzip()
    }

    /// Compress each block on a thread of its own.
    fn compress(
        &self,
        blocks: &[Block],
        methods: &(dyn Fn(bool) -> Vec<EncoderConfiguration> + Sync),
    ) -> Result<Vec<PreparedBlock>, LibError> {
        std::thread::scope(|scope| {
            let mut threads = Vec::new();
            let mut refused = None;
            for block in blocks {
                let thread = std::thread::Builder::new().name(THREAD_NAME.to_owned());
                let started = thread.spawn_scoped(scope, || {
                    let (entries, sources) = self.open(block);
                    let methods = Arc::new(methods(block.x86_filter));
                    let done = prepare_block(methods, entries, sources);
                    if done.is_err() {
                        self.stopped.store(true, Ordering::Relaxed);
                    }
                    done
                });
                match started {
                    Ok(thread) => threads.push(thread),
                    Err(e) => {
                        // This stops the others.
                        refused = Some(LibError::Io(self.fail(e.into()), "".into()));
                        break;
                    }
                }
            }
            let done = threads
                .into_iter()
                .map(|t| t.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
                .collect();
            refused.map_or(done, Err)
        })
    }

    fn fail(&self, error: RustyRarError) -> io::Error {
        self.stopped.store(true, Ordering::Relaxed);
        self.error.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
        io::Error::other("stopped")
    }

    fn take_error(&self) -> Result<(), RustyRarError> {
        match self.error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// The content of one file or link in a block. The file is open only while it is read, as a block
/// can have more files than a process may open.
struct BlockFile<'j> {
    job: &'j Job<'j>,
    item: &'j InputItem,
    /// The date that its entry has.
    modified: Option<SystemTime>,
    state: FileState,
}

enum FileState {
    New,
    File(BufReader<InputFile>),
    Link(io::Cursor<Vec<u8>>),
    Done,
}

impl BlockFile<'_> {
    fn start(&self) -> Result<FileState, RustyRarError> {
        self.job.tracker.set_current_file(&self.item.archive_path);
        let ItemKind::Symlink(target) = &self.item.kind else {
            let input = InputFile::open(&self.item.disk_path)?;
            return Ok(FileState::File(BufReader::with_capacity(64 * 1024, input)));
        };
        let target = target.to_str().ok_or_else(|| {
            RustyRarError::InvalidInput(format!(
                "the target of the link '{}' is not valid UTF-8",
                self.item.disk_path.display()
            ))
        })?;
        Ok(FileState::Link(io::Cursor::new(target.as_bytes().to_vec())))
    }

    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, RustyRarError> {
        let Job { tracker, cancel, .. } = *self.job;
        if matches!(self.state, FileState::New) {
            cancel.check()?;
            self.state = self.start()?;
        }
        let n = match &mut self.state {
            FileState::File(input) => loop {
                match TrackedReader::new(&mut *input, tracker, cancel).read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    result => break result?,
                }
            },
            FileState::Link(target) => target.read(buf)?,
            FileState::New | FileState::Done => return Ok(0),
        };
        if n == 0 {
            if let FileState::File(input) = &self.state {
                let mut skipped = self.job.skipped.lock().unwrap_or_else(|e| e.into_inner());
                let (input, name) = (input.get_ref(), &self.item.archive_path);
                if input.modified() != self.modified {
                    report(&mut skipped, name, "changed while the archive was made, and has its old date");
                }
                input.report_changes(name, &mut skipped)?;
            }
            self.state = FileState::Done;
            tracker.inc_files(1);
        }
        Ok(n)
    }
}

impl Read for BlockFile<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.job.stopped.load(Ordering::Relaxed) {
            return Err(io::Error::other("stopped"));
        }
        self.read_some(buf).map_err(|e| self.job.fail(e))
    }
}

/// Finished blocks are large and written at once, so this makes sure that a cancel is noticed.
struct CancelSink<'a> {
    inner: ArchiveSink,
    cancel: &'a CancelToken,
}

impl Write for CancelSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.cancel.check().map_err(io::Error::other)?;
        self.inner.write(&buf[..buf.len().min(1024 * 1024)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for CancelSink<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The archive of one file with 5 bytes, which names a dictionary of 4 GiB and a size of `size`
    /// bytes. The header is not compressed.
    fn hostile_archive(size: u64) -> Vec<u8> {
        hostile_archive_with("a", size)
    }

    /// The same, with this name for the file.
    fn hostile_archive_with(name: &str, size: u64) -> Vec<u8> {
        let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
        let entry = Entry::new_file("a");
        writer.push_archive_entry(entry, Some(&b"hello"[..])).unwrap();
        let mut bytes = writer.finish().unwrap().into_inner();
        let number = |bytes: &[u8], at: usize| {
            u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
        };
        let header = bytes.split_off(32 + number(&bytes, 12));
        // The method LZMA2 with one byte of properties, and then the list of sizes.
        let at = header.windows(3).position(|w| w == [0x21, 0x21, 1]).unwrap();
        let sizes = at + header[at..].iter().position(|b| *b == 0x0c).unwrap();
        assert_eq!(header[sizes + 1], 5);
        let mut changed = header[..=sizes].to_vec();
        changed[at + 3] = 40;
        changed.push(0xff);
        changed.extend(size.to_le_bytes());
        changed.extend(&header[sizes + 2..]);
        // The names: their length, a zero, and each one in UTF-16 with a zero at its end.
        let names = changed.windows(7).position(|w| w == [0x11, 5, 0, b'a', 0, 0, 0]).unwrap();
        let text: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        let len = text.len() + 1;
        assert!(len < 1 << 21);
        let len = [0xc0 | (len >> 16) as u8, len as u8, (len >> 8) as u8];
        changed.splice(names + 1..names + 7, [&len[..], &[0], &text].concat());

        bytes[20..28].copy_from_slice(&(changed.len() as u64).to_le_bytes());
        bytes[28..32].copy_from_slice(&crc32fast::hash(&changed).to_le_bytes());
        let crc = crc32fast::hash(&bytes[12..32]);
        bytes[8..12].copy_from_slice(&crc.to_le_bytes());
        bytes.extend(changed);
        bytes
    }

    fn extract(archive: Vec<u8>, memory_limit: u64) -> (Result<(), RustyRarError>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out");
        let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
        let ex = Extractor::new(&dest, true, None, &tracker, &cancel).unwrap();
        let reader = Reader::new(Cursor::new(archive), None, memory_limit).unwrap();
        let result = extract_entries(reader, &[], &ex);
        drop(ex);
        (result, dest.exists())
    }

    /// Counts what is read.
    struct Tallied<'a>(Cursor<Vec<u8>>, &'a std::cell::Cell<usize>);

    impl Read for Tallied<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.0.read(buf)?;
            self.1.set(self.1.get() + count);
            Ok(count)
        }
    }

    impl Seek for Tallied<'_> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    /// For a large dictionary, the list of files is read again with another limit. The first one
    /// must be gone by then, and names that are refused need no second one.
    #[test]
    fn names_are_refused_before_the_list_is_read_again() {
        let read = std::cell::Cell::new(0);
        let open = |name: &str| {
            let archive = hostile_archive_with(name, 5);
            let len = archive.len();
            read.set(0);
            let result = Reader::new(Tallied(Cursor::new(archive), &read), None, 8 << 30);
            (result.map(|reader| reader.archive.files.len()), read.get() as f64 / len as f64)
        };
        let (result, times) = open("a");
        assert!(matches!(result, Ok(1)) && times > 1.5, "{times}");
        let (result, times) = open(&"n".repeat(70_000));
        assert!(result.unwrap_err().to_string().contains("more than 64 KB"));
        assert!(times < 1.5, "{times}");
    }

    #[test]
    fn a_huge_dictionary_is_a_clear_error() {
        let (result, left) = extract(hostile_archive(1 << 40), 1 << 30);
        let error = result.unwrap_err();
        assert!(matches!(error, RustyRarError::UnsupportedFormat(_)), "{error:?}");
        assert!(error.to_string().contains("needs 4097 MiB of memory"), "{error}");
        assert!(!left);

        // The lower limit for the list of files is not that of the decoder.
        let error = extract(hostile_archive(1 << 40), 3 << 30).0.unwrap_err();
        assert!(error.to_string().contains("more than the 3072 MiB"), "{error}");
    }

    #[test]
    fn checking_the_password_stops_on_cancel() {
        let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
        let aes = AesEncoderOptions::new("pw".into());
        writer.set_content_methods(vec![aes.into(), EncoderMethod::COPY.into()]);
        writer.set_encrypt_header(false);
        writer.push_archive_entry(Entry::new_file("a"), Some(&b"some data"[..])).unwrap();
        let source = writer.finish().unwrap();
        let mut reader = Reader::new(source, Some("pw"), 1 << 30).unwrap();
        let (tracker, cancel) = (ProgressTracker::noop("extract"), CancelToken::new());
        reader.check_password(&tracker, &cancel, u64::MAX, |_| true).unwrap();
        cancel.cancel();
        let result = reader.check_password(&tracker, &cancel, u64::MAX, |_| true);
        assert!(matches!(result, Err(RustyRarError::Cancelled)), "{result:?}");
    }

    /// Counts the bytes that are read.
    struct Counted {
        inner: Cursor<Vec<u8>>,
        read: u64,
    }

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read += n as u64;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn an_encrypted_header_proves_the_password() {
        for encrypt_names in [true, false] {
            let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
            let aes = AesEncoderOptions::new("pw".into());
            writer.set_content_methods(vec![aes.into(), EncoderMethod::COPY.into()]);
            writer.set_encrypt_header(encrypt_names);
            let data = vec![7u8; 1 << 20];
            writer.push_archive_entry(Entry::new_file("a"), Some(&data[..])).unwrap();
            let source = Counted { inner: writer.finish().unwrap(), read: 0 };
            let mut reader = Reader::new(source, Some("pw"), 1 << 30).unwrap();
            let tracker = ProgressTracker::noop("extract");
            reader.check_password(&tracker, &CancelToken::new(), u64::MAX, |_| true).unwrap();
            let read = reader.source.read;
            assert_eq!(read < 10_000, encrypt_names, "{read}");
        }
    }

    #[test]
    fn a_false_size_is_an_error() {
        // The dictionary is never larger than the data is said to be.
        for (size, reason) in [
            (6, "its data ends too early"),
            (1 << 20, "its data ends too early"),
            (4, "it has more data than the archive says"),
        ] {
            let (result, left) = extract(hostile_archive(size), 1 << 30);
            let error = result.unwrap_err();
            assert!(matches!(error, RustyRarError::Damaged(_)), "{error:?}");
            let message = format!("7z archive error: 'a' is damaged: {reason}");
            assert_eq!(error.to_string(), message, "{size}");
            assert!(!left, "{size}");
        }
        extract(hostile_archive(5), 1 << 30).0.unwrap();
    }

    #[test]
    fn skipping_stops_on_cancel() {
        /// Has no end, and cancels after some reads.
        struct Endless(CancelToken, u32);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.1 += 1;
                if self.1 == 3 {
                    self.0.cancel();
                }
                assert!(self.1 < 10, "went on");
                Ok(buf.len())
            }
        }
        let cancel = CancelToken::new();
        let result = skip(&mut Endless(cancel.clone(), 0), &cancel);
        assert!(matches!(result, Err(EachError::Other(RustyRarError::Cancelled))));
    }
}
