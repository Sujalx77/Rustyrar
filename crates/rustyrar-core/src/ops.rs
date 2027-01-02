use std::path::{Path, PathBuf};

use crate::detect::{archive_folder_stem, detect_format, detect_format_with};
use crate::extract_out::{ConflictHandler, Extractor, ReplaceCheck};
use crate::formats::{rar_fmt, sevenz_fmt, tar_fmt, zip_add, zip_fmt, zip_utf8, zstd_fmt};
use crate::model::{
    ArchiveFormat, ArchiveListing, CompressionLevel, ConflictChoice, CreateOptions, ExtractOptions,
    ExtractTarget, ExtractedEntry, NameEncoding, OperationSummary, PreviewContent, TestSummary,
};
use crate::progress::{CancelToken, ProgressTracker};
use crate::security::normalize_archive_entry_path;
use crate::volume::{VolumeKind, VolumeSet, check_free, check_replaceable, resolve_volume_set};
use crate::RustyRarError;

/// Inspect an archive's contents without extracting it to disk.
pub fn list_archive(
    archive_path: &Path,
    password: Option<&str>,
) -> Result<ArchiveListing, RustyRarError> {
    list_archive_with(archive_path, password, NameEncoding::Auto)
}

/// Like `list_archive`, with a chosen encoding for ZIP names that are not marked as UTF-8.
pub fn list_archive_with(
    archive_path: &Path,
    password: Option<&str>,
    encoding: NameEncoding,
) -> Result<ArchiveListing, RustyRarError> {
    list_archive_cancellable(archive_path, password, encoding, &CancelToken::new())
}

/// Like `list_archive_with`, but can be cancelled, and waits while it is paused. A compressed TAR has
/// to be unpacked to list it, and other archives can be large or on a slow disk.
pub fn list_archive_cancellable(
    archive_path: &Path,
    password: Option<&str>,
    encoding: NameEncoding,
    cancel: &CancelToken,
) -> Result<ArchiveListing, RustyRarError> {
    let listing = cancelled_or(list(archive_path, password, encoding, cancel), cancel)?;
    // What cannot be read of a link target or a size is left out, also because of a cancel.
    if cancel.is_cancelled() { Err(RustyRarError::Cancelled) } else { Ok(listing) }
}

fn list(
    archive_path: &Path,
    password: Option<&str>,
    encoding: NameEncoding,
    cancel: &CancelToken,
) -> Result<ArchiveListing, RustyRarError> {
    cancel.check()?;
    let format = detect_format_with(archive_path, cancel)?;
    let volumes = resolve_volume_set(archive_path)?;
    let result = match format {
        ArchiveFormat::Zip => zip_fmt::list_zip(archive_path, password, encoding, cancel),
        ArchiveFormat::SevenZ => sevenz_fmt::list_7z(archive_path, password, cancel),
        ArchiveFormat::Rar => rar_fmt::list_rar(archive_path, password, cancel),
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::TarZst | ArchiveFormat::Gz => {
            tar_fmt::list_tar(archive_path, format, cancel)
        }
        ArchiveFormat::Zst => zstd_fmt::list_zst(archive_path, cancel),
    };
    hint_at_lost_volume(result, &volumes)
}

/// Returns the compression ratio if the listing looks like a zip bomb. What has an unknown size does
/// not count.
pub fn zip_bomb_ratio(listing: &ArchiveListing) -> Option<u64> {
    let archive_size = listing.archive_size.max(1);
    let known = if listing.sizes_incomplete {
        let files = listing.entries.iter().filter(|e| !e.is_dir && !e.size_unknown);
        files.fold(0u64, |sum, e| sum.saturating_add(e.size))
    } else {
        listing.total_uncompressed
    };
    let size = known.saturating_add(listing.size_hint.unwrap_or(0));
    let ratio = size / archive_size;
    if ratio >= 100 && size >= 100 * 1024 * 1024 {
        Some(ratio)
    } else {
        None
    }
}

