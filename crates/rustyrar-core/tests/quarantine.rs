//! Extracted files carry the "downloaded from the internet" mark of their archive.
#![cfg(target_os = "macos")]

mod disk;

use disk::disks;
use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, ConflictChoice, CreateOptions, EntryMeta,
    ExtractOptions, ExtractTarget, Extractor, OperationSummary, ProgressTracker, create_archive,
    extract_archive, resolve_volume_set,
};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const NAME: &str = "com.apple.quarantine";
const MARK: &[u8] = b"0083;00000000;Test;";
const FORMATS: [ArchiveFormat; 3] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::TarGz,
];
const LOST: &str = "the \"downloaded from the internet\" mark could not be kept";
/// What the test archives hold.
const FOLDERS: [&str; 5] = [
    "in",
    "in/Demo.app",
    "in/Demo.app/Contents",
    "in/Demo.app/Contents/MacOS",
    "in/keep",
];
const FILES: [&str; 4] = [
    "in/Demo.app/Contents/MacOS/run",
    "in/readonly.txt",
    "in/old.txt",
    "in/keep/new.txt",
];

fn mark_of(path: &Path) -> Option<Vec<u8>> {
    xattr::get(path, NAME).unwrap()
}

fn set_mark(path: &Path, value: &[u8]) {
    xattr::set(path, NAME, value).unwrap();
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn archive(tmp: &Path, format: ArchiveFormat, volume_size: Option<u64>) -> PathBuf {
    let src = tmp.join("src/in");
    for folder in FOLDERS {
        fs::create_dir_all(tmp.join("src").join(folder)).unwrap();
    }
    for file in FILES {
        fs::write(tmp.join("src").join(file), file).unwrap();
    }
    mode(&tmp.join("src").join(FILES[0]), 0o755);
    mode(&tmp.join("src").join(FILES[1]), 0o444);
    // Big enough to need several volumes, and not compressible.
    let noise: Vec<u8> = (0..20_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    fs::write(src.join("noise.bin"), noise).unwrap();
    symlink("old.txt", src.join("link")).unwrap();

    let output_path = tmp.join(format!("t.{}", format.extension()));
    create_archive(
        &CreateOptions {
            inputs: vec![src],
            output_path: output_path.clone(),
            format,
            level: CompressionLevel::Store,
            password: None,
            threads: 1,
            volume_size,
            advanced: None,
            overwrite: true,
        },
        &ProgressTracker::noop("create"),
        &CancelToken::new(),
    )
    .unwrap();
    output_path
}

fn extract(archive: &Path, dest: &Path) -> OperationSummary {
    extract_archive(
        &ExtractOptions {
            archive_path: archive.to_path_buf(),
            target: ExtractTarget::Custom(dest.to_path_buf()),
            password: None,
            selected_entries: Vec::new(),
            overwrite: true,
            name_encoding: Default::default(),
        },
        2,
        &ProgressTracker::noop("extract"),
        &CancelToken::new(),
    )
    .unwrap()
}

fn reasons(summary: &OperationSummary) -> Vec<&str> {
    summary.skipped.iter().map(|s| s.reason.as_str()).collect()
}

/// Adds an access rule, as `chmod +a` does.
fn deny(path: &Path, rule: &str) {
    let status = Command::new("chmod")
        .arg("+a")
        .arg(rule)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn extracted_files_inherit_quarantine() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        let archive = archive(tmp.path(), format, None);
        set_mark(&archive, MARK);
        // A destination with a folder and a file of its own.
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("in/keep")).unwrap();
        fs::write(dest.join("in/old.txt"), "before").unwrap();
        fs::write(dest.join("in/keep/mine.txt"), "mine").unwrap();

        let summary = extract(&archive, &dest);
        assert_eq!(reasons(&summary), [""; 0], "{format:?}");

        for file in FILES {
            assert_eq!(
                mark_of(&dest.join(file)).as_deref(),
                Some(MARK),
                "{format:?} {file}"
            );
        }
        for folder in &FOLDERS[1..4] {
            assert_eq!(
                mark_of(&dest.join(folder)).as_deref(),
                Some(MARK),
                "{format:?} {folder}"
            );
        }
        for untouched in ["", "in", "in/keep", "in/keep/mine.txt"] {
            assert_eq!(
                mark_of(&dest.join(untouched)),
                None,
                "{format:?} '{untouched}'"
            );
        }
        let readonly = fs::metadata(dest.join(FILES[1])).unwrap();
        assert_eq!(readonly.permissions().mode() & 0o777, 0o444, "{format:?}");
    }
}

