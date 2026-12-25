pub mod rar_fmt;
pub mod sevenz_fmt;
pub mod tar_fmt;
pub mod zip_fmt;
pub mod zstd_fmt;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::model::{ArchiveEntry, ArchiveFormat, ArchiveListing};
use crate::security::normalize_archive_entry_path;
use crate::volume::VolumeSet;
use crate::RustyRarError;

/// Source item collected from disk for archiving.
#[derive(Debug, Clone)]
pub struct InputItem {
    pub disk_path: PathBuf,
    pub archive_path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Recursively scan input paths with `walkdir` into clean relative archive entries.
pub fn collect_input_items(inputs: &[PathBuf]) -> Result<(Vec<InputItem>, u64), RustyRarError> {
    if inputs.is_empty() {
        return Err(RustyRarError::InvalidInput(
            "at least one input file or folder is required".to_owned(),
        ));
    }

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut total_bytes = 0u64;

    for raw_input in inputs {
        if !raw_input.exists() {
            return Err(RustyRarError::InvalidInput(format!(
                "input path does not exist: {}",
                raw_input.display()
            )));
        }

        let base_parent = raw_input.parent().unwrap_or_else(|| Path::new(""));
        if raw_input.is_file() {
            let file_name = raw_input
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| RustyRarError::InvalidInput("invalid input filename".to_owned()))?;
            let archive_path = normalize_archive_entry_path(file_name)?;
            if seen.insert(archive_path.clone()) {
                let size = fs::metadata(raw_input)?.len();
                total_bytes = total_bytes.saturating_add(size);
                items.push(InputItem {
                    disk_path: raw_input.clone(),
                    archive_path,
                    is_dir: false,
                    size,
                });
            }
            continue;
        }

        // Directory: walk recursively including the root folder name.
        for entry_res in WalkDir::new(raw_input).follow_links(false) {
            let entry = entry_res.map_err(|e| RustyRarError::Io(e.into()))?;
            let rel = entry
                .path()
                .strip_prefix(base_parent)
                .unwrap_or(entry.path());
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let archive_path = normalize_archive_entry_path(&rel_str)?;
            if archive_path.is_empty() {
                continue;
            }
            if !seen.insert(archive_path.clone()) {
                continue;
            }
            let is_dir = entry.file_type().is_dir();
            let size = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            total_bytes = total_bytes.saturating_add(size);
            items.push(InputItem {
                disk_path: entry.path().to_path_buf(),
                archive_path,
                is_dir,
                size,
            });
        }
    }

    Ok((items, total_bytes))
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

    for e in &entries {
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
    })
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
