use crate::RustyRarError;
use crate::formats::{build_listing, collect_input_items, make_entry, matches_selection};
use crate::model::{
    ArchiveFormat, ArchiveListing, CompressionLevel, OperationSummary, PreviewContent, TestSummary,
};
use crate::preview::{build_preview, max_preview_bytes_for_entry};
use crate::progress::{CancelToken, ProgressTracker, TrackedWriter};
use crate::security::{normalize_archive_entry_path, sanitize_extract_path};
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::Cursor;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use tempfile::NamedTempFile;
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod, ZipArchive, ZipWriter};

pub fn list_zip(path: &Path, password: Option<&str>) -> Result<ArchiveListing, RustyRarError> {
    let file = BufReader::new(File::open(path)?);
    let mut archive = ZipArchive::new(file)?;
    let mut entries = Vec::with_capacity(archive.len());

    for i in 0..archive.len() {
        let mut need_decrypt = false;
        let mut meta = match archive.by_index(i) {
            Ok(entry) => Some((
                entry.name()?.into_owned(),
                entry.is_dir(),
                entry.size(),
                Some(entry.compressed_size()),
                format_zip_time(entry.last_modified()),
                entry.encrypted(),
                Some(format!("{:?}", entry.compression())),
                Some(entry.crc32()),
            )),
            Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                need_decrypt = true;
                None
            }
            Err(e) => return Err(e.into()),
        };

        if need_decrypt {
            if let Some(pw) = password {
                let entry = archive
                    .by_index_decrypt(i, pw.as_bytes())
                    .map_err(map_zip_decrypt_error)?;
                meta = Some((
                    entry.name()?.into_owned(),
                    entry.is_dir(),
                    entry.size(),
                    Some(entry.compressed_size()),
                    format_zip_time(entry.last_modified()),
                    true,
                    Some(format!("{:?}", entry.compression())),
                    Some(entry.crc32()),
                ));
            } else {
                let name = match archive.name_for_index(i) {
                    Some(Ok(n)) => n.into_owned(),
                    _ => String::new(),
                };
                if let Ok(norm) = normalize_archive_entry_path(&name) {
                    if !norm.is_empty() {
                        entries.push(make_entry(
                            &norm,
                            name.ends_with('/'),
                            0,
                            None,
                            None,
                            true,
                            Some("Encrypted".to_owned()),
                            None,
                        )?);
                    }
                }
                continue;
            }
        }

        let Some((raw_name, is_dir, size, compressed_size, modified, encrypted, method, crc32)) =
            meta
        else {
            continue;
        };

        if let Ok(norm) = normalize_archive_entry_path(&raw_name) {
            if norm.is_empty() {
                continue;
            }
            entries.push(make_entry(
                &norm,
                is_dir,
                size,
                compressed_size,
                modified,
                encrypted,
                method,
                crc32,
            )?);
        }
    }

    build_listing(path, ArchiveFormat::Zip, entries)
}

#[derive(Debug)]
struct CompressedZipPayload {
    archive: Vec<u8>,
    uncompressed_size: u64,
}

enum PreparedZipPayload {
    InMemory(Vec<u8>),
    Compressed(CompressedZipPayload),
    StreamFromDisk,
}

struct PreparedZipEntry<'a> {
    archive_path: &'a str,
    disk_path: &'a Path,
    is_dir: bool,
    payload: PreparedZipPayload,
}

#[inline]
fn requires_zip64(size: u64) -> bool {
    const ZIP32_SIZE_LIMIT: u64 = u32::MAX as u64;
    const ZIP64_SAFETY_MARGIN: u64 = 64 * 1024 * 1024;

    size >= ZIP32_SIZE_LIMIT - ZIP64_SAFETY_MARGIN
}

fn read_file_bounded(
    path: &Path,
    expected_size: u64,
    cancel: &CancelToken,
) -> Result<Option<Vec<u8>>, RustyRarError> {
    const CHUNK_SIZE: usize = 256 * 1024;
    cancel.check()?;
    let mut file = File::open(path)?;
    if file.metadata()?.len() != expected_size {
        return Ok(None);
    }
    let mut data = vec![0u8; expected_size as usize];
    for chunk in data.chunks_mut(CHUNK_SIZE) {
        cancel.check()?;
        file.read_exact(chunk)?;
    }
    cancel.check()?;
    let mut extra = [0u8; 1];
    if file.read(&mut extra)? != 0 {
        return Ok(None);
    }
    Ok(Some(data))
}

