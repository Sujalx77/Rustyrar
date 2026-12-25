use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::RustyRarError;

/// Minimum allowed split volume size (4 KB) to prevent accidental millions of tiny part files.
pub const MIN_VOLUME_SIZE: u64 = 4 * 1024;

/// Classification of a resolved archive volume set on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    /// Standard single-file archive.
    Single,
    /// Sequential byte-split volumes (`.001`, `.002`, ...), used by `.7z.001`, `.zip.001`, `.tar.gz.001`, etc.
    NumberedSplit,
    /// Native multi-part RAR archive (`.part1.rar`, `.part2.rar`, ... or legacy `.rar` + `.r00`, `.r01`, ...).
    RarMultipart,
}

/// Resolved ordered list of volume files belonging to an archive.
#[derive(Debug, Clone)]
pub struct VolumeSet {
    pub kind: VolumeKind,
    /// First volume path (e.g. `backup.7z.001` or `movie.part1.rar`).
    pub first_volume: PathBuf,
    /// Logical archive filename with the volume suffix removed (e.g. `backup.7z` or `movie.rar`),
    /// used for inner extension detection and single-stream output naming.
    pub logical_archive_path: PathBuf,
    /// Ordered list of all volume paths from first to last.
    pub volumes: Vec<PathBuf>,
    /// Combined byte size across all volumes in the set.
    pub total_size: u64,
}

impl VolumeSet {
    pub fn volume_count(&self) -> usize {
        self.volumes.len()
    }
}

/// Parse a human-readable volume size string such as `"100M"`, `"700MB"`, `"4G"`, `"1.5GB"`, `"512K"`, or `"65536"`.
pub fn parse_volume_size(raw: &str) -> Result<u64, RustyRarError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RustyRarError::InvalidInput(
            "volume size cannot be empty".to_owned(),
        ));
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let (num_part, unit_part) = trimmed.split_at(split_idx);
    let num: f64 = num_part.trim().parse().map_err(|_| {
        RustyRarError::InvalidInput(format!("invalid volume size number: '{trimmed}'"))
    })?;

    if !num.is_finite() || num <= 0.0 {
        return Err(RustyRarError::InvalidInput(format!(
            "volume size must be positive: '{trimmed}'"
        )));
    }

    let multiplier: f64 = match unit_part.trim().to_ascii_lowercase().as_str() {
        "" | "b" | "byte" | "bytes" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(RustyRarError::InvalidInput(format!(
                "unknown volume size unit '{other}' in '{trimmed}' (use B, KB, MB, or GB)"
            )));
        }
    };

    let bytes_f = num * multiplier;
    if bytes_f > u64::MAX as f64 {
        return Err(RustyRarError::InvalidInput(format!(
            "volume size is too large: '{trimmed}'"
        )));
    }
    let bytes = bytes_f.round() as u64;
    if bytes < MIN_VOLUME_SIZE {
        return Err(RustyRarError::InvalidInput(format!(
            "volume size must be at least {MIN_VOLUME_SIZE} bytes (4 KB), got {bytes} B"
        )));
    }
    Ok(bytes)
}

