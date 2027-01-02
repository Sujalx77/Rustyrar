//! Adding to an archive keeps everything that is in it, or changes nothing.
#![cfg(unix)]

#[cfg(target_os = "macos")]
mod disk;

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    LinkKind, MIN_EVENT_GAP, OperationSummary, ProgressTracker, RustyRarError,
    add_entries_to_archive, create_archive, extract_archive, list_archive, test_archive,
};
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::TempDir;
use zip::write::{FullFileOptions, SimpleFileOptions};
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const BOTH: [ArchiveFormat; 2] = [ArchiveFormat::Zip, ArchiveFormat::SevenZ];

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self(TempDir::new().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }

    /// An archive in a folder of its own with `tree/a.txt`, `tree/empty`, the link `tree/link` and the
    /// folder `tree/sub`.
    fn archive(&self, format: ArchiveFormat, password: Option<&str>) -> PathBuf {
        self.write("tree/a.txt", "old a");
        self.write("tree/empty", "");
        self.write("tree/private", "secret");
        fs::set_permissions(self.path("tree/private"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir_all(self.path("tree/sub")).unwrap();
        if !self.path("tree/link").is_symlink() {
            symlink("a.txt", self.path("tree/link")).unwrap();
        }
        self.create(format, password, None)
    }

    fn create(
        &self,
        format: ArchiveFormat,
        password: Option<&str>,
        volume: Option<u64>,
    ) -> PathBuf {
        let opts = CreateOptions {
            inputs: vec![self.path("tree")],
            output_path: self.path(&format!("box/a.{}", format.extension())),
            format,
            level: CompressionLevel::Normal,
            password: password.map(str::to_owned),
            threads: 1,
            volume_size: volume,
            advanced: None,
            overwrite: true,
        };
        create_archive(&opts, &ProgressTracker::noop("create"), &CancelToken::new())
            .unwrap()
            .output_path
    }

    fn extract(&self, archive: &Path) -> PathBuf {
        self.extract_with_summary(archive).0
    }

    fn extract_with_summary(&self, archive: &Path) -> (PathBuf, OperationSummary) {
        let out = self.path("out");
        let opts = ExtractOptions {
            archive_path: archive.to_owned(),
            target: ExtractTarget::Custom(out.clone()),
            password: None,
            selected_entries: Vec::new(),
            overwrite: false,
            name_encoding: Default::default(),
        };
        let summary = extract_archive(
            &opts,
            1,
            &ProgressTracker::noop("extract"),
            &CancelToken::new(),
        )
        .unwrap();
        (out, summary)
    }
}

fn add(archive: &Path, inputs: &[PathBuf]) -> Result<OperationSummary, RustyRarError> {
    let tracker = ProgressTracker::noop("add");
    add_entries_to_archive(
        archive,
        inputs,
        CompressionLevel::Normal,
        &tracker,
        &CancelToken::new(),
    )
}

/// Adding fails with a text that has `reason`, and nothing at all changes.
#[track_caller]
fn assert_refused(archive: &Path, inputs: &[PathBuf], reason: &str) {
    let before = fs::read(archive).unwrap();
    let text = add(archive, inputs).unwrap_err().to_string();
    assert!(text.contains(reason), "{text}");
    assert_untouched(archive, &before);
}

#[track_caller]
fn assert_untouched(archive: &Path, before: &[u8]) {
    assert!(
        fs::read(archive).unwrap() == before,
        "the archive has changed"
    );
    assert_no_stray(archive);
}

#[track_caller]
fn assert_no_stray(archive: &Path) {
    let names = fs::read_dir(archive.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name());
    let stray: Vec<_> = names
        .filter(|n| n.to_string_lossy().starts_with(".rustyrar"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

fn find(bytes: &[u8], part: &[u8]) -> usize {
    bytes
        .windows(part.len())
        .position(|w| w == part)
        .expect("the part is there")
}

/// Whether other tools can read it, if they are there.
fn check_with_tools(archive: &Path) {
    let (tool, args): (_, &[&str]) = match archive.extension().unwrap().to_str().unwrap() {
        "zip" => ("unzip", &["-tqq"]),
        _ => ("7z", &["t", "-bso0"]),
    };
    if let Ok(out) = Command::new(tool).args(args).arg(archive).output() {
        assert!(out.status.success(), "{tool}: {out:?}");
    }
}

#[test]
fn the_old_part_of_a_zip_stays_byte_for_byte() {
    let fx = Fixture::new();
    // A name in Big5 without a mark, details that only the index has, and a path that is not safe.
    let legacy = encoding_rs::BIG5
        .encode("會議紀錄報價單使用說明.txt")
        .0
        .into_owned();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let plain = SimpleFileOptions::default();
    let options: FullFileOptions = plain
        .compression_method(CompressionMethod::Bzip2)
        .unix_permissions(0o4750)
        .into_full_options()
        .with_file_comment("a comment of an entry");
    zip.start_file("tool", options).unwrap();
    zip.write_all(b"program").unwrap();
    zip.start_file("L".repeat(legacy.len()), plain).unwrap();
    zip.write_all(b"legacy").unwrap();
    zip.start_file("../unsafe", plain).unwrap();
    zip.add_symlink("link", "tool", plain).unwrap();
    zip.set_raw_comment(b"comment \xFF of the archive".to_vec().into())
        .unwrap();
    let mut old = zip.finish().unwrap().into_inner();
    for _ in 0..2 {
        let at = find(&old, "L".repeat(legacy.len()).as_bytes());
        old[at..at + legacy.len()].copy_from_slice(&legacy);
    }
    let archive = fx.write("box/old.zip", &old);
    fs::set_permissions(&archive, fs::Permissions::from_mode(0o640)).unwrap();
    let link = fx.path("link.zip");
    symlink(&archive, &link).unwrap();
    let new_file = fx.write("new.txt", "new");

    let summary = add(&link, &[new_file]).unwrap();
    assert_eq!((summary.files_processed, summary.skipped.len()), (1, 0));
    assert!(link.is_symlink());
    assert_eq!(
        fs::metadata(&archive).unwrap().permissions().mode() & 0o7777,
        0o640
    );

    let new = fs::read(&archive).unwrap();
    let old_zip = ZipArchive::new(Cursor::new(&old)).unwrap();
    let new_zip = ZipArchive::new(Cursor::new(&new)).unwrap();
    let start = old_zip.central_directory_start() as usize;
    let index = &old[start..find(&old, b"PK\x05\x06")];
    assert!(new[..start] == old[..start]);
    assert!(new[new_zip.central_directory_start() as usize..].starts_with(index));
    assert_eq!(new_zip.comment(), b"comment \xFF of the archive");
    assert_eq!(new_zip.len(), 5);

    let listing = list_archive(&archive, None).unwrap();
    let paths: Vec<_> = listing.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        ["tool", "會議紀錄報價單使用說明.txt", "link", "new.txt"]
    );
    assert_eq!(listing.unsafe_entry_count, 1);
    assert_no_stray(&archive);
}

#[test]
fn entries_keep_their_links_modes_and_dates() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let old = list_archive(&archive, None).unwrap();
        fx.write("more/b.txt", "new b");
        symlink("b.txt", fx.path("more/to b")).unwrap();
        fs::set_permissions(fx.path("more/b.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        fx.write("tree/late.txt", "late");

        add(&archive, &[fx.path("more")]).unwrap();
        // The folder is there already, and the new file in it is not.
        fs::remove_file(fx.path("tree/a.txt")).unwrap();
        for old in ["empty", "private", "link"] {
            fs::remove_file(fx.path("tree").join(old)).unwrap();
        }
        add(&archive, &[fx.path("tree")]).unwrap();

        let new = list_archive(&archive, None).unwrap();
        for entry in &old.entries {
            let same = new.entries.iter().find(|e| e.path == entry.path).unwrap();
            let details = |e: &rustyrar_core::ArchiveEntry| {
                (
                    e.is_dir,
                    e.size,
                    e.modified.clone(),
                    e.method.clone(),
                    e.crc32,
                    e.link_target.clone(),
                )
            };
            assert_eq!(details(same), details(entry), "{format:?} {}", entry.path);
        }
        assert_eq!(new.entries.len(), old.entries.len() + 4, "{format:?}");
        let link = new.entries.iter().find(|e| e.path == "more/to b").unwrap();
        assert_eq!(link.link_kind, Some(LinkKind::Symbolic));

        test_archive(
            &archive,
            None,
            &ProgressTracker::noop("t"),
            &CancelToken::new(),
        )
        .unwrap();
        check_with_tools(&archive);
        let out = fx.extract(&archive);
        let mode = |name| fs::metadata(out.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (mode("tree/private"), mode("more/b.txt")),
            (0o600, 0o755),
            "{format:?}"
        );
        assert_eq!(fs::read(out.join("tree/a.txt")).unwrap(), b"old a");
        assert_eq!(fs::read(out.join("tree/late.txt")).unwrap(), b"late");
        assert_eq!(
            fs::read_link(out.join("tree/link")).unwrap(),
            Path::new("a.txt")
        );
        assert!(out.join("tree/sub").is_dir());
    }
}

/// Archives of 7-Zip have other blocks, dates and orders.
#[test]
fn an_archive_of_7_zip_keeps_all_entries() {
    let fx = Fixture::new();
    fx.archive(ArchiveFormat::Zip, None);
    for i in 0..20 {
        fx.write(&format!("tree/{i}.txt"), format!("text {i} ").repeat(i));
    }
    fs::copy("/bin/ls", fx.path("tree/ls")).unwrap();
    let archive = fx.path("box/7.7z");
    let made = Command::new("7z")
        .args(["a", "-bso0", "-ms=on", "-snl", "-mtc=on", "-mta=on"])
        .args([&archive, &fx.path("tree")])
        .status();
    let Ok(made) = made else {
        eprintln!("skipped: there is no 7z");
        return;
    };
    assert!(made.success(), "{made}");
    let old = list_archive(&archive, None).unwrap();
    add(&archive, &[fx.write("new.txt", "new")]).unwrap();
    let new = list_archive(&archive, None).unwrap();
    assert_eq!(new.entries.len(), old.entries.len() + 1);
    check_with_tools(&archive);
    let out = fx.extract(&archive);
    assert_eq!(
        fs::read(out.join("tree/ls")).unwrap(),
        fs::read("/bin/ls").unwrap()
    );
    assert_eq!(fs::read(out.join("new.txt")).unwrap(), b"new");
}

#[test]
fn a_name_that_is_taken_is_refused() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let taken = "is already in the archive";
        // The same file, one more that is new, a folder for a file, and a file below a link.
        assert_refused(&archive, &[fx.path("tree")], taken);
        let other = Fixture::new();
        let fine = other.write("fine.txt", "x");
        other.write("tree/a.txt/b", "x");
        assert_refused(&archive, &[fine, other.path("tree")], taken);
        let other = Fixture::new();
        other.write("tree/link/b", "x");
        assert_refused(&archive, &[other.path("tree")], taken);
        let file = Fixture::new();
        assert_refused(&archive, &[file.write("tree", "a file")], taken);
    }
}

/// On many disks, such names lead to the same file, so one of the two would be numbered or lost when
/// the archive is extracted.
#[test]
fn a_name_in_another_case_or_unicode_form_is_refused() {
    for format in BOTH {
        let fx = Fixture::new();
        // The accent is a letter of its own here.
        fx.write("tree/Cafe\u{301}.txt", "old");
        fx.write("tree/\u{3a3}\u{391}\u{3a3}", "old");
        fx.write("tree/Sub/x", "old");
        let archive = fx.create(format, None, None);
        for (name, old) in [
            ("tree/CAFE\u{301}.txt", "tree/Cafe\u{301}.txt"),
            ("tree/Caf\u{e9}.txt", "tree/Cafe\u{301}.txt"),
            ("tree/CAF\u{c9}.TXT", "tree/Cafe\u{301}.txt"),
            ("tree/\u{3c3}\u{3b1}\u{3c2}", "tree/\u{3a3}\u{391}\u{3a3}"),
            ("tree/Sub/X", "tree/Sub/x"),
            // The whole path counts, not only the last name.
            ("tree/sub/x", "tree/Sub/x"),
            ("TREE/SUB/X", "tree/Sub/x"),
            // A file and a folder cannot become one.
            ("tree/sub", "tree/Sub"),
            ("Tree", "tree"),
            ("tree/sub/X/new", "tree/Sub/x"),
        ] {
            let other = Fixture::new();
            other.write(name, "new");
            let top = other.path(name.split('/').next().unwrap());
            let new = name.strip_suffix("/new").unwrap_or(name);
            let text = format!("'{new}' is already in the archive as '{old}'");
            assert_refused(&archive, &[top], &text);
        }
        // Without its accent it is another name.
        let other = Fixture::new();
        other.write("tree/Cafe.txt", "new");
        other.write("tree/Sub/y", "new");
        add(&archive, &[other.path("tree")]).unwrap();
        // And if both are there already, a folder still joins its own.
        let other = Fixture::new();
        other.write("tree/Sub/z", "new");
        add(&archive, &[other.path("tree")]).unwrap();
    }
}

/// Two folders become one on such disks, and nothing is lost. The new entries keep their own names.
#[test]
fn a_folder_in_another_case_or_unicode_form_is_added() {
    for format in BOTH {
        let fx = Fixture::new();
        fx.write("tree/Sub/old", "old");
        fx.write("tree/Cafe\u{301}/old", "old");
        let mut archives = vec![fx.create(format, None, None)];
        if format == ArchiveFormat::Zip {
            // Here the folders are only parts of the paths.
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            for name in ["tree/Sub/old", "tree/Cafe\u{301}/old"] {
                zip.start_file(name, SimpleFileOptions::default()).unwrap();
                zip.write_all(b"old").unwrap();
            }
            let bytes = zip.finish().unwrap().into_inner();
            archives.push(fx.write("parts/a.zip", bytes));
        }
        for archive in archives {
            let other = Fixture::new();
            other.write("tree/sub/new", "new 1");
            other.write("tree/Caf\u{e9}/new", "new 2");
            add(&archive, &[other.path("tree")]).unwrap();
            let other = Fixture::new();
            other.write("TREE/SUB/top", "new 3");
            add(&archive, &[other.path("TREE")]).unwrap();

            let entries = list_archive(&archive, None).unwrap().entries;
            let names: Vec<_> = entries
                .iter()
                .map(|e| e.path.trim_end_matches('/'))
                .collect();
            for name in ["tree/sub", "tree/Caf\u{e9}", "TREE", "TREE/SUB"] {
                assert!(names.contains(&name), "{name:?}: {names:?}");
            }
            let (out, summary) = other.extract_with_summary(&archive);
            assert!(summary.skipped.is_empty(), "{:?}", summary.skipped);
            for (name, data) in [
                ("tree/Sub/old", "old"),
                ("tree/Cafe\u{301}/old", "old"),
                ("tree/sub/new", "new 1"),
                ("tree/Caf\u{e9}/new", "new 2"),
                ("TREE/SUB/top", "new 3"),
            ] {
                assert!(names.contains(&name), "{name:?}: {names:?}");
                assert_eq!(fs::read_to_string(out.join(name)).unwrap(), data);
            }
            // Whether this disk takes such names for the same.
            if other.path("tree").exists() {
                assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
                assert_eq!(fs::read_dir(out.join("tree")).unwrap().count(), 2);
                assert_eq!(fs::read_dir(out.join("tree/Sub")).unwrap().count(), 3);
            }
        }
    }
}

#[test]
fn what_cannot_be_kept_is_refused() {
    for format in BOTH {
        let fx = Fixture::new();
        let new = fx.write("new.txt", "new");
        let archive = fx.archive(format, Some("secret"));
        assert_refused(
            &archive,
            std::slice::from_ref(&new),
            "cannot add entries to an encrypted archive",
        );

        let archive = fx.archive(format, None);
        assert_refused(
            &archive,
            std::slice::from_ref(&archive),
            "cannot be added to itself",
        );
        let alias = archive.with_file_name(format!("alias.{}", format.extension()));
        std::os::unix::fs::symlink(&archive, &alias).unwrap();
        assert_refused(&alias, std::slice::from_ref(&archive), "cannot be added to itself");
        assert_refused(&archive, &[fx.path("missing")], "does not exist");
        let mut bytes = fs::read(&archive).unwrap();
        bytes.extend(b"something else");
        fs::write(&archive, bytes).unwrap();
        assert_refused(&archive, std::slice::from_ref(&new), "data after its end");

        fx.write(
            "tree/large",
            (0..300_000u32)
                .flat_map(|i| i.wrapping_mul(1_664_525).to_le_bytes())
                .collect::<Vec<_>>(),
        );
        let volume = fx.create(format, None, Some(100_000));
        assert_refused(&volume, &[new], "split");
    }

    // A program in front of the entries, as in an archive that unpacks itself.
    let fx = Fixture::new();
    let mut bytes = b"PK\x03\x04 stub".to_vec();
    bytes.extend(fs::read(fx.archive(ArchiveFormat::Zip, None)).unwrap());
    let archive = fx.write("box/stub.zip", bytes);
    assert_refused(&archive, &[fx.write("new.txt", "new")], "would be lost");
    let tar = fx.create(ArchiveFormat::Tar, None, None);
    assert_refused(&tar, &[fx.path("new.txt")], "only supported for ZIP and 7Z");
}

#[test]
fn an_archive_in_an_added_folder_is_reported() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        fx.write("box/new.txt", "new");
        let summary = add(&archive, &[fx.path("box")]).unwrap();
        assert_eq!(summary.skipped.len(), 1, "{:?}", summary.skipped);
        assert_eq!(summary.skipped[0].reason, "is the archive itself");
        let listing = list_archive(&archive, None).unwrap();
        assert!(listing.entries.iter().any(|e| e.path == "box/new.txt"));
    }
}