fn prepare_zip_payload(
    archive_path: &str,
    disk_path: &Path,
    size: u64,
    is_dir: bool,
    level: CompressionLevel,
    parallel_compression: bool,
    cancel: &CancelToken,
) -> Result<PreparedZipPayload, RustyRarError> {
    const PARALLEL_READ_CAP: u64 = 16 * 1024 * 1024;

    cancel.check()?;

    if is_dir || size > PARALLEL_READ_CAP {
        return Ok(PreparedZipPayload::StreamFromDisk);
    }

    let Some(data) = read_file_bounded(disk_path, size, cancel)? else {
        return Ok(PreparedZipPayload::StreamFromDisk);
    };

    if !parallel_compression {
        return Ok(PreparedZipPayload::InMemory(data));
    }

    let payload = prepare_compressed_payload(archive_path, data, level, cancel)?;

    Ok(PreparedZipPayload::Compressed(payload))
}
fn prepare_compressed_payload(
    archive_path: &str,
    data: Vec<u8>,
    level: CompressionLevel,
    cancel: &CancelToken,
) -> Result<CompressedZipPayload, RustyRarError> {
    const CHUNK_SIZE: usize = 256 * 1024;

    cancel.check()?;

    let uncompressed_size = data.len() as u64;

    let options = match level {
        CompressionLevel::Store => {
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        }
        _ => SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level.zip_level())),
    }
    .large_file(requires_zip64(uncompressed_size));
    let initial_capacity = if matches!(level, CompressionLevel::Store) {
        data.len().saturating_add(4096)
    } else {
        (data.len() / 4).clamp(4096, 1024 * 1024)
    };
    let mut writer = ZipWriter::new(Cursor::new(Vec::with_capacity(initial_capacity)));
    writer.start_file(archive_path, options)?;
    for chunk in data.chunks(CHUNK_SIZE) {
        cancel.check()?;
        writer.write_all(chunk)?;
        cancel.check()?;
    }
    cancel.check()?;
    let archive = writer.finish()?.into_inner();
    cancel.check()?;
    Ok(CompressedZipPayload {
        archive,
        uncompressed_size,
    })
}

const BUFFER_SIZE: usize = 1024 * 1024;
const PARALLEL_READ_CAP: u64 = 16 * 1024 * 1024;
const MEMORY_BUDGET: u64 = 128 * 1024 * 1024;
const MAX_BATCH_ENTRIES: usize = 1024;
const CANCEL_CHECK_INTERVAL: usize = 256 * 1024;

const COMPRESSION_WORKSPACE: u64 = 2 * 1024 * 1024;
const ZIP_METADATA_RESERVE: u64 = 512 * 1024;