/// Resolve the effective output directory for `ExtractTarget`.
pub fn resolve_extract_destination(archive_path: &Path, target: &ExtractTarget) -> PathBuf {
    let parent = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match target {
        ExtractTarget::Here => parent.to_path_buf(),
        ExtractTarget::ToFolder => parent.join(archive_folder_stem(archive_path)),
        ExtractTarget::Custom(path) => path.clone(),
    }
}

/// Each format wraps the reader and writer errors in its own way, so a cancelled operation is
/// reported as `Cancelled` here, for all of them.
fn cancelled_or<T>(
    result: Result<T, RustyRarError>,
    cancel: &CancelToken,
) -> Result<T, RustyRarError> {
    match result {
        Err(RustyRarError::FilesLeft { files, .. }) if cancel.is_cancelled() => {
            Err(RustyRarError::FilesLeft { error: Box::new(RustyRarError::Cancelled), files })
        }
        Err(_) if cancel.is_cancelled() => Err(RustyRarError::Cancelled),
        other => other,
    }
}

/// Name the volume that seems to be missing from a damaged archive. Only the last one of a split
/// archive is smaller than the others, so if they are all equal, there was probably another.
fn hint_at_lost_volume<T>(
    result: Result<T, RustyRarError>,
    volumes: &VolumeSet,
) -> Result<T, RustyRarError> {
    let len = |path: &PathBuf| path.metadata().map(|meta| meta.len()).ok();
    match (result, volumes.volumes.as_slice()) {
        (Err(RustyRarError::Damaged(text)), [first, .., last] | [first @ last])
            if volumes.kind == VolumeKind::NumberedSplit && len(first) == len(last) =>
        {
            let width = last.extension().map_or(3, |number| number.len());
            let name = volumes.logical_archive_path.file_name().unwrap_or_default();
            let (name, number) = (name.to_string_lossy(), volumes.volumes.len() + 1);
            Err(RustyRarError::Damaged(format!(
                "{text} (or the volume '{name}.{number:0width$}' is missing)"
            )))
        }
        (result, _) => result,
    }
}

/// Extract an archive (full or selected entries) with Zip-Slip protection, progress tracking,
/// and cooperative cancellation.
pub fn extract_archive(
    opts: &ExtractOptions,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    extract_archive_with(opts, threads, tracker, cancel, None)
}

/// Like `extract_archive`, but `on_conflict` decides about each file that already exists, whatever
/// `overwrite` says.
pub fn extract_archive_with(
    opts: &ExtractOptions,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
    on_conflict: Option<ConflictHandler<'_>>,
) -> Result<OperationSummary, RustyRarError> {
    extract_archive_checked(opts, threads, tracker, cancel, on_conflict, None)
}

/// Like `extract_archive_with`, but asks `may_replace` once more immediately before a file or link is
/// replaced, also if only `overwrite` allows that. See `ReplaceCheck`.
pub fn extract_archive_checked(
    opts: &ExtractOptions,
    threads: usize,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
    on_conflict: Option<ConflictHandler<'_>>,
    may_replace: Option<ReplaceCheck<'_>>,
) -> Result<OperationSummary, RustyRarError> {
    let path = opts.archive_path.as_path();
    let format = cancelled_or(detect_format_with(path, cancel), cancel)?;
    let volumes = resolve_volume_set(path)?;
    let dest_dir = resolve_extract_destination(path, &opts.target);
    let ex = Extractor::new(&dest_dir, opts.overwrite, on_conflict, tracker, cancel)?
        .with_replace_check(may_replace);
    let password = opts.password.as_deref();
    let (encoding, selected) = (opts.name_encoding, &opts.selected_entries);
    let result = ex.run(|ex| {
        extract_into(ex, path, &volumes, format, password, encoding, selected, threads)?
            .finish(format, volumes.volume_count())
    });
    cancelled_or(result, cancel)
}

