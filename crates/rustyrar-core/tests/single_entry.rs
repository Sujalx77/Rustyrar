//! One entry of an archive, extracted on its own.
#![cfg(target_os = "macos")]

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    ExtractedEntry, MIN_EVENT_GAP, PreviewContent, ProgressTracker, RustyRarError, SevenZAdvanced,
    create_archive, extract_archive, extract_entry_to, list_archive, preview_entry,
    sevenz_defaults,
};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

/// Longer than the time without progress events that every tracker keeps between two of them.
const GAP: Duration = MIN_EVENT_GAP.saturating_mul(2);

const MARK: &[u8] = b"0083;00000000;Test;";
const QUARANTINE: &str = "com.apple.quarantine";
/// 2020-01-01 00:00:00 UTC.
const DATE: u32 = 1_577_836_800;
/// Spaces, a pattern, a leading `-` and letters that are not ASCII.
const ODD: &str = "-x *[1] [ä] ö?.txt";
const SCRIPT: &[u8] = b"#!/bin/sh\n";

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self(TempDir::new().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    /// Files whose names start in the same way, a script with its details, and a link.
    fn source(&self) -> PathBuf {
        for name in ["a", "ab", "d.txt", "d/x", "d/in/y", "d/in/yy"] {
            self.write(&format!("src/{name}"), name.as_bytes());
        }
        self.write(&format!("src/{ODD}"), b"odd");
        let script = self.write("src/d/run.sh", SCRIPT);
        if !self.path("src/d/link").exists() {
            symlink("run.sh", self.path("src/d/link")).unwrap();
        }
        for (path, mode) in [(script, 0o750), (self.path("src/d/in"), 0o700)] {
            let file = File::open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(DATE.into()))
                .unwrap();
            file.set_permissions(fs::Permissions::from_mode(mode))
                .unwrap();
        }
        self.path("src")
    }

    /// Everything in the source, packed by RustyRAR.
    fn pack(
        &self,
        name: &str,
        format: ArchiveFormat,
        password: Option<&str>,
        advanced: Option<SevenZAdvanced>,
    ) -> PathBuf {
        let mut inputs: Vec<PathBuf> = fs::read_dir(self.source())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        inputs.sort();
        self.pack_inputs(name, format, inputs, password, advanced)
    }

    fn pack_inputs(
        &self,
        name: &str,
        format: ArchiveFormat,
        inputs: Vec<PathBuf>,
        password: Option<&str>,
        advanced: Option<SevenZAdvanced>,
    ) -> PathBuf {
        let opts = CreateOptions {
            inputs,
            output_path: self.path(name),
            format,
            level: CompressionLevel::Fast,
            password: password.map(str::to_owned),
            threads: 2,
            volume_size: None,
            advanced,
            overwrite: true,
        };
        let tracker = ProgressTracker::noop("create");
        create_archive(&opts, &tracker, &CancelToken::new())
            .unwrap()
            .output_path
    }

    /// Extract one entry into the folder `out`, and return where it is.
    fn one(
        &self,
        archive: &Path,
        entry: &str,
        password: Option<&str>,
    ) -> Result<PathBuf, RustyRarError> {
        self.one_with_report(archive, entry, password)
            .map(|found| found.path)
    }

    fn one_with_report(
        &self,
        archive: &Path,
        entry: &str,
        password: Option<&str>,
    ) -> Result<ExtractedEntry, RustyRarError> {
        let tracker = ProgressTracker::noop("extract");
        extract_entry_to(
            archive,
            entry,
            password,
            &self.path("out"),
            &tracker,
            &CancelToken::new(),
        )
    }

    /// The names in the folder `out`, also of temporary files.
    fn out(&self) -> Vec<String> {
        tree(&self.path("out")).into_keys().collect()
    }

    /// It must fail with this text, and leave nothing.
    fn assert_refused(&self, archive: &Path, entry: &str, text: &str) {
        let error = self.one(archive, entry, None).expect_err(entry).to_string();
        assert!(
            error.contains(text) && error.contains(entry),
            "'{entry}': {error}"
        );
        assert!(!self.path("out").exists(), "'{entry}'");
    }
}

