//! What is packed comes back: folders, files and links, also after more is added to the archive.
#![cfg(unix)]

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    OperationSummary, ProgressTracker, RustyRarError, add_entries_to_archive, create_archive,
    extract_archive,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const FORMATS: [ArchiveFormat; 4] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
    ArchiveFormat::TarGz,
];

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    /// The folder `src` with files, a folder and a link to a file.
    fn new() -> Self {
        let fx = Self {
            tmp: TempDir::new().unwrap(),
        };
        fx.write("src/a.txt", "first");
        fx.write("src/sub/b.txt", "second");
        symlink("a.txt", fx.path("src/to-file")).unwrap();
        fx
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn pack(&self, format: ArchiveFormat, input: &str) -> Result<PathBuf, RustyRarError> {
        let output = self.path(&format!("t.{}", format.extension()));
        let opts = CreateOptions {
            inputs: vec![self.path(input)],
            output_path: output.clone(),
            format,
            level: CompressionLevel::Fast,
            ..Default::default()
        };
        let summary = create_archive(&opts, &ProgressTracker::noop("t"), &CancelToken::new())?;
        // A note for each link without its target.
        let noted: Vec<&str> = summary.skipped.iter().map(|note| note.path.as_str()).collect();
        let expected = match input {
            "src" if fs::symlink_metadata(self.path("src/to-nothing")).is_ok() => {
                vec!["src/to-nothing"]
            }
            "src" => vec![],
            link => vec![link.trim_start_matches("src/")],
        };
        assert_eq!(noted, expected, "{:?}", summary.skipped);
        Ok(output)
    }

    fn add(&self, archive: &Path, input: &str) -> Result<OperationSummary, RustyRarError> {
        add_entries_to_archive(
            archive,
            &[self.path(input)],
            CompressionLevel::Fast,
            &ProgressTracker::noop("t"),
            &CancelToken::new(),
        )
    }

    /// Extract into the folder `name` and return what is there.
    fn extract(&self, archive: &Path, name: &str) -> BTreeMap<String, String> {
        let opts = ExtractOptions {
            archive_path: archive.to_path_buf(),
            target: ExtractTarget::Custom(self.path(name)),
            password: None,
            selected_entries: Vec::new(),
            overwrite: false,
            name_encoding: Default::default(),
        };
        let tracker = ProgressTracker::noop("t");
        let summary = extract_archive(&opts, 2, &tracker, &CancelToken::new()).unwrap();
        assert!(summary.skipped.is_empty(), "{:?}", summary.skipped);
        tree(&self.path(name))
    }
}

/// Everything in `dir`, with the content of the files and the targets of the links.
fn tree(dir: &Path) -> BTreeMap<String, String> {
    let entries = walkdir::WalkDir::new(dir).min_depth(1);
    let found = entries.into_iter().map(|entry| {
        let entry = entry.unwrap();
        let path = entry.path();
        let what = if entry.path_is_symlink() {
            format!("-> {}", fs::read_link(path).unwrap().display())
        } else if entry.file_type().is_dir() {
            "folder".to_owned()
        } else {
            fs::read_to_string(path).unwrap()
        };
        (path.strip_prefix(dir).unwrap().display().to_string(), what)
    });
    found.collect()
}

fn expected(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = entries.iter().map(|(name, what)| (name.to_string(), what.to_string()));
    owned.collect()
}

/// Add links to a folder and to nothing.
fn with_all_links() -> Fixture {
    let fx = Fixture::new();
    symlink("sub", fx.path("src/to-folder")).unwrap();
    symlink("gone", fx.path("src/to-nothing")).unwrap();
    fx
}

const PACKED: [(&str, &str); 7] = [
    ("src", "folder"),
    ("src/a.txt", "first"),
    ("src/sub", "folder"),
    ("src/sub/b.txt", "second"),
    ("src/to-file", "-> a.txt"),
    ("src/to-folder", "-> sub"),
    ("src/to-nothing", "-> gone"),
];

#[test]
fn a_folder_comes_back_with_its_links() {
    for format in FORMATS {
        let fx = with_all_links();
        let archive = fx.pack(format, "src").unwrap();
        assert_eq!(fx.extract(&archive, "out"), expected(&PACKED), "{format:?}");
        // A link itself is the input.
        for (name, target) in [("to-folder", "-> sub"), ("to-nothing", "-> gone")] {
            let archive = fx.pack(format, &format!("src/{name}")).unwrap();
            let found = fx.extract(&archive, name);
            assert_eq!(found, expected(&[(name, target)]), "{format:?}");
        }
    }
}