/// Format a byte count as a compact human-readable label (e.g. `"100 MB"`).
pub fn format_volume_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB && bytes % GB == 0 {
        format!("{} GB", bytes / GB)
    } else if bytes >= MB && bytes % MB == 0 {
        format!("{} MB", bytes / MB)
    } else if bytes >= KB && bytes % KB == 0 {
        format!("{} KB", bytes / KB)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Parse trailing numbered split suffix `.<digits>` (3 to 6 digits, value >= 1),
/// returning `(base_name, digit_width, part_number)`.
pub fn split_numbered_suffix(file_name: &str) -> Option<(&str, usize, u32)> {
    let (base, digits) = file_name.rsplit_once('.')?;
    if base.is_empty() || digits.len() < 3 || digits.len() > 6 {
        return None;
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    if num == 0 {
        return None;
    }
    Some((base, digits.len(), num))
}

/// Parse `<stem>.part<digits>.rar` (case-insensitive), returning
/// `(stem, part_literal, digit_width, part_number, rar_ext_literal)`.
pub fn split_rar_part_suffix(file_name: &str) -> Option<(&str, &str, usize, u32, &str)> {
    if file_name.len() < 11 {
        return None;
    }
    let rar_start = file_name.len() - 4;
    let rar_ext = file_name.get(rar_start..)?;
    if !rar_ext.eq_ignore_ascii_case(".rar") {
        return None;
    }
    let before_rar = &file_name[..rar_start];
    let dot_idx = before_rar.rfind('.')?;
    let after_dot = &before_rar[dot_idx..];
    if after_dot.len() < 6 {
        return None;
    }
    let part_tag = &after_dot[..5];
    if !part_tag.eq_ignore_ascii_case(".part") {
        return None;
    }
    let digits = &after_dot[5..];
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let stem = &before_rar[..dot_idx];
    if stem.is_empty() {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    if num == 0 {
        return None;
    }
    Some((stem, part_tag, digits.len(), num, rar_ext))
}

/// Parse legacy RAR continuation suffix `<stem>.r<2..=3 digits>` (e.g. `archive.r00`, `archive.r01`),
/// returning `(stem, r_char, digit_width, index_from_0)`.
pub fn split_legacy_rar_r_suffix(file_name: &str) -> Option<(&str, char, usize, u32)> {
    let (stem, ext) = file_name.rsplit_once('.')?;
    if stem.is_empty() || (ext.len() != 3 && ext.len() != 4) {
        return None;
    }
    let mut chars = ext.chars();
    let r_ch = chars.next()?;
    if r_ch != 'r' && r_ch != 'R' {
        return None;
    }
    let digits = chars.as_str();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    Some((stem, r_ch, digits.len(), num))
}

/// Strip a multi-volume suffix from a filename so format detection sees the underlying archive name:
/// - `"backup.7z.001"` -> `"backup.7z"`
/// - `"bundle.tar.gz.002"` -> `"bundle.tar.gz"`
/// - `"movie.part02.rar"` -> `"movie.rar"`
/// - `"movie.r00"` -> `"movie.rar"`
pub fn strip_volume_suffix(file_name: &str) -> String {
    if let Some((base, _, _)) = split_numbered_suffix(file_name) {
        return base.to_owned();
    }
    if let Some((stem, _, _, _, rar_ext)) = split_rar_part_suffix(file_name) {
        return format!("{stem}{rar_ext}");
    }
    if let Some((stem, _, _, _)) = split_legacy_rar_r_suffix(file_name) {
        return format!("{stem}.rar");
    }
    file_name.to_owned()
}

/// Normalize an output path before creating `.001, .002, ...` split volumes so passing
/// `backup.7z.001` does not produce `backup.7z.001.001`.
pub fn strip_split_output_suffix(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return path.to_path_buf();
    };
    if let Some((base, _, 1)) = split_numbered_suffix(name) {
        return match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(base),
            _ => PathBuf::from(base),
        };
    }
    path.to_path_buf()
}

fn find_sibling_case_insensitive(dir: &Path, wanted_name: &str) -> PathBuf {
    let direct = dir.join(wanted_name);
    if direct.is_file() {
        return direct;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.eq_ignore_ascii_case(wanted_name) && entry.path().is_file() {
                    return entry.path();
                }
            }
        }
    }
    direct
}