#[inline]
fn estimate_entry_memory(size: u64, is_dir: bool, parallel_compression: bool) -> u64 {
    if is_dir || size > PARALLEL_READ_CAP {
        return 0;
    }

    if !parallel_compression {
        return size;
    }

    let fragment_size = estimate_fragment_size(size);

    size.saturating_add(fragment_size.saturating_mul(2))
        .saturating_add(COMPRESSION_WORKSPACE)
}
#[inline]
fn estimate_fragment_size(size: u64) -> u64 {
    size.saturating_add(size / 8)
        .saturating_add(ZIP_METADATA_RESERVE)
}
/// Create a `.zip` archive with Rayon parallel file loading + optional AES-256 encryption.
pub fn create_zip(
    inputs: &[std::path::PathBuf],
    output_path: &Path,
    level: CompressionLevel,
    password: Option<&str>,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    cancel.check()?;

    let parent = output_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    fs::create_dir_all(parent)?;

    let (items, total_bytes) = collect_input_items(inputs)?;
    let file_count = items.iter().filter(|i| !i.is_dir).count() as u64;

    tracker.set_totals(file_count, total_bytes);

    let pool = build_rayon_pool(threads)?;

    let parallel_compression =
        password.is_none() && threads > 1 && level != CompressionLevel::Store;

    let mut temp_file = NamedTempFile::new_in(parent)?;

    let out_file = BufWriter::with_capacity(BUFFER_SIZE, temp_file.as_file_mut());

    let mut writer = ZipWriter::new(out_file);

    let base_options = if level == CompressionLevel::Store {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level.zip_level()))
    };

    let file_options = if let Some(pw) = password {
        base_options.with_aes_encryption(AesMode::Aes256, pw)
    } else {
        base_options
    };
    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut offset = 0;
    while offset < items.len() {
        cancel.check()?;
        let mut end = offset;
        let mut batch_memory = 0u64;
        while end < items.len() && end - offset < MAX_BATCH_ENTRIES {
            let item = &items[end];
            let required_memory =
                estimate_entry_memory(item.size, item.is_dir, parallel_compression);

            if end > offset && batch_memory.saturating_add(required_memory) > MEMORY_BUDGET {
                break;
            }
            batch_memory = batch_memory.saturating_add(required_memory);
            end += 1;
        }

        let prepared: Vec<PreparedZipEntry<'_>> = pool.install(|| {
            items[offset..end]
                .par_iter()
                .map(|item| {
                    let required_memory =
                        estimate_entry_memory(item.size, item.is_dir, parallel_compression);

                    let payload = if required_memory > MEMORY_BUDGET {
                        PreparedZipPayload::StreamFromDisk
                    } else {
                        prepare_zip_payload(
                            item.archive_path.as_str(),
                            item.disk_path.as_path(),
                            item.size,
                            item.is_dir,
                            level,
                            parallel_compression,
                            cancel,
                        )?
                    };

                    Ok(PreparedZipEntry {
                        archive_path: item.archive_path.as_str(),
                        disk_path: item.disk_path.as_path(),
                        is_dir: item.is_dir,
                        payload,
                    })
                })
                .collect::<Result<Vec<_>, RustyRarError>>()
        })?;
        for entry in prepared {
            cancel.check()?;
            tracker.set_current_file(entry.archive_path);
            if entry.is_dir {
                writer.add_directory(entry.archive_path, SimpleFileOptions::default())?;
                continue;
            }
            match entry.payload {
                PreparedZipPayload::InMemory(data) => {
                    let opts = file_options.large_file(requires_zip64(data.len() as u64));
                    writer.start_file(entry.archive_path, opts)?;
                    let mut tw = TrackedWriter::new(&mut writer, tracker, cancel);
                    for chunk in data.chunks(CANCEL_CHECK_INTERVAL) {
                        cancel.check()?;
                        tw.write_all(chunk)?;
                    }
                }
                PreparedZipPayload::StreamFromDisk => {
                    let mut file = File::open(entry.disk_path)?;
                    let opts = file_options.large_file(requires_zip64(file.metadata()?.len()));
                    writer.start_file(entry.archive_path, opts)?;
                    let mut tw = TrackedWriter::new(&mut writer, tracker, cancel);
                    loop {
                        cancel.check()?;
                        let n = match file.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        };
                        for chunk in buffer[..n].chunks(CANCEL_CHECK_INTERVAL) {
                            cancel.check()?;
                            tw.write_all(chunk)?;
                        }
                    }
                }

                PreparedZipPayload::Compressed(payload) => {
                    cancel.check()?;
                    let uncompressed_size = payload.uncompressed_size;
                    let mut fragment = ZipArchive::new(Cursor::new(payload.archive))?;
                    let file = fragment.by_index(0)?;
                    writer.raw_copy_file(file)?;
                    tracker.inc_bytes(uncompressed_size);
                    cancel.check()?;
                }
            }
            tracker.inc_files(1);
        }

        offset = end;
    }
    cancel.check()?;
    {
        let mut output = writer.finish()?;
        output.flush()?;
    }
    cancel.check()?;
    temp_file.as_file().sync_all()?;
    cancel.check()?;
    temp_file
        .persist(output_path)
        .map_err(|error| error.error)?;

    tracker.finish();

    let snap = tracker.snapshot();

    Ok(OperationSummary {
        output_path: output_path.to_path_buf(),
        format: ArchiveFormat::Zip,
        files_processed: snap.files_done,
        bytes_processed: snap.bytes_done,
        elapsed_ms: snap.elapsed_ms,
        average_speed_mb_s: snap.speed_mb_s,
    })
}

