//! An extraction that does not succeed removes what it made, and nothing else.

use rustyrar_core::extract_out::{ConflictHandler, EntryMeta, Extractor};
use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, ConflictChoice, CreateOptions, ExtractOptions,
    ExtractTarget, OperationSummary, ProgressTracker, RustyRarError, create_archive,
    extract_archive_with,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const FORMATS: [ArchiveFormat; 3] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
];
/// Files in the folder `in/sub` of the test archives. The last entry is `z.bin`.
const FILES: usize = 200;

struct Fixture {
    tmp: TempDir,
    tracker: ProgressTracker,
    cancel: CancelToken,
}

/// Every path below `root`, with the content of files. Links are not followed.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(|e| e.unwrap())
        .map(|e| {
            let content = e.file_type().is_file().then(|| fs::read(e.path()).unwrap());
            (e.path().to_path_buf(), content)
        })
        .collect()
}

/// Bytes that no format can make smaller, so they are found again in the archive.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn put(ex: &Extractor<'_>, name: &str, text: &str) {
    let mut out = ex.file(name, EntryMeta::default()).unwrap().unwrap();
    out.write_all(text.as_bytes()).unwrap();
    out.commit().unwrap();
}

fn replace(_: &Path) -> ConflictChoice {
    ConflictChoice::Replace
}

impl Fixture {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
            tracker: ProgressTracker::noop("extract"),
            cancel: CancelToken::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// A destination that has files of its own, one of them in a folder the archive also has.
    fn used_dest(&self) -> PathBuf {
        let dest = self.path("dest");
        fs::create_dir_all(dest.join("in/empty-before")).unwrap();
        fs::write(dest.join("in/mine.txt"), "mine").unwrap();
        fs::write(dest.join("z.bin"), "old").unwrap();
        dest
    }

    fn archive(&self, format: ArchiveFormat) -> PathBuf {
        let folder = self.path("src/in");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::create_dir_all(folder.join("empty")).unwrap();
        for i in 0..FILES {
            fs::write(folder.join(format!("sub/{i}.txt")), format!("file {i}")).unwrap();
        }
        let last = self.path("src/z.bin");
        fs::write(&last, noise(100_000)).unwrap();
        let archive = self.path(&format!("t.{}", format.extension()));
        create_archive(
            &CreateOptions {
                inputs: vec![folder, last],
                output_path: archive.clone(),
                format,
                level: CompressionLevel::Store,
                password: None,
                threads: 1,
                volume_size: None,
                advanced: None,
                overwrite: true,
            },
            &ProgressTracker::noop("create"),
            &CancelToken::new(),
        )
        .unwrap();
        archive
    }

    /// Damage `z.bin`. TAR has no checksums, so there the end is cut off.
    fn damaged_archive(&self, format: ArchiveFormat) -> PathBuf {
        let archive = self.archive(format);
        let mut bytes = fs::read(&archive).unwrap();
        let middle = &noise(100_000)[50_000..50_016];
        let at = bytes
            .windows(middle.len())
            .position(|w| w == middle)
            .unwrap();
        if format == ArchiveFormat::Tar {
            bytes.truncate(at);
        } else {
            bytes[at] ^= 1;
        }
        fs::write(&archive, bytes).unwrap();
        archive
    }

    fn extract(
        &self,
        archive: &Path,
        dest: &Path,
        overwrite: bool,
        ask: Option<ConflictHandler<'_>>,
    ) -> Result<OperationSummary, RustyRarError> {
        let opts = ExtractOptions {
            archive_path: archive.to_path_buf(),
            target: ExtractTarget::Custom(dest.to_path_buf()),
            password: None,
            selected_entries: Vec::new(),
            overwrite,
            name_encoding: Default::default(),
        };
        extract_archive_with(&opts, 4, &self.tracker, &self.cancel, ask)
    }

    fn open<'a>(&'a self, dest: &Path, ask: Option<ConflictHandler<'a>>) -> Extractor<'a> {
        Extractor::new(dest, false, ask, &self.tracker, &self.cancel).unwrap()
    }

    /// Without this, a test proves nothing about files that were already finished.
    fn assert_some_were_finished(&self, format: ArchiveFormat) {
        let done = self.tracker.snapshot().files_done;
        assert!(done >= 3, "{format:?}: only {done} files were finished");
    }
}

// ---- Whole archives ----