/// Resolve any path belonging to a single-file or multi-volume archive into its full ordered `VolumeSet`.
///
/// Works even when the user opens a middle volume (e.g. `.002`, `.part3.rar`, `.r01`), and reports
/// a clear error if the first volume or any intermediate volume in the sequence is missing.
pub fn resolve_volume_set(path: &Path) -> Result<VolumeSet, RustyRarError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

    // 1. Numbered byte-split volumes: `<base>.001`, `<base>.002`, ...
    if let Some((base, width, _clicked_num)) = split_numbered_suffix(file_name) {
        let first_name = format!("{base}.{:0width$}", 1, width = width);
        let first_volume = find_sibling_case_insensitive(parent, &first_name);
        if !first_volume.is_file() {
            if !path.exists() {
                return Err(RustyRarError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("archive not found: {}", path.display()),
                )));
            }
            return Err(RustyRarError::InvalidInput(format!(
                "missing first volume '{}' required to open split archive",
                first_volume.display()
            )));
        }

        let mut volumes = Vec::new();
        let mut total_size = 0u64;
        let mut n = 1u32;
        loop {
            let cand_name = format!("{base}.{:0width$}", n, width = width);
            let cand = find_sibling_case_insensitive(parent, &cand_name);
            if !cand.is_file() {
                break;
            }
            total_size = total_size.saturating_add(fs::metadata(&cand)?.len());
            volumes.push(cand);
            n += 1;
        }

        // Check for a gap if a higher-numbered sibling exists in the same folder.
        let last_num = volumes.len() as u32;
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(other_name) = entry.file_name().to_str() {
                    if let Some((other_base, _, other_num)) = split_numbered_suffix(other_name) {
                        if other_base.eq_ignore_ascii_case(base)
                            && other_num > last_num
                            && entry.path().is_file()
                        {
                            let missing = parent.join(format!(
                                "{base}.{:0width$}",
                                last_num + 1,
                                width = width
                            ));
                            return Err(RustyRarError::InvalidInput(format!(
                                "missing volume '{}' in multi-volume archive",
                                missing.display()
                            )));
                        }
                    }
                }
            }
        }

        return Ok(VolumeSet {
            kind: VolumeKind::NumberedSplit,
            first_volume,
            logical_archive_path: parent.join(base),
            volumes,
            total_size,
        });
    }

    // 2. Modern multi-part RAR: `<stem>.part1.rar`, `<stem>.part01.rar`, ...
    if let Some((stem, part_tag, width, _clicked_num, rar_ext)) = split_rar_part_suffix(file_name) {
        let first_name = format!("{stem}{part_tag}{:0width$}{rar_ext}", 1, width = width);
        let first_volume = find_sibling_case_insensitive(parent, &first_name);
        if !first_volume.is_file() {
            if !path.exists() {
                return Err(RustyRarError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("archive not found: {}", path.display()),
                )));
            }
            return Err(RustyRarError::InvalidInput(format!(
                "missing first RAR volume '{}'",
                first_volume.display()
            )));
        }

        let mut volumes = Vec::new();
        let mut total_size = 0u64;
        let mut n = 1u32;
        loop {
            let cand_name = format!("{stem}{part_tag}{:0width$}{rar_ext}", n, width = width);
            let cand = find_sibling_case_insensitive(parent, &cand_name);
            if !cand.is_file() {
                break;
            }
            total_size = total_size.saturating_add(fs::metadata(&cand)?.len());
            volumes.push(cand);
            n += 1;
        }

        let last_num = volumes.len() as u32;
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(other_name) = entry.file_name().to_str() {
                    if let Some((other_stem, _, _, other_num, _)) = split_rar_part_suffix(other_name)
                    {
                        if other_stem.eq_ignore_ascii_case(stem)
                            && other_num > last_num
                            && entry.path().is_file()
                        {
                            let missing = parent.join(format!(
                                "{stem}{part_tag}{:0width$}{rar_ext}",
                                last_num + 1,
                                width = width
                            ));
                            return Err(RustyRarError::InvalidInput(format!(
                                "missing RAR volume '{}' in multi-volume archive",
                                missing.display()
                            )));
                        }
                    }
                }
            }
        }

        return Ok(VolumeSet {
            kind: VolumeKind::RarMultipart,
            first_volume,
            logical_archive_path: parent.join(format!("{stem}{rar_ext}")),
            volumes,
            total_size,
        });
    }

    // 3. Legacy multi-part RAR: `<stem>.rar` + `<stem>.r00`, `<stem>.r01`, ...
    if let Some((stem, r_ch, width, _idx)) = split_legacy_rar_r_suffix(file_name) {
        let first_volume = find_sibling_case_insensitive(parent, &format!("{stem}.rar"));
        if !first_volume.is_file() {
            if !path.exists() {
                return Err(RustyRarError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("archive not found: {}", path.display()),
                )));
            }
            return Err(RustyRarError::InvalidInput(format!(
                "missing first RAR volume '{}'",
                first_volume.display()
            )));
        }
        return collect_legacy_rar_set(parent, stem, r_ch, width, first_volume);
    }

    if file_name.len() > 4 && file_name[file_name.len() - 4..].eq_ignore_ascii_case(".rar") {
        let stem = &file_name[..file_name.len() - 4];
        let r00 = find_sibling_case_insensitive(parent, &format!("{stem}.r00"));
        if path.is_file() && r00.is_file() {
            return collect_legacy_rar_set(parent, stem, 'r', 2, path.to_path_buf());
        }
    }

    // 4. Standard single-file archive.
    let meta = fs::metadata(path)?;
    Ok(VolumeSet {
        kind: VolumeKind::Single,
        first_volume: path.to_path_buf(),
        logical_archive_path: path.to_path_buf(),
        volumes: vec![path.to_path_buf()],
        total_size: meta.len(),
    })
}