/// Extract a `.zip` archive in parallel using Rayon worker-local `ZipArchive` handles,
/// enforcing Zip-Slip protection on every entry.
pub fn extract_zip(
    archive_path: &Path,
    dest_dir: &Path,
    password: Option<&str>,
    selected: &[String],
    overwrite: bool,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    cancel.check()?;
    fs::create_dir_all(dest_dir)?;

    let mut index_archive = ZipArchive::new(BufReader::new(File::open(archive_path)?))?;
    let mut file_indices: Vec<usize> = Vec::new();
    let mut total_bytes = 0u64;

    for i in 0..index_archive.len() {
        cancel.check()?;
        let mut need_decrypt = false;
        let basic = match index_archive.by_index(i) {
            Ok(e) => Some((e.name()?.into_owned(), e.is_dir(), e.size())),
            Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                need_decrypt = true;
                None
            }
            Err(e) => return Err(e.into()),
        };

        let (raw_name, is_dir, size) = if need_decrypt {
            let pw = password.ok_or(RustyRarError::PasswordRequired)?;
            let e = index_archive
                .by_index_decrypt(i, pw.as_bytes())
                .map_err(map_zip_decrypt_error)?;
            (e.name()?.into_owned(), e.is_dir(), e.size())
        } else {
            basic.ok_or_else(|| {
                RustyRarError::InvalidInput("missing zip entry metadata".to_owned())
            })?
        };

        let norm = normalize_archive_entry_path(&raw_name)?;
        if norm.is_empty() || !matches_selection(&norm, selected) {
            continue;
        }
        let target = sanitize_extract_path(dest_dir, &raw_name)?;
        if is_dir {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if target.exists() && !overwrite {
                return Err(RustyRarError::AlreadyExists(target.display().to_string()));
            }
            total_bytes = total_bytes.saturating_add(size);
            file_indices.push(i);
        }
    }

    tracker.set_totals(file_indices.len() as u64, total_bytes);

    let pool = build_rayon_pool(threads)?;
    let pw_owned = password.map(str::to_owned);

    pool.install(|| {
        file_indices
            .par_chunks(16)
            .try_for_each(|chunk| -> Result<(), RustyRarError> {
                let mut local_archive = ZipArchive::new(BufReader::with_capacity(
                    1024 * 1024,
                    File::open(archive_path)?,
                ))?;
                let mut copy_buf = vec![0u8; 1024 * 1024];
                for &idx in chunk {
                    cancel.check()?;
                    let mut entry = if let Some(pw) = pw_owned.as_deref() {
                        local_archive
                            .by_index_decrypt(idx, pw.as_bytes())
                            .map_err(map_zip_decrypt_error)?
                    } else {
                        match local_archive.by_index(idx) {
                            Ok(e) => e,
                            Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                                return Err(RustyRarError::PasswordRequired);
                            }
                            Err(e) => return Err(e.into()),
                        }
                    };

                    let raw_name = entry.name()?.into_owned();
                    let target = sanitize_extract_path(dest_dir, &raw_name)?;
                    tracker.set_current_file(&raw_name);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut writer = TrackedWriter::new(
                        BufWriter::with_capacity(1024 * 1024, File::create(&target)?),
                        tracker,
                        cancel,
                    );
                    loop {
                        let n = entry.read(&mut copy_buf)?;
                        if n == 0 {
                            break;
                        }
                        writer.write_all(&copy_buf[..n])?;
                    }
                    writer.flush()?;
                    tracker.inc_files(1);
                }
                Ok(())
            })
    })?;

    tracker.finish();
    let snap = tracker.snapshot();
    Ok(OperationSummary {
        output_path: dest_dir.to_path_buf(),
        format: ArchiveFormat::Zip,
        files_processed: snap.files_done,
        bytes_processed: snap.bytes_done,
        elapsed_ms: snap.elapsed_ms,
        average_speed_mb_s: snap.speed_mb_s,
    })
}