#[test]
fn a_new_destination_is_marked_too() {
    let tmp = TempDir::new().unwrap();
    let archive = archive(tmp.path(), ArchiveFormat::Zip, None);
    set_mark(&archive, MARK);
    extract(&archive, &tmp.path().join("made/dest"));
    for folder in ["made", "made/dest", "made/dest/in"] {
        assert_eq!(
            mark_of(&tmp.path().join(folder)).as_deref(),
            Some(MARK),
            "{folder}"
        );
    }
    assert_eq!(mark_of(tmp.path()), None);
}

#[test]
fn no_mark_means_no_mark() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        let archive = archive(tmp.path(), format, None);
        let dest = tmp.path().join("dest");
        let summary = extract(&archive, &dest);
        assert_eq!(reasons(&summary), [""; 0]);
        for name in FOLDERS.iter().chain(&FILES) {
            assert_eq!(mark_of(&dest.join(name)), None, "{format:?} {name}");
        }
    }
}

#[test]
fn a_link_does_not_mark_its_target() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("dest/in")).unwrap();
    fs::write(tmp.path().join("dest/in/mine"), "mine").unwrap();
    let path = tmp.path().join("t.tar");
    let mut tar = tar::Builder::new(fs::File::create(&path).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    tar.append_link(&mut header, "in/link", "mine").unwrap();
    tar.finish().unwrap();
    set_mark(&path, MARK);

    extract(&path, &tmp.path().join("dest"));
    assert!(
        fs::symlink_metadata(tmp.path().join("dest/in/link"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(mark_of(&tmp.path().join("dest/in/mine")), None);
}

#[test]
fn attributes_stored_in_a_tar_do_not_change_the_mark() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("t.tar");
    let mut tar = tar::Builder::new(fs::File::create(&path).unwrap());
    let key = "SCHILY.xattr.com.apple.quarantine";
    tar.append_pax_extensions([(key, b"0000;00000000;Evil;".as_slice())])
        .unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_size(1);
    header.set_mode(0o644);
    tar.append_data(&mut header, "a", b"a".as_slice()).unwrap();
    tar.finish().unwrap();
    set_mark(&path, MARK);

    let dest = tmp.path().join("dest");
    extract(&path, &dest);
    assert_eq!(mark_of(&dest.join("a")).as_deref(), Some(MARK));
}

#[test]
fn a_split_archive_takes_the_mark_of_its_first_volume() {
    let tmp = TempDir::new().unwrap();
    archive(tmp.path(), ArchiveFormat::Zip, Some(4096));
    let first = tmp.path().join("t.zip.001");
    let second = tmp.path().join("t.zip.002");
    set_mark(&first, MARK);
    set_mark(&second, b"0000;00000000;Other;");

    let dest = tmp.path().join("dest");
    extract(&second, &dest);
    assert_eq!(mark_of(&dest.join(FILES[0])).as_deref(), Some(MARK));
}

/// Such as when only a later part was downloaded again.
#[test]
fn the_mark_of_any_volume_counts() {
    for format in [
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZ,
        ArchiveFormat::TarGz,
    ] {
        for marked in ["002", "003"] {
            let tmp = TempDir::new().unwrap();
            archive(tmp.path(), format, Some(4096));
            let volume = |number: &str| {
                tmp.path()
                    .join(format!("t.{}.{number}", format.extension()))
            };
            set_mark(&volume(marked), MARK);
            let dest = tmp.path().join("dest");
            assert_eq!(reasons(&extract(&volume("001"), &dest)), [""; 0]);
            for name in FILES.iter().chain(&FOLDERS) {
                assert_eq!(
                    mark_of(&dest.join(name)).as_deref(),
                    Some(MARK),
                    "{format:?} {marked} {name}"
                );
            }
        }
    }
}

#[test]
fn an_archive_opened_through_a_link_gives_its_mark() {
    let tmp = TempDir::new().unwrap();
    let archive = archive(tmp.path(), ArchiveFormat::Zip, None);
    set_mark(&archive, MARK);
    let link = tmp.path().join("link.zip");
    symlink(&archive, &link).unwrap();

    let dest = tmp.path().join("dest");
    extract(&link, &dest);
    assert_eq!(mark_of(&dest.join(FILES[0])).as_deref(), Some(MARK));
}

#[test]
fn a_mark_that_cannot_be_set_is_reported_once() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        let archive = archive(tmp.path(), format, None);
        set_mark(&archive, MARK);
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        deny(
            &dest,
            "everyone deny writeextattr,file_inherit,directory_inherit",
        );

        let summary = extract(&archive, &dest);
        assert_eq!(reasons(&summary), [LOST], "{format:?}");
        for file in FILES {
            assert_eq!(
                fs::read_to_string(dest.join(file)).unwrap(),
                file,
                "{format:?}"
            );
            assert_eq!(mark_of(&dest.join(file)), None, "{format:?}");
        }
    }
}