fn collect_legacy_rar_set(
    parent: &Path,
    stem: &str,
    r_ch: char,
    width: usize,
    first_volume: PathBuf,
) -> Result<VolumeSet, RustyRarError> {
    let mut total_size = fs::metadata(&first_volume)?.len();
    let mut volumes = vec![first_volume.clone()];
    let mut idx = 0u32;
    loop {
        let cand_name = format!("{stem}.{r_ch}{:0width$}", idx, width = width);
        let cand = find_sibling_case_insensitive(parent, &cand_name);
        if !cand.is_file() {
            break;
        }
        total_size = total_size.saturating_add(fs::metadata(&cand)?.len());
        volumes.push(cand);
        idx += 1;
    }

    // `idx` is the next expected `.rNN` index (0 if `.r00` was missing).
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if let Some(other_name) = entry.file_name().to_str() {
                if let Some((other_stem, _, _, other_idx)) = split_legacy_rar_r_suffix(other_name) {
                    if other_stem.eq_ignore_ascii_case(stem)
                        && other_idx >= idx
                        && entry.path().is_file()
                    {
                        let missing =
                            parent.join(format!("{stem}.{r_ch}{:0width$}", idx, width = width));
                        return Err(RustyRarError::InvalidInput(format!(
                            "missing RAR volume '{}' in multi-volume archive",
                            missing.display()
                        )));
                    }
                }
            }
        }
    }

    Ok(VolumeSet {
        kind: VolumeKind::RarMultipart,
        logical_archive_path: first_volume.clone(),
        first_volume,
        volumes,
        total_size,
    })
}

#[derive(Debug, Clone)]
struct VolumeSegment {
    path: PathBuf,
    start_offset: u64,
    len: u64,
}

/// Virtual contiguous `Read + Seek` view across one or more split volume files.
/// Keeps at most one OS file handle open at a time.
pub struct MultiVolumeReader {
    segments: Vec<VolumeSegment>,
    total_len: u64,
    pos: u64,
    open_idx: Option<usize>,
    open_file: Option<File>,
    open_file_pos: u64,
}

impl MultiVolumeReader {
    pub fn open(set: &VolumeSet) -> Result<Self, RustyRarError> {
        Self::from_paths(&set.volumes)
    }

    pub fn from_paths(paths: &[PathBuf]) -> Result<Self, RustyRarError> {
        if paths.is_empty() {
            return Err(RustyRarError::InvalidInput(
                "multi-volume reader requires at least one volume path".to_owned(),
            ));
        }
        let mut segments = Vec::with_capacity(paths.len());
        let mut offset = 0u64;
        for p in paths {
            let len = fs::metadata(p)?.len();
            segments.push(VolumeSegment {
                path: p.clone(),
                start_offset: offset,
                len,
            });
            offset = offset.saturating_add(len);
        }
        Ok(Self {
            segments,
            total_len: offset,
            pos: 0,
            open_idx: None,
            open_file: None,
            open_file_pos: 0,
        })
    }

    pub fn total_len(&self) -> u64 {
        self.total_len
    }
}

