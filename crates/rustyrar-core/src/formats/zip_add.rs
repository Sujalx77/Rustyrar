//! Adds entries to a ZIP archive without touching the ones that are there.
//!
//! A ZIP has the data of its entries, then an index of them, and then an end record with a comment. The
//! data and the index of the old entries are copied byte for byte, so nothing in them can get lost,
//! also what this program does not know. The new ones come after them in both.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use zip::{ZipArchive, ZipWriter};

use crate::RustyRarError;
use crate::formats::add::{
    create_sink, encrypted, new_items, not_kept, not_read_back, not_the_same, pass_on_mark,
};
use crate::formats::zip_fmt::{write_items, zip_error};
use crate::formats::zip_names::{decode_entry_names, is_dir_name};
use crate::formats::{Cancellable, Inputs};
use crate::model::{ArchiveFormat, CompressionLevel, NameEncoding, OperationSummary};
use crate::progress::{CancelToken, ProgressTracker, TrackedWriter};
use crate::volume::Unchanged;

pub(crate) fn add_to_zip(
    path: &Path,
    inputs: &[PathBuf],
    level: CompressionLevel,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    let unchanged = Unchanged::of(path)?;
    let mut old_file = File::open(path)?;
    let old_index = Index::find(&mut old_file)?;
    let old_count = old_index.check_entries(&mut old_file, cancel)?;
    let reader = BufReader::new(Cancellable::new(old_file.try_clone()?, cancel));
    let mut old = ZipArchive::new(reader).map_err(zip_error)?;
    // The library must see the same archive.
    if old.offset() != 0
        || old.central_directory_start() != old_index.start
        || old.comment() != old_index.comment
    {
        return Err(not_kept("data before or after its entries"));
    }

    let names = decode_entry_names(&old, NameEncoding::Auto)?.names;
    let known = names.iter().map(|name| (name.as_str(), is_dir_name(name)));
    let Inputs {
        items,
        total_bytes,
        mut skipped,
    } = new_items(path, inputs, known)?;
    let file_count = items.iter().filter(|item| !item.is_dir()).count() as u64;
    // What is new is read back at the end.
    let new_bytes = total_bytes.saturating_mul(2);
    tracker.set_totals(file_count, new_bytes.saturating_add(old_index.start));

    let mut sink = create_sink(path, unchanged)?;
    old_file.seek(SeekFrom::Start(0))?;
    let mut data = (&mut old_file).take(old_index.start);
    copy_all(
        &mut data,
        &mut TrackedWriter::new(&mut sink, tracker, cancel),
        old_index.start,
    )?;

    let mut writer = ZipWriter::new(sink);
    write_items(
        &mut writer,
        &items,
        level,
        None,
        0,
        tracker,
        cancel,
        &mut skipped,
    )?;
    let mut sink = writer.finish()?;

    // The library has written an index of the new entries. That of the old ones goes before it.
    let mut written = sink.temp()?.reopen()?;
    let new_index = Index::find(&mut written)?;
    let new_count = new_index.check_entries(&mut written, cancel)?;
    written.seek(SeekFrom::Start(new_index.start))?;
    let mut new_records = Vec::new();
    (&mut written)
        .take(new_index.len)
        .read_to_end(&mut new_records)?;
    sink.seek(SeekFrom::Start(new_index.start))?;
    old_file.seek(SeekFrom::Start(old_index.start))?;
    copy_all(
        &mut (&mut old_file).take(old_index.len),
        &mut sink,
        old_index.len,
    )?;
    sink.write_all(&new_records)?;
    let index = Index {
        start: new_index.start,
        len: old_index.len + new_records.len() as u64,
        comment: old_index.comment,
    };
    sink.write_all(&index.end_records(old_count + new_count))?;
    sink.end_here()?;
    pass_on_mark(&[path.to_owned()], &mut sink, path, tracker, &mut skipped)?;

    let written = Cancellable::new(sink.temp()?.reopen()?, cancel);
    let mut new = ZipArchive::new(BufReader::new(written)).map_err(zip_error)?;
    let has_all = new.len() == old.len() + items.len()
        && new.offset() == 0
        && new.central_directory_start() == index.start
        && new.comment() == index.comment
        && has_same_entries(&mut old, &mut new)?;
    if !has_all {
        return Err(not_the_same());
    }
    let bytes_processed = tracker.bytes_done();
    for (i, item) in (old.len()..).zip(&items) {
        let name = &item.archive_path;
        tracker.set_current_file(name);
        let mut entry = new.by_index(i).map_err(|e| not_read_back(name, e))?;
        // The library compares the checksum at the end.
        io::copy(
            &mut entry,
            &mut TrackedWriter::new(io::sink(), tracker, cancel),
        )
        .map_err(|e| not_read_back(name, e))?;
    }
    drop((old, new, old_file));

    let (output_path, volume_count) = sink.commit(cancel, &mut skipped)?;
    tracker.finish();
    let snap = tracker.snapshot();
    Ok(OperationSummary {
        output_path,
        format: ArchiveFormat::Zip,
        files_processed: snap.files_done,
        bytes_processed,
        elapsed_ms: snap.elapsed_ms,
        average_speed_mb_s: snap.speed_mb_s,
        volume_count,
        skipped,
        unmarked_files: tracker.unmarked_files(),
    })
}