/// Do something during the work.
fn add_with(
    archive: &Path,
    input: &Path,
    cancel: &CancelToken,
    during: impl Fn() + Send + Sync + 'static,
) -> Result<OperationSummary, RustyRarError> {
    let tracker = ProgressTracker::new("add", 0, 0, move |_| during());
    std::thread::sleep(MIN_EVENT_GAP * 2);
    let level = CompressionLevel::Fast;
    add_entries_to_archive(archive, &[input.to_owned()], level, &tracker, cancel)
}

#[test]
fn a_cancel_or_another_program_changes_nothing() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let large = fx.write("large.bin", vec![7; 30 << 20]);
        let before = fs::read(&archive).unwrap();

        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let result = add_with(&archive, &large, &cancel, move || stop.cancel());
        assert!(
            matches!(result, Err(RustyRarError::Cancelled)),
            "{result:?}"
        );
        assert_untouched(&archive, &before);

        // Somebody else writes to the archive while the new one is made.
        let (path, other) = (archive.clone(), fx.path("other"));
        let change = move || {
            fs::write(&other, "of somebody else").unwrap();
            fs::rename(&other, &path).unwrap();
        };
        let result = add_with(&archive, &large, &CancelToken::new(), change);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed by another program")
        );
        assert_untouched(&archive, b"of somebody else");

        // Or into it, so that there is nothing left to copy.
        fs::write(&archive, &before).unwrap();
        let path = archive.clone();
        let change = move || fs::write(&path, "of somebody else").unwrap();
        assert!(add_with(&archive, &large, &CancelToken::new(), change).is_err());
        assert_untouched(&archive, b"of somebody else");
    }
}