impl Read for MultiVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }

        // Advance through any 0-byte volume segments if present.
        let mut seg_idx = self
            .segments
            .partition_point(|seg| seg.start_offset.saturating_add(seg.len) <= self.pos);
        while seg_idx < self.segments.len() && self.segments[seg_idx].len == 0 {
            seg_idx += 1;
        }
        if seg_idx >= self.segments.len() {
            return Ok(0);
        }

        let seg_start = self.segments[seg_idx].start_offset;
        let seg_len = self.segments[seg_idx].len;
        let local_pos = self.pos - seg_start;
        let rem = seg_len - local_pos;

        if self.open_idx != Some(seg_idx) {
            let mut f = File::open(&self.segments[seg_idx].path)?;
            if local_pos > 0 {
                f.seek(SeekFrom::Start(local_pos))?;
            }
            self.open_file = Some(f);
            self.open_idx = Some(seg_idx);
            self.open_file_pos = local_pos;
        } else if self.open_file_pos != local_pos {
            if let Some(f) = self.open_file.as_mut() {
                f.seek(SeekFrom::Start(local_pos))?;
                self.open_file_pos = local_pos;
            }
        }

        let max_read = (buf.len() as u64).min(rem) as usize;
        let file = self.open_file.as_mut().expect("open segment file");
        let n = file.read(&mut buf[..max_read])?;
        self.pos += n as u64;
        self.open_file_pos += n as u64;
        Ok(n)
    }
}

impl Seek for MultiVolumeReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::End(delta) => self.total_len as i128 + delta as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of multi-volume stream",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// Seekable multi-volume writer that splits a byte stream into fixed-size `.001`, `.002`, ... files.
///
/// Supports backward seeking (required by `SevenZWriter` signature headers and `ZipWriter` headers)
/// and automatically removes partial volume files on `Drop` if an operation fails or is cancelled
/// before `commit()` is called.
pub struct MultiVolumeWriter {
    base_path: PathBuf,
    volume_size: u64,
    parts: Vec<PathBuf>,
    pos: u64,
    total_len: u64,
    open_idx: Option<usize>,
    open_file: Option<File>,
    open_file_pos: u64,
    committed: bool,
}

impl MultiVolumeWriter {
    pub fn new(output_path: &Path, volume_size: u64) -> Result<Self, RustyRarError> {
        if volume_size < MIN_VOLUME_SIZE {
            return Err(RustyRarError::InvalidInput(format!(
                "volume size must be at least {MIN_VOLUME_SIZE} bytes (4 KB), got {volume_size} B"
            )));
        }
        let base_path = strip_split_output_suffix(output_path);
        if let Some(parent) = base_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        // Remove any pre-existing `.001`, `.002`, ... parts for this archive base name so
        // overwriting an older split archive with fewer parts leaves no stale trailing volumes.
        let mut old_idx = 1u32;
        loop {
            let old_part = Self::format_part_path(&base_path, old_idx);
            if old_part.is_file() {
                let _ = fs::remove_file(&old_part);
                old_idx += 1;
            } else {
                break;
            }
        }

        let mut writer = Self {
            base_path,
            volume_size,
            parts: Vec::new(),
            pos: 0,
            total_len: 0,
            open_idx: None,
            open_file: None,
            open_file_pos: 0,
            committed: false,
        };
        writer.ensure_part(0)?;
        Ok(writer)
    }

    fn format_part_path(base_path: &Path, part_number_1_based: u32) -> PathBuf {
        let mut os = base_path.as_os_str().to_os_string();
        os.push(format!(".{part_number_1_based:03}"));
        PathBuf::from(os)
    }