/// Extract one entry into `dir`, with the "downloaded from the internet" mark of the archive. Its path is below `dir`
/// as in the archive.
///
/// `entry` is the path as listed by `list_archive`, which detects the encoding of the names. A folder comes with everything in it. If the name occurs several
/// times, the last entry wins.
///
/// Nothing is overwritten: a file whose name is taken gets a number, and a folder joins the one that
/// is there. An entry that is missing or has to be skipped is an error, and so is a link that would
/// lead nowhere. The result reports what is skipped inside a folder, and the same notes about the
/// whole archive as a full extraction, but nothing about other entries.
pub fn extract_entry_to(
    archive: &Path,
    entry: &str,
    password: Option<&str>,
    dir: &Path,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<ExtractedEntry, RustyRarError> {
    let format = cancelled_or(detect_format_with(archive, cancel), cancel)?;
    let name = normalize_archive_entry_path(entry)?;
    let is_one_file = matches!(
        format,
        ArchiveFormat::Gz | ArchiveFormat::Zst
    );
    // These formats ignore what is selected.
    let is_listed = || -> Result<bool, RustyRarError> {
        let listing = list_archive_cancellable(archive, None, NameEncoding::Auto, cancel)?;
        // The name of the file comes from that of the archive, and can be unsafe too.
        for path in &listing.unsafe_entries {
            normalize_archive_entry_path(path)?;
        }
        Ok(listing.entries.iter().any(|e| e.path == name))
    };
    if name.is_empty() || is_one_file && !is_listed()? {
        return Err(RustyRarError::EntryNotFound(entry.to_owned()));
    }
    let volumes = resolve_volume_set(archive)?;
    let keep_both = |_: &Path| ConflictChoice::KeepBoth;
    let selected = [name.clone()];
    let ex = Extractor::new(dir, false, Some(&keep_both), tracker, cancel)?.for_entry(name);
    let result = ex.run(|ex| {
        extract_into(ex, archive, &volumes, format, password, NameEncoding::Auto, &selected, 0)?
            .finish_entry()
    });
    cancelled_or(result, cancel)
}

/// Give the selected entries, or all, to `ex`, and return it to be finished.
#[allow(clippy::too_many_arguments)]
fn extract_into<'a>(
    ex: Extractor<'a>,
    path: &Path,
    volumes: &VolumeSet,
    format: ArchiveFormat,
    password: Option<&str>,
    encoding: NameEncoding,
    selected: &[String],
    threads: usize,
) -> Result<Extractor<'a>, RustyRarError> {
    let pw = password.filter(|s| !s.is_empty());
    ex.add_volumes(&volumes.volumes);
    let result = match format {
        ArchiveFormat::Zip => zip_fmt::extract_zip(path, pw, encoding, selected, threads, &ex),
        ArchiveFormat::SevenZ => sevenz_fmt::extract_7z(path, pw, selected, &ex),
        ArchiveFormat::Rar => rar_fmt::extract_rar(path, pw, selected, &ex),
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::TarZst | ArchiveFormat::Gz => {
            tar_fmt::extract_tar(path, format, selected, &ex)
        }
        ArchiveFormat::Zst => zstd_fmt::extract_zst(path, &ex),
    };
    hint_at_lost_volume(result, volumes)?;
    Ok(ex)
}