fn mark(path: &Path) {
    xattr::set(path, QUARANTINE, MARK).unwrap();
}

#[derive(Debug, PartialEq)]
struct Found {
    mode: u32,
    date: i64,
    mark: Option<Vec<u8>>,
    content: Vec<u8>,
}

/// Everything below `root`. A link has its target as its content, and is not followed.
fn tree(root: &Path) -> BTreeMap<String, Found> {
    if !root.exists() {
        return BTreeMap::new();
    }
    walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .map(|e| {
            let e = e.unwrap();
            let meta = e.metadata().unwrap();
            let content = if meta.is_dir() {
                b"folder".to_vec()
            } else if meta.is_symlink() {
                fs::read_link(e.path())
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                fs::read(e.path()).unwrap()
            };
            let found = Found {
                mode: meta.mode(),
                date: if meta.is_symlink() { 0 } else { meta.mtime() },
                mark: if meta.is_symlink() {
                    None
                } else {
                    xattr::get(e.path(), QUARANTINE).unwrap()
                },
                content,
            };
            (
                e.path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
                found,
            )
        })
        .collect()
}

/// Extract each entry on its own, and compare it with what the whole archive gives. Returns that.
fn check(archive: &Path, password: Option<&str>, has_dates: bool) -> BTreeMap<String, Found> {
    mark(archive);
    let tmp = TempDir::new().unwrap();
    let full = tmp.path().join("full");
    let opts = ExtractOptions {
        archive_path: archive.to_path_buf(),
        target: ExtractTarget::Custom(full.clone()),
        password: password.map(str::to_owned),
        selected_entries: Vec::new(),
        overwrite: true,
        name_encoding: Default::default(),
    };
    let tracker = ProgressTracker::noop("extract");
    let summary = extract_archive(&opts, 0, &tracker, &CancelToken::new()).unwrap();
    let whole = tree(&full);
    let undated = |mut found: Found| {
        if !has_dates {
            found.date = 0;
        }
        found
    };
    let whole: BTreeMap<_, _> = whole
        .into_iter()
        .map(|(name, f)| (name, undated(f)))
        .collect();
    let listing = list_archive(archive, password).unwrap();
    assert!(!listing.entries.is_empty());
    for (i, entry) in listing.entries.iter().enumerate() {
        let name = entry.path.as_str();
        let Some(expected) = whole.get(name) else {
            // The links of this ISO have no target that can be read.
            let error = Fixture::new()
                .one(archive, name, password)
                .unwrap_err()
                .to_string();
            assert!(
                name == "d/link" && error.contains("leads outside"),
                "{name}: {error}"
            );
            continue;
        };
        if expected.mode & 0o170_000 == 0o120_000 {
            continue; // See `a_link_alone`.
        }
        let context = format!("{} '{name}'", archive.display());
        let dir = tmp.path().join(i.to_string());
        let tracker = ProgressTracker::noop("extract");
        let cancel = CancelToken::new();
        let found = extract_entry_to(archive, name, password, &dir, &tracker, &cancel);
        let ExtractedEntry { path, skipped } = found.unwrap_or_else(|e| panic!("{context}: {e}"));
        assert_eq!(path, dir.join(name), "{context}");
        // The entry itself and what is in it, and the folders on the way, which have no details.
        let is_in = |path: &str| path == name || path.starts_with(&format!("{name}/"));
        // What a full extraction reports, without the other entries.
        let is_other = |path: &str| !is_in(path) && listing.entries.iter().any(|e| e.path == path);
        let reported: Vec<_> = summary
            .skipped
            .iter()
            .filter(|s| !is_other(&s.path))
            .cloned()
            .collect();
        assert_eq!(skipped, reported, "{context}");
        let is_above = |path: &str| name.starts_with(&format!("{path}/"));
        let mut got = tree(&dir);
        got.retain(|path, found| {
            assert_eq!(
                found.mark.is_some(),
                found.mode & 0o170_000 != 0o120_000,
                "{context}: {path}"
            );
            !is_above(path)
        });
        let got: Vec<_> = got
            .into_iter()
            .map(|(path, found)| (path, undated(found)))
            .collect();
        let expected: Vec<_> = whole.iter().filter(|(path, _)| is_in(path)).collect();
        assert!(
            got.iter().map(|(path, found)| (path, found)).eq(expected),
            "{context}: {got:?}"
        );
    }
    whole
        .into_iter()
        .map(|(name, found)| (composed(&name), found))
        .collect()
}