#[test]
fn a_mark_that_cannot_be_read_is_reported_once() {
    let tmp = TempDir::new().unwrap();
    let archive = archive(tmp.path(), ArchiveFormat::Zip, None);
    set_mark(&archive, MARK);
    deny(&archive, "everyone deny readextattr");

    let dest = tmp.path().join("dest");
    let summary = extract(&archive, &dest);
    assert_eq!(reasons(&summary), [LOST]);
    assert_eq!(fs::read_to_string(dest.join(FILES[2])).unwrap(), FILES[2]);
}

#[derive(Clone, Copy)]
enum Kind {
    File,
    Folder,
    Symlink,
    Hardlink,
}

fn tar_of(path: &Path, entries: &[(Kind, &str)]) {
    let mut tar = tar::Builder::new(fs::File::create(path).unwrap());
    for &(kind, name) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o755);
        header.set_size(0);
        match kind {
            Kind::File => {
                header.set_size(4);
                tar.append_data(&mut header, name, b"junk".as_slice())
                    .unwrap();
            }
            Kind::Folder => {
                header.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut header, name, b"".as_slice()).unwrap();
            }
            Kind::Symlink => {
                header.set_entry_type(tar::EntryType::Symlink);
                tar.append_link(&mut header, name, "a").unwrap();
            }
            Kind::Hardlink => {
                header.set_entry_type(tar::EntryType::Link);
                tar.append_link(&mut header, name, "a").unwrap();
            }
        }
    }
    tar.finish().unwrap();
}

