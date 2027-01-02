//! Archive names that are not ASCII. Positions in them are counted in bytes, and a wrong one is
//! inside of a character.

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    ProgressTracker, archive_folder_stem, create_archive, detect_by_extension, extract_archive,
    format_volume_size, list_archive, parse_size, resolve_extract_destination, resolve_volume_set,
    strip_split_output_suffix, strip_volume_suffix, test_archive, volume,
};
use std::fs;
use std::path::{Component, Path, PathBuf};
use tempfile::TempDir;

const NAMES: [&str; 7] = [
    "ä",
    "a\u{308}",
    "家",
    "é.rar",
    "🎉",
    ".rar\u{200D}.rar",
    ".001İPartiso.rar",
];

const FORMATS: [ArchiveFormat; 7] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
    ArchiveFormat::TarGz,
    ArchiveFormat::TarZst,
    ArchiveFormat::Gz,
    ArchiveFormat::Zst,
];

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
}

#[test]
fn every_format_works_with_every_name() {
    let tmp = TempDir::new().unwrap();
    let mut random = Random(1);
    let data: Vec<u8> = (0..10_000).map(|_| random.below(256) as u8).collect();
    let input = tmp.path().join("input.bin");
    fs::write(&input, &data).unwrap();
    let (tracker, cancel) = (ProgressTracker::noop("x"), CancelToken::new());
    for (i, name) in NAMES.iter().enumerate() {
        for format in FORMATS {
            for volume_size in [None, Some(4096)] {
                let what = format!("{name} {format:?} {volume_size:?}");
                let dir = tmp
                    .path()
                    .join(format!("{i}-{format:?}-{volume_size:?}"))
                    .join(name);
                fs::create_dir_all(&dir).unwrap();
                let opts = CreateOptions {
                    inputs: vec![input.clone()],
                    output_path: dir.join(format!("{name}.{}", format.extension())),
                    format,
                    level: CompressionLevel::Fast,
                    volume_size,
                    threads: 1,
                    ..CreateOptions::default()
                };
                let made = create_archive(&opts, &tracker, &cancel).unwrap();
                assert_eq!(
                    made.volume_count,
                    if volume_size.is_some() { 3 } else { 1 },
                    "{what}"
                );
                let archive = made.output_path;
                let listing = list_archive(&archive, None).unwrap();
                assert_eq!((listing.format, listing.entry_count), (format, 1), "{what}");
                test_archive(&archive, None, &tracker, &cancel).unwrap();
                let opts = ExtractOptions {
                    archive_path: archive,
                    target: ExtractTarget::ToFolder,
                    password: None,
                    selected_entries: Vec::new(),
                    overwrite: false,
                    name_encoding: Default::default(),
                };
                extract_archive(&opts, 1, &tracker, &cancel).unwrap();
                let out: Vec<PathBuf> = fs::read_dir(dir.join(name))
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                assert_eq!(out.len(), 1, "{what}");
                assert_eq!(fs::read(&out[0]).unwrap(), data, "{what}");
            }
        }
    }
}

#[test]
fn no_name_is_too_strange() {
    const PARTS: &[&str] = &[
        ".", "..", " ", ".rar", ".RAR", ".part", ".Part", "part1", "1", "01", ".001", ".000",
        ".r00", ".R", "r", ".zip", ".7z", ".tar", ".gz", ".zst", ".zstd", "a", "ä", "a\u{308}",
        "\u{308}", "家", "é", "🎉", "\u{200D}", "İ", "ı", "ß", "K", "\u{202E}", "٣", "\n", "\\",
        ":", "\u{0}", "\u{FFFD}",
    ];
    let mut random = Random(20261227);
    let parent = Path::new("/a/parent");
    let empty = TempDir::new().unwrap();
    for i in 0..200_000 {
        let name: String = (0..=random.below(6))
            .map(|_| PARTS[random.below(PARTS.len())])
            .collect();
        // These two are folders.
        if matches!(name.as_str(), "." | "..") {
            continue;
        }
        // On Windows, no name has these: they separate folders and disks.
        if cfg!(windows) && name.contains(['\\', ':']) {
            continue;
        }
        volume::split_numbered_suffix(&name);
        volume::split_rar_part_suffix(&name);
        volume::split_legacy_rar_r_suffix(&name);
        strip_volume_suffix(&name);
        strip_split_output_suffix(Path::new(&name));
        let _ = detect_by_extension(Path::new(&name));
        // This one looks for the file.
        if i % 10 == 0 {
            let _ = resolve_volume_set(&empty.path().join(&name));
        }
        let _ = parse_size(&name).map(format_volume_size);

        let folder = archive_folder_stem(Path::new(&name));
        assert!(
            !folder.trim_matches(['.', ' ']).is_empty(),
            "{name:?}: {folder:?}"
        );
        let to = resolve_extract_destination(&parent.join(&name), &ExtractTarget::ToFolder);
        let below: Vec<_> = to.strip_prefix(parent).unwrap().components().collect();
        assert!(
            matches!(below[..], [Component::Normal(_)]),
            "{name:?}: {to:?}"
        );
    }
}

/// Windows keeps these names for devices. Everywhere else they are ordinary, so an archive with them has
/// to work like any other.
#[cfg(unix)]
#[test]
fn names_of_windows_devices_are_ordinary_elsewhere() {
    use rustyrar_core::{PreviewContent, extract_entry_to, preview_entry};
    const DEVICES: [&str; 6] = [
        "aux.c",
        "nul.txt",
        "con.md",
        "CON",
        "com1/lpt9.log",
        "prn/x",
    ];
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    for name in DEVICES {
        fs::create_dir_all(src.join(name).parent().unwrap()).unwrap();
        fs::write(src.join(name), name).unwrap();
    }
    let (tracker, cancel) = (ProgressTracker::noop("x"), CancelToken::new());
    for format in &FORMATS[..5] {
        let archive = tmp.path().join(format!("t.{}", format.extension()));
        let opts = CreateOptions {
            inputs: vec![src.clone()],
            output_path: archive.clone(),
            format: *format,
            ..CreateOptions::default()
        };
        create_archive(&opts, &tracker, &cancel).unwrap();
        let listing = list_archive(&archive, None).unwrap();
        assert!(listing.unsafe_entries.is_empty());
        assert_eq!(listing.entry_count, DEVICES.len());
        assert!(test_archive(&archive, None, &tracker, &cancel).unwrap().ok);
        let opts = ExtractOptions {
            archive_path: archive.clone(),
            target: ExtractTarget::Custom(tmp.path().join(format!("{format:?}"))),
            password: None,
            selected_entries: Vec::new(),
            overwrite: false,
            name_encoding: Default::default(),
        };
        let summary = extract_archive(&opts, 0, &tracker, &cancel).unwrap();
        assert!(
            summary.skipped.is_empty(),
            "{format:?}: {:?}",
            summary.skipped
        );
        for name in DEVICES {
            let entry = format!("src/{name}");
            assert_eq!(
                fs::read_to_string(summary.output_path.join(&entry)).unwrap(),
                name
            );
            let preview = preview_entry(&archive, &entry, None).unwrap();
            assert!(matches!(preview, PreviewContent::Text { text, .. } if text == name));
            let alone = tmp.path().join(format!("alone-{format:?}"));
            let path = extract_entry_to(&archive, &entry, None, &alone, &tracker, &cancel)
                .unwrap()
                .path;
            assert_eq!(fs::read_to_string(path).unwrap(), name);
        }
    }
}