#[test]
fn a_cancel_removes_the_finished_files() {
    for format in FORMATS {
        let fx = Fixture::new();
        let archive = fx.archive(format);
        let dest = fx.used_dest();
        let before = tree(&dest);
        // The question comes with the last entry.
        let ask = |_: &Path| {
            fx.cancel.cancel();
            ConflictChoice::Replace
        };
        let res = fx.extract(&archive, &dest, false, Some(&ask));
        assert!(
            matches!(res, Err(RustyRarError::Cancelled)),
            "{format:?}: {res:?}"
        );
        fx.assert_some_were_finished(format);
        assert!(
            tree(&dest) == before,
            "{format:?}: {:?}",
            tree(&dest).keys()
        );
    }
}

#[test]
fn a_damaged_last_entry_removes_the_finished_files() {
    for format in FORMATS {
        let fx = Fixture::new();
        let archive = fx.damaged_archive(format);
        let dest = fx.used_dest();
        let before = tree(&dest);
        let res = fx.extract(&archive, &dest, true, None);
        assert!(
            !matches!(res, Ok(_) | Err(RustyRarError::Cancelled)),
            "{format:?}: {res:?}"
        );
        fx.assert_some_were_finished(format);
        assert!(
            tree(&dest) == before,
            "{format:?}: {:?}",
            tree(&dest).keys()
        );

        // Folders made for the destination go too, but not the one that was there.
        fs::create_dir(fx.path("there")).unwrap();
        assert!(
            fx.extract(&archive, &fx.path("there/new/dest"), true, None)
                .is_err()
        );
        assert_eq!(tree(&fx.path("there")).len(), 1, "{format:?}");
    }
}

#[test]
fn a_conflict_partway_removes_the_finished_files() {
    for format in FORMATS {
        let fx = Fixture::new();
        let archive = fx.archive(format);
        let dest = fx.used_dest();
        let before = tree(&dest);
        let res = fx.extract(&archive, &dest, false, None);
        assert!(
            matches!(res, Err(RustyRarError::AlreadyExists(_))),
            "{format:?}: {res:?}"
        );
        fx.assert_some_were_finished(format);
        assert!(
            tree(&dest) == before,
            "{format:?}: {:?}",
            tree(&dest).keys()
        );
    }
}

#[test]
fn a_panic_in_a_worker_removes_the_finished_files() {
    let fx = Fixture::new();
    let archive = fx.archive(ArchiveFormat::Zip);
    let dest = fx.used_dest();
    let before = tree(&dest);
    let ask = |_: &Path| -> ConflictChoice { panic!("expected by the test") };
    let res = catch_unwind(AssertUnwindSafe(|| {
        fx.extract(&archive, &dest, false, Some(&ask))
    }));
    assert!(res.is_err());
    fx.assert_some_were_finished(ArchiveFormat::Zip);
    assert!(tree(&dest) == before, "{:?}", tree(&dest).keys());
}

#[test]
fn skipped_entries_are_no_failure() {
    for format in FORMATS {
        let fx = Fixture::new();
        let archive = fx.archive(format);
        let dest = fx.used_dest();
        let summary = fx
            .extract(&archive, &dest, false, Some(&|_| ConflictChoice::Skip))
            .unwrap();
        assert_eq!(summary.skipped.len(), 1, "{format:?}");
        assert_eq!(
            fs::read_dir(dest.join("in/sub")).unwrap().count(),
            FILES,
            "{format:?}"
        );
        assert_eq!(
            fs::read_to_string(dest.join("z.bin")).unwrap(),
            "old",
            "{format:?}"
        );
    }
}

// ---- Single rules ----