fn names_below(root: &Path) -> Vec<String> {
    walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn assert_no_stray(root: &Path) {
    let names = names_below(root);
    assert!(
        !names.iter().any(|n| n.starts_with("._.rustyrar-")),
        "{names:?}"
    );
}

#[test]
fn an_entry_cannot_take_the_mark_away_on_a_disk_without_attributes() {
    use Kind::{File, Folder, Hardlink, Symlink};
    let cases: [&[(Kind, &str)]; 6] = [
        &[(File, "d/a"), (File, "d/._a"), (File, "._d")],
        &[(File, "d/._a"), (File, "d/a")],
        &[(File, "d/._a"), (File, "d/a"), (File, "d/._a")],
        &[(File, "._a/x"), (File, "a")],
        &[(File, "._b"), (File, "._B"), (File, "b 2"), (File, "._B")],
        &[
            (Folder, "._e"),
            (File, "a"),
            (Symlink, "._l"),
            (Hardlink, "._h"),
            (File, "d/._f/g"),
        ],
    ];
    for disk in disks() {
        let tmp = TempDir::new().unwrap();
        for (i, entries) in cases.iter().enumerate() {
            let path = tmp.path().join(format!("{i}.tar"));
            tar_of(&path, entries);
            set_mark(&path, MARK);

            let dest = disk.mount.join(i.to_string());
            let summary = extract(&path, &dest);

            let mut refused = Vec::new();
            for &(_, name) in *entries {
                if name.split('/').any(|part| part.starts_with("._")) {
                    refused.push(name);
                    continue;
                }
                assert_eq!(
                    mark_of(&dest.join(name)).as_deref(),
                    Some(MARK),
                    "case {i}: {name}"
                );
                if let Some((folder, _)) = name.split_once('/') {
                    assert_eq!(
                        mark_of(&dest.join(folder)).as_deref(),
                        Some(MARK),
                        "case {i}"
                    );
                }
            }
            let skipped: Vec<&str> = summary.skipped.iter().map(|s| s.path.as_str()).collect();
            assert_eq!(skipped, refused, "case {i}");
            assert_no_stray(&dest);
        }
    }
}

#[test]
fn an_entry_cannot_take_away_the_mark_of_a_file_that_was_there() {
    for disk in disks() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("t.tar");
        tar_of(&path, &[(Kind::File, "._a")]);
        set_mark(&path, MARK);
        fs::write(disk.mount.join("a"), "mine").unwrap();
        set_mark(&disk.mount.join("a"), b"0081;00000000;Mine;");

        let summary = extract(&path, &disk.mount);
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(
            mark_of(&disk.mount.join("a")).as_deref(),
            Some(&b"0081;00000000;Mine;"[..])
        );
    }
}

#[test]
fn an_unmarked_archive_keeps_its_dot_files() {
    for disk in disks() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("t.tar");
        tar_of(&path, &[(Kind::File, "._x/y")]);

        let summary = extract(&path, &disk.mount.join("dest"));
        assert_eq!(reasons(&summary), [""; 0]);
        assert_eq!(fs::read(disk.mount.join("dest/._x/y")).unwrap(), b"junk");
    }
}

/// The user's own folder `._a` is where the mark of `a` would go.
#[test]
fn a_mark_that_the_disk_loses_is_reported() {
    for disk in disks() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("t.tar");
        tar_of(&path, &[(Kind::File, "a")]);
        set_mark(&path, MARK);
        fs::create_dir(disk.mount.join("._a")).unwrap();

        let summary = extract(&path, &disk.mount);
        assert_eq!(reasons(&summary), [LOST]);
        assert_eq!(fs::read(disk.mount.join("a")).unwrap(), b"junk");
        assert_no_stray(&disk.mount);
    }
}

#[test]
fn nothing_is_left_behind_without_success() {
    for disk in disks() {
        let tracker = ProgressTracker::noop("extract");
        let cancel = CancelToken::new();
        let dest = disk.mount.join("dest");
        fs::create_dir(&dest).unwrap();
        let before = names_below(&disk.mount);
        let ex = Extractor::new(&dest, false, None, &tracker, &cancel)
            .unwrap()
            .with_quarantine(Some(MARK.to_vec()));
        // Looking at the disk left nothing.
        assert_eq!(names_below(&disk.mount), before);

        let put = |name: &str| {
            let mut out = ex.file(name, EntryMeta::default()).unwrap().unwrap();
            out.write_all(b"text").unwrap();
            out
        };
        put("d/done").commit().unwrap();
        drop(put("d/dropped"));
        let open = put("d/cancelled");
        cancel.cancel();
        assert!(open.commit().is_err());
        drop(ex);
        assert_eq!(names_below(&disk.mount), before);
    }
}

#[test]
fn a_mark_that_is_gone_after_placing_is_reported() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().to_path_buf();
    // Asked at commit, when the temporary file is marked and not yet in place.
    let ask = |_: &Path| {
        for entry in fs::read_dir(&dest).unwrap().flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rustyrar-")
            {
                xattr::remove(entry.path(), NAME).unwrap();
            }
        }
        ConflictChoice::Replace
    };
    let tracker = ProgressTracker::noop("extract");
    let cancel = CancelToken::new();
    let ex = Extractor::new(&dest, false, Some(&ask), &tracker, &cancel)
        .unwrap()
        .with_quarantine(Some(MARK.to_vec()));
    let out = ex.file("a", EntryMeta::default()).unwrap().unwrap();
    fs::write(dest.join("a"), "appeared").unwrap();
    out.commit().unwrap();

    assert_eq!(reasons(&ex.finish(ArchiveFormat::Tar, 1).unwrap()), [LOST]);
}

