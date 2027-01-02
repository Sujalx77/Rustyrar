use serde::{Deserialize, Deserializer, Serialize};
use std::path::PathBuf;

/// Supported archive and single-stream compression formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Tar,
    TarGz,
    TarZst,
    Gz,
    Zst,
}

impl ArchiveFormat {
    /// Human-readable short label for UI and CLI output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7Z",
            Self::Rar => "RAR",
            Self::Tar => "TAR",
            Self::TarGz => "TAR.GZ",
            Self::TarZst => "TAR.ZST",
            Self::Gz => "GZ",
            Self::Zst => "ZST",
        }
    }

    /// Standard file extension without leading dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Rar => "rar",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::Gz => "gz",
            Self::Zst => "zst",
        }
    }

    /// Whether this format supports creating new archives in RustyRAR.
    pub fn supports_create(self) -> bool {
        matches!(
            self,
            Self::Zip | Self::SevenZ | Self::Tar | Self::TarGz | Self::TarZst | Self::Zst | Self::Gz
        )
    }

    /// Whether this format supports AES-256 password encryption on creation.
    pub fn supports_encryption(self) -> bool {
        matches!(self, Self::Zip | Self::SevenZ)
    }
}

/// User-selectable compression levels across supported encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompressionLevel {
    Store,
    Fast,
    #[default]
    Normal,
    Maximum,
    /// The smallest 7Z archive, slower and with more memory. For other formats like `Maximum`.
    Ultra,
}

impl CompressionLevel {
    /// Map level to deflate/gzip numeric level (0..=9).
    pub fn gzip_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 6,
            Self::Maximum | Self::Ultra => 9,
        }
    }

    /// Map level to zip deflate numeric level (0..=9).
    pub fn zip_level(self) -> i64 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 6,
            Self::Maximum | Self::Ultra => 9,
        }
    }

    /// Map level to Zstandard compression level.
    pub fn zstd_level(self) -> i32 {
        match self {
            Self::Store => 1,
            Self::Fast => 3,
            Self::Normal => 7,
            Self::Maximum | Self::Ultra => 19,
        }
    }

    /// Map level to LZMA2 preset level (0..=9) for 7z. `Store` does not use LZMA2.
    pub fn sevenz_level(self) -> u32 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Normal => 5,
            Self::Maximum | Self::Ultra => 9,
        }
    }
}

/// Extraction target mode matching WinRAR / Explorer ergonomics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "path", rename_all = "snake_case")]
pub enum ExtractTarget {
    /// Extract directly into the archive's parent directory.
    Here,
    /// Extract into a subfolder named after the archive stem.
    ToFolder,
    /// Extract into a caller-specified directory.
    Custom(PathBuf),
}

/// What an entry is, if it is a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// Leads to a path. A junction of Windows is one too.
    Symbolic,
    /// A second name for another entry.
    Hard,
}

/// Encoding of ZIP entry names that are not marked as UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NameEncoding {
    /// Detected from the names.
    #[default]
    Auto,
    Utf8,
    /// Big5 with the Hong Kong characters (HKSCS).
    Big5,
    /// Big5 with the characters of Unicode-At-On (Unicode 補完計畫), which many computers in Taiwan
    /// used for Japanese and Simplified Chinese names. It gives other characters to codes that
    /// HKSCS uses too, so the bytes do not tell which of the two is right.
    Big5Uao,
    Gbk,
    ShiftJis,
    EucKr,
    Cp866,
    Cp437,
}

impl NameEncoding {
    pub const ALL: [NameEncoding; 9] = [
        Self::Auto,
        Self::Utf8,
        Self::Big5,
        Self::Big5Uao,
        Self::Gbk,
        Self::ShiftJis,
        Self::EucKr,
        Self::Cp866,
        Self::Cp437,
    ];

    /// Short name for menus and messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic",
            Self::Utf8 => "UTF-8",
            Self::Big5 => "Big5",
            Self::Big5Uao => "Big5-UAO",
            Self::Gbk => "GBK",
            Self::ShiftJis => "Shift_JIS",
            Self::EucKr => "EUC-KR",
            Self::Cp866 => "CP866",
            Self::Cp437 => "CP437",
        }
    }
}

/// Single entry inside an archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    /// Normalized forward-slash path inside the archive (e.g. "src/main.rs").
    pub path: String,
    /// File or folder display name (last path segment).
    pub name: String,
    /// Parent directory inside the archive (empty string for root).
    pub parent: String,
    pub is_dir: bool,
    pub size: u64,
    /// Whether `size` is not the real size, as the archive does not tell it. Then it means nothing:
    /// it is 0, the size of the archive, or what the archive has in its place.
    #[serde(default)]
    pub size_unknown: bool,
    pub compressed_size: Option<u64>,
    /// Savings ratio percentage (0.0..=100.0) when both sizes are known.
    pub ratio: Option<f64>,
    /// ISO-8601 UTC timestamp if present in archive metadata.
    pub modified: Option<String>,
    pub encrypted: bool,
    pub method: Option<String>,
    pub crc32: Option<u32>,
    /// `None` for everything that is not extracted as a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_kind: Option<LinkKind>,
    /// Where a link leads, exactly as the archive says. It can lead anywhere, so it is only a text to
    /// show. `None` if it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

fn default_volume_count() -> usize {
    1
}