/// Also at the very start, when the kind of the archive is not known yet.
#[test]
fn a_cancel_is_never_another_error() {
    let fx = Fixture::new();
    let archive = fx.archive(ArchiveFormat::Zip, None);
    let input = [fx.path("tree")];
    let mut cancelled = 0;
    for i in 0..3000u32 {
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let ready = std::sync::Barrier::new(2);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                ready.wait();
                (0..i % 300 * 20).for_each(|_| std::hint::spin_loop());
                stop.cancel();
            });
            ready.wait();
            let tracker = ProgressTracker::noop("add");
            add_entries_to_archive(&archive, &input, CompressionLevel::Fast, &tracker, &cancel)
        });
        match result.unwrap_err() {
            RustyRarError::Cancelled => cancelled += 1,
            // Without a cancel, the names are taken.
            RustyRarError::InvalidInput(text) if text.contains("already") => {}
            error => panic!("{error:?}"),
        }
    }
    assert!(cancelled > 0);
}

/// What is new is read back before the old archive is replaced.
#[test]
fn a_new_entry_that_the_disk_damages_is_noticed() {
    let mut noise = 1u32;
    let next = || {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (noise >> 24) as u8
    };
    let data: Vec<u8> = std::iter::repeat_with(next).take(256 << 10).collect();
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let before = fs::read(&archive).unwrap();
        let large = fx.write("large.bin", &data);
        let (folder, damaged) = (fx.path("box"), Arc::new(AtomicBool::new(false)));
        let done = damaged.clone();
        let tracker = ProgressTracker::new("add", 0, 0, move |event| {
            // Events are throttled. This way every step gets one.
            if !done.load(Ordering::SeqCst) {
                std::thread::sleep(MIN_EVENT_GAP);
            }
            // The last part of the work is to read the start of the new entry.
            let is_checked =
                event.bytes_total > 0 && event.bytes_done > event.bytes_total - (256 << 10);
            if !is_checked || done.swap(true, Ordering::SeqCst) {
                return;
            }
            let files = fs::read_dir(&folder).unwrap().flatten().map(|e| e.path());
            let is_temp = |path: &PathBuf| path.extension().is_some_and(|end| end == "tmp");
            let temp = files.into_iter().find(is_temp).unwrap();
            let file = File::options().read(true).write(true).open(temp).unwrap();
            let (at, mut byte) = (200 << 10, [0]);
            file.read_exact_at(&mut byte, at).unwrap();
            file.write_all_at(&[!byte[0]], at).unwrap();
        });
        std::thread::sleep(MIN_EVENT_GAP * 2);
        let level = CompressionLevel::Fast;
        let result =
            add_entries_to_archive(&archive, &[large], level, &tracker, &CancelToken::new());
        assert!(damaged.load(Ordering::SeqCst), "{format:?}");
        let text = result.unwrap_err().to_string();
        assert!(
            text.contains("'large.bin' cannot be read back"),
            "{format:?}: {text}"
        );
        assert_untouched(&archive, &before);
    }
}

