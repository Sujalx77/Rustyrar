pub mod detect;
mod download_mark;
pub mod extract_out;
pub mod formats;
mod long_path;
pub mod model;
pub mod ops;
pub mod preview;
pub mod progress;
pub mod security;
pub mod volume;

use thiserror::Error;

pub use detect::{archive_folder_stem, detect_by_extension, detect_format};
pub use extract_out::{ConflictHandler, EntryMeta, Extractor, OutFile, ReplaceCheck};
pub use formats::sevenz_plan::sevenz_defaults;
pub use model::{
    ArchiveEntry, ArchiveFormat, ArchiveListing, CompressionLevel, ConflictChoice,
    CreateOptions, ExtractOptions, ExtractTarget, ExtractedEntry, LeftFile, LinkKind, NameEncoding,
    OperationSummary, PreviewContent, SevenZAdvanced, SkippedEntry, TestSummary,
};
pub use ops::{
    add_entries_to_archive, create_archive, extract_archive, extract_archive_checked,
    extract_archive_with, extract_entry_to, list_archive, list_archive_cancellable,
    list_archive_with, preview_entry, preview_entry_with, resolve_extract_destination,
    save_with_utf8_names, test_archive, zip_bomb_ratio,
};
pub use progress::{CancelToken, MIN_EVENT_GAP, ProgressEvent, ProgressPhase, ProgressTracker};
pub use security::{has_hidden_direction, normalize_archive_entry_path, visible_name};
pub use volume::{
    MIN_VOLUME_SIZE, MultiVolumeReader, MultiVolumeWriter, VolumeKind, VolumeSet,
    format_volume_size, parse_size, parse_volume_size, resolve_volume_set,
    strip_split_output_suffix, strip_volume_suffix,
};

/// The name of every thread that this crate starts.
pub const THREAD_NAME: &str = "rustyrar";

#[derive(Debug, Error)]
pub enum RustyRarError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("7z archive error: {0}")]
    SevenZ(String),

    #[error("RAR archive error: {0}")]
    Rar(String),

    /// The content of the archive is broken. The text names the format.
    #[error("{0}")]
    Damaged(String),

    #[error("unsupported archive format: {0}")]
    UnsupportedFormat(String),

    #[error("unsafe path blocked (Zip-Slip protection) for entry '{entry}': {reason}")]
    UnsafePath { entry: String, reason: String },

    #[error("password required to open or extract this archive")]
    PasswordRequired,

    #[error("incorrect password for encrypted archive")]
    InvalidPassword,

    #[error("entry not found inside archive: {0}")]
    EntryNotFound(String),

    #[error("destination file already exists: {0}")]
    AlreadyExists(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("operation cancelled by user")]
    Cancelled,

    #[error("{0}")]
    Other(String),

    /// The extraction ended with `error`, and some files are not where they were before.
    #[error("{error} ({})", left_files_text(files))]
    FilesLeft { error: Box<RustyRarError>, files: Vec<LeftFile> },
}

fn left_files_text(files: &[LeftFile]) -> String {
    const NAMED: usize = 20;
    let mut texts: Vec<String> = files.iter().take(NAMED).map(ToString::to_string).collect();
    if files.len() > NAMED {
        texts.push(format!("and {} more files", files.len() - NAMED));
    }
    texts.join("; ")
}