/// Create an archive (`.zip`, `.7z`, `.tar`, `.tar.gz`, `.tar.zst`, `.gz`, `.zst`) with optional
/// compression levels, multi-threading, and AES-256 encryption (`.zip` / `.7z`).
pub fn create_archive(
    opts: &CreateOptions,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    if !opts.format.supports_create() {
        return Err(RustyRarError::UnsupportedFormat(format!(
            "creating {} archives is not supported (it is extract-only)",
            opts.format.label()
        )));
    }
    let pw = opts.password.as_deref().filter(|s| !s.is_empty());
    if pw.is_some() && !opts.format.supports_encryption() {
        return Err(RustyRarError::InvalidInput(format!(
            "{} format does not support AES-256 encryption; choose ZIP or 7Z",
            opts.format.label()
        )));
    }

    // Before minutes of work. This is checked again when the archive is ready.
    let is_split = opts.volume_size.is_some();
    if !opts.overwrite {
        check_free(&opts.output_path, is_split)?;
    } else if is_split {
        check_replaceable(&opts.output_path)?;
    }

    let result = match opts.format {
        ArchiveFormat::Zip => zip_fmt::create_zip(
            &opts.inputs,
            &opts.output_path,
            opts.level,
            pw,
            opts.threads,
            opts.volume_size,
            opts.overwrite,
            tracker,
            cancel,
        ),
        ArchiveFormat::SevenZ => sevenz_fmt::create_7z(
            &opts.inputs,
            &opts.output_path,
            opts.level,
            opts.advanced.as_ref(),
            pw,
            opts.threads,
            opts.volume_size,
            opts.overwrite,
            tracker,
            cancel,
        ),
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::Gz => tar_fmt::create_tar_or_gz(
            &opts.inputs,
            &opts.output_path,
            opts.format,
            opts.level,
            opts.volume_size,
            opts.overwrite,
            tracker,
            cancel,
        ),
        ArchiveFormat::Zst | ArchiveFormat::TarZst => zstd_fmt::create_zst(
            &opts.inputs,
            &opts.output_path,
            opts.format,
            opts.level,
            opts.threads,
            opts.volume_size,
            opts.overwrite,
            tracker,
            cancel,
        ),
        // The formats without `supports_create()`, which were refused above.
        ArchiveFormat::Rar => Err(RustyRarError::UnsupportedFormat(format!(
            "creating {} archives is not supported",
            opts.format.label()
        ))),
    };
    cancelled_or(result, cancel)
}

/// Save a copy of a ZIP archive with every entry name stored as UTF-8. The data is not recompressed.
/// An existing file at `output` is replaced only with `overwrite`.
pub fn save_with_utf8_names(
    archive_path: &Path,
    output: &Path,
    encoding: NameEncoding,
    overwrite: bool,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    let format = detect_format(archive_path)?;
    if format != ArchiveFormat::Zip {
        return Err(RustyRarError::UnsupportedFormat(format!(
            "changing the names of {} archives is not supported",
            format.label()
        )));
    }
    let result =
        zip_utf8::save_zip_with_utf8_names(archive_path, output, encoding, overwrite, tracker, cancel);
    cancelled_or(result, cancel)
}