#[test]
fn a_replaced_file_stays_complete() {
    let fx = Fixture::new();
    let dest = fx.used_dest();
    fs::write(dest.join("twice"), "old").unwrap();
    let ex = fx.open(&dest, Some(&replace));
    put(&ex, "z.bin", "new");
    put(&ex, "twice", "first");
    put(&ex, "twice", "second");
    // Nothing was there before these, however often they are replaced.
    put(&ex, "fresh", "first");
    put(&ex, "fresh", "second");
    put(&ex, "d/a", "one");
    put(&ex, "d\\a", "two");
    drop(ex);
    assert_eq!(fs::read_to_string(dest.join("z.bin")).unwrap(), "new");
    assert_eq!(fs::read_to_string(dest.join("twice")).unwrap(), "second");
    assert!(!dest.join("fresh").exists());
    assert!(!dest.join("d").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_replaced_under_another_spelling_is_removed() {
    let fx = Fixture::new();
    let dest = fx.used_dest();
    let before = tree(&dest);
    let ex = fx.open(&dest, Some(&replace));
    put(&ex, "A.txt", "one");
    put(&ex, "a.txt", "two");
    drop(ex);
    assert!(tree(&dest) == before);
}

#[test]
fn files_of_the_user_survive() {
    let fx = Fixture::new();
    let dest = fx.used_dest();
    let ex = fx.open(&dest, None);
    for name in ["d/swapped", "d/edited", "d/gone", "e/ours"] {
        put(&ex, name, "ours");
    }
    fs::write(fx.path("other"), "user").unwrap();
    fs::rename(fx.path("other"), dest.join("d/swapped")).unwrap();
    fs::write(dest.join("d/edited"), "changed by the user").unwrap();
    fs::remove_file(dest.join("d/gone")).unwrap();
    fs::write(dest.join("e/added"), "user").unwrap();
    drop(ex);
    assert_eq!(fs::read_to_string(dest.join("d/swapped")).unwrap(), "user");
    assert_eq!(
        fs::read_to_string(dest.join("d/edited")).unwrap(),
        "changed by the user"
    );
    assert_eq!(fs::read_to_string(dest.join("e/added")).unwrap(), "user");
    assert!(!dest.join("e/ours").exists());
}

#[test]
fn an_error_in_finish_removes_everything() {
    let fx = Fixture::new();
    let dest = fx.path("new");
    let ex = fx.open(&dest, None);
    ex.dir("d/empty", EntryMeta::default()).unwrap();
    put(&ex, "d/f", "x");
    fx.cancel.cancel();
    assert!(matches!(
        ex.finish(ArchiveFormat::Tar, 1),
        Err(RustyRarError::Cancelled)
    ));
    assert!(!dest.exists());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn links_are_removed_when_finish_fails() {
        let fx = Fixture::new();
        let dest = fx.used_dest();
        let ex = fx.open(&dest, None);
        put(&ex, "d/f", "x");
        ex.hardlink("d/hard", "d/f").unwrap();
        ex.symlink("d/soft", "f").unwrap();
        ex.symlink("to-mine", "in").unwrap();
        ex.symlink("last", "d").unwrap();
        // Takes a name that was free when the entry was read.
        fs::write(dest.join("last"), "user").unwrap();
        let before = {
            let mut tree = tree(&dest);
            tree.retain(|path, _| !path.starts_with(dest.join("d")));
            tree
        };
        let res = ex.finish(ArchiveFormat::Tar, 1);
        assert!(
            matches!(res, Err(RustyRarError::AlreadyExists(_))),
            "{res:?}"
        );
        // The file and the hard link. Symbolic links count once all of them are checked.
        assert_eq!(fx.tracker.snapshot().files_done, 2);
        assert!(tree(&dest) == before, "{:?}", tree(&dest).keys());
    }

    /// The links wait for `finish()`, so the files they replace can still be given back.
    #[test]
    fn a_file_replaced_by_a_link_comes_back() {
        for panics in [false, true] {
            let fx = Fixture::new();
            let dest = fx.used_dest();
            for name in ["hard", "soft"] {
                fs::write(dest.join(name), format!("old {name}")).unwrap();
            }
            symlink("in", dest.join("old-link")).unwrap();
            fs::write(dest.join("in/twice"), "old twice").unwrap();
            let before = tree(&dest);
            let finishing = AtomicBool::new(false);
            let ask = |p: &Path| {
                if p.ends_with("late") && finishing.load(Ordering::SeqCst) {
                    // Everything before this link is in place now.
                    assert_eq!(fs::read_link(dest.join("soft")).unwrap(), Path::new("d/f"));
                    assert_eq!(fs::read_to_string(dest.join("hard")).unwrap(), "new");
                    fs::remove_file(dest.join("late")).unwrap();
                    if panics {
                        panic!("expected by the test");
                    }
                    fx.cancel.cancel();
                }
                ConflictChoice::Replace
            };
            let ex = fx.open(&dest, Some(&ask));
            put(&ex, "d/f", "new");
            // A new file that a link replaces is removed, not given back.
            put(&ex, "d/x", "new");
            ex.symlink("d\\x", "f").unwrap();
            ex.hardlink("hard", "d/f").unwrap();
            ex.symlink("soft", "d/f").unwrap();
            ex.symlink("old-link", "d").unwrap();
            ex.symlink("in/twice", "one").unwrap();
            ex.symlink("in\\twice", "two").unwrap();
            ex.symlink("late", "d/f").unwrap();
            fs::write(dest.join("late"), "appeared").unwrap();
            finishing.store(true, Ordering::SeqCst);
            let res = catch_unwind(AssertUnwindSafe(|| ex.finish(ArchiveFormat::Tar, 1)));
            match res {
                Ok(res) => assert!(matches!(res, Err(RustyRarError::Cancelled)), "{res:?}"),
                Err(_) => assert!(panics),
            }
            assert!(
                tree(&dest) == before,
                "panics {panics}: {:?}",
                tree(&dest).keys()
            );
            assert_eq!(
                fs::read_link(dest.join("old-link")).unwrap(),
                Path::new("in")
            );
        }
    }

    /// The replaced file is removed on success, and that does not change the date of its folder.
    #[test]
    fn a_replaced_file_leaves_no_trace_on_success() {
        let fx = Fixture::new();
        let dest = fx.path("dest");
        let ex = fx.open(&dest, Some(&|_| ConflictChoice::Replace));
        let date = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        ex.dir(
            "d",
            EntryMeta {
                mode: None,
                modified: Some(date),
            },
        )
        .unwrap();
        put(&ex, "d/f", "new");
        put(&ex, "d/x", "new");
        ex.symlink("d\\x", "f").unwrap();
        ex.finish(ArchiveFormat::Tar, 1).unwrap();
        assert_eq!(fs::read_dir(dest.join("d")).unwrap().count(), 2);
        assert_eq!(
            fs::metadata(dest.join("d")).unwrap().modified().unwrap(),
            date
        );
    }

    /// The user puts a file where a link had replaced theirs: nothing of theirs is lost.
    #[test]
    fn a_file_swapped_in_for_a_link_survives() {
        let fx = Fixture::new();
        let dest = fx.used_dest();
        fs::write(dest.join("soft"), "before the link").unwrap();
        let ask = |p: &Path| {
            if p.ends_with("late") {
                fs::remove_file(dest.join("soft")).unwrap();
                fs::write(dest.join("soft"), "user").unwrap();
                fx.cancel.cancel();
            }
            ConflictChoice::Replace
        };
        let ex = fx.open(&dest, Some(&ask));
        ex.symlink("soft", "in").unwrap();
        ex.symlink("late", "in").unwrap();
        fs::write(dest.join("late"), "appeared").unwrap();
        assert!(ex.finish(ArchiveFormat::Tar, 1).is_err());
        assert_eq!(fs::read_to_string(dest.join("soft")).unwrap(), "user");
        let texts: Vec<_> = tree(&dest).into_values().flatten().collect();
        assert!(
            texts.contains(&b"before the link".to_vec()),
            "the old file is gone"
        );
    }

    /// The user moves a new folder away and leaves a link to it.
    #[test]
    fn a_link_is_not_followed() {
        let fx = Fixture::new();
        let dest = fx.used_dest();
        let ex = fx.open(&dest, None);
        put(&ex, "d/f", "x");
        put(&ex, "d/in/f", "x");
        fs::rename(dest.join("d"), fx.path("moved")).unwrap();
        symlink(fx.path("moved"), dest.join("d")).unwrap();
        drop(ex);
        assert!(fx.path("moved/f").exists());
        assert!(fx.path("moved/in/f").exists());
        assert!(dest.join("d").is_symlink());
    }

    /// The file cannot be removed, but the error is still the one that stopped the extraction.
    #[test]
    fn a_failed_clean_up_keeps_the_error() {
        let fx = Fixture::new();
        let dest = fx.used_dest();
        let ex = fx.open(&dest, None);
        put(&ex, "d/f", "x");
        put(&ex, "e/f", "x");
        fs::set_permissions(dest.join("d"), fs::Permissions::from_mode(0o555)).unwrap();
        fx.cancel.cancel();
        assert!(matches!(
            ex.finish(ArchiveFormat::Tar, 1),
            Err(RustyRarError::Cancelled)
        ));
        fs::set_permissions(dest.join("d"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(dest.join("d/f").exists());
        assert!(!dest.join("e").exists(), "the rest is still removed");
    }
}