/// Archive summary returned when opening/listing an archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveListing {
    pub archive_path: PathBuf,
    pub format: ArchiveFormat,
    pub format_label: String,
    pub archive_size: u64,
    #[serde(default = "default_volume_count")]
    pub volume_count: usize,
    /// The sum of all sizes, also of those that are not the real ones.
    pub total_uncompressed: u64,
    /// Whether the size of any entry is unknown.
    #[serde(default)]
    pub sizes_incomplete: bool,
    pub total_compressed: u64,
    pub entry_count: usize,
    pub folder_count: usize,
    pub has_encrypted_entries: bool,
    /// How the names without a UTF-8 mark were read. `None` when there are no such names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_encoding: Option<NameEncoding>,
    pub entries: Vec<ArchiveEntry>,
    /// The paths of entries that are not in `entries`, because they lead outside of the destination.
    /// Extracting the archive is refused because of them. They are as the archive has them, but only
    /// the first 1,000, and one of more than 1,024 bytes has "…" instead of its middle.
    #[serde(default)]
    pub unsafe_entries: Vec<String>,
    /// How many of those there are in all.
    #[serde(default)]
    pub unsafe_entry_count: usize,
    /// How much the archive says that it unpacks to, if that could not be confirmed. Only for
    /// `zip_bomb_ratio`.
    #[serde(skip)]
    pub size_hint: Option<u64>,
}

/// Options for creating a new archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateOptions {
    pub inputs: Vec<PathBuf>,
    pub output_path: PathBuf,
    pub format: ArchiveFormat,
    pub level: CompressionLevel,
    pub password: Option<String>,
    /// Number of worker threads (0 = automatic via rayon/num_cpus).
    pub threads: usize,
    /// Optional max size in bytes per split volume (`.001`, `.002`, ...). `None` creates a single file.
    #[serde(default)]
    pub volume_size: Option<u64>,
    /// Only for 7Z, other formats ignore it. `None` uses the settings of the level.
    #[serde(default)]
    pub advanced: Option<SevenZAdvanced>,
    /// Whether to replace an archive that is there. Without it, a taken name is the error
    /// `AlreadyExists`, whether it was taken before or is by the time the archive is ready.
    #[serde(default = "yes", deserialize_with = "yes_if_null")]
    pub overwrite: bool,
}

fn yes() -> bool {
    true
}

fn yes_if_null<'de, D: Deserializer<'de>>(value: D) -> Result<bool, D::Error> {
    Ok(Option::deserialize(value)?.unwrap_or(true))
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            output_path: PathBuf::new(),
            format: ArchiveFormat::Zip,
            level: CompressionLevel::default(),
            password: None,
            threads: 0,
            volume_size: None,
            advanced: None,
            overwrite: true,
        }
    }
}

/// Settings for a 7Z archive. `sevenz_defaults` gives those of a level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SevenZAdvanced {
    /// In bytes, from 64 KiB to 768 MiB. It is made smaller if the files are smaller together, if
    /// the encoder would need more than half of the memory, or to the next size that the format
    /// knows. `Store` ignores it.
    pub dictionary_size: u32,
    /// From 8 to 273. `Store` ignores it.
    pub word_size: u32,
    /// The most bytes that are compressed together. With 0, every file is compressed on its own.
    pub solid_block_size: u64,
    /// Whether a password also hides the names.
    pub encrypt_names: bool,
}

/// Options for extracting an archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractOptions {
    pub archive_path: PathBuf,
    pub target: ExtractTarget,
    pub password: Option<String>,
    /// Optional subset of normalized archive entry paths; empty means extract all.
    pub selected_entries: Vec<String>,
    pub overwrite: bool,
    /// Must be the one the archive was listed with, or the selected entries are not found.
    #[serde(default)]
    pub name_encoding: NameEncoding,
}

/// What to do with an entry whose target already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictChoice {
    Replace,
    /// Keep the old file and number the new one: "name 2.ext".
    KeepBoth,
    Skip,
}

/// An entry that was skipped or altered, when it was extracted or packed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedEntry {
    pub path: String,
    pub reason: String,
}

/// A file that could not be put back when an extraction ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftFile {
    /// Where it was before.
    pub path: PathBuf,
    /// Where it is now, beside that: with a number, or with a hidden name. Without it, no file of the
    /// user is meant, but an empty one of this extraction that may be left at `path`.
    pub now: Option<PathBuf>,
    pub reason: String,
}

impl std::fmt::Display for LeftFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (path, reason) = (self.path.display(), &self.reason);
        match &self.now {
            Some(now) => write!(f, "the old '{path}' is now '{}': {reason}", now.display()),
            None => write!(f, "an empty file '{path}' may be left: {reason}"),
        }
    }
}

/// Result summary after an extraction or creation operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationSummary {
    pub output_path: PathBuf,
    pub format: ArchiveFormat,
    pub files_processed: u64,
    pub bytes_processed: u64,
    pub elapsed_ms: u64,
    pub average_speed_mb_s: f64,
    #[serde(default = "default_volume_count")]
    pub volume_count: usize,
    /// Entries that were skipped or altered.
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
    /// Extracted files that could not get the "downloaded from the internet" mark of the archive.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unmarked_files: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Result of extracting one entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractedEntry {
    /// Where the entry is, also if it had to be renamed.
    pub path: PathBuf,
    /// What was skipped or altered in it, and notes about the whole archive.
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
}

/// Result of archive integrity testing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestSummary {
    pub archive_path: PathBuf,
    pub format: ArchiveFormat,
    pub files_tested: u64,
    pub bytes_verified: u64,
    pub elapsed_ms: u64,
    pub ok: bool,
    /// What was not looked at, or is unusual, though nothing is damaged. The path is the name of the
    /// archive. An extraction reports the same.
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
}

/// In-app preview payload for a single archive entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewContent {
    Text {
        text: String,
        language: String,
        truncated: bool,
        total_size: u64,
    },
    Image {
        mime: String,
        base64_data: String,
        size: u64,
    },
    Binary {
        size: u64,
        hex_head: String,
        message: String,
    },
}