/// Whether the new archive begins with the entries of the old one, as the library reads both.
fn has_same_entries<R: Read + Seek, S: Read + Seek>(
    old: &mut ZipArchive<R>,
    new: &mut ZipArchive<S>,
) -> Result<bool, RustyRarError> {
    for i in 0..old.len() {
        let (a, b) = (
            old.by_index_data(i).map_err(zip_error)?,
            new.by_index_data(i).map_err(zip_error)?,
        );
        let same = a.name_raw() == b.name_raw()
            && a.crc32() == b.crc32()
            && a.size() == b.size()
            && a.compressed_size() == b.compressed_size()
            && a.header_start() == b.header_start()
            && a.comment() == b.comment()
            && a.unix_mode() == b.unix_mode();
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copy exactly `len` bytes.
fn copy_all(from: &mut impl Read, to: &mut impl Write, len: u64) -> io::Result<()> {
    if io::copy(from, to)? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from(read_u16(bytes, at)) | u32::from(read_u16(bytes, at + 2)) << 16
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from(read_u32(bytes, at)) | u64::from(read_u32(bytes, at + 4)) << 32
}

/// The index of the entries and the end of the archive.
#[derive(Debug)]
struct Index {
    start: u64,
    len: u64,
    comment: Vec<u8>,
}

const END: &[u8; 4] = b"PK\x05\x06";
const END_LEN: usize = 22;
const END64: &[u8; 4] = b"PK\x06\x06";
/// Without the signature and the field for its own length, which is counted from there.
const END64_REST: u64 = 44;
const LOCATOR: &[u8; 4] = b"PK\x06\x07";
const LOCATOR_LEN: usize = 20;
const RECORD: &[u8; 4] = b"PK\x01\x02";
const RECORD_LEN: usize = 46;

impl Index {
    /// Find it. Only an archive in which everything after the entries is known is accepted, as the
    /// rest would be lost.
    fn find(file: &mut (impl Read + Seek)) -> Result<Self, RustyRarError> {
        let file_len = file.seek(SeekFrom::End(0))?;
        let tail_len = file_len.min((END_LEN + LOCATOR_LEN + usize::from(u16::MAX)) as u64);
        let tail_start = file_len - tail_len;
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = vec![0; tail_len as usize];
        file.read_exact(&mut tail)?;
        // The comment goes up to the end of the file.
        let is_end = |at: &usize| {
            tail[*at..].starts_with(END)
                && *at + END_LEN + usize::from(read_u16(&tail, *at + 20)) == tail.len()
        };
        let last = tail.len().checked_sub(END_LEN);
        let end = last.and_then(|last| (0..=last).rev().find(is_end));
        let Some(end) = end else {
            return Err(not_kept("data after its end"));
        };
        // The numbers of this volume and of the one where the index starts.
        if tail[end + 4..end + 8] != [0; 4] {
            return Err(not_kept("a part of a split archive"));
        }
        let comment = tail[end + END_LEN..].to_vec();
        let (mut len, mut start) = (
            u64::from(read_u32(&tail, end + 12)),
            u64::from(read_u32(&tail, end + 16)),
        );
        let mut stop = tail_start + end as u64;

        let locator = end
            .checked_sub(LOCATOR_LEN)
            .filter(|at| tail[*at..].starts_with(LOCATOR));
        if let Some(locator) = locator {
            let at = read_u64(&tail, locator + 8);
            let mut end64 = [0; 56];
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut end64)?;
            let is_known = end64.starts_with(END64)
                && read_u64(&end64, 4) == END64_REST
                && at.checked_add(56) == Some(tail_start + locator as u64);
            if !is_known {
                return Err(not_kept("additional data of its index"));
            }
            (len, start, stop) = (read_u64(&end64, 40), read_u64(&end64, 48), at);
        }
        if start.checked_add(len) != Some(stop) {
            return Err(not_kept("data before or after its index"));
        }
        Ok(Self {
            start,
            len,
            comment,
        })
    }

    /// Count the entries, and look whether they fill the index and none is encrypted. The number in
    /// the end record can be too small for them.
    fn check_entries(
        &self,
        file: &mut (impl Read + Seek),
        cancel: &CancelToken,
    ) -> Result<u64, RustyRarError> {
        file.seek(SeekFrom::Start(self.start))?;
        let mut records = BufReader::new(file.take(self.len));
        let (mut left, mut count) = (self.len, 0);
        while left > 0 {
            cancel.check()?;
            let mut record = [0; RECORD_LEN];
            if left < RECORD_LEN as u64 {
                return Err(not_kept("additional data of its index"));
            }
            records.read_exact(&mut record)?;
            if !record.starts_with(RECORD) {
                return Err(not_kept("additional data of its index"));
            }
            // Bit 0 is for the data of an entry, and bit 13 for the index.
            if read_u16(&record, 8) & (1 | 1 << 13) != 0 {
                return Err(encrypted());
            }
            let rest: u64 = [28, 30, 32]
                .iter()
                .map(|at| u64::from(read_u16(&record, *at)))
                .sum();
            left = (left - RECORD_LEN as u64)
                .checked_sub(rest)
                .ok_or_else(|| not_kept("a damaged index"))?;
            copy_all(&mut (&mut records).take(rest), &mut io::sink(), rest)?;
            count += 1;
        }
        Ok(count)
    }

    /// What comes after the index of `count` entries.
    fn end_records(&self, count: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let needs_64 = count >= u16::MAX.into()
            || self.start >= u32::MAX.into()
            || self.len >= u32::MAX.into();
        if needs_64 {
            out.extend(END64);
            out.extend(END64_REST.to_le_bytes());
            // Made on Unix or a system without modes, and version 4.5 is needed.
            out.extend([45, if cfg!(unix) { 3 } else { 0 }, 45, 0]);
            out.extend([0; 8]);
            for number in [count, count, self.len, self.start] {
                out.extend(number.to_le_bytes());
            }
            out.extend(LOCATOR);
            out.extend([0; 4]);
            out.extend((self.start + self.len).to_le_bytes());
            out.extend(1u32.to_le_bytes());
        }
        let count = u16::try_from(count).unwrap_or(u16::MAX).to_le_bytes();
        let short = |number: u64| u32::try_from(number).unwrap_or(u32::MAX).to_le_bytes();
        out.extend(END);
        out.extend([0; 4]);
        out.extend(count);
        out.extend(count);
        out.extend(short(self.len));
        out.extend(short(self.start));
        out.extend((self.comment.len() as u16).to_le_bytes());
        out.extend(&self.comment);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// What is written for many entries, or far into a large file, is found again.
    #[test]
    fn the_end_of_a_large_archive_is_read_back() {
        for (count, is_64) in [
            (1u64, false),
            (65_534, false),
            (65_535, true),
            (70_000, true),
        ] {
            let index = Index {
                start: 5,
                len: count * 46,
                comment: b"PK\x05\x06 text".to_vec(),
            };
            let mut bytes = vec![0; 5];
            for _ in 0..count {
                bytes.extend(RECORD);
                bytes.extend([0; RECORD_LEN - 4]);
            }
            let end = index.end_records(count);
            assert_eq!(end.starts_with(END64), is_64, "{count}");
            bytes.extend(end);
            let mut file = Cursor::new(bytes);
            let found = Index::find(&mut file).unwrap();
            assert_eq!(
                (found.start, found.len, &found.comment),
                (5, count * 46, &index.comment)
            );
            assert_eq!(
                found.check_entries(&mut file, &CancelToken::new()).unwrap(),
                count
            );
        }
        let far = Index {
            start: 5 << 32,
            len: 46,
            comment: Vec::new(),
        }
        .end_records(1);
        assert_eq!(
            (read_u64(&far, 48), read_u32(&far, far.len() - 6)),
            (5 << 32, u32::MAX)
        );
    }

    #[test]
    fn unknown_data_is_not_accepted() {
        let index = Index {
            start: 0,
            len: 46,
            comment: Vec::new(),
        };
        let make = |extra: &[u8]| {
            let mut bytes = [RECORD.as_slice(), &[0; RECORD_LEN - 4], extra].concat();
            bytes.extend(index.end_records(1));
            bytes
        };
        assert!(Index::find(&mut Cursor::new(make(b""))).is_ok());
        assert!(Index::find(&mut Cursor::new(make(b"PK\x05\x05signature"))).is_err());
        assert!(Index::find(&mut Cursor::new([make(b""), b"x".to_vec()].concat())).is_err());
        assert!(Index::find(&mut Cursor::new(b"short")).is_err());
    }
}