    fn ensure_part(&mut self, vol_idx: usize) -> io::Result<()> {
        while self.parts.len() <= vol_idx {
            let part_num = (self.parts.len() + 1) as u32;
            let part_path = Self::format_part_path(&self.base_path, part_num);
            let _ = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part_path)?;
            self.parts.push(part_path);
        }
        Ok(())
    }

    fn open_part_at(&mut self, vol_idx: usize, offset_in_vol: u64) -> io::Result<&mut File> {
        self.ensure_part(vol_idx)?;
        if self.open_idx != Some(vol_idx) {
            if let Some(mut prev) = self.open_file.take() {
                prev.flush()?;
            }
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.parts[vol_idx])?;
            if offset_in_vol > 0 {
                f.seek(SeekFrom::Start(offset_in_vol))?;
            }
            self.open_file = Some(f);
            self.open_idx = Some(vol_idx);
            self.open_file_pos = offset_in_vol;
        } else if self.open_file_pos != offset_in_vol {
            if let Some(f) = self.open_file.as_mut() {
                f.seek(SeekFrom::Start(offset_in_vol))?;
                self.open_file_pos = offset_in_vol;
            }
        }
        Ok(self.open_file.as_mut().expect("open part handle"))
    }

    fn write_raw_at_cursor(&mut self, buf: &[u8]) -> io::Result<usize> {
        let vol_idx = (self.pos / self.volume_size) as usize;
        let offset_in_vol = self.pos % self.volume_size;
        let space_in_vol = self.volume_size - offset_in_vol;
        let to_write = (buf.len() as u64).min(space_in_vol) as usize;

        let file = self.open_part_at(vol_idx, offset_in_vol)?;
        let n = file.write(&buf[..to_write])?;
        self.pos += n as u64;
        self.open_file_pos += n as u64;
        if self.pos > self.total_len {
            self.total_len = self.pos;
        }
        Ok(n)
    }

    /// Finalize all written volume files and prevent rollback deletion on drop.
    pub fn commit(mut self) -> Result<Vec<PathBuf>, RustyRarError> {
        if let Some(mut f) = self.open_file.take() {
            f.flush()?;
        }
        self.open_idx = None;
        self.committed = true;
        Ok(std::mem::take(&mut self.parts))
    }
}

impl Write for MultiVolumeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        // If a caller sought past `total_len` (for example `SevenZWriter::new` seeking to byte 32
        // before writing compressed data), zero-fill the gap so earlier segments have exact sizes.
        if self.pos > self.total_len {
            let target_pos = self.pos;
            self.pos = self.total_len;
            let zeros = [0u8; 4096];
            while self.pos < target_pos {
                let rem = (target_pos - self.pos).min(zeros.len() as u64) as usize;
                let n = self.write_raw_at_cursor(&zeros[..rem])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to zero-fill multi-volume gap",
                    ));
                }
            }
        }

        self.write_raw_at_cursor(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.open_file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

impl Seek for MultiVolumeWriter {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::End(delta) => self.total_len as i128 + delta as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of multi-volume writer",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

impl Drop for MultiVolumeWriter {
    fn drop(&mut self) {
        let _ = self.open_file.take();
        if !self.committed {
            for part in &self.parts {
                let _ = fs::remove_file(part);
            }
        }
    }
}

/// Unified buffered output sink supporting both single-file and multi-volume archive creation.
pub enum ArchiveSink {
    Single {
        path: PathBuf,
        writer: BufWriter<File>,
    },
    Split {
        writer: BufWriter<MultiVolumeWriter>,
    },
}

impl ArchiveSink {
    pub fn create(output_path: &Path, volume_size: Option<u64>) -> Result<Self, RustyRarError> {
        match volume_size {
            Some(vol_bytes) => {
                let mv = MultiVolumeWriter::new(output_path, vol_bytes)?;
                Ok(Self::Split {
                    writer: BufWriter::with_capacity(1024 * 1024, mv),
                })
            }
            None => {
                if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent)?;
                }
                let file = File::create(output_path)?;
                Ok(Self::Single {
                    path: output_path.to_path_buf(),
                    writer: BufWriter::with_capacity(1024 * 1024, file),
                })
            }
        }
    }

    /// Flush buffers, commit volume files, and return `(primary_output_path, volume_count)`.
    pub fn commit(self) -> Result<(PathBuf, usize), RustyRarError> {
        match self {
            Self::Single { path, mut writer } => {
                writer.flush()?;
                Ok((path, 1))
            }
            Self::Split { writer } => {
                let mv = writer
                    .into_inner()
                    .map_err(|e| RustyRarError::Io(e.into_error()))?;
                let parts = mv.commit()?;
                let first = parts
                    .first()
                    .cloned()
                    .ok_or_else(|| RustyRarError::Other("no split volume created".to_owned()))?;
                Ok((first, parts.len()))
            }
        }
    }
}