pub fn test_zip(
    archive_path: &Path,
    password: Option<&str>,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<TestSummary, RustyRarError> {
    cancel.check()?;
    let mut archive = ZipArchive::new(BufReader::new(File::open(archive_path)?))?;
    let total_files = archive.len() as u64;
    tracker.set_totals(total_files, 0);
    let mut tested = 0u64;
    let mut bytes = 0u64;

    for i in 0..archive.len() {
        cancel.check()?;
        let mut entry = if let Some(pw) = password {
            archive
                .by_index_decrypt(i, pw.as_bytes())
                .map_err(map_zip_decrypt_error)?
        } else {
            match archive.by_index(i) {
                Ok(e) => e,
                Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                    return Err(RustyRarError::PasswordRequired);
                }
                Err(e) => return Err(e.into()),
            }
        };
        let raw_name = entry.name()?.into_owned();
        let _ = normalize_archive_entry_path(&raw_name)?;
        tracker.set_current_file(&raw_name);
        if !entry.is_dir() {
            let mut sink = TrackedWriter::new(io::sink(), tracker, cancel);
            bytes = bytes.saturating_add(io::copy(&mut entry, &mut sink)?);
            tested += 1;
            tracker.inc_files(1);
        }
    }

    tracker.finish();
    Ok(TestSummary {
        archive_path: archive_path.to_path_buf(),
        format: ArchiveFormat::Zip,
        files_tested: tested,
        bytes_verified: bytes,
        elapsed_ms: tracker.elapsed().as_millis() as u64,
        ok: true,
    })
}

pub fn preview_zip(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<PreviewContent, RustyRarError> {
    let target_norm = normalize_archive_entry_path(entry_path)?;
    let max_bytes = max_preview_bytes_for_entry(&target_norm);
    let mut archive = ZipArchive::new(BufReader::new(File::open(archive_path)?))?;

    for i in 0..archive.len() {
        let name_matches = matches!(
            archive.name_for_index(i),
            Some(Ok(n)) if normalize_archive_entry_path(n.as_ref()).is_ok_and(|norm| norm == target_norm)
        );
        if !name_matches {
            continue;
        }
        let entry = if let Some(pw) = password {
            archive
                .by_index_decrypt(i, pw.as_bytes())
                .map_err(map_zip_decrypt_error)?
        } else {
            match archive.by_index(i) {
                Ok(e) => e,
                Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                    return Err(RustyRarError::PasswordRequired);
                }
                Err(e) => return Err(e.into()),
            }
        };

        if entry.is_dir() {
            return Err(RustyRarError::InvalidInput(
                "cannot preview a directory entry".to_owned(),
            ));
        }

        let total = entry.size();
        let mut buf = Vec::new();
        entry.take((max_bytes + 1) as u64).read_to_end(&mut buf)?;
        return Ok(build_preview(&target_norm, &buf, total));
    }

    Err(RustyRarError::EntryNotFound(entry_path.to_owned()))
}

fn map_zip_decrypt_error(err: zip::result::ZipError) -> RustyRarError {
    match err {
        zip::result::ZipError::InvalidPassword => RustyRarError::InvalidPassword,
        zip::result::ZipError::UnsupportedArchive(msg)
            if msg.to_ascii_lowercase().contains("password") =>
        {
            RustyRarError::PasswordRequired
        }
        other => other.into(),
    }
}

fn format_zip_time(dt: Option<zip::DateTime>) -> Option<String> {
    let dt = dt?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    ))
}

pub fn build_rayon_pool(threads: usize) -> Result<rayon::ThreadPool, RustyRarError> {
    let mut builder = rayon::ThreadPoolBuilder::new();
    if threads > 0 {
        builder = builder.num_threads(threads);
    }
    builder
        .build()
        .map_err(|e| RustyRarError::Other(format!("failed to initialize worker pool: {e}")))
}