/// Add files and folders to an existing ZIP or 7Z archive.
///
/// The entries that are there stay as they are: their packed data is copied and not unpacked, so
/// nothing of them is written to another place and nothing is lost, like comments, links, dates and
/// modes. What cannot be kept is an error before anything is changed, and so are an archive that is
/// encrypted or split, one that is not writable, and an input whose name is in the archive already,
/// or differs from one there only in case or Unicode form. Only a folder may be like one that is
/// there: the two become one when they are extracted, on many disks also if the names are only alike.
///
/// The new archive is written next to the old one and then takes its place. Before that, the new
/// entries are read back and compared with their checksums. Of the old ones, only the list is read
/// back and compared: their data is copied, but not read again.
///
/// After an error or a cancel the old archive is as it was. That is so too if the program is killed,
/// but then the unfinished file stays beside it, with a name like `.rustyrar-….tmp`. Nothing removes
/// it later. If the archive has another name through a hard link, that one keeps the old archive.
pub fn add_entries_to_archive(
    archive_path: &Path,
    inputs: &[PathBuf],
    level: CompressionLevel,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<OperationSummary, RustyRarError> {
    cancel.check()?;
    let format = cancelled_or(detect_format_with(archive_path, cancel), cancel)?;
    if !matches!(format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
        return Err(RustyRarError::UnsupportedFormat(format!(
            "adding entries is only supported for ZIP and 7Z ({} archives cannot be modified)",
            format.label()
        )));
    }
    let volumes = resolve_volume_set(archive_path)?;
    if volumes.kind != VolumeKind::Single {
        return Err(RustyRarError::UnsupportedFormat(
            "cannot add entries to a split (multi-volume) archive".to_owned(),
        ));
    }
    let result = match format {
        ArchiveFormat::Zip => zip_add::add_to_zip(archive_path, inputs, level, tracker, cancel),
        _ => sevenz_fmt::add_to_7z(archive_path, inputs, level, tracker, cancel),
    };
    cancelled_or(result, cancel)
}

/// Verify archive readability, path safety, and decompression checksums without writing files.
pub fn test_archive(
    archive_path: &Path,
    password: Option<&str>,
    tracker: &ProgressTracker,
    cancel: &CancelToken,
) -> Result<TestSummary, RustyRarError> {
    let format = detect_format(archive_path)?;
    let volumes = resolve_volume_set(archive_path)?;
    let pw = password.filter(|s| !s.is_empty());
    let result = match format {
        ArchiveFormat::Zip => zip_fmt::test_zip(archive_path, pw, tracker, cancel),
        ArchiveFormat::SevenZ => sevenz_fmt::test_7z(archive_path, pw, tracker, cancel),
        ArchiveFormat::Rar => rar_fmt::test_rar(archive_path, pw, tracker, cancel),
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::TarZst | ArchiveFormat::Gz => {
            tar_fmt::test_tar(archive_path, format, tracker, cancel)
        }
        ArchiveFormat::Zst => zstd_fmt::test_zst(archive_path, tracker, cancel),
    };
    cancelled_or(hint_at_lost_volume(result, &volumes), cancel)
}

/// Read an archive entry into memory (bounded to preview caps) for in-app text/code/image preview.
///
/// This cannot be cancelled. In a ZIP or 7Z, if more than `preview::MAX_PASSWORD_CHECK_BYTES` would
/// have to be read to tell a right password from a wrong one, it is an error, and not a preview that
/// can be noise.
pub fn preview_entry(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<PreviewContent, RustyRarError> {
    preview_entry_with(archive_path, entry_path, password, NameEncoding::Auto)
}

/// Like `preview_entry`, for a path from a listing made with a chosen name encoding.
pub fn preview_entry_with(
    archive_path: &Path,
    entry_path: &str,
    password: Option<&str>,
    encoding: NameEncoding,
) -> Result<PreviewContent, RustyRarError> {
    let format = detect_format(archive_path)?;
    let volumes = resolve_volume_set(archive_path)?;
    let pw = password.filter(|s| !s.is_empty());
    let result = match format {
        ArchiveFormat::Zip => zip_fmt::preview_zip(archive_path, entry_path, pw, encoding),
        ArchiveFormat::SevenZ => sevenz_fmt::preview_7z(archive_path, entry_path, pw),
        ArchiveFormat::Rar => rar_fmt::preview_rar(archive_path, entry_path, pw),
        ArchiveFormat::Tar | ArchiveFormat::TarGz | ArchiveFormat::TarZst | ArchiveFormat::Gz => {
            tar_fmt::preview_tar_or_gz(archive_path, format, entry_path)
        }
        ArchiveFormat::Zst => zstd_fmt::preview_zst(archive_path, entry_path),
    };
    hint_at_lost_volume(result, &volumes)
}

#[cfg(test)]
mod zip_bomb_tests {
    use super::zip_bomb_ratio;
    use crate::model::{ArchiveFormat, ArchiveListing};
    use std::path::PathBuf;

    fn listing(archive_size: u64, total_uncompressed: u64) -> ArchiveListing {
        ArchiveListing {
            archive_path: PathBuf::from("test.zip"),
            format: ArchiveFormat::Zip,
            format_label: "ZIP".into(),
            archive_size,
            volume_count: 1,
            total_uncompressed,
            total_compressed: archive_size,
            entry_count: 1,
            folder_count: 0,
            has_encrypted_entries: false,
            entries: Vec::new(),
            sizes_incomplete: false,
            unsafe_entries: Vec::new(),
            unsafe_entry_count: 0,
            size_hint: None,
            name_encoding: None,
        }
    }

    #[test]
    fn below_ratio_returns_none() {
        assert!(zip_bomb_ratio(&listing(2 * 1024 * 1024, 100 * 1024 * 1024)).is_none());
    }

    #[test]
    fn below_size_returns_none() {
        assert!(zip_bomb_ratio(&listing(1024 * 1024, 100 * 1024 * 1024 / 2)).is_none());
    }

    #[test]
    fn bomb_returns_ratio() {
        assert_eq!(zip_bomb_ratio(&listing(1024 * 1024, 200 * 1024 * 1024)), Some(200));
    }
}