impl Write for ArchiveSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Single { writer, .. } => writer.write(buf),
            Self::Split { writer } => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Single { writer, .. } => writer.flush(),
            Self::Split { writer } => writer.flush(),
        }
    }
}

impl Seek for ArchiveSink {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Single { writer, .. } => writer.seek(pos),
            Self::Split { writer } => writer.seek(pos),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_human_volume_sizes() {
        assert_eq!(parse_volume_size("4096").unwrap(), 4096);
        assert_eq!(parse_volume_size("64K").unwrap(), 64 * 1024);
        assert_eq!(parse_volume_size("10 MB").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_volume_size("1.5G").unwrap(), 1_610_612_736);
        assert!(parse_volume_size("0").is_err());
        assert!(parse_volume_size("100B").is_err());
        assert!(parse_volume_size("abc").is_err());
    }

    #[test]
    fn strips_volume_suffixes_accurately() {
        assert_eq!(strip_volume_suffix("backup.7z.001"), "backup.7z");
        assert_eq!(strip_volume_suffix("bundle.tar.gz.012"), "bundle.tar.gz");
        assert_eq!(strip_volume_suffix("movie.part1.rar"), "movie.rar");
        assert_eq!(strip_volume_suffix("movie.PART03.RAR"), "movie.RAR");
        assert_eq!(strip_volume_suffix("legacy.r00"), "legacy.rar");
        assert_eq!(strip_volume_suffix("normal.zip"), "normal.zip");
    }

    #[test]
    fn multi_volume_writer_and_reader_roundtrip_with_back_seek() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("test.bin");
        let payload: Vec<u8> = (0..(25 * 1024)).map(|i| (i % 251) as u8).collect();

        let mut writer = MultiVolumeWriter::new(&base, 8 * 1024).unwrap();
        // Leave a 32-byte header hole at offset 0 (simulating 7z signature header).
        writer.seek(SeekFrom::Start(32)).unwrap();
        writer.write_all(&payload).unwrap();
        // Seek back to offset 0 across volume boundaries to patch header.
        writer.seek(SeekFrom::Start(0)).unwrap();
        writer.write_all(&[0xAA; 32]).unwrap();
        let parts = writer.commit().unwrap();
        assert_eq!(parts.len(), 4);
        assert!(parts[0].ends_with("test.bin.001"));
        assert!(parts[3].ends_with("test.bin.004"));

        // Opening via volume .003 resolves the full 4-volume set starting at .001.
        let resolved = resolve_volume_set(&parts[2]).unwrap();
        assert_eq!(resolved.kind, VolumeKind::NumberedSplit);
        assert_eq!(resolved.volume_count(), 4);
        assert_eq!(resolved.total_size, 32 + payload.len() as u64);

        let mut reader = MultiVolumeReader::open(&resolved).unwrap();
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(&all[..32], &[0xAA; 32]);
        assert_eq!(&all[32..], &payload[..]);

        // Verify random backward seek across volumes.
        reader.seek(SeekFrom::End(-100)).unwrap();
        let mut tail = [0u8; 100];
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(&tail[..], &payload[payload.len() - 100..]);
    }

    #[test]
    fn detects_missing_intermediate_volume() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("split.zip.001"), b"part1").unwrap();
        fs::write(dir.path().join("split.zip.003"), b"part3").unwrap();
        let err = resolve_volume_set(&dir.path().join("split.zip.001")).unwrap_err();
        assert!(err.to_string().contains("split.zip.002"));
    }

    #[test]
    fn uncommitted_writer_cleans_up_parts_on_drop() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("aborted.zip");
        {
            let mut writer = MultiVolumeWriter::new(&base, 4096).unwrap();
            writer.write_all(&vec![1u8; 10_000]).unwrap();
            assert!(dir.path().join("aborted.zip.001").exists());
            assert!(dir.path().join("aborted.zip.002").exists());
            // Dropped without commit()
        }
        assert!(!dir.path().join("aborted.zip.001").exists());
        assert!(!dir.path().join("aborted.zip.002").exists());
    }
}