/// The creation tells already what will be missing after the extraction, and the reason is the right one.
#[test]
fn links_that_do_not_come_back_have_a_note() {
    for format in FORMATS {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        for (name, target) in [("abs", "/etc/hosts"), ("circle", "circle"), ("up", "../../../x")] {
            symlink(target, src.join(name)).unwrap();
        }
        let (tracker, cancel) = (ProgressTracker::noop("t"), CancelToken::new());
        let archive = tmp.path().join("a.zip");
        let opts = CreateOptions {
            inputs: vec![src],
            output_path: archive.clone(),
            format,
            ..Default::default()
        };
        let texts = |summary: OperationSummary| -> Vec<String> {
            let mut texts: Vec<_> =
                summary.skipped.into_iter().map(|n| format!("{}: {}", n.path, n.reason)).collect();
            texts.sort();
            texts
        };
        let created = texts(create_archive(&opts, &tracker, &cancel).unwrap());
        let opts = ExtractOptions {
            archive_path: archive,
            target: ExtractTarget::Custom(tmp.path().join("out")),
            password: None,
            selected_entries: Vec::new(),
            overwrite: false,
            name_encoding: Default::default(),
        };
        let extracted = texts(extract_archive(&opts, 2, &tracker, &cancel).unwrap());
        for (found, circle, outside) in [
            (&created, "leads in a circle", "is outside the archive"),
            (&extracted, "leads in a circle", "leads outside the destination"),
        ] {
            assert_eq!(found.len(), 3, "{format:?}: {found:?}");
            for (text, (name, reason)) in
                found.iter().zip([("abs", outside), ("circle", circle), ("up", outside)])
            {
                let is_right = text.starts_with(&format!("src/{name}: ")) && text.contains(reason);
                assert!(is_right, "{format:?}: {text}");
            }
        }
    }
}

#[test]
fn adding_keeps_what_is_there() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ] {
        let fx = with_all_links();
        let archive = fx.pack(format, "src").unwrap();
        fx.write("more/c.txt", "third");
        symlink("c.txt", fx.path("more/to-c")).unwrap();
        symlink("../src", fx.path("more/to-src")).unwrap();
        fx.add(&archive, "more").unwrap();
        // A folder that is there gets the new file.
        fx.write("other/src/d.txt", "fourth");
        fx.add(&archive, "other/src").unwrap();
        let mut all = expected(&PACKED);
        all.extend(expected(&[
            ("more", "folder"),
            ("more/c.txt", "third"),
            ("more/to-c", "-> c.txt"),
            ("more/to-src", "-> ../src"),
            ("src/d.txt", "fourth"),
        ]));
        assert_eq!(fx.extract(&archive, "out"), all, "{format:?}");
    }
}

#[test]
fn adding_a_file_that_is_there_changes_nothing() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ] {
        let fx = Fixture::new();
        let archive = fx.pack(format, "src").unwrap();
        let before = fs::read(&archive).unwrap();
        fx.write("other/src/a.txt", "another");
        let message = fx.add(&archive, "other/src").unwrap_err().to_string();
        assert!(message.contains("'src/a.txt'"), "{format:?}: {message}");
        assert!(!message.contains("rustyrar-add"), "{format:?}: {message}");
        assert_eq!(fs::read(&archive).unwrap(), before, "{format:?}");
    }
}

/// Adding does not unpack, so both files stay.
#[test]
fn a_name_twice_stays_twice() {
    let fx = Fixture::new();
    let archive = fx.path("twice.7z");
    let mut sevenz = sevenz_rust2::ArchiveWriter::create(&archive).unwrap();
    for text in ["first", "second!"] {
        let entry = sevenz_rust2::ArchiveEntry::new_file("d/a.txt");
        sevenz.push_archive_entry(entry, Some(text.as_bytes())).unwrap();
    }
    sevenz.finish().unwrap();
    fx.write("more.txt", "more");

    fx.add(&archive, "more.txt").unwrap();
    let listing = rustyrar_core::list_archive(&archive, None).unwrap();
    let found: Vec<_> = listing.entries.iter().map(|e| (e.path.as_str(), e.size)).collect();
    assert_eq!(found, [("d/a.txt", 5), ("d/a.txt", 7), ("more.txt", 4)]);
}