/// libarchive gives names whose accents follow the letters.
fn composed(name: &str) -> String {
    name.replace("a\u{308}", "ä").replace("o\u{308}", "ö")
}

/// See that the comparison was with something that has the details of the source.
fn assert_details(whole: &BTreeMap<String, Found>) {
    let script = &whole["d/run.sh"];
    assert_eq!((script.mode & 0o7777, script.date), (0o750, DATE.into()));
    assert_eq!(script.content, SCRIPT);
    assert_eq!(whole[ODD].content, b"odd");
    assert!(whole.contains_key("d/in/yy"));
}

#[test]
fn single_entry_keeps_details_in_own_formats() {
    use ArchiveFormat::{SevenZ, Tar, TarGz, TarZst, Zip};
    for format in [Zip, SevenZ, Tar, TarGz, TarZst] {
        let fx = Fixture::new();
        let archive = fx.pack(&format!("t.{}", format.extension()), format, None, None);
        assert_details(&check(&archive, None, true));
    }
}

#[test]
fn single_entry_keeps_details_with_a_password() {
    let fx = Fixture::new();
    let defaults = sevenz_defaults(CompressionLevel::Fast, 1000);
    let hidden = SevenZAdvanced {
        encrypt_names: true,
        ..defaults
    };
    let open = SevenZAdvanced {
        encrypt_names: false,
        ..hidden.clone()
    };
    for (name, format, advanced) in [
        ("t.zip", ArchiveFormat::Zip, None),
        ("t.7z", ArchiveFormat::SevenZ, Some(open)),
        ("hidden.7z", ArchiveFormat::SevenZ, Some(hidden)),
    ] {
        let archive = fx.pack(name, format, Some("right"), advanced);
        assert_details(&check(&archive, Some("right"), true));
        assert_password_errors(&archive, "d/run.sh");
    }
}

fn assert_password_errors(archive: &Path, entry: &str) {
    let fx = Fixture::new();
    let error = fx.one(archive, entry, None).unwrap_err();
    assert!(
        matches!(error, RustyRarError::PasswordRequired),
        "{error:?}"
    );
    // An empty password is none, as in the other functions.
    let error = fx.one(archive, entry, Some("")).unwrap_err();
    assert!(
        matches!(error, RustyRarError::PasswordRequired),
        "{error:?}"
    );
    let error = fx.one(archive, entry, Some("wrong")).unwrap_err();
    assert!(matches!(error, RustyRarError::InvalidPassword), "{error:?}");
    assert!(!fx.path("out").exists());
}

/// The formats that hold one file, without a name.
#[test]
fn single_entry_of_a_compressed_file() {
    let fx = Fixture::new();
    let input = fx.write("a [1].txt", b"text");
    for format in [ArchiveFormat::Gz, ArchiveFormat::Zst] {
        let name = format!("a [1].txt.{}", format.extension());
        fx.pack_inputs(&name, format, vec![input.clone()], None, None);
    }
    for ext in ["gz", "zst"] {
        let archive = fx.path(&format!("a [1].txt.{ext}"));
        assert_eq!(
            check(&archive, None, false)["a [1].txt"].content,
            b"text",
            "{ext}"
        );
        let error = fx.one(&archive, "other", None).unwrap_err();
        assert!(
            matches!(&error, RustyRarError::EntryNotFound(name) if name == "other"),
            "{error}"
        );
        assert!(!fx.path("out").exists());
    }
}

// ---- RAR, LHA and CAB, which no tool here can make ----

