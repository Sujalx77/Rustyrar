//! Paths of more than 260 characters, which is the limit of many Windows functions.

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    NameEncoding, ProgressTracker, RustyRarError, add_entries_to_archive, create_archive, extract_archive,
};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const FORMATS: [ArchiveFormat; 4] =
    [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::Tar, ArchiveFormat::TarGz];

/// More than 260 characters below `folder`, with letters that take more than one byte.
fn deep(folder: &Path) -> PathBuf {
    let path = (0..6).fold(folder.to_path_buf(), |path, i| {
        path.join(format!("{}{i}", "長い資料夾 folder ".repeat(4)))
    });
    assert!(path.to_str().unwrap().chars().count() - folder.to_str().unwrap().chars().count() > 260);
    path
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn create(
    input: &Path,
    output: &Path,
    format: ArchiveFormat,
    volume_size: Option<u64>,
    overwrite: bool,
) -> Result<PathBuf, RustyRarError> {
    let opts = CreateOptions {
        inputs: vec![input.to_path_buf()],
        output_path: output.to_path_buf(),
        format,
        level: CompressionLevel::Store,
        volume_size,
        overwrite,
        ..Default::default()
    };
    create_archive(&opts, &ProgressTracker::noop("t"), &CancelToken::new()).map(|s| s.output_path)
}

fn extract(archive: &Path, dest: &Path, overwrite: bool) -> Result<(), RustyRarError> {
    let opts = ExtractOptions {
        archive_path: archive.to_path_buf(),
        target: ExtractTarget::Custom(dest.to_path_buf()),
        password: None,
        selected_entries: Vec::new(),
        overwrite,
        name_encoding: NameEncoding::Auto,
    };
    extract_archive(&opts, 0, &ProgressTracker::noop("t"), &CancelToken::new()).map(drop)
}

/// The names in a folder, without those below it.
fn names(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).unwrap();
    let mut names: Vec<String> =
        entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[test]
fn a_long_name_in_an_archive_is_extracted() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        let file = deep(&tmp.path().join("src")).join("f.txt");
        write(&file, "content");
        let archive = tmp.path().join(format!("a.{}", format.extension()));
        create(&tmp.path().join("src"), &archive, format, None, true).unwrap();

        let dest = tmp.path().join("out");
        extract(&archive, &dest, false).unwrap();
        let folder = deep(&dest.join("src"));
        assert_eq!(fs::read_to_string(folder.join("f.txt")).unwrap(), "content", "{format:?}");

        // Something is there now.
        write(&folder.join("f.txt"), "older");
        assert!(matches!(extract(&archive, &dest, false), Err(RustyRarError::AlreadyExists(_))));
        assert_eq!(fs::read_to_string(folder.join("f.txt")).unwrap(), "older");
        extract(&archive, &dest, true).unwrap();
        assert_eq!(fs::read_to_string(folder.join("f.txt")).unwrap(), "content");
        assert_eq!(names(&folder), ["f.txt"]);
    }
}

/// The limit for a folder is lower than that for a file, and a temporary file has a name of its own.
#[test]
fn every_length_around_the_limit_works() {
    let tmp = TempDir::new().unwrap();
    write(&tmp.path().join("f"), "content");
    let archive = tmp.path().join("a.zip");
    create(&tmp.path().join("f"), &archive, ArchiveFormat::Zip, None, true).unwrap();

    let base = tmp.path().to_str().unwrap().chars().count() + 1;
    for length in 190..270 {
        let dest = tmp.path().join("d".repeat(length - base));
        extract(&archive, &dest, false).unwrap_or_else(|e| panic!("{length}: {e}"));
        extract(&archive, &dest, true).unwrap_or_else(|e| panic!("{length}: {e}"));
        assert_eq!(names(&dest), ["f"], "{length}");
    }
}

#[test]
fn an_archive_is_created_in_a_long_folder() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("one.txt"), "one");
        write(&tmp.path().join("two.txt"), "two");
        let folder = deep(tmp.path());
        let name = format!("a.{}", format.extension());
        let archive = folder.join(&name);

        create(&tmp.path().join("one.txt"), &archive, format, None, false).unwrap();
        let again = create(&tmp.path().join("one.txt"), &archive, format, None, false);
        assert!(matches!(again, Err(RustyRarError::AlreadyExists(_))), "{again:?}");
        create(&tmp.path().join("one.txt"), &archive, format, None, true).unwrap();
        let mut expected = vec!["one.txt"];
        // Nothing can be added to the others.
        if matches!(format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
            let (progress, cancel) = (ProgressTracker::noop("t"), CancelToken::new());
            let input = [tmp.path().join("two.txt")];
            add_entries_to_archive(&archive, &input, CompressionLevel::Store, &progress, &cancel)
                .unwrap();
            expected.push("two.txt");
        }
        assert_eq!(names(&folder), [name]);

        let dest = tmp.path().join("out");
        extract(&archive, &dest, false).unwrap();
        assert_eq!(names(&dest), expected, "{format:?}");
    }
}

#[test]
fn a_split_archive_is_replaced_in_a_long_folder() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("f.txt");
    write(&input, &"x".repeat(200_000));
    let folder = deep(tmp.path());
    let archive = folder.join("a.zip");

    create(&input, &archive, ArchiveFormat::Zip, Some(65_536), true).unwrap();
    let volumes = names(&folder);
    assert!(volumes.len() > 2, "{volumes:?}");
    let first = create(&input, &archive, ArchiveFormat::Zip, Some(65_536), true).unwrap();
    assert_eq!(names(&folder), volumes);

    let dest = tmp.path().join("out");
    extract(&first, &dest, false).unwrap();
    assert_eq!(fs::metadata(dest.join("f.txt")).unwrap().len(), 200_000);
}