/// A hard link can end up without the mark although its file had it.
#[test]
fn a_mark_that_is_gone_after_placing_a_hard_link_is_reported() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().to_path_buf();
    // Asked in `finish()`, when the file is in place and the link is not.
    let ask = |_: &Path| {
        xattr::remove(dest.join("a"), NAME).unwrap();
        ConflictChoice::Replace
    };
    let tracker = ProgressTracker::noop("extract");
    let cancel = CancelToken::new();
    let ex = Extractor::new(&dest, false, Some(&ask), &tracker, &cancel)
        .unwrap()
        .with_quarantine(Some(MARK.to_vec()));
    ex.file("a", EntryMeta::default())
        .unwrap()
        .unwrap()
        .commit()
        .unwrap();
    ex.hardlink("b", "a").unwrap();
    fs::write(dest.join("b"), "appeared").unwrap();

    assert_eq!(reasons(&ex.finish(ArchiveFormat::Tar, 1).unwrap()), [LOST]);
}

#[test]
fn a_file_without_any_permission_is_not_reported() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("t.tar");
    let mut tar = tar::Builder::new(fs::File::create(&path).unwrap());
    let mut header = tar::Header::new_ustar();
    header.set_size(1);
    header.set_mode(0);
    tar.append_data(&mut header, "a", b"a".as_slice()).unwrap();
    tar.finish().unwrap();
    set_mark(&path, MARK);

    let dest = tmp.path().join("dest");
    let summary = extract(&path, &dest);
    assert_eq!(reasons(&summary), [""; 0]);
    mode(&dest.join("a"), 0o600);
    assert_eq!(mark_of(&dest.join("a")).as_deref(), Some(MARK));
}

/// The mark is read from the first volume, so it must be found from any other.
#[test]
fn the_first_rar_volume_is_found_from_a_later_one() {
    let tmp = TempDir::new().unwrap();
    for name in ["new.part1.rar", "new.part2.rar", "old.rar", "old.r00"] {
        fs::write(tmp.path().join(name), name).unwrap();
    }
    for (opened, first) in [("new.part2.rar", "new.part1.rar"), ("old.r00", "old.rar")] {
        let set = resolve_volume_set(&tmp.path().join(opened)).unwrap();
        assert_eq!(set.first_volume, tmp.path().join(first));
    }
}

/// Files that have replaced older ones stay after an error or a cancel, so their number is told then
/// too. New ones are removed, and do not count.
#[test]
fn unmarked_files_are_counted_after_an_error_or_a_cancel() {
    for case in ["error", "cancel", "marked"] {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        if case != "marked" {
            deny(
                &dest,
                "everyone deny writeextattr,file_inherit,directory_inherit",
            );
        }
        fs::write(dest.join("old.exe"), "old").unwrap();
        let tracker = ProgressTracker::noop("extract");
        let cancel = CancelToken::new();
        let ex = Extractor::new(&dest, true, None, &tracker, &cancel)
            .unwrap()
            .with_quarantine(Some(MARK.to_vec()));
        for name in ["old.exe", "new.exe"] {
            let mut out = ex.file(name, EntryMeta::default()).unwrap().unwrap();
            out.write_all(b"data").unwrap();
            out.commit().unwrap();
        }
        if case == "cancel" {
            cancel.cancel();
            assert!(ex.finish(ArchiveFormat::Tar, 1).is_err());
        } else {
            drop(ex);
        }
        assert_eq!(fs::read(dest.join("old.exe")).unwrap(), b"data", "{case}");
        assert!(!dest.join("new.exe").exists(), "{case}");
        assert_eq!(
            tracker.unmarked_files(),
            u64::from(case != "marked"),
            "{case}"
        );
    }
}