/// `some data` with the encryption of RAR 5 and the password "right", and the value that tells
/// whether a password is right. See `keep_intact.rs`.
const LOCKED_RAR5: [u8; 16] = 0x5d1eb5418c472f31e7755afee905d473u128.to_be_bytes();
const RAR5_CHECK: [u8; 12] = [
    0x66, 0xd0, 0x41, 0x46, 2, 0x34, 0xc8, 0x8c, 0xb9, 0x54, 0x97, 0x5b,
];
/// The files `a` and `b` with `some data`, in the older format with encrypted headers.
const LOCKED_HEADERS: &[u8] = b"\
    \x52\x61\x72\x21\x1a\x07\x00\xce\x99\x73\x80\x00\x0d\x00\x00\x00\x00\x00\x00\x00\x01\x02\x03\x04\
    \x05\x06\x07\x08\x1f\x44\xbb\x93\xa2\x9d\xf1\xdf\x42\x81\x08\xfc\x35\xfb\xf9\x5d\x20\x08\xff\x08\
    \xe7\x9a\x93\x19\x5a\xf7\x91\x7b\x66\xfd\x8d\xe0\x5c\x89\x99\xb5\x73\x2c\xad\x7b\xc4\x85\x49\x1e\
    \x8b\xdc\xba\x78\x58\x5d\xd1\x1b\xa7\x4d\x5b\xb2\xed\xd1\x58\xe0\x3a\x22\xd0\xa1\x01\x02\x03\x04\
    \x05\x06\x07\x08\x92\x60\x5e\xbb\xc0\x09\x19\x20\x7d\x0c\xf4\x59\x5f\x22\xd3\x05\x3a\x06\x04\x77\
    \x3d\x26\x90\xf1\x92\x63\x89\x50\xa2\xb3\x50\xa3\x2f\x40\x74\xdb\x57\x47\xa8\x14\xef\x10\xb4\xeb\
    \x64\xfb\xc9\x60\x58\x5d\xd1\x1b\xa7\x4d\x5b\xb2\xed\xd1\x58\xe0\x3a\x22\xd0\xa1\x01\x02\x03\x04\
    \x05\x06\x07\x08\xa9\x70\x26\x89\xd3\xdc\xf7\xf4\x6b\x6a\x46\x3d\x8c\x04\x1c\x97\
    ";