/// The new entries are read twice, but count once in the result.
#[test]
fn the_progress_has_the_check_and_the_result_has_not() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let large = fx.write("large.bin", vec![7; 3 << 20]);
        let tracker = ProgressTracker::noop("add");
        let level = CompressionLevel::Fast;
        let summary =
            add_entries_to_archive(&archive, &[large], level, &tracker, &CancelToken::new())
                .unwrap();
        let end = tracker.snapshot();
        assert_eq!(
            (end.bytes_done, end.percent),
            (end.bytes_total, 100.0),
            "{format:?}"
        );
        assert_eq!(
            end.bytes_done - summary.bytes_processed,
            3 << 20,
            "{format:?}"
        );
        assert_eq!(
            (summary.files_processed, end.files_done),
            (1, 1),
            "{format:?}"
        );
    }
}

#[test]
fn a_read_only_archive_or_folder_is_refused() {
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        let new = fx.write("new.txt", "new");
        for (path, mode, back) in [
            (archive.clone(), 0o444, 0o644),
            (fx.path("box"), 0o555, 0o755),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            // The superuser may write anyway.
            let may_write = match path.is_dir() {
                true => File::create(path.join("probe")).is_ok(),
                false => File::options().append(true).open(&path).is_ok(),
            };
            if !may_write {
                assert_refused(&archive, std::slice::from_ref(&new), "denied");
                if path == archive {
                    // It is not clear otherwise which of the files is meant.
                    let text = format!("cannot write to '{}'", archive.display());
                    assert_refused(&archive, std::slice::from_ref(&new), &text);
                }
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(back)).unwrap();
        }
        // An input that cannot be read is found while the new archive is made.
        fs::set_permissions(&new, fs::Permissions::from_mode(0o0)).unwrap();
        if File::open(&new).is_err() {
            assert_refused(&archive, &[new], "denied");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_full_disk_leaves_the_old_archive() {
    let mut noise = 1u32;
    let mut random = |len: usize| -> Vec<u8> {
        let next = || {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (noise >> 24) as u8
        };
        std::iter::repeat_with(next).take(len).collect()
    };
    for disk in disk::disks() {
        for format in BOTH {
            let fx = Fixture::new();
            fx.write("tree/noise", random(8 << 20));
            let made = fx.create(format, None, None);
            let archive = disk.mount.join(made.file_name().unwrap());
            fs::copy(&made, &archive).unwrap();
            let before = fs::read(&archive).unwrap();
            let large = fx.write("large", random(40 << 20));
            let result = add(&archive, &[large]);
            assert!(
                matches!(result, Err(RustyRarError::Io(_))),
                "{format:?}: {result:?}"
            );
            assert_untouched(&archive, &before);
            fs::remove_file(&archive).unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_new_archive_has_the_mark_of_the_old_one() {
    const NAME: &str = "com.apple.quarantine";
    const MARK: &[u8] = b"0083;5e0c1e80;Safari;";
    for format in BOTH {
        let fx = Fixture::new();
        let archive = fx.archive(format, None);
        xattr::set(&archive, NAME, MARK).unwrap();
        let summary = add(&archive, &[fx.write("new.txt", "new")]).unwrap();
        assert_eq!((summary.unmarked_files, summary.skipped.len()), (0, 0));
        assert_eq!(xattr::get(&archive, NAME).unwrap().as_deref(), Some(MARK));
    }
}