#[derive(Clone, Copy)]
enum Rar<'a> {
    File(&'a [u8]),
    Folder,
    /// Holds `some data`.
    Locked,
    /// 1 is a symbolic link, 4 a hard link, 5 a copy of another file.
    Redirect(u8, &'a str),
}

fn vint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n > 0x7f {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out
}

/// A RAR 5 archive without compression.
fn rar(solid: bool, entries: &[(&str, Rar<'_>)]) -> Vec<u8> {
    let block = |header: &[u8]| {
        let body = [vint(header.len()), header.to_vec()].concat();
        [crc32fast::hash(&body).to_le_bytes().to_vec(), body].concat()
    };
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    out.extend(block(&[1, 0, if solid { 4 } else { 0 }]));
    for (name, kind) in entries {
        let (data, stored, attr, record): (&[u8], &[u8], usize, Vec<u8>) = match kind {
            Rar::File(data) => (data, data, 0o100_750, Vec::new()),
            Rar::Folder => (b"", b"", 0o040_700, Vec::new()),
            Rar::Locked => {
                let salt_and_start: Vec<u8> = (1..=32).collect();
                let record = [&[1, 0, 1, 5][..], &salt_and_start, &RAR5_CHECK].concat();
                (b"some data", &LOCKED_RAR5, 0o100_750, record)
            }
            Rar::Redirect(kind, target) => {
                let head = vec![5, *kind, 0, target.len() as u8];
                (
                    b"",
                    b"",
                    0o100_750,
                    [head, target.as_bytes().to_vec()].concat(),
                )
            }
        };
        let extra = if record.is_empty() {
            record
        } else {
            [vint(record.len()), record].concat()
        };
        let is_folder = u8::from(matches!(kind, Rar::Folder));
        let header = [
            vec![2, 1 | 2],
            vint(extra.len()),
            vint(stored.len()),
            vec![2 | 4 | is_folder],
            vint(data.len()),
            vint(attr),
            DATE.to_le_bytes().to_vec(),
            crc32fast::hash(data).to_le_bytes().to_vec(),
            vec![0, 1],
            vint(name.len()),
            name.as_bytes().to_vec(),
            extra,
        ]
        .concat();
        out.extend(block(&header));
        out.extend(stored);
    }
    out.extend(block(&[5, 0, 0]));
    out
}

const RAR_FILES: [(&str, Rar<'_>); 8] = [
    ("a", Rar::File(b"a")),
    ("ab", Rar::File(b"ab")),
    (ODD, Rar::File(b"odd")),
    ("d.txt", Rar::File(b"text")),
    ("d/in/y", Rar::File(b"y")),
    ("d/in/yy", Rar::File(b"yy")),
    ("d/in", Rar::Folder),
    ("d/run.sh", Rar::File(SCRIPT)),
];

#[test]
fn single_entry_keeps_details_in_rar() {
    let fx = Fixture::new();
    for solid in [false, true] {
        assert_details(&check(
            &fx.write("t.rar", &rar(solid, &RAR_FILES)),
            None,
            true,
        ));

        let locked = [&RAR_FILES[..], &[("d/secret", Rar::Locked)]].concat();
        let archive = fx.write("locked.rar", &rar(solid, &locked));
        let whole = check(&archive, Some("right"), true);
        assert_details(&whole);
        assert_eq!(whole["d/secret"].content, b"some data");
        assert_password_errors(&archive, "d/secret");
    }
    let archive = fx.write("headers.rar", LOCKED_HEADERS);
    assert_eq!(
        check(&archive, Some("right"), true)["b"].content,
        b"some data"
    );
    assert_password_errors(&archive, "b");
}

// ---- What is selected, and where it ends up ----

fn tar_of(path: &Path, entries: &[(&str, tar::EntryType, &str)]) -> PathBuf {
    let mut tar = tar::Builder::new(File::create(path).unwrap());
    for (name, kind, content) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o755);
        header.set_mtime(DATE.into());
        header.set_entry_type(*kind);
        let mut data = "";
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_link_name_literal(content).unwrap();
        } else {
            data = content;
        }
        header.set_size(data.len() as u64);
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        tar.append(&header, data.as_bytes()).unwrap();
    }
    tar.finish().unwrap();
    path.to_path_buf()
}

use tar::EntryType::{Directory, Fifo, Link, Regular, Symlink};

#[test]
fn a_folder_comes_with_everything_in_it() {
    let fx = Fixture::new();
    // The folder has no entry of its own.
    let files = [
        ("d/a", Regular, "1"),
        ("d/in/b", Regular, "2"),
        ("d.txt", Regular, "3"),
        ("da", Regular, "4"),
    ];
    let archive = tar_of(&fx.path("t.tar"), &files);
    assert_eq!(fx.one(&archive, "d", None).unwrap(), fx.path("out/d"));
    assert_eq!(fx.out(), ["d", "d/a", "d/in", "d/in/b"]);
    let fx = Fixture::new();
    assert_eq!(
        fx.one(&archive, "d/in/", None).unwrap(),
        fx.path("out/d/in")
    );
    assert_eq!(fx.out(), ["d", "d/in", "d/in/b"]);
}

#[test]
fn a_missing_entry_is_named() {
    let fx = Fixture::new();
    let archive = tar_of(&fx.path("t.tar"), &[("d/ab", Regular, "1")]);
    for name in ["a", "d/a", "D/ab", "d/ab/c", "*", ""] {
        let error = fx.one(&archive, name, None).unwrap_err();
        assert!(
            matches!(&error, RustyRarError::EntryNotFound(n) if n == name),
            "{name}: {error}"
        );
        assert!(!fx.path("out").exists());
    }
}

#[test]
fn nothing_is_overwritten() {
    let fx = Fixture::new();
    let files = [
        ("a.txt", Regular, "new"),
        ("d/a.txt", Regular, "new"),
        ("d/b", Regular, "new"),
    ];
    let archive = tar_of(&fx.path("t.tar"), &files);
    fx.write("out/a.txt", b"mine");
    fx.write("out/a 2.txt", b"mine too");
    assert_eq!(
        fx.one(&archive, "a.txt", None).unwrap(),
        fx.path("out/a 3.txt")
    );
    assert_eq!(
        fx.one(&archive, "a.txt", None).unwrap(),
        fx.path("out/a 4.txt")
    );
    fs::create_dir(fx.path("out/a 5.txt")).unwrap();
    assert_eq!(
        fx.one(&archive, "a.txt", None).unwrap(),
        fx.path("out/a 6.txt")
    );
    let read = |name: &str| fs::read_to_string(fx.path(name)).unwrap();
    assert_eq!(
        [read("out/a.txt"), read("out/a 2.txt"), read("out/a 3.txt")],
        ["mine", "mine too", "new"]
    );

    // A folder joins the one that is there.
    fx.write("out/d/a.txt", b"mine");
    assert_eq!(fx.one(&archive, "d", None).unwrap(), fx.path("out/d"));
    assert_eq!(
        [read("out/d/a.txt"), read("out/d/a 2.txt"), read("out/d/b")],
        ["mine", "new", "new"]
    );

    // A file has the name of the folder.
    let fx = Fixture::new();
    fx.write("out/d", b"mine");
    for entry in ["d", "d/b"] {
        let error = fx.one(&archive, entry, None).unwrap_err().to_string();
        assert!(error.contains("is not a folder"), "{error}");
        assert_eq!(fx.out(), ["d"]);
    }
}

#[test]
fn the_last_entry_of_a_name_wins() {
    let fx = Fixture::new();
    // Both spellings are listed as `d/a`.
    let names = [
        ("d/a", "first"),
        ("d\\a", "second"),
        ("d/a", "third"),
        ("d/ab", "other"),
    ];
    let tar = tar_of(
        &fx.path("t.tar"),
        &names.map(|(name, text)| (name, Regular, text)),
    );
    let mut zip = zip::ZipWriter::new(File::create(fx.path("t.zip")).unwrap());
    for (name, text) in [
        ("d/a", "first"),
        ("d/ab", "other"),
        ("d\\a", "second"),
        ("e/a", "third"),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    // The writer refuses a name that it has already.
    let bytes = fs::read(fx.path("t.zip")).unwrap();
    let text = bytes
        .iter()
        .map(|b| char::from(*b))
        .collect::<String>()
        .replace("e/a", "d/a");
    let zip = fx.write("t.zip", &text.chars().map(|c| c as u8).collect::<Vec<u8>>());
    for archive in [tar, zip] {
        let preview = preview_entry(&archive, "d/a", None).unwrap();
        assert!(
            matches!(&preview, PreviewContent::Text { text, .. } if text == "third"),
            "{preview:?}"
        );
        for _ in 0..5 {
            let fx = Fixture::new();
            let path = fx.one(&archive, "d/a", None).unwrap();
            assert_eq!(path, fx.path("out/d/a"));
            assert_eq!(fs::read(path).unwrap(), b"third", "{}", archive.display());
            assert_eq!(fx.out(), ["d", "d/a"], "{}", archive.display());
        }
    }

    // The last one is what counts, also if it is skipped.
    let fx = Fixture::new();
    let kinds = [
        ("x", Regular, "file"),
        ("x", Symlink, "/etc"),
        ("y", Symlink, "/etc"),
        ("y", Regular, "file"),
    ];
    let archive = tar_of(&fx.path("t.tar"), &kinds);
    fx.assert_refused(&archive, "x", "leads outside");
    assert_eq!(
        fs::read(fx.one(&archive, "y", None).unwrap()).unwrap(),
        b"file"
    );
}

#[test]
fn an_entry_that_is_skipped_is_an_error() {
    let fx = Fixture::new();
    let archive = tar_of(
        &fx.path("t.tar"),
        &[
            ("a", Regular, "text"),
            ("out", Symlink, "../../secret"),
            ("root", Symlink, "/etc/passwd"),
            ("pipe", Fifo, ""),
            ("hard", Link, "a"),
            ("d", Directory, ""),
            ("d/pipe", Fifo, ""),
        ],
    );
    fx.assert_refused(&archive, "out", "leads outside");
    fx.assert_refused(&archive, "root", "leads outside");
    fx.assert_refused(&archive, "pipe", "devices and pipes");
    fx.assert_refused(&archive, "d/pipe", "devices and pipes");
    fx.assert_refused(&archive, "hard", "link to 'a', which was not extracted");
    // An older folder with the name of the link is not the entry.
    fs::create_dir_all(fx.path("out/root")).unwrap();
    assert!(fx.one(&archive, "root", None).is_err());
    assert_eq!(fx.out(), ["root"]);

    let fx = Fixture::new();
    let copy = [
        ("a", Rar::File(b"text")),
        ("copy", Rar::Redirect(5, "a")),
        ("out", Rar::Redirect(1, "/etc")),
    ];
    let archive = fx.write("t.rar", &rar(false, &copy));
    fx.assert_refused(&archive, "copy", "stored only as a reference");
    fx.assert_refused(&archive, "out", "leads outside");
}

#[test]
fn what_is_left_out_of_a_folder_is_reported() {
    let fx = Fixture::new();
    let mut data = fs::read(tar_of(
        &fx.path("t.tar"),
        &[
            ("other", Symlink, "/etc"),
            ("d/a", Regular, "text"),
            ("d/out", Symlink, "/etc"),
            ("d/pipe", Fifo, ""),
            ("dd/pipe", Fifo, ""),
        ],
    ))
    .unwrap();
    // Something after the end is noted for the whole archive.
    data.extend(b"more");
    let archive = fx.write("t.tar", &data);
    let found = fx.one_with_report(&archive, "d", None).unwrap();
    assert_eq!(found.path, fx.path("out/d"));
    assert_eq!(fx.out(), ["d", "d/a"]);
    let mut skipped: Vec<_> = found
        .skipped
        .iter()
        .map(|s| (s.path.as_str(), s.reason.as_str()))
        .collect();
    skipped.sort();
    assert_eq!(
        skipped,
        [
            ("d/out", "link to '/etc' leads outside the destination"),
            ("d/pipe", "devices and pipes are not extracted"),
            (
                "t.tar",
                "extra data after the end of the archive was ignored"
            ),
        ]
    );
    let found = fx.one_with_report(&archive, "d/a", None).unwrap();
    assert_eq!(found.skipped.len(), 1);
    assert_eq!(found.skipped[0].path, "t.tar");
}

#[test]
fn a_lost_mark_is_reported() {
    let fx = Fixture::new();
    let archive = tar_of(&fx.path("t.tar"), &[("a", Regular, "text")]);
    mark(&archive);
    // The mark of the archive cannot be read.
    let mut chmod = Command::new("chmod");
    chmod
        .args(["+a", "everyone deny readextattr"])
        .arg(&archive);
    assert!(chmod.status().unwrap().success());
    let found = fx.one_with_report(&archive, "a", None).unwrap();
    assert_eq!(fs::read(found.path).unwrap(), b"text");
    assert_eq!(found.skipped.len(), 1);
    assert!(
        found.skipped[0].reason.contains("mark could not be kept"),
        "{:?}",
        found.skipped
    );
}

/// A link without what it leads to is a path to nothing.
#[test]
fn a_link_alone() {
    let fx = Fixture::new();
    let files = [
        ("d/a", Regular, "text"),
        ("d/link", Symlink, "a"),
        ("up", Symlink, "d/a"),
    ];
    let archive = tar_of(&fx.path("t.tar"), &files);
    fx.assert_refused(&archive, "up", "link to 'd/a'");
    fx.assert_refused(&archive, "d/link", "link to 'a'");
    // With its folder it leads somewhere.
    assert_eq!(fx.one(&archive, "d", None).unwrap(), fx.path("out/d"));
    assert_eq!(fs::read(fx.path("out/d/link")).unwrap(), b"text");
    assert_eq!(fx.one(&archive, "up", None).unwrap(), fx.path("out/up"));
    // Renamed, since the name is taken now.
    assert_eq!(fx.one(&archive, "up", None).unwrap(), fx.path("out/up 2"));
    assert_eq!(
        fs::read_link(fx.path("out/up 2")).unwrap(),
        Path::new("d/a")
    );
}

#[test]
fn details_that_cannot_be_set_do_not_hide_the_file() {
    let fx = Fixture::new();
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(1);
    // Later than the system can store.
    header
        .as_old_mut()
        .mtime
        .copy_from_slice(b"\x80\0\0\0\x7f\xff\xff\xff\xff\xff\xff\xff");
    let mut tar = tar::Builder::new(File::create(fx.path("t.tar")).unwrap());
    header.as_old_mut().name[0] = b'a';
    header.set_cksum();
    tar.append(&header, &b"a"[..]).unwrap();
    tar.finish().unwrap();
    assert_eq!(
        fx.one(&fx.path("t.tar"), "a", None).unwrap(),
        fx.path("out/a")
    );
}

#[test]
fn cancel_leaves_nothing() {
    let fx = Fixture::new();
    let archive = tar_of(&fx.path("t.tar"), &[("a", Regular, "text")]);
    let cancel = CancelToken::new();
    cancel.cancel();
    let tracker = ProgressTracker::noop("extract");
    let result = extract_entry_to(&archive, "a", None, &fx.path("out"), &tracker, &cancel);
    assert!(
        matches!(result, Err(RustyRarError::Cancelled)),
        "{result:?}"
    );
    assert!(!fx.path("out").exists());
}

/// Both the solid 7Z, where another file has to be unpacked first, and the TAR are cancelled when
/// a part of the entry is on the disk.
#[test]
fn cancel_while_writing_leaves_nothing() {
    const LEN: usize = 8 << 20;
    let fx = Fixture::new();
    let inputs = vec![fx.write("a", &[1; 100_000]), fx.write("b", &vec![2; LEN])];
    for format in [ArchiveFormat::SevenZ, ArchiveFormat::Tar] {
        let defaults = sevenz_defaults(CompressionLevel::Fast, 1 << 30);
        let solid = SevenZAdvanced {
            solid_block_size: 1 << 30,
            ..defaults
        };
        let name = format!("t.{}", format.extension());
        let archive = fx.pack_inputs(&name, format, inputs.clone(), None, Some(solid));
        if format == ArchiveFormat::SevenZ {
            let mut file = File::open(&archive).unwrap();
            let header = sevenz_rust2::Archive::read(&mut file, &sevenz_rust2::Password::empty());
            assert_eq!(header.unwrap().blocks.len(), 1);
        }

        let cancel = CancelToken::new();
        // How much was done, and how large the temporary file was.
        let (at, on_disk) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (done, size, token, out) =
            (at.clone(), on_disk.clone(), cancel.clone(), fx.path("out"));
        // Progress is throttled.
        let tracker = ProgressTracker::new("extract", 0, 0, move |event| {
            std::thread::sleep(GAP);
            // The first piece can still be in the buffer.
            if event.bytes_done >= 1 << 16 && !token.is_cancelled() {
                let files = fs::read_dir(&out)
                    .unwrap()
                    .map(|e| e.unwrap().metadata().unwrap().len());
                size.store(files.sum(), Ordering::SeqCst);
                done.store(event.bytes_done, Ordering::SeqCst);
                token.cancel();
            }
        });
        std::thread::sleep(GAP);
        let result = extract_entry_to(&archive, "b", None, &fx.path("out"), &tracker, &cancel);
        let at = at.load(Ordering::SeqCst);
        assert!(at > 0 && at < LEN as u64, "{name}: cancelled at {at}");
        assert!(
            on_disk.load(Ordering::SeqCst) > 0,
            "{name}: nothing was written yet"
        );
        assert!(
            matches!(result, Err(RustyRarError::Cancelled)),
            "{name}: {result:?}"
        );
        assert!(!fx.path("out").exists(), "{name}: {:?}", fx.out());
    }
}
