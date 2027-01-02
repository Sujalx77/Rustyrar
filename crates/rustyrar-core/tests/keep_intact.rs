//! Extraction keeps files as they were packed: permissions, dates, links and whole content.
#![cfg(unix)]

use rustyrar_core::extract_out::ConflictHandler;
use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, ConflictChoice, CreateOptions, ExtractOptions,
    ExtractTarget, MIN_EVENT_GAP, OperationSummary, PreviewContent, ProgressEvent, ProgressPhase,
    ProgressTracker, RustyRarError, SevenZAdvanced, create_archive, extract_archive_with,
    extract_entry_to, list_archive, preview_entry, sevenz_defaults, test_archive,
};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

/// Longer than the time without progress events that every tracker keeps between two of them.
const GAP: Duration = MIN_EVENT_GAP.saturating_mul(2);

const ITEMS: [&str; 3] = ["run.sh", "link", "ro"];

/// 2020-01-01 00:00:00 UTC.
const DATE: i64 = 1_577_836_800;

struct Fixture {
    tmp: TempDir,
}

impl Drop for Fixture {
    /// Read-only folders would stop the temporary folder from being deleted.
    fn drop(&mut self) {
        for entry in walkdir::WalkDir::new(self.tmp.path()).into_iter().flatten() {
            if entry.file_type().is_dir() {
                let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755));
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// `run.sh`, `link -> run.sh` and the read-only folder `ro` with `f.txt`.
    fn source(&self) -> PathBuf {
        let src = self.path("src");
        fs::create_dir_all(src.join("ro")).unwrap();
        fs::write(src.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::write(src.join("ro/f.txt"), "inside").unwrap();
        symlink("run.sh", src.join("link")).unwrap();
        for (name, mode) in [("run.sh", 0o755), ("ro", 0o555)] {
            let file = File::open(src.join(name)).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(DATE as u64))
                .unwrap();
            file.set_permissions(fs::Permissions::from_mode(mode))
                .unwrap();
        }
        src
    }

    /// Pack `items` of the source with a system tool.
    fn pack(&self, archive: &str, tool: &str, args: &[&str], items: &[&str]) -> PathBuf {
        let archive = self.path(archive);
        let out = Command::new(tool)
            .args(args)
            .arg(&archive)
            .args(items)
            .current_dir(self.source())
            .env("COPYFILE_DISABLE", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{tool}: {out:?}");
        archive
    }

    /// Pack one file, named `a.txt`, with RustyRAR.
    fn create(&self, format: ArchiveFormat, data: &[u8], password: Option<&str>) -> PathBuf {
        let input = self.path("a.txt");
        fs::write(&input, data).unwrap();
        let archive = self.path(&format!("a.txt.{}", format.extension()));
        create_archive(
            &CreateOptions {
                inputs: vec![input],
                output_path: archive.clone(),
                format,
                level: CompressionLevel::Store,
                password: password.map(str::to_owned),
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

    /// Pack `inputs` with RustyRAR into the file `name`.
    fn pack_own(
        &self,
        name: &str,
        format: ArchiveFormat,
        inputs: &[PathBuf],
        password: Option<&str>,
    ) -> Result<PathBuf, RustyRarError> {
        let archive = self.path(name);
        let tracker = ProgressTracker::noop("create");
        let opts = create_opts(&archive, format, inputs, password);
        create_archive(&opts, &tracker, &CancelToken::new())?;
        Ok(archive)
    }

    fn write(&self, name: &str, data: &[u8]) -> PathBuf {
        fs::write(self.path(name), data).unwrap();
        self.path(name)
    }

    fn out(&self) -> PathBuf {
        self.path("out")
    }

    fn extract(&self, archive: &Path) -> Result<OperationSummary, RustyRarError> {
        self.extract_with(archive, None, None)
    }

    fn extract_with(
        &self,
        archive: &Path,
        password: Option<&str>,
        ask: Option<ConflictHandler<'_>>,
    ) -> Result<OperationSummary, RustyRarError> {
        let tracker = ProgressTracker::noop("extract");
        extract_archive_with(
            &self.opts(archive, password),
            4,
            &tracker,
            &CancelToken::new(),
            ask,
        )
    }

    fn opts(&self, archive: &Path, password: Option<&str>) -> ExtractOptions {
        ExtractOptions {
            archive_path: archive.to_path_buf(),
            target: ExtractTarget::Custom(self.out()),
            password: password.map(str::to_owned),
            selected_entries: Vec::new(),
            overwrite: true,
            name_encoding: Default::default(),
        }
    }

    /// Every name in the output folder, also of temporary files.
    fn names(&self) -> Vec<String> {
        names_in(&self.out())
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.out().join(name)).unwrap()
    }

    fn mode(&self, name: &str) -> u32 {
        fs::metadata(self.out().join(name)).unwrap().mode() & 0o7777
    }

    fn assert_date(&self, name: &str) {
        let date = fs::metadata(self.out().join(name)).unwrap().mtime();
        assert!((date - DATE).abs() <= 2, "'{name}' is dated {date}");
    }

    fn assert_link(&self, name: &str, target: &str) {
        assert_eq!(
            fs::read_link(self.out().join(name)).unwrap(),
            Path::new(target)
        );
    }

    fn assert_details(&self, archive: &Path) {
        let summary = self.extract(archive).unwrap();
        assert!(summary.skipped.is_empty(), "{:?}", summary.skipped);
        assert_eq!(self.mode("run.sh"), 0o755);
        self.assert_date("run.sh");
        self.assert_link("link", "run.sh");
        assert_eq!(self.read("ro/f.txt"), "inside");
        assert_eq!(self.mode("ro"), 0o555);
        self.assert_date("ro");
        assert_eq!(self.names(), ["link", "ro", "run.sh"]);
    }
}

fn create_opts(
    output: &Path,
    format: ArchiveFormat,
    inputs: &[PathBuf],
    password: Option<&str>,
) -> CreateOptions {
    CreateOptions {
        inputs: inputs.to_vec(),
        output_path: output.to_path_buf(),
        format,
        level: CompressionLevel::Fast,
        password: password.map(str::to_owned),
        threads: 2,
        volume_size: None,
        advanced: None,
        overwrite: true,
    }
}

/// The formats that store permissions, dates and links.
const DETAIL_FORMATS: [ArchiveFormat; 5] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
    ArchiveFormat::TarGz,
    ArchiveFormat::TarZst,
];

/// Only the `tar` of macOS reads 7Z.
fn system_reads(format: ArchiveFormat) -> bool {
    format != ArchiveFormat::SevenZ || cfg!(target_os = "macos")
}

/// Extract with the tool of the system into the new folder `dest`.
fn system_extract(archive: &Path, format: ArchiveFormat, dest: &Path) {
    fs::create_dir(dest).unwrap();
    let mut command = if format == ArchiveFormat::Zip {
        let mut unzip = Command::new("/usr/bin/unzip");
        unzip.arg("-q").arg(archive).arg("-d").arg(dest);
        unzip
    } else {
        let mut tar = Command::new("/usr/bin/tar");
        tar.arg("-xpf").arg(archive).arg("-C").arg(dest);
        tar
    };
    let out = command.output().unwrap();
    assert!(out.status.success(), "{format:?}: {out:?}");
}

fn set_date(path: &Path, date: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(date)
        .unwrap();
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|dir| {
            dir.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn skipped(summary: &OperationSummary) -> Vec<&str> {
    summary.skipped.iter().map(|s| s.path.as_str()).collect()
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

// ---- Archives made by the system tools ----

#[test]
fn tar_gz_keeps_details() {
    let fx = Fixture::new();
    fx.assert_details(&fx.pack("t.tar.gz", "/usr/bin/tar", &["-czf"], &ITEMS));
}

#[test]
fn zip_keeps_details() {
    let fx = Fixture::new();
    fx.assert_details(&fx.pack("t.zip", "/usr/bin/zip", &["-qry"], &ITEMS));
}

#[test]
fn sevenz_keeps_details() {
    if Command::new("7z").output().is_err() {
        println!("note: 7z is not installed, so this test did nothing");
        return;
    }
    let fx = Fixture::new();
    // p7zip 17 stores a link that is named on the command line as a normal file, so name the folder.
    fx.assert_details(&fx.pack("t.7z", "7z", &["a", "-snl"], &["."]));
}

#[test]
fn wrong_zip_password_leaves_nothing() {
    // The old ZIP encryption: one byte per entry checks the password, so use several entries.
    let fx = Fixture::new();
    let old = fx.pack("t.zip", "/usr/bin/zip", &["-qry", "-P", "right"], &ITEMS);
    let res = fx.extract_with(&old, Some("wrong"), None);
    assert!(
        matches!(res, Err(RustyRarError::InvalidPassword)),
        "{res:?}"
    );
    assert!(fx.names().is_empty());

    // AES, with a file that needs no password before the one that does.
    let mixed = fx.path("mixed.zip");
    let mut zip = zip::ZipWriter::new(File::create(&mixed).unwrap());
    zip.add_directory("folder", SimpleFileOptions::default())
        .unwrap();
    zip.start_file("folder/open.txt", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"open").unwrap();
    let locked = SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, "right");
    zip.start_file("locked.txt", locked).unwrap();
    zip.write_all(b"locked").unwrap();
    zip.finish().unwrap();
    let res = fx.extract_with(&mixed, Some("wrong"), None);
    assert!(
        matches!(res, Err(RustyRarError::InvalidPassword)),
        "{res:?}"
    );
    let res = fx.extract_with(&mixed, None, None);
    assert!(
        matches!(res, Err(RustyRarError::PasswordRequired)),
        "{res:?}"
    );
    assert!(fx.names().is_empty());

    fx.extract_with(&mixed, Some("right"), None).unwrap();
    assert_eq!(fx.read("locked.txt"), "locked");
    fx.extract_with(&old, Some("right"), None).unwrap();
    fx.assert_link("link", "run.sh");
}

// ---- Archives made by RustyRAR ----

#[test]
fn created_archives_keep_details() {
    for (format, password) in [
        (ArchiveFormat::Zip, None),
        (ArchiveFormat::Zip, Some("pw")),
        (ArchiveFormat::SevenZ, Some("pw")),
        (ArchiveFormat::Tar, None),
        (ArchiveFormat::TarGz, None),
        (ArchiveFormat::TarZst, None),
    ] {
        let fx = Fixture::new();
        let src = fx.source();
        let inputs = ITEMS.map(|name| src.join(name));
        let name = format!("t.{}", format.extension());
        let archive = fx.pack_own(&name, format, &inputs, password).unwrap();

        let summary = fx.extract_with(&archive, password, None).unwrap();
        assert!(
            summary.skipped.is_empty(),
            "{format:?}: {:?}",
            summary.skipped
        );
        assert_eq!(fx.names(), ["link", "ro", "run.sh"], "{format:?}");
        let mut outputs = vec![fx.out()];
        // `unzip` cannot read AES.
        if password.is_none() {
            let dest = fx.path("system");
            system_extract(&archive, format, &dest);
            outputs.push(dest);
        }
        for dir in outputs {
            let meta = |name: &str| fs::symlink_metadata(dir.join(name)).unwrap();
            assert_eq!(meta("run.sh").mode() & 0o7777, 0o755, "{format:?} {dir:?}");
            assert_eq!(meta("ro").mode() & 0o7777, 0o555, "{format:?} {dir:?}");
            assert_eq!(meta("run.sh").mtime(), DATE, "{format:?} {dir:?}");
            assert_eq!(meta("ro").mtime(), DATE, "{format:?} {dir:?}");
            assert_eq!(
                fs::read_link(dir.join("link")).unwrap(),
                Path::new("run.sh")
            );
            assert_eq!(fs::read_to_string(dir.join("ro/f.txt")).unwrap(), "inside");
        }
    }
}

#[test]
fn modes_are_stored_without_special_bits() {
    let fx = Fixture::new();
    let src = fx.source();
    fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o4755)).unwrap();
    let inputs = ITEMS.map(|name| src.join(name));

    let archive = fx
        .pack_own("t.zip", ArchiveFormat::Zip, &inputs, None)
        .unwrap();
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    for (name, mode) in [("run.sh", 0o100755), ("ro/", 0o040555)] {
        assert_eq!(zip.by_name(name).unwrap().unix_mode(), Some(mode), "{name}");
    }
    let link = zip.by_name("link").unwrap();
    assert_eq!(link.unix_mode().unwrap() & 0o170000, 0o120000);

    let archive = fx
        .pack_own("t.tar", ArchiveFormat::Tar, &inputs, None)
        .unwrap();
    let mut tar = tar::Archive::new(File::open(archive).unwrap());
    let mut found = Vec::new();
    for entry in tar.entries().unwrap() {
        let header = entry.unwrap().header().clone();
        if !header.entry_type().is_symlink() {
            found.push((header.path().unwrap().into_owned(), header.mode().unwrap()));
        }
    }
    found.sort();
    let expected = [("ro", 0o555), ("ro/f.txt", 0o644), ("run.sh", 0o755)];
    assert_eq!(
        found,
        expected.map(|(name, mode)| (PathBuf::from(name), mode))
    );
}

#[test]
fn folder_link_is_stored_as_a_link() {
    for (format, password) in DETAIL_FORMATS
        .map(|format| (format, None))
        .into_iter()
        .chain([
            (ArchiveFormat::Zip, Some("pw")),
            (ArchiveFormat::SevenZ, Some("pw")),
        ])
    {
        let fx = Fixture::new();
        let src = fx.path("src");
        fs::create_dir_all(src.join("real")).unwrap();
        // Compressed data before the links.
        fs::write(src.join("real/f.txt"), "text ".repeat(10_000)).unwrap();
        for (name, target) in [
            ("d", "real"),
            ("gone", "nowhere"),
            ("outside", "../../secret"),
        ] {
            symlink(target, src.join(name)).unwrap();
        }
        fs::create_dir(fx.path("secret")).unwrap();
        fs::write(fx.path("secret/s.txt"), "secret").unwrap();

        // The whole folder, and a link that is an input itself.
        for (input, name) in [(src.clone(), "whole"), (src.join("d"), "single")] {
            let name = format!("{name}.{}", format.extension());
            let archive = fx.pack_own(&name, format, &[input], password).unwrap();
            let listing = list_archive(&archive, password).unwrap();
            let mut names: Vec<_> = listing.entries.iter().map(|e| e.path.as_str()).collect();
            names.sort();
            if name.starts_with("single") {
                assert_eq!(names, ["d"], "{format:?}");
                continue;
            }
            let expected = [
                "src",
                "src/d",
                "src/gone",
                "src/outside",
                "src/real",
                "src/real/f.txt",
            ];
            assert_eq!(names, expected, "{format:?}");

            let summary = fx.extract_with(&archive, password, None).unwrap();
            assert_eq!(skipped(&summary), ["src/outside"], "{format:?}");
            fx.assert_link("src/d", "real");
            fx.assert_link("src/gone", "nowhere");
            // Apple's `unzip` refuses a link that leads outside, so ZIP is read directly.
            if format == ArchiveFormat::Zip {
                let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
                let options =
                    zip::read::ZipReadOptions::new().password(password.map(str::as_bytes));
                let mut entry = zip.by_name_with_options("src/outside", options).unwrap();
                assert_eq!(entry.unix_mode().unwrap() & 0o170000, 0o120000);
                let mut target = String::new();
                io::Read::read_to_string(&mut entry, &mut target).unwrap();
                assert_eq!(target, "../../secret");
            } else if password.is_none() && system_reads(format) {
                let dest = fx.path("system");
                system_extract(&archive, format, &dest);
                let target = fs::read_link(dest.join("src/outside")).unwrap();
                assert_eq!(target, Path::new("../../secret"), "{format:?}");
            }
        }
    }
}

#[test]
fn a_single_stream_follows_a_linked_input() {
    for format in [ArchiveFormat::Gz, ArchiveFormat::Zst] {
        let fx = Fixture::new();
        fx.write("real", b"content");
        symlink("real", fx.path("a")).unwrap();
        let name = format!("a.{}", format.extension());
        let archive = fx.pack_own(&name, format, &[fx.path("a")], None).unwrap();
        fx.extract(&archive).unwrap();
        assert_eq!(fx.read("a"), "content", "{format:?}");
    }
}

#[test]
fn ds_store_is_left_out() {
    let fx = Fixture::new();
    let src = fx.path("src");
    fs::create_dir_all(src.join("sub/.DS_Store.d")).unwrap();
    for name in [".DS_Store", "sub/.DS_Store", "sub/a"] {
        fs::write(src.join(name), "x").unwrap();
    }
    // Only the files are of the Finder.
    fs::create_dir_all(src.join("other/.DS_Store")).unwrap();
    fs::write(src.join("other/.DS_Store/mine"), "x").unwrap();
    fs::create_dir(fx.path("picked")).unwrap();
    let picked = fx.write("picked/.DS_Store", b"x");
    for format in DETAIL_FORMATS {
        let name = format!("t.{}", format.extension());
        let inputs = [src.clone(), picked.clone()];
        let archive = fx.pack_own(&name, format, &inputs, None).unwrap();
        let listing = list_archive(&archive, None).unwrap();
        let mut names: Vec<_> = listing
            .entries
            .iter()
            .map(|e| e.path.trim_end_matches('/'))
            .collect();
        names.sort();
        let expected = [
            ".DS_Store",
            "src",
            "src/other",
            "src/other/.DS_Store",
            "src/other/.DS_Store/mine",
            "src/sub",
            "src/sub/.DS_Store.d",
            "src/sub/a",
        ];
        assert_eq!(names, expected, "{format:?}");
    }
}

#[test]
fn unreadable_input_names_the_file_and_keeps_the_old_archive() {
    // Larger ZIP inputs are read while the archive is written, smaller ones before.
    let large = 17 * 1024 * 1024;
    for (format, len) in DETAIL_FORMATS
        .into_iter()
        .chain([ArchiveFormat::Gz, ArchiveFormat::Zst])
        .map(|format| (format, 3))
        .chain([(ArchiveFormat::Zip, large)])
    {
        let fx = Fixture::new();
        fs::create_dir(fx.path("src")).unwrap();
        fx.write("src/a.txt", b"fine");
        let locked = fx.path("src/locked.bin");
        File::create(&locked).unwrap().set_len(len).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::create_dir(fx.path("dest")).unwrap();
        let output = fx.write("dest/old", b"old");
        let input = match format {
            ArchiveFormat::Gz | ArchiveFormat::Zst => locked.clone(),
            _ => fx.path("src"),
        };

        let res = fx.pack_own("dest/old", format, &[input], None);
        let message = res.expect_err(&format!("{format:?}")).to_string();
        assert!(message.contains("locked.bin"), "{format:?}: {message}");
        assert_eq!(fs::read(output).unwrap(), b"old", "{format:?}");
        assert_eq!(names_in(&fx.path("dest")), ["old"], "{format:?}");
    }
}

/// Every format that RustyRAR creates.
const CREATE_FORMATS: [ArchiveFormat; 7] = [
    ArchiveFormat::Zip,
    ArchiveFormat::SevenZ,
    ArchiveFormat::Tar,
    ArchiveFormat::TarGz,
    ArchiveFormat::TarZst,
    ArchiveFormat::Gz,
    ArchiveFormat::Zst,
];

/// Larger ZIP inputs are read while the archive is written, smaller ones before.
const LARGE: u64 = 17 * 1024 * 1024;

/// A file that is large enough to be changed while it is read.
fn first_len(format: ArchiveFormat) -> u64 {
    if format == ArchiveFormat::Zip {
        LARGE
    } else {
        8 * 1024 * 1024
    }
}

struct Created {
    fx: Fixture,
    output: PathBuf,
    result: Result<OperationSummary, RustyRarError>,
}

impl Created {
    /// The job failed, and left the old archive and no other file behind.
    fn failure(&self) -> String {
        let message = self
            .result
            .as_ref()
            .expect_err("success was reported")
            .to_string();
        assert_eq!(fs::read(&self.output).unwrap(), b"old");
        assert_eq!(names_in(&self.fx.path("dest")).len(), 1);
        message
    }
}

/// Create an archive of `a.bin`, and of `b.bin` if `b_len` is given, and call `act` while the
/// first of them is being read.
fn create_while(
    format: ArchiveFormat,
    b_len: Option<u64>,
    act: impl Fn(&Path, &Path) + Send + Sync + 'static,
) -> Created {
    let fx = Fixture::new();
    let a = fx.path("a.bin");
    File::create(&a)
        .unwrap()
        .set_len(first_len(format))
        .unwrap();
    set_date(
        &a,
        SystemTime::UNIX_EPOCH + Duration::from_secs(DATE as u64),
    );
    let b = fx.path("b.bin");
    let mut inputs = vec![a.clone()];
    if let Some(len) = b_len {
        File::create(&b).unwrap().set_len(len).unwrap();
        inputs.push(b.clone());
    }
    fs::create_dir(fx.path("dest")).unwrap();
    let output = fx.write(&format!("dest/a.bin.{}", format.extension()), b"old");
    let (tracker, at) = act_mid_entry(move || act(&a, &b));
    let mut opts = create_opts(&output, format, &inputs, None);
    if format == ArchiveFormat::SevenZ {
        // With more, both files would be read at the same time.
        opts.threads = 1;
    }
    let result = create_archive(&opts, &tracker, &CancelToken::new());
    assert!(
        at.load(Ordering::SeqCst) > 0,
        "{format:?}: nothing was done to the files"
    );
    Created { fx, output, result }
}

#[test]
fn a_file_that_disappears_is_named() {
    for format in DETAIL_FORMATS {
        // Large enough that ZIP has not read it in advance.
        let job = create_while(format, Some(LARGE), |_, b| fs::remove_file(b).unwrap());
        let message = job.failure();
        assert!(message.contains("b.bin"), "{format:?}: {message}");
    }
}

#[test]
fn a_file_that_shrinks_while_it_is_read_is_named() {
    for format in CREATE_FORMATS {
        let job = create_while(format, None, |a, _| {
            File::options()
                .write(true)
                .open(a)
                .unwrap()
                .set_len(10)
                .unwrap();
        });
        let message = job.failure();
        assert!(message.contains("a.bin"), "{format:?}: {message}");
        assert!(message.contains("shorter"), "{format:?}: {message}");
    }
}

#[test]
fn a_file_that_changes_while_it_is_read_is_reported() {
    let grow = |a: &Path| {
        let mut file = File::options().append(true).open(a).unwrap();
        file.write_all(b"more").unwrap();
    };
    let touch = |a: &Path| set_date(a, SystemTime::now());
    for format in CREATE_FORMATS {
        for (act, what) in [
            (grow as fn(&Path), "grown"),
            (touch as fn(&Path), "touched"),
        ] {
            let job = create_while(format, None, move |a, _| act(a));
            let summary = job.result.as_ref().unwrap();
            let reported: Vec<_> = summary
                .skipped
                .iter()
                .map(|s| (s.path.as_str(), s.reason.as_str()))
                .collect();
            let expected = [("a.bin", "changed while it was being read")];
            assert_eq!(reported, expected, "{format:?} {what}");
            job.fx.extract(&job.output).unwrap();
            let len = fs::metadata(job.fx.out().join("a.bin")).unwrap().len();
            assert_eq!(len, first_len(format), "{format:?} {what}");
        }
    }
}

/// It was found long before it is read, so the date has to be that of the content.
#[test]
fn a_file_gets_the_date_that_it_has_when_it_is_read() {
    let new = SystemTime::UNIX_EPOCH + Duration::from_secs(DATE as u64 + 1000);
    for format in [
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZ,
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
    ] {
        let job = create_while(format, Some(LARGE), move |_, b| set_date(b, new));
        let summary = job.result.as_ref().unwrap();
        job.fx.extract(&job.output).unwrap();
        let date = fs::metadata(job.fx.out().join("b.bin"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(date, new, "{format:?}");
        assert!(
            summary.skipped.is_empty(),
            "{format:?}: {:?}",
            summary.skipped
        );
    }

    // In a 7Z the dates of a whole block are needed before its first file is read.
    let fx = Fixture::new();
    let (a, b) = (fx.path("a.bin"), fx.path("b.bin"));
    for path in [&a, &b] {
        File::create(path).unwrap().set_len(LARGE).unwrap();
        set_date(path, SystemTime::UNIX_EPOCH);
    }
    let archive = fx.path("t.7z");
    let mut opts = create_opts(&archive, ArchiveFormat::SevenZ, &[a, b.clone()], None);
    let settings = sevenz_defaults(CompressionLevel::Normal, 2 * LARGE);
    opts.advanced = Some(SevenZAdvanced {
        solid_block_size: 4 * LARGE,
        ..settings
    });
    let (tracker, _) = act_mid_entry(move || set_date(&b, new));
    let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
    assert_eq!(summary.skipped.len(), 1, "{:?}", summary.skipped);
    assert_eq!(summary.skipped[0].path, "b.bin");
    assert!(
        summary.skipped[0].reason.contains("old date"),
        "{:?}",
        summary.skipped
    );
}

fn make_pipe(path: &Path) {
    assert!(
        Command::new("/usr/bin/mkfifo")
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

/// Fails instead of hanging for ever if a pipe is read.
fn create_in_time(opts: CreateOptions) -> Result<OperationSummary, RustyRarError> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let tracker = ProgressTracker::noop("create");
        send.send(create_archive(&opts, &tracker, &CancelToken::new()))
            .ok();
    });
    receive
        .recv_timeout(Duration::from_secs(20))
        .expect("creation hangs")
}

fn reports(summary: &OperationSummary) -> Vec<(&str, &str)> {
    let mut all: Vec<_> = summary
        .skipped
        .iter()
        .map(|s| (s.path.as_str(), s.reason.as_str()))
        .collect();
    all.sort();
    all
}

fn listed(archive: &Path) -> Vec<String> {
    let listing = list_archive(archive, None).unwrap();
    let mut names: Vec<_> = listing
        .entries
        .iter()
        .map(|e| e.path.trim_end_matches('/').to_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn pipes_sockets_and_devices_are_left_out_and_reported() {
    for format in CREATE_FORMATS {
        if matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            continue;
        }
        let fx = Fixture::new();
        fs::create_dir(fx.path("src")).unwrap();
        fx.write("src/a", b"a");
        make_pipe(&fx.path("src/pipe"));
        let _socket = std::os::unix::net::UnixListener::bind(fx.path("src/socket")).unwrap();
        let output = fx.path(&format!("t.{}", format.extension()));
        let inputs = [fx.path("src"), PathBuf::from("/dev/null")];
        let summary = create_in_time(create_opts(&output, format, &inputs, None)).unwrap();
        let expected = ["null", "src/pipe", "src/socket"].map(|name| (name, "not a regular file"));
        assert_eq!(reports(&summary), expected, "{format:?}");
        assert_eq!(listed(&output), ["src", "src/a"], "{format:?}");
    }
}

#[test]
fn a_pipe_as_the_only_input_is_an_error() {
    for format in CREATE_FORMATS {
        let fx = Fixture::new();
        make_pipe(&fx.path("pipe"));
        let output = fx.path("t");
        let opts = create_opts(&output, format, &[fx.path("pipe")], None);
        let message = create_in_time(opts)
            .expect_err(&format!("{format:?}"))
            .to_string();
        assert!(
            message.contains("pipe' is not a regular file"),
            "{format:?}: {message}"
        );
        assert!(!output.exists(), "{format:?}");
    }
}

#[test]
fn an_archive_of_nothing_is_an_error() {
    for format in CREATE_FORMATS {
        let fx = Fixture::new();
        make_pipe(&fx.path("one"));
        make_pipe(&fx.path("two"));
        let output = fx.write("t", b"old");
        let opts = create_opts(&output, format, &[fx.path("one"), fx.path("two")], None);
        let res = create_in_time(opts);
        assert!(
            matches!(res, Err(RustyRarError::InvalidInput(_))),
            "{format:?}: {res:?}"
        );
        if !matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            let message = res.unwrap_err().to_string();
            assert!(
                message.contains("nothing to store: 'one'"),
                "{format:?}: {message}"
            );
        }
        assert_eq!(fs::read(&output).unwrap(), b"old", "{format:?}");
    }
}

#[test]
fn a_file_swapped_for_a_pipe_is_named() {
    for format in DETAIL_FORMATS {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let job = create_while(format, Some(LARGE), |_, b| {
                fs::remove_file(b).unwrap();
                make_pipe(b);
            });
            send.send(job).ok();
        });
        let job = receive
            .recv_timeout(Duration::from_secs(60))
            .expect("creation hangs");
        let message = job.failure();
        assert!(
            message.contains("b.bin' is not a regular file"),
            "{format:?}: {message}"
        );
    }
}

#[test]
fn inputs_with_one_name_are_an_error() {
    for format in CREATE_FORMATS {
        if matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            continue;
        }
        let fx = Fixture::new();
        for dir in ["p/d", "q/d"] {
            fs::create_dir_all(fx.path(dir)).unwrap();
        }
        fx.write("p/n.txt", b"first");
        fx.write("q/n.txt", b"second");
        let output = fx.path(&format!("t.{}", format.extension()));
        for dir in ["q/x", "p/e", "q/e"] {
            fs::create_dir(fx.path(dir)).unwrap();
        }
        fx.write("p/x", b"a file");
        fx.write("q/x/n.txt", b"in a folder");
        // Also two files that are in folders with one name.
        fx.write("p/e/n.txt", b"first");
        fx.write("q/e/n.txt", b"second");
        for (first, second) in [
            ("p/n.txt", "q/n.txt"),
            ("p/x", "q/x"),
            ("q/x", "p/x"),
            ("p/e", "q/e"),
        ] {
            let inputs = [fx.path(first), fx.path(second)];
            let res = fx.pack_own("t", format, &inputs, None);
            let message = res.expect_err(&format!("{format:?}")).to_string();
            for input in inputs {
                assert!(
                    message.contains(input.to_str().unwrap()),
                    "{format:?}: {message}"
                );
            }
            assert!(!fx.path("t").exists(), "{format:?}");
        }
        // The same file twice is one entry.
        let inputs = [
            fx.path("p/n.txt"),
            fx.path("q/../p/n.txt"),
            fx.path("p/./n.txt"),
        ];
        let archive = fx
            .pack_own(output.to_str().unwrap(), format, &inputs, None)
            .unwrap();
        assert_eq!(listed(&archive), ["n.txt"], "{format:?}");
    }
}

/// Two folders with one name become one in the archive, at each level.
#[test]
fn folders_with_one_name_are_joined() {
    for format in CREATE_FORMATS {
        if matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            continue;
        }
        let fx = Fixture::new();
        for dir in ["p/docs/sub", "q/docs/sub"] {
            fs::create_dir_all(fx.path(dir)).unwrap();
        }
        fx.write("p/docs/a.txt", b"first");
        fx.write("p/docs/sub/c.txt", b"third");
        fx.write("q/docs/b.txt", b"second");
        fx.write("q/docs/sub/d.txt", b"fourth");
        let inputs = [fx.path("p/docs"), fx.path("q/docs")];
        let archive = fx.pack_own("t", format, &inputs, None).unwrap();
        let expected = [
            "docs",
            "docs/a.txt",
            "docs/b.txt",
            "docs/sub",
            "docs/sub/c.txt",
            "docs/sub/d.txt",
        ];
        assert_eq!(listed(&archive), expected, "{format:?}");
    }
}

/// Also if the new name of a folder is that of another one.
#[cfg(unix)]
#[test]
fn a_folder_that_is_joined_under_a_new_name_is_reported() {
    let fx = Fixture::new();
    for (dir, file) in [("p/a_b", "1.txt"), ("q/a\\b", "2.txt")] {
        fs::create_dir_all(fx.path(dir)).unwrap();
        fx.write(&format!("{dir}/{file}"), b"data");
    }
    let output = fx.path("t.zip");
    let inputs = [fx.path("p/a_b"), fx.path("q/a\\b")];
    let opts = create_opts(&output, ArchiveFormat::Zip, &inputs, None);
    let tracker = ProgressTracker::noop("create");
    let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
    assert_eq!(reports(&summary), [("a\\b", "stored as \"a_b\"")]);
    assert_eq!(listed(&output), ["a_b", "a_b/1.txt", "a_b/2.txt"]);
}

#[test]
fn a_backslash_in_a_name_is_replaced_and_reported() {
    for format in CREATE_FORMATS {
        if matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            continue;
        }
        let fx = Fixture::new();
        fs::create_dir_all(fx.path("c/a")).unwrap();
        fx.write("c/a\\b", b"one");
        fx.write("c/a/b", b"two");
        fx.write("x\\y", b"three");
        let output = fx.path(&format!("t.{}", format.extension()));
        let inputs = [fx.path("c"), fx.path("x\\y")];
        let tracker = ProgressTracker::noop("create");
        let opts = create_opts(&output, format, &inputs, None);
        let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
        let expected = [
            ("c/a\\b", "stored as \"c/a_b\""),
            ("x\\y", "stored as \"x_y\""),
        ];
        assert_eq!(reports(&summary), expected, "{format:?}");
        assert_eq!(
            listed(&output),
            ["c", "c/a", "c/a/b", "c/a_b", "x_y"],
            "{format:?}"
        );

        // The new name is taken.
        fx.write("c/a_b", b"four");
        let res = fx.pack_own("u", format, &[fx.path("c")], None);
        let message = res.expect_err(&format!("{format:?}")).to_string();
        assert!(
            message.contains("c/a\\b") && message.contains("c/a_b"),
            "{message}"
        );
        assert!(!fx.path("u").exists(), "{format:?}");
    }
}

#[test]
fn progress_reaches_all_files_also_with_links() {
    for format in CREATE_FORMATS {
        if matches!(format, ArchiveFormat::Gz | ArchiveFormat::Zst) {
            continue;
        }
        let fx = Fixture::new();
        let src = fx.source();
        let last = Arc::new(std::sync::Mutex::new((0, 0)));
        let seen = last.clone();
        let tracker = ProgressTracker::new("create", 0, 0, move |ev| {
            *seen.lock().unwrap() = (ev.files_done, ev.files_total);
        });
        let inputs = [src.join("run.sh"), src.join("link")];
        let opts = create_opts(&fx.path("t"), format, &inputs, None);
        create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
        assert_eq!(*last.lock().unwrap(), (2, 2), "{format:?}");
    }
}

#[test]
fn link_targets_are_stored_as_they_are() {
    let long = format!("{}end/", "a//./".repeat(40));
    let targets = ["a//b/./c/", "./x", long.as_str()];
    for format in DETAIL_FORMATS
        .into_iter()
        .filter(|format| system_reads(*format))
    {
        let fx = Fixture::new();
        fs::create_dir(fx.path("src")).unwrap();
        // Also a name that needs the long form, together with a long target.
        let names = ["1", "2", &"n".repeat(150)];
        for (name, target) in names.iter().zip(targets) {
            symlink(target, fx.path("src").join(name)).unwrap();
        }
        let output = format!("t.{}", format.extension());
        let archive = fx
            .pack_own(&output, format, &[fx.path("src")], None)
            .unwrap();
        let dest = fx.path("system");
        system_extract(&archive, format, &dest);
        for (name, target) in names.iter().zip(targets) {
            let found = fs::read_link(dest.join("src").join(name)).unwrap();
            assert_eq!(found.to_str(), Some(target), "{format:?}");
        }
    }
}

#[test]
fn a_missing_gz_input_is_named() {
    let fx = Fixture::new();
    for format in [ArchiveFormat::Gz, ArchiveFormat::Zst] {
        let res = fx.pack_own("t", format, &[fx.path("absent.txt")], None);
        let message = res.expect_err("missing").to_string();
        assert!(message.contains("absent.txt"), "{format:?}: {message}");
        assert!(message.contains("No such file"), "{format:?}: {message}");
    }
}

#[test]
fn dates_that_do_not_fit_are_clamped() {
    let year = 365 * 24 * 3600;
    let early = SystemTime::UNIX_EPOCH - Duration::from_secs(10 * year);
    let late = SystemTime::UNIX_EPOCH + Duration::from_secs(230 * year);
    // An odd second, which the DOS date of ZIP cannot hold.
    let odd = SystemTime::UNIX_EPOCH + Duration::from_secs(DATE as u64 + 1);
    for format in DETAIL_FORMATS {
        let fx = Fixture::new();
        let inputs = [("early", early), ("late", late), ("odd", odd)].map(|(name, date)| {
            let path = fx.write(name, b"x");
            set_date(&path, date);
            path
        });
        let name = format!("t.{}", format.extension());
        let archive = fx.pack_own(&name, format, &inputs, None).unwrap();
        fx.extract(&archive).unwrap();
        let date = |name: &str| fs::metadata(fx.out().join(name)).unwrap().mtime();
        let first = if format == ArchiveFormat::SevenZ {
            -10 * year as i64
        } else {
            0
        };
        assert_eq!(date("early"), first, "{format:?}");
        let last = if format == ArchiveFormat::Zip {
            i64::from(u32::MAX)
        } else {
            230 * year as i64
        };
        assert_eq!(date("late"), last, "{format:?}");
        assert_eq!(date("odd"), DATE + 1, "{format:?}");
        if format == ArchiveFormat::Zip {
            let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
            for (name, year) in [("early", 1980), ("late", 2107)] {
                let dos = zip.by_name(name).unwrap().last_modified().unwrap();
                assert_eq!(dos.year(), year, "{name}");
            }
        }
    }
}

#[test]
fn a_changed_byte_in_a_split_zst_is_found() {
    for format in [ArchiveFormat::Zst, ArchiveFormat::TarZst] {
        let fx = Fixture::new();
        let input = fx.write("a.txt", &noise(100_000));
        let output = fx.path(&format!("a.txt.{}", format.extension()));
        let mut opts = create_opts(&output, format, &[input], None);
        opts.volume_size = Some(16 * 1024);
        let tracker = ProgressTracker::noop("create");
        let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
        assert!(summary.volume_count > 2, "{format:?}");
        let first = PathBuf::from(format!("{}.001", output.display()));
        fx.extract(&first).unwrap();
        fs::remove_dir_all(fx.out()).unwrap();

        let second = PathBuf::from(format!("{}.002", output.display()));
        let mut bytes = fs::read(&second).unwrap();
        bytes[100] ^= 1;
        fs::write(&second, bytes).unwrap();
        assert!(fx.extract(&first).is_err(), "{format:?}");
        assert!(fx.names().is_empty(), "{format:?}: {:?}", fx.names());
        let tracker = ProgressTracker::noop("test");
        let res = test_archive(&first, None, &tracker, &CancelToken::new());
        assert!(res.is_err(), "{format:?}: the test found nothing");
    }
}

// ---- Rules for every format ----

#[test]
fn the_handler_is_asked_in_every_format() {
    for format in [
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZ,
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::Gz,
        ArchiveFormat::Zst,
        ArchiveFormat::Rar,
    ] {
        let fx = Fixture::new();
        let archive = match format {
            ArchiveFormat::Rar => fx.write("a.rar", &rar5(&[RarEntry::file("a.txt", b"new")])),
            _ => fx.create(format, b"new", None),
        };
        fs::create_dir(fx.out()).unwrap();
        fs::write(fx.out().join("a.txt"), "old").unwrap();

        // `overwrite` is on, but the handler decides.
        let summary = fx
            .extract_with(&archive, None, Some(&|_| ConflictChoice::Skip))
            .unwrap();
        assert_eq!(skipped(&summary), ["a.txt"], "{format:?}");
        assert_eq!(summary.files_processed, 0, "{format:?}");
        assert_eq!(fx.read("a.txt"), "old", "{format:?}");

        let summary = fx
            .extract_with(&archive, None, Some(&|_| ConflictChoice::KeepBoth))
            .unwrap();
        assert!(summary.skipped.is_empty(), "{format:?}");
        assert_eq!(fx.read("a 2.txt"), "new", "{format:?}");
        assert_eq!(fx.read("a.txt"), "old", "{format:?}");

        fx.extract_with(&archive, None, Some(&|_| ConflictChoice::Replace))
            .unwrap();
        assert_eq!(fx.read("a.txt"), "new", "{format:?}");
        assert_eq!(fx.names(), ["a 2.txt", "a.txt"], "{format:?}");
    }
}

#[test]
fn a_damaged_entry_is_never_put_in_place() {
    let data = noise(100_000);
    for (format, password) in [
        (ArchiveFormat::Zip, None),
        (ArchiveFormat::Zip, Some("pw")),
        (ArchiveFormat::SevenZ, None),
        (ArchiveFormat::SevenZ, Some("pw")),
        (ArchiveFormat::TarGz, None),
        (ArchiveFormat::TarZst, None),
        (ArchiveFormat::Gz, None),
        (ArchiveFormat::Zst, None),
        (ArchiveFormat::Rar, None),
    ] {
        let fx = Fixture::new();
        let archive = match format {
            ArchiveFormat::Rar => fx.write("a.rar", &rar5(&[RarEntry::file("a.txt", &data)])),
            _ => fx.create(format, &data, password),
        };
        // The content fills nearly the whole archive, so its middle is a byte of the entry.
        let mut bytes = fs::read(&archive).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::write(&archive, bytes).unwrap();
        let res = fx.extract_with(&archive, password, None);
        assert!(res.is_err(), "{format:?} {password:?}");
        assert!(
            fx.names().is_empty(),
            "{format:?} {password:?}: {:?}",
            fx.names()
        );
        let tracker = ProgressTracker::noop("test");
        let res = test_archive(&archive, password, &tracker, &CancelToken::new());
        assert!(
            res.is_err(),
            "{format:?} {password:?}: the test found nothing"
        );
    }
}

#[test]
fn a_cut_off_entry_is_never_put_in_place() {
    let data = noise(100_000);
    for format in [
        ArchiveFormat::SevenZ,
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::Gz,
        ArchiveFormat::Zst,
    ] {
        let fx = Fixture::new();
        let archive = fx.create(format, &data, None);
        let bytes = fs::read(&archive).unwrap();
        fs::write(&archive, &bytes[..bytes.len() / 2]).unwrap();
        assert!(fx.extract(&archive).is_err(), "{format:?}");
        assert!(fx.names().is_empty(), "{format:?}: {:?}", fx.names());
        let tracker = ProgressTracker::noop("test");
        let res = test_archive(&archive, None, &tracker, &CancelToken::new());
        assert!(res.is_err(), "{format:?}: the test found nothing");
    }
}

/// Extract into a folder with an older `a` or `b`, without a password and with wrong ones.
fn assert_password_comes_first(archive: &Path, wrong: usize) {
    let fx = Fixture::new();
    fs::create_dir(fx.out()).unwrap();
    for name in ["a", "b"] {
        fs::write(fx.out().join(name), "my newer notes").unwrap();
    }
    let asked = AtomicU64::new(0);
    let ask = |_: &Path| {
        asked.fetch_add(1, Ordering::Relaxed);
        ConflictChoice::Replace
    };
    let passwords = (0..wrong).map(|i| Some(format!("wrong {i}")));
    for password in std::iter::once(None).chain(passwords) {
        for handler in [None, Some(&ask as ConflictHandler<'_>)] {
            let context = format!("{} {password:?} {}", archive.display(), handler.is_some());
            let error = fx
                .extract_with(archive, password.as_deref(), handler)
                .unwrap_err();
            for name in ["a", "b"] {
                assert_eq!(
                    fx.read(name),
                    "my newer notes",
                    "{context}: {name}, {error:?}"
                );
            }
            assert_eq!(fx.names(), ["a", "b"], "{context}");
            assert_eq!(asked.load(Ordering::Relaxed), 0, "{context}: asked");
            match password {
                None => assert!(
                    matches!(error, RustyRarError::PasswordRequired),
                    "{error:?}"
                ),
                _ => assert!(matches!(error, RustyRarError::InvalidPassword), "{error:?}"),
            }
        }
    }
    let password = Some("right");
    fx.extract_with(archive, password, Some(&ask)).unwrap();
    assert_eq!(asked.load(Ordering::Relaxed), 2);
    assert_ne!(fx.read("a"), "my newer notes");
    assert_ne!(fx.read("b"), "my newer notes");
}

#[test]
fn a_password_error_comes_before_any_change() {
    let fx = Fixture::new();
    let inputs = [fx.write("a", b""), fx.write("b", b"some data")];
    let zip = fx
        .pack_own("own.zip", ArchiveFormat::Zip, &inputs, Some("right"))
        .unwrap();
    assert_password_comes_first(&zip, 3);

    // An entry that needs no password, before the one that does.
    let mixed = fx.path("mixed.zip");
    let mut zip = zip::ZipWriter::new(File::create(&mixed).unwrap());
    zip.start_file("a", SimpleFileOptions::default()).unwrap();
    zip.write_all(b"open").unwrap();
    let locked = SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, "right");
    zip.start_file("b", locked).unwrap();
    zip.write_all(b"locked").unwrap();
    zip.finish().unwrap();
    assert_password_comes_first(&mixed, 3);
}

#[test]
fn a_wrong_password_that_the_old_zip_encryption_accepts_changes_nothing() {
    // One byte checks the password, so one in 256 gets past it.
    let fx = Fixture::new();
    fx.write("a", b"open");
    fx.write("b", b"some data");
    for args in [
        &["-q", "t.zip", "a"][..],
        &["-q", "-P", "right", "t.zip", "b"],
    ] {
        let tool = Command::new("/usr/bin/zip")
            .args(args)
            .current_dir(fx.tmp.path())
            .status();
        assert!(tool.unwrap().success());
    }
    assert_password_comes_first(&fx.path("t.zip"), 2000);
}

type Check = fn(&RustyRarError) -> bool;

#[track_caller]
fn assert_test(archive: &Path, password: &str, expected: Check) {
    let tracker = ProgressTracker::noop("test");
    let tested = test_archive(archive, Some(password), &tracker, &CancelToken::new());
    assert!(
        tested.as_ref().is_err_and(expected),
        "{password}: {tested:?}"
    );
}

/// Everything that asks for `entry` alone has to tell the same, and so has what asks for all.
#[track_caller]
fn assert_errors(archive: &Path, entry: &str, password: &str, alone: Check, whole: Check) {
    assert_test(archive, password, whole);
    assert_alone(archive, entry, password, alone);
    assert_extract(archive, entry, password, false, whole);
}

#[track_caller]
fn assert_alone(archive: &Path, entry: &str, password: &str, alone: Check) {
    let tracker = ProgressTracker::noop("extract");
    let shown = preview_entry(archive, entry, Some(password));
    assert!(shown.as_ref().is_err_and(alone), "{password}: {shown:?}");
    let out = TempDir::new().unwrap();
    let cancel = CancelToken::new();
    let one = extract_entry_to(
        archive,
        entry,
        Some(password),
        out.path(),
        &tracker,
        &cancel,
    );
    assert!(one.as_ref().is_err_and(alone), "{password}: {one:?}");
    assert_extract(archive, entry, password, true, alone);
}

/// Extract `entry`, alone or with all others.
#[track_caller]
fn assert_extract(archive: &Path, entry: &str, password: &str, alone: bool, expected: Check) {
    let out = TempDir::new().unwrap();
    let opts = ExtractOptions {
        archive_path: archive.to_owned(),
        target: ExtractTarget::Custom(out.path().to_owned()),
        password: Some(password.to_owned()),
        selected_entries: if alone {
            vec![entry.to_owned()]
        } else {
            Vec::new()
        },
        overwrite: false,
        name_encoding: Default::default(),
    };
    let tracker = ProgressTracker::noop("extract");
    let extracted = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None);
    assert!(
        extracted.as_ref().is_err_and(expected),
        "{password}: {extracted:?}"
    );
    assert!(!out.path().join(entry).exists(), "{password}");
}

#[track_caller]
fn assert_error(archive: &Path, entry: &str, password: &str, expected: Check) {
    assert_errors(archive, entry, password, expected, expected);
}

/// Damage that can also be another password.
fn is_refused(error: &RustyRarError) -> bool {
    is_damage(error)
        && error
            .to_string()
            .contains("damaged, or has another password")
}

/// A ZIP with the old encryption. The files hold `LOCKED`, and the password of `b` is "other".
fn old_zip(fx: &Fixture, archive: &str, names: [&str; 2], password_of_a: &str) -> PathBuf {
    for name in names {
        add_to_old_zip(
            fx,
            archive,
            name,
            if name == "a" { password_of_a } else { "other" },
        );
    }
    fx.path(archive)
}

/// Add the file `name` with `LOCKED` to a ZIP with the old encryption.
fn add_to_old_zip(fx: &Fixture, archive: &str, name: &str, password: &str) {
    fx.write(name, LOCKED);
    let args = ["-q", "-P", password, archive, name];
    let tool = Command::new("/usr/bin/zip")
        .args(args)
        .current_dir(fx.tmp.path())
        .status();
    assert!(tool.unwrap().success());
}

/// Archives where the password of `a` is "right", and that of `b` is "other".
fn two_passwords(fx: &Fixture) -> Vec<PathBuf> {
    let mut archives = Vec::new();
    for names in [["a", "b"], ["b", "a"]] {
        let order = names.concat();
        let password = |name| if name == "a" { "right" } else { "other" };
        archives.push(old_zip(fx, &format!("{order}-old.zip"), names, "right"));
        let path = fx.path(&format!("{order}-aes.zip"));
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for name in names {
            let options = SimpleFileOptions::default();
            let options = options.with_aes_encryption(zip::AesMode::Aes256, password(name));
            zip.start_file(name, options).unwrap();
            zip.write_all(LOCKED).unwrap();
        }
        zip.finish().unwrap();
        archives.push(path);

        let old = names.map(|name| match name {
            "a" => Rar4File::locked("a"),
            _ => Rar4File {
                stored: &OTHER_RAR4,
                ..Rar4File::locked("b")
            },
        });
        archives.push(fx.write(&format!("{order}-old.rar"), &rar4(0, &old, 0)));
        let new = names.map(|name| RarEntry {
            other: name == "b",
            ..RarEntry::locked(name)
        });
        archives.push(fx.write(&format!("{order}-new.rar"), &rar5(&new)));

        let path = fx.path(&format!("{order}.7z"));
        let mut writer = sevenz_rust2::ArchiveWriter::create(&path).unwrap();
        writer.set_encrypt_header(false);
        for name in names {
            let aes = sevenz_rust2::encoder_options::AesEncoderOptions::new(password(name).into());
            writer.set_content_methods(vec![aes.into(), sevenz_rust2::EncoderMethod::LZMA2.into()]);
            let entry = sevenz_rust2::ArchiveEntry::new_file(name);
            writer.push_archive_entry(entry, Some(LOCKED)).unwrap();
        }
        writer.finish().unwrap();
        archives.push(path);
    }
    archives
}

/// For one entry the user can be asked again. For everything that would not help.
#[test]
fn an_entry_with_another_password_can_be_asked_for_alone() {
    let fx = Fixture::new();
    for archive in two_passwords(&fx) {
        println!("{}", archive.display());
        assert_errors(&archive, "b", "right", is_wrong_password, is_refused);
        assert_errors(&archive, "a", "other", is_wrong_password, is_refused);
        assert_error(&archive, "a", "neither", is_wrong_password);
        for (name, password) in [("a", "right"), ("b", "other")] {
            preview_entry(&archive, name, Some(password)).unwrap();
            let mut opts = fx.opts(&archive, Some(password));
            opts.selected_entries = vec![name.to_owned()];
            let tracker = ProgressTracker::noop("extract");
            extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None).unwrap();
            assert_eq!(fx.read(name).as_bytes(), LOCKED);
        }
    }
}

/// In a solid RAR everything before an entry is read too, but it was not asked for.
#[test]
fn an_entry_of_a_solid_rar_can_be_asked_for_alone() {
    let fx = Fixture::new();
    let old = [
        Rar4File::locked("a"),
        Rar4File {
            stored: &OTHER_RAR4,
            ..Rar4File::locked("b")
        },
    ];
    let new = [
        RarEntry::locked("a"),
        RarEntry {
            other: true,
            ..RarEntry::locked("b")
        },
    ];
    for (name, bytes) in [
        ("old.rar", rar4(8, &old, 0)),
        ("new.rar", rar5_with(4, &new)),
    ] {
        let archive = fx.write(name, &bytes);
        assert_errors(&archive, "b", "right", is_wrong_password, is_refused);
    }
}

/// The old encryption lets one wrong password in 256 open an entry.
#[test]
fn an_old_zip_with_two_passwords_never_depends_on_chance() {
    let fx = Fixture::new();
    for i in 0..400 {
        let right = format!("right {i}");
        let names = if i % 2 == 0 { ["a", "b"] } else { ["b", "a"] };
        let archive = old_zip(&fx, &format!("{i}.zip"), names, &right);
        assert_errors(&archive, "b", &right, is_wrong_password, is_refused);
    }
}

/// Twelve entries `r00` and so on with the password "right", and before or after them `others`
/// entries `o00` and so on with "other". All hold `LOCKED`, each in a block of its own.
fn many_with_two_passwords(fx: &Fixture, kind: &str, others: usize, right_first: bool) -> PathBuf {
    let right = (0..12).map(|i| (format!("r{i:02}"), "right"));
    let other = (0..others).map(|i| (format!("o{i:02}"), "other"));
    let entries: Vec<(String, &str)> = match right_first {
        true => right.chain(other).collect(),
        false => other.chain(right).collect(),
    };
    let archive = format!("{others}-{right_first}-{kind}");
    let path = fx.path(&archive);
    match kind {
        "old.zip" => {
            for (name, password) in &entries {
                add_to_old_zip(fx, &archive, name, password);
            }
        }
        "aes.zip" => {
            let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
            for (name, password) in &entries {
                let options = SimpleFileOptions::default();
                let options = options.with_aes_encryption(zip::AesMode::Aes256, password);
                zip.start_file(name.as_str(), options).unwrap();
                zip.write_all(LOCKED).unwrap();
            }
            zip.finish().unwrap();
        }
        "7z" => {
            let mut writer = sevenz_rust2::ArchiveWriter::create(&path).unwrap();
            writer.set_encrypt_header(false);
            for (name, password) in &entries {
                let aes = sevenz_rust2::encoder_options::AesEncoderOptions::new((*password).into());
                let methods = vec![aes.into(), sevenz_rust2::EncoderMethod::LZMA2.into()];
                writer.set_content_methods(methods);
                let entry = sevenz_rust2::ArchiveEntry::new_file(name);
                writer.push_archive_entry(entry, Some(LOCKED)).unwrap();
            }
            writer.finish().unwrap();
        }
        "old.rar" => {
            let files: Vec<Rar4File<'_>> = entries
                .iter()
                .map(|(name, password)| match *password {
                    "right" => Rar4File::locked(name),
                    _ => Rar4File {
                        stored: &OTHER_RAR4,
                        ..Rar4File::locked(name)
                    },
                })
                .collect();
            fx.write(&archive, &rar4(0, &files, 0));
        }
        "new.rar" => {
            let files: Vec<RarEntry<'_>> = entries
                .iter()
                .map(|(name, password)| RarEntry {
                    other: *password == "other",
                    ..RarEntry::locked(name)
                })
                .collect();
            fx.write(&archive, &rar5(&files));
        }
        _ => unreachable!(),
    }
    path
}

/// Extract `selected`, or everything, into a new folder. Returns the result and what is there then.
fn extract_some(
    archive: &Path,
    password: &str,
    selected: &[String],
) -> (Result<OperationSummary, RustyRarError>, Vec<String>) {
    let out = TempDir::new().unwrap();
    let opts = ExtractOptions {
        archive_path: archive.to_owned(),
        target: ExtractTarget::Custom(out.path().to_owned()),
        password: Some(password.to_owned()),
        selected_entries: selected.to_vec(),
        overwrite: false,
        name_encoding: Default::default(),
    };
    let tracker = ProgressTracker::noop("extract");
    let result = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None);
    (result, names_in(out.path()))
}

/// Opening an entry of a ZIP is cheap, so every requested one is asked, however many refuse.
#[test]
fn many_zip_entries_with_another_password_are_no_wrong_password() {
    let fx = Fixture::new();
    for kind in ["aes.zip", "old.zip"] {
        for right_first in [true, false] {
            for others in [8, 30] {
                let archive = many_with_two_passwords(&fx, kind, others, right_first);
                let context = archive.display();
                for password in ["right", "other"] {
                    assert_test(&archive, password, is_refused);
                    let (result, names) = extract_some(&archive, password, &[]);
                    assert!(
                        result.as_ref().is_err_and(is_refused),
                        "{context}: {result:?}"
                    );
                    assert!(names.is_empty(), "{context} {password}: {names:?}");
                }
                assert_test(&archive, "neither", is_wrong_password);
                let (result, names) = extract_some(&archive, "neither", &[]);
                assert!(
                    result.as_ref().is_err_and(is_wrong_password),
                    "{context}: {result:?}"
                );
                assert!(names.is_empty(), "{context}: {names:?}");

                // Only the entries that were asked for count.
                let selected: Vec<String> = (0..others).map(|i| format!("o{i:02}")).collect();
                let (result, names) = extract_some(&archive, "right", &selected);
                assert!(
                    result.as_ref().is_err_and(is_wrong_password),
                    "{context}: {result:?}"
                );
                assert!(names.is_empty(), "{context}: {names:?}");
                let (result, names) = extract_some(&archive, "other", &selected);
                assert!(result.is_ok(), "{context}: {result:?}");
                assert_eq!(names, selected, "{context}");
            }
        }
    }
}

/// In a RAR and a 7Z every entry that refuses the password costs a key and the reading, so only a
/// few are tried. Up to that limit the order does not matter.
#[test]
fn a_few_entries_with_another_password_are_no_wrong_password() {
    let fx = Fixture::new();
    for kind in ["old.rar", "new.rar", "7z"] {
        for right_first in [true, false] {
            let archive = many_with_two_passwords(&fx, kind, 7, right_first);
            assert_test(&archive, "right", is_refused);
            let (result, _) = extract_some(&archive, "right", &[]);
            assert!(
                result.as_ref().is_err_and(is_refused),
                "{}: {result:?}",
                archive.display()
            );
            let (result, names) = extract_some(&archive, "neither", &[]);
            assert!(
                result.as_ref().is_err_and(is_wrong_password),
                "{kind}: {result:?}"
            );
            assert!(names.is_empty(), "{kind}: {names:?}");
        }
    }
}

/// Entries of the same size are tried in the order of the archive, so the answer and the files that
/// are replaced before it are the same every time.
#[test]
fn a_rar_with_two_passwords_never_depends_on_chance() {
    let fx = Fixture::new();
    // Extract everything over an older `r00`. Returns the result, and whether that was replaced.
    let run = |archive: &Path| {
        let out = TempDir::new().unwrap();
        fs::write(out.path().join("r00"), "old").unwrap();
        let mut opts = fx.opts(archive, Some("right"));
        opts.target = ExtractTarget::Custom(out.path().to_owned());
        let tracker = ProgressTracker::noop("extract");
        let result = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None);
        (result, fs::read(out.path().join("r00")).unwrap() != b"old")
    };
    for kind in ["old.rar", "new.rar"] {
        // The first entry proves the password, so the extraction starts.
        let archive = many_with_two_passwords(&fx, kind, 30, true);
        for i in 0..150 {
            let (result, is_replaced) = run(&archive);
            assert!(
                result.as_ref().is_err_and(is_refused),
                "{kind}, run {i}: {result:?}"
            );
            assert!(is_replaced, "{kind}, run {i}");
        }
        // The first ones refuse it, and after a few of them it is taken for a wrong password.
        let archive = many_with_two_passwords(&fx, kind, 30, false);
        for i in 0..150 {
            let (result, is_replaced) = run(&archive);
            assert!(
                result.as_ref().is_err_and(is_wrong_password),
                "{kind}, run {i}: {result:?}"
            );
            assert!(!is_replaced, "{kind}, run {i}");
        }
    }
}

/// Reading encrypted names proves the password, so what refuses it later is damaged.
#[test]
fn damage_in_a_7z_with_encrypted_names_is_damage() {
    let fx = Fixture::new();
    for encrypt_names in [false, true] {
        for damaged in ["first", "second"] {
            let path = fx.path(&format!("{encrypt_names}-{damaged}.7z"));
            let mut writer = sevenz_rust2::ArchiveWriter::create(&path).unwrap();
            writer.set_encrypt_header(encrypt_names);
            for name in ["first", "second"] {
                let aes = sevenz_rust2::encoder_options::AesEncoderOptions::new("right".into());
                let methods = vec![aes.into(), sevenz_rust2::EncoderMethod::LZMA2.into()];
                writer.set_content_methods(methods);
                let entry = sevenz_rust2::ArchiveEntry::new_file(name);
                writer.push_archive_entry(entry, Some(LOCKED)).unwrap();
            }
            writer.finish().unwrap();
            // The packed streams start after the first header, and each has 16 bytes.
            let mut bytes = fs::read(&path).unwrap();
            bytes[if damaged == "first" { 33 } else { 32 + 16 + 1 }] ^= 1;
            fs::write(&path, bytes).unwrap();

            let context = path.display();
            assert_test(&path, "right", is_refused);
            let (result, _) = extract_some(&path, "right", &[]);
            assert!(
                result.as_ref().is_err_and(is_refused),
                "{context}: {result:?}"
            );
            // Alone, only the names can prove the password.
            let alone: Check = if encrypt_names {
                is_refused
            } else {
                is_wrong_password
            };
            assert_alone(&path, damaged, "right", alone);
            assert_error(&path, damaged, "wrong", is_wrong_password);
        }
    }
}

/// An entry that needs no password is damaged whatever the password is, also when it is asked for
/// alone.
#[test]
fn damage_in_an_open_entry_of_a_zip_is_damage() {
    let fx = Fixture::new();
    for aes in [false, true] {
        let path = fx.path(&format!("{aes}.zip"));
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let stored = zip::CompressionMethod::Stored;
        let stored = SimpleFileOptions::default().compression_method(stored);
        zip.start_file("a", stored).unwrap();
        zip.write_all(b"open content").unwrap();
        if aes {
            let locked = stored.with_aes_encryption(zip::AesMode::Aes256, "right");
            zip.start_file("b", locked).unwrap();
            zip.write_all(LOCKED).unwrap();
        }
        zip.finish().unwrap();
        if !aes {
            add_to_old_zip(&fx, "false.zip", "b", "right");
        }
        let mut bytes = fs::read(&path).unwrap();
        let at = bytes
            .windows(12)
            .position(|w| w == b"open content")
            .unwrap();
        bytes[at] ^= 1;
        let archive = fx.write("damaged.zip", &bytes);
        for password in ["right", "wrong"] {
            assert_alone(&archive, "a", password, is_damage);
        }
        assert_test(&archive, "right", is_damage);
    }
}

fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let mut inner = Sha1::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    parts.iter().for_each(|part| inner.update(part));
    let mut outer = Sha1::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The two bytes with which a ZIP entry with AES-256 checks a password before it reads anything:
/// bytes 64 and 65 of PBKDF2 with HMAC-SHA1 and 1000 rounds.
fn aes_zip_check(password: &str, salt: &[u8]) -> [u8; 2] {
    // The fourth block of 20 bytes holds them.
    let mut last = hmac_sha1(password.as_bytes(), &[salt, &4u32.to_be_bytes()]);
    let mut block = last;
    for _ in 1..1000 {
        last = hmac_sha1(password.as_bytes(), &[&last]);
        block
            .iter_mut()
            .zip(last)
            .for_each(|(byte, last)| *byte ^= last);
    }
    [block[4], block[5]]
}

/// Where the data of the entry `name` starts in a ZIP. With AES-256 that is a salt of 16 bytes, the
/// two bytes of `aes_zip_check` and then the content.
fn zip_data_start(bytes: &[u8], name: &str) -> usize {
    let len = |at: usize| usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    let is_header = |at: &usize| {
        bytes[*at..].starts_with(b"PK\x03\x04")
            && len(at + 26) == name.len()
            && bytes[at + 30..].starts_with(name.as_bytes())
    };
    let at = (0..bytes.len() - 30).find(is_header).unwrap();
    at + 30 + name.len() + len(at + 28)
}

/// An ordinary ZIP with AES: `count` entries `f00` and so on with the password "right".
fn aes_zip(count: usize) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    for i in 0..count {
        let options = SimpleFileOptions::default();
        let options = options.with_aes_encryption(zip::AesMode::Aes256, "right");
        zip.start_file(format!("f{i:02}"), options).unwrap();
        zip.write_all(b"some ordinary content of a file").unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// Make the entry `name` accept `password` when it is opened, as one in 65536 does by chance. Its
/// content then does not fit.
fn accept_by_chance(bytes: &mut [u8], name: &str, password: &str) {
    let salt = zip_data_start(bytes, name);
    let check = aes_zip_check("right", &bytes[salt..salt + 16]);
    assert_eq!(
        bytes[salt + 16..salt + 18],
        check,
        "the entry is not as expected"
    );
    let check = aes_zip_check(password, &bytes[salt..salt + 16]);
    bytes[salt + 16..salt + 18].copy_from_slice(&check);
}

/// A wrong password opens one AES entry in 65536, and then its content looks damaged. The other
/// entries still show that the password is wrong.
#[test]
fn a_wrong_password_that_an_aes_entry_accepts_is_still_wrong() {
    const COUNT: usize = 40;
    let fx = Fixture::new();
    let plain = aes_zip(COUNT);
    for place in [0, COUNT / 2, COUNT - 1] {
        let name = format!("f{place:02}");
        let mut lucky = plain.clone();
        accept_by_chance(&mut lucky, &name, "wrong");
        // The same with another entry that is really damaged, before or after it.
        let mut damaged = lucky.clone();
        let other = format!("f{:02}", (place + COUNT / 2 + 3) % COUNT);
        damaged[zip_data_start(&plain, &other) + 20] ^= 1;
        for (kind, bytes) in [("lucky", &lucky), ("damaged", &damaged)] {
            let archive = fx.write(&format!("{kind}-{place}.zip"), bytes);
            let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
            assert!(
                zip.by_index_decrypt(place, b"wrong").is_ok(),
                "{kind} {place}"
            );
            assert!(zip.by_index_decrypt((place + 1) % COUNT, b"wrong").is_err());

            assert_test(&archive, "wrong", is_wrong_password);
            let (result, names) = extract_some(&archive, "wrong", &[]);
            assert!(
                result.as_ref().is_err_and(is_wrong_password),
                "{kind} {place}: {result:?}"
            );
            assert!(names.is_empty(), "{kind} {place}: {names:?}");
            // With one other entry that refuses it, too.
            let selected = [name.clone(), format!("f{:02}", (place + 1) % COUNT)];
            let (result, names) = extract_some(&archive, "wrong", &selected);
            assert!(
                result.as_ref().is_err_and(is_wrong_password),
                "{kind} {place}: {result:?}"
            );
            assert!(names.is_empty(), "{kind} {place}: {names:?}");
            // Alone, nothing tells it from damage. `rustyrar.h` names this limit.
            assert_alone(&archive, &name, "wrong", is_damage);
        }

        // Real damage with the right password is damage, wherever it is.
        let mut damaged = plain.clone();
        damaged[zip_data_start(&plain, &name) + 20] ^= 1;
        let archive = fx.write(&format!("only-damaged-{place}.zip"), &damaged);
        assert_test(&archive, "right", is_damage);
        let (result, _) = extract_some(&archive, "right", &[]);
        assert!(result.as_ref().is_err_and(is_damage), "{place}: {result:?}");
        assert_alone(&archive, &name, "right", is_damage);
        assert_error(&archive, &name, "wrong", is_wrong_password);
    }

    // The entry that was really damaged is read first, as it is the smallest. Nothing is written.
    let mut zip = zip::ZipWriter::new(File::create(fx.path("small.zip")).unwrap());
    for (name, content) in [
        ("large", &b"some ordinary content"[..]),
        ("small", b"little"),
    ] {
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .with_aes_encryption(zip::AesMode::Aes256, "right");
        zip.start_file(name, options).unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap();
    let mut bytes = fs::read(fx.path("small.zip")).unwrap();
    let at = zip_data_start(&bytes, "small") + 20;
    bytes[at] ^= 1;
    let archive = fx.write("small-damaged.zip", &bytes);
    assert_test(&archive, "right", is_damage);
    let (result, names) = extract_some(&archive, "right", &[]);
    assert!(result.as_ref().is_err_and(is_damage), "{result:?}");
    assert!(names.is_empty(), "{names:?}");
    assert_error(&archive, "small", "wrong", is_wrong_password);
}

/// Many wrong passwords for ordinary archives. With the old encryption one entry in 256 opens for
/// each, with AES one in 65536.
#[test]
fn no_wrong_password_for_an_ordinary_zip_looks_like_damage() {
    let fx = Fixture::new();
    for i in 0..30 {
        add_to_old_zip(&fx, "old.zip", &format!("f{i:02}"), "right");
    }
    let old = fx.path("old.zip");
    // Making the key for AES is slow in a test build, so that archive gets fewer of them. There the
    // case itself is in `a_wrong_password_that_an_aes_entry_accepts_is_still_wrong`.
    let aes = fx.write("aes.zip", &aes_zip(20));
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= 600 {
                        break;
                    }
                    let password = format!("wrong {i}");
                    for archive in [&old, &aes] {
                        if archive == &aes && i >= 100 {
                            continue;
                        }
                        assert_test(archive, &password, is_wrong_password);
                        let (result, names) = extract_some(archive, &password, &[]);
                        assert!(
                            result.as_ref().is_err_and(is_wrong_password),
                            "{i}: {result:?}"
                        );
                        assert!(names.is_empty(), "{i}: {names:?}");
                    }
                }
            });
        }
    });
}

/// Opening very many entries takes a while, as each needs a key. So the phase is shown before that.
#[test]
fn the_password_phase_of_a_zip_starts_before_its_entries_are_opened() {
    let fx = Fixture::new();
    let archive = fx.write("t.zip", &aes_zip(60));
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let tracker = ProgressTracker::new("extract", 0, 0, move |event| {
        if event.phase == Some(ProgressPhase::CheckingPassword) {
            token.cancel();
        }
    });
    let opts = fx.opts(&archive, Some("wrong"));
    // The cancel is noticed between two entries. If all were open by then, and the phase was only for
    // what comes after, the answer would be that they all refuse the password.
    let result = extract_archive_with(&opts, 1, &tracker, &cancel, None);
    assert!(
        matches!(result, Err(RustyRarError::Cancelled)),
        "{result:?}"
    );
    let result = extract_archive_with(
        &opts,
        1,
        &ProgressTracker::noop("x"),
        &CancelToken::new(),
        None,
    );
    assert!(
        matches!(result, Err(RustyRarError::InvalidPassword)),
        "{result:?}"
    );
}

/// With AES the password was checked on its own, so a wrong checksum is damage.
#[test]
fn damage_in_an_aes_entry_is_damage() {
    let fx = Fixture::new();
    let path = fx.path("t.zip");
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .with_aes_encryption(zip::AesMode::Aes256, "right");
    zip.start_file("a", options).unwrap();
    zip.write_all(LOCKED).unwrap();
    zip.finish().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let index = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let code = bytes[..index]
        .windows(4)
        .rposition(|w| w == b"PK\x07\x08")
        .unwrap_or(index)
        - 10;
    bytes[code - 1] ^= 1;
    let archive = fx.write("damaged.zip", &bytes);
    assert_error(&archive, "a", "right", is_damage);
    assert_error(&archive, "a", "wrong", is_wrong_password);
}

fn is_wrong_password(error: &RustyRarError) -> bool {
    matches!(error, RustyRarError::InvalidPassword)
}

fn is_damage(error: &RustyRarError) -> bool {
    matches!(error, RustyRarError::Damaged(_))
}

#[test]
fn a_wrong_password_for_an_older_rar_is_no_damage() {
    const SOLID: u16 = 8;
    let fx = Fixture::new();
    let broken = |file| Rar4File { crc: 1, ..file };
    for flags in [0, SOLID] {
        let files = [
            Rar4File::open("a", b"open"),
            Rar4File::locked("b"),
            Rar4File::locked("c"),
        ];
        let archive = fx.write("t.rar", &rar4(flags, &files, 0));
        assert_error(&archive, "b", "wrong", is_wrong_password);
        assert_error(&archive, "c", "wrong", is_wrong_password);
        let tracker = ProgressTracker::noop("test");
        assert!(
            test_archive(&archive, Some("right"), &tracker, &CancelToken::new())
                .unwrap()
                .ok
        );

        // An entry that needs no password says nothing about it.
        let files = [broken(Rar4File::open("a", b"open")), Rar4File::locked("b")];
        let archive = fx.write("open.rar", &rar4(flags, &files, 0));
        assert_error(&archive, "a", "right", is_damage);
        assert_test(&archive, "wrong", is_damage);
        // A solid one is checked from the start, also for one entry. So are a preview and
        // `extract_entry_to`.
        assert_alone(&archive, "a", "wrong", is_damage);
        // The password is checked first. In a solid archive that reads `a` too.
        let whole = if flags == SOLID {
            is_damage
        } else {
            is_wrong_password
        };
        assert_extract(&archive, "a", "wrong", false, whole);

        // `b` shows that the password is right.
        let files = [Rar4File::locked("b"), broken(Rar4File::locked("c"))];
        let archive = fx.write("damaged.rar", &rar4(flags, &files, 0));
        assert_errors(&archive, "c", "right", is_wrong_password, is_refused);
        assert_error(&archive, "c", "wrong", is_wrong_password);
    }

    // With encrypted headers, the first of them does.
    let mut bytes = LOCKED_HEADERS.to_vec();
    let at = bytes.windows(16).position(|w| w == LOCKED_RAR4).unwrap();
    bytes[at] ^= 1;
    let archive = fx.write("headers.rar", &bytes);
    assert_error(&archive, "a", "right", is_damage);
    assert_error(&archive, "a", "wrong", is_wrong_password);
}

#[test]
fn a_wrong_password_for_the_old_zip_encryption_is_no_damage() {
    let fx = Fixture::new();
    fx.write("a", b"some data");
    fx.write("b", b"other data");
    // Stored, so that the content can be changed below.
    let args = ["-q", "-0", "-P", "right", "t.zip", "a", "b"];
    let tool = Command::new("/usr/bin/zip")
        .args(args)
        .current_dir(fx.tmp.path())
        .status();
    assert!(tool.unwrap().success());
    let archive = fx.path("t.zip");
    for i in 0..2000 {
        assert_error(&archive, "a", &format!("wrong {i}"), is_wrong_password);
    }
    // The last byte of the content of `b`, before its data descriptor and the index.
    let mut bytes = fs::read(&archive).unwrap();
    let at = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let descriptor = bytes[..at]
        .windows(4)
        .rposition(|w| w == b"PK\x07\x08")
        .unwrap();
    let mut content = bytes.clone();
    content[descriptor - 1] ^= 1;
    let archive = fx.write("damaged.zip", &content);
    assert_errors(&archive, "b", "right", is_wrong_password, is_refused);
    // The byte that checks the password of an entry, just before its content. The other entry shows
    // that the password is right.
    let descriptor_a = bytes.windows(4).position(|w| w == b"PK\x07\x08").unwrap();
    let checks = [
        ("a", descriptor_a - b"some data".len()),
        ("b", descriptor - b"other data".len()),
    ];
    for (name, content) in checks {
        let mut bytes = bytes.clone();
        bytes[content - 1] ^= 1;
        let archive = fx.write("check.zip", &bytes);
        assert_errors(&archive, name, "right", is_wrong_password, is_refused);
        for i in 0..300 {
            assert_error(&archive, name, &format!("wrong {i}"), is_wrong_password);
        }
    }
    // Nothing shows it if both are damaged.
    for (_, content) in checks {
        bytes[content - 1] ^= 1;
    }
    let archive = fx.write("both.zip", &bytes);
    assert_error(&archive, "b", "right", is_wrong_password);
}

/// A preview cannot be cancelled, so it does not read a huge file to check the password.
#[test]
fn a_preview_reads_only_so_much_to_check_the_password() {
    let fx = Fixture::new();
    let large = fx.write("large.txt", b"text");
    let file = fs::File::options().write(true).open(&large).unwrap();
    file.set_len(33 << 20).unwrap();
    let small = fx.write("small.txt", b"some data");
    for with_small in [false, true] {
        let inputs = if with_small {
            vec![large.clone(), small.clone()]
        } else {
            vec![large.clone()]
        };
        let zip = fx.path(&format!("{with_small}.zip"));
        let mut tool = Command::new("/usr/bin/zip");
        tool.args(["-q", "-0", "-j", "-P", "right"])
            .arg(&zip)
            .args(&inputs);
        assert!(tool.status().unwrap().success());
        let sevenz = fx.path(&format!("{with_small}.7z"));
        let mut opts = create_opts(&sevenz, ArchiveFormat::SevenZ, &inputs, Some("right"));
        opts.level = CompressionLevel::Store;
        let mut advanced = rustyrar_core::sevenz_defaults(opts.level, u64::MAX);
        advanced.encrypt_names = false;
        opts.advanced = Some(advanced);
        create_archive(&opts, &ProgressTracker::noop("x"), &CancelToken::new()).unwrap();
        for (archive, passwords) in [(&zip, 300), (&sevenz, 3)] {
            let shown = preview_entry(archive, "large.txt", Some("right"));
            // The small file can have another password, so it does not help.
            let refused = |e: &RustyRarError| e.to_string().contains("extract it");
            assert!(shown.as_ref().is_err_and(refused), "{archive:?}: {shown:?}");
            // No noise, whatever the error is.
            for i in 0..passwords {
                let shown = preview_entry(archive, "large.txt", Some(&format!("wrong {i}")));
                assert!(shown.is_err(), "{i}: {archive:?}");
            }
        }
    }
}

/// The preview ends before the checksum of such a file.
#[test]
fn a_preview_of_a_large_stored_file_checks_the_password() {
    let fx = Fixture::new();
    let text = "some text\n".repeat(60_000);
    let inputs = [fx.write("a.txt", text.as_bytes())];
    let args = ["-q", "-0", "-P", "right", "t.zip", "a.txt"];
    let tool = Command::new("/usr/bin/zip")
        .args(args)
        .current_dir(fx.tmp.path())
        .status();
    assert!(tool.unwrap().success());
    let sevenz = fx.path("t.7z");
    let mut opts = create_opts(&sevenz, ArchiveFormat::SevenZ, &inputs, Some("right"));
    opts.level = CompressionLevel::Store;
    let mut advanced = rustyrar_core::sevenz_defaults(opts.level, u64::MAX);
    advanced.encrypt_names = false;
    opts.advanced = Some(advanced);
    create_archive(&opts, &ProgressTracker::noop("x"), &CancelToken::new()).unwrap();

    for (archive, passwords) in [(fx.path("t.zip"), 1500), (sevenz, 5)] {
        for i in 0..passwords {
            let shown = preview_entry(&archive, "a.txt", Some(&format!("wrong {i}")));
            assert!(
                shown.as_ref().is_err_and(is_wrong_password),
                "{i}: {archive:?}"
            );
        }
        let shown = preview_entry(&archive, "a.txt", Some("right")).unwrap();
        assert!(matches!(
            shown,
            PreviewContent::Text {
                truncated: true,
                ..
            }
        ));
    }
}

#[test]
fn a_wrong_password_for_a_7z_with_readable_names_is_no_damage() {
    let fx = Fixture::new();
    let inputs = [fx.write("a", b"some data")];
    for level in [CompressionLevel::Store, CompressionLevel::Normal] {
        let archive = fx.path("own.7z");
        let mut opts = create_opts(&archive, ArchiveFormat::SevenZ, &inputs, Some("right"));
        opts.level = level;
        let mut advanced = rustyrar_core::sevenz_defaults(level, u64::MAX);
        advanced.encrypt_names = false;
        opts.advanced = Some(advanced);
        create_archive(&opts, &ProgressTracker::noop("create"), &CancelToken::new()).unwrap();
        for i in 0..20 {
            assert_error(&archive, "a", &format!("wrong {i}"), is_wrong_password);
        }
    }
}

#[test]
fn a_7z_password_error_comes_before_any_change() {
    let fx = Fixture::new();
    // Without 4 bytes to check, a checksum would match by chance for one wrong password in 256.
    for (a, b) in [
        ("", "some data"),
        ("", "tiny"),
        ("four", "five"),
        ("some data", "x"),
    ] {
        let inputs = [fx.write("a", a.as_bytes()), fx.write("b", b.as_bytes())];
        for (level, encrypt_names) in [
            (CompressionLevel::Store, false),
            (CompressionLevel::Normal, false),
            (CompressionLevel::Normal, true),
        ] {
            let archive = fx.path("own.7z");
            let mut opts = create_opts(&archive, ArchiveFormat::SevenZ, &inputs, Some("right"));
            opts.level = level;
            let mut advanced = rustyrar_core::sevenz_defaults(level, u64::MAX);
            advanced.encrypt_names = encrypt_names;
            opts.advanced = Some(advanced);
            let tracker = ProgressTracker::noop("create");
            create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
            assert_password_comes_first(&archive, 3);
        }
    }

    // A block that needs no password, before the one that does.
    let mixed = fx.path("mixed.7z");
    let mut writer = sevenz_rust2::ArchiveWriter::create(&mixed).unwrap();
    writer.set_encrypt_header(false);
    let entry = sevenz_rust2::ArchiveEntry::new_file;
    writer
        .push_archive_entry(entry("a"), Some(&b"open"[..]))
        .unwrap();
    let aes = sevenz_rust2::encoder_options::AesEncoderOptions::new("right".into());
    writer.set_content_methods(vec![aes.into(), sevenz_rust2::EncoderMethod::LZMA2.into()]);
    writer
        .push_archive_entry(entry("b"), Some(&b"locked"[..]))
        .unwrap();
    writer.finish().unwrap();
    assert_password_comes_first(&mixed, 3);
}

// ---- ZIP ----

#[test]
fn the_last_zip_entry_of_a_name_wins() {
    let fx = Fixture::new();
    let archive = fx.path("t.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    // The first of each pair is much larger, so in parallel it would finish last.
    let big = "first ".repeat(200_000);
    for i in 0..20 {
        for (name, text) in [
            (format!("{i}.txt"), big.as_str()),
            (format!("./{i}.txt"), "last"),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
    }
    zip.start_file("link", SimpleFileOptions::default())
        .unwrap();
    zip.add_symlink("./link", "0.txt", SimpleFileOptions::default())
        .unwrap();
    zip.finish().unwrap();
    fx.extract(&archive).unwrap();
    for i in 0..20 {
        assert_eq!(fx.read(&format!("{i}.txt")), "last", "{i}");
    }
    fx.assert_link("link", "0.txt");
    assert_eq!(fx.names().len(), 21);
}

#[test]
fn a_zip_date_without_the_extra_field_is_local_time() {
    use chrono::TimeZone;
    let fx = Fixture::new();
    let archive = fx.path("t.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    let date = zip::DateTime::from_date_and_time(2020, 7, 1, 12, 30, 10).unwrap();
    zip.start_file("a", SimpleFileOptions::default().last_modified_time(date))
        .unwrap();
    zip.finish().unwrap();
    fx.extract(&archive).unwrap();
    let expected = chrono::Local
        .with_ymd_and_hms(2020, 7, 1, 12, 30, 10)
        .unwrap();
    assert_eq!(
        fs::metadata(fx.out().join("a")).unwrap().mtime(),
        expected.timestamp()
    );
}

#[test]
fn a_zip_made_on_windows_gives_no_mode() {
    let fx = Fixture::new();
    let archive = fx.path("t.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    zip.start_file("a", SimpleFileOptions::default().system(zip::System::Dos))
        .unwrap();
    zip.finish().unwrap();
    fx.extract(&archive).unwrap();
    fs::write(fx.out().join("normal"), "").unwrap();
    assert_eq!(fx.mode("a"), fx.mode("normal"));
}

#[test]
fn unsafe_zip_links_are_skipped_and_reported() {
    let fx = Fixture::new();
    let archive = fx.path("t.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    let options = SimpleFileOptions::default();
    zip.add_symlink("out", "../secret", options).unwrap();
    zip.add_symlink("long", "x".repeat(100_000), options)
        .unwrap();
    zip.start_file("a", options).unwrap();
    zip.finish().unwrap();
    let mut reported = Vec::new();
    let summary = fx.extract(&archive).unwrap();
    reported.extend(skipped(&summary));
    reported.sort();
    assert_eq!(reported, ["long", "out"]);
    assert_eq!(fx.names(), ["a"]);
}

// ---- TAR and GZ ----

#[test]
fn tar_links_are_created_or_reported() {
    let fx = Fixture::new();
    let archive = fx.path("t.tar");
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o4750);
    header.set_mtime(DATE as u64);
    header.set_size(4);
    tar.append_data(&mut header, "./f", &b"data"[..]).unwrap();
    for (kind, name, target) in [
        (tar::EntryType::Link, "hard", "./f"),
        (tar::EntryType::Symlink, "soft", "f"),
        (tar::EntryType::Link, "bad-hard", "../secret"),
        (tar::EntryType::Symlink, "bad-soft", "/etc/passwd"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(0);
        tar.append_link(&mut header, name, target).unwrap();
    }
    tar.finish().unwrap();
    drop(tar);

    let summary = fx.extract(&archive).unwrap();
    assert_eq!(skipped(&summary), ["bad-hard", "bad-soft"]);
    assert_eq!(fx.names(), ["f", "hard", "soft"]);
    assert_eq!(fx.mode("f"), 0o750);
    fx.assert_date("f");
    fx.assert_link("soft", "f");
    let ino = |name: &str| fs::metadata(fx.out().join(name)).unwrap().ino();
    assert_eq!(ino("f"), ino("hard"));
}

#[test]
fn the_root_folder_of_a_tar_is_ignored() {
    let fx = Fixture::new();
    fx.assert_details(&fx.pack("t.tar", "/usr/bin/tar", &["-cf"], &["."]));
}

#[test]
fn gz_keeps_its_date() {
    let fx = Fixture::new();
    let archive = fx.path("a.txt.gz");
    let mut gz = flate2::GzBuilder::new()
        .mtime(DATE as u32)
        .write(File::create(&archive).unwrap(), flate2::Compression::fast());
    gz.write_all(b"data").unwrap();
    gz.finish().unwrap();
    fx.extract(&archive).unwrap();
    fx.assert_date("a.txt");
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(data).unwrap();
    gz.finish().unwrap()
}

/// `cat a.gz b.gz`, pigz and bgzip make files with several members.
#[test]
fn every_member_of_a_gz_is_read() {
    let zeros = vec![0u8; 20_000];
    for padding in [&[][..], &[0], &zeros] {
        let fx = Fixture::new();
        let archive = fx.write(
            "a.txt.gz",
            &[&gz(b"one "), &gz(b""), &gz(b"two"), padding].concat(),
        );
        fx.extract(&archive).unwrap();
        assert_eq!(fx.read("a.txt"), "one two");
        let tracker = ProgressTracker::noop("test");
        let tested = test_archive(&archive, None, &tracker, &CancelToken::new()).unwrap();
        assert_eq!(tested.bytes_verified, 7);
        let preview = format!("{:?}", preview_entry(&archive, "a.txt", None).unwrap());
        assert!(preview.contains("one two"), "{preview}");

        let fx = Fixture::new();
        let tar = fs::read(fx.create(ArchiveFormat::Tar, &noise(5_000), None)).unwrap();
        let (start, end) = tar.split_at(1_000);
        let archive = fx.write("t.tar.gz", &[&gz(start), &gz(end), padding].concat());
        assert_eq!(list_archive(&archive, None).unwrap().entry_count, 1);
        fx.extract(&archive).unwrap();
        assert!(fs::read(fx.out().join("a.txt")).unwrap() == noise(5_000));
        test_archive(&archive, None, &tracker, &CancelToken::new()).unwrap();
        preview_entry(&archive, "a.txt", None).unwrap();
    }

    // The first byte of the second member is the last one in the read buffer.
    let fx = Fixture::new();
    let first = gz(b"one ");
    let zeros = vec![0u8; 8191 - first.len()];
    let archive = fx.write("a.txt.gz", &[&first, &zeros[..], &gz(b"two")].concat());
    assert!(fx.extract(&archive).unwrap().skipped.is_empty());
    assert_eq!(fx.read("a.txt"), "one two");
}

/// A GZ and a TAR.GZ that hold `a.txt`, each with `extra` after the end.
fn gz_archives_with(fx: &Fixture, extra: &[u8]) -> [PathBuf; 2] {
    let tar = fs::read(fx.create(ArchiveFormat::Tar, b"content", None)).unwrap();
    [
        fx.write("a.txt.gz", &[&gz(b"content"), extra].concat()),
        fx.write("t.tar.gz", &[&gz(&tar), extra].concat()),
    ]
}

/// The `gzip` tool ignores such data with a warning.
#[test]
fn extra_data_after_a_gz_is_ignored_and_reported() {
    let extras: [&[u8]; 4] = [b"some text", b"\0\0some text", b"\x1f", b"\x1fnot gzip"];
    for extra in extras {
        for i in 0..2 {
            let fx = Fixture::new();
            let archive = &gz_archives_with(&fx, extra)[i];
            let summary = fx.extract(archive).unwrap();
            assert_eq!(fx.names(), ["a.txt"]);
            assert_eq!(fx.read("a.txt"), "content");
            assert_eq!(skipped(&summary), [["a.txt.gz", "t.tar.gz"][i]]);
            assert_eq!(
                summary.skipped[0].reason,
                "extra data after the end of the archive was ignored"
            );
            let tracker = ProgressTracker::noop("test");
            assert!(
                test_archive(archive, None, &tracker, &CancelToken::new())
                    .unwrap()
                    .ok
            );
            assert_eq!(list_archive(archive, None).unwrap().entry_count, 1);
            let preview = format!("{:?}", preview_entry(archive, "a.txt", None).unwrap());
            assert!(preview.contains("content"), "{preview}");
        }
    }
}

#[test]
fn a_damaged_later_gz_member_is_an_error() {
    let member = gz(b"more");
    let mut bad_checksum = member.clone();
    let at = member.len() - 8;
    bad_checksum[at] ^= 1;
    for extra in [&member[..2], &member[..member.len() - 4], &bad_checksum] {
        for i in 0..2 {
            let fx = Fixture::new();
            let archive = &gz_archives_with(&fx, extra)[i];
            assert!(fx.extract(archive).is_err());
            assert!(fx.names().is_empty(), "{:?}", fx.names());
            let tracker = ProgressTracker::noop("test");
            assert!(test_archive(archive, None, &tracker, &CancelToken::new()).is_err());
        }
    }
}

#[test]
fn special_tar_entries_are_reported_and_metadata_is_not() {
    let fx = Fixture::new();
    let archive = fx.path("t.tar");
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    for (kind, name, data) in [
        (
            tar::EntryType::XGlobalHeader,
            "pax_global_header",
            &b"15 comment=abc\n"[..],
        ),
        (tar::EntryType::Char, "char", b""),
        (tar::EntryType::Block, "block", b""),
        (tar::EntryType::Fifo, "pipe", b""),
        (tar::EntryType::Regular, "f", b"data"),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, name, data).unwrap();
    }
    tar.finish().unwrap();
    drop(tar);
    let summary = fx.extract(&archive).unwrap();
    assert_eq!(skipped(&summary), ["char", "block", "pipe"]);
    assert_eq!(fx.names(), ["f"]);
    let listed = list_archive(&archive, None).unwrap().entries;
    assert!(listed.iter().all(|e| e.name != "pax_global_header"));
}

// ---- RAR. No free tool makes these archives, so they are built here, without compression. ----

const UNIX: u64 = 1;
const WINDOWS: u64 = 0;

#[derive(Clone, Copy)]
struct RarEntry<'a> {
    name: &'a str,
    data: &'a [u8],
    attr: u64,
    host: u64,
    /// Kind and target: 1 is a symbolic link, 4 a hard link, 5 a copy of another file.
    redirect: Option<(u64, &'a str)>,
    /// Encrypted. Then `data` has to be `LOCKED` or empty.
    locked: bool,
    /// The password is "other".
    other: bool,
    /// Has a checksum, and the value that tells whether a password is right.
    checks: bool,
    /// Has no such value for the password, whatever `checks` says.
    silent: bool,
    /// The flags 8 and 16: a part of the entry is in the volume before or after.
    split: u8,
    /// The field for the version, the method and the dictionary of the compression. 0 means none.
    method: u64,
}

impl<'a> RarEntry<'a> {
    fn file(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            attr: 0o100755,
            host: UNIX,
            redirect: None,
            locked: false,
            other: false,
            checks: true,
            silent: false,
            split: 0,
            method: 0,
        }
    }

    fn locked(name: &'a str) -> Self {
        Self {
            locked: true,
            ..Self::file(name, LOCKED)
        }
    }

    fn redirect(name: &'a str, kind: u64, target: &'a str) -> Self {
        Self {
            redirect: Some((kind, target)),
            ..Self::file(name, b"")
        }
    }
}

fn vint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n > 0x7f {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out
}

fn rar5_block(header: &[u8]) -> Vec<u8> {
    let body = [vint(header.len() as u64), header.to_vec()].concat();
    [crc32fast::hash(&body).to_le_bytes().to_vec(), body].concat()
}

fn rar5(entries: &[RarEntry<'_>]) -> Vec<u8> {
    rar5_with(0, entries)
}

/// The flag 4 means solid.
fn rar5_with(flags: u8, entries: &[RarEntry<'_>]) -> Vec<u8> {
    rar5_volume(&[1, 0, flags], entries, 0)
}

/// `main` is the header of the archive, and `end_flags` is 1 if another volume follows.
fn rar5_volume(main: &[u8], entries: &[RarEntry<'_>], end_flags: u8) -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    out.extend(rar5_block(main));
    for e in entries {
        let mut extra = Vec::new();
        if let Some((kind, target)) = e.redirect {
            let len = vint(target.len() as u64);
            let record = [
                vec![5],
                vint(kind),
                vec![0],
                len,
                target.as_bytes().to_vec(),
            ]
            .concat();
            extra.extend([vint(record.len() as u64), record].concat());
        }
        if e.locked {
            let salt_and_start: Vec<u8> = (1..=32).collect();
            let tells = e.checks && !e.silent;
            let check: &[u8] = match (tells, e.other) {
                (false, _) => &[],
                (true, false) => &RAR5_CHECK,
                (true, true) => &OTHER_CHECK,
            };
            let start = vec![1, 0, u8::from(tells), 5];
            let record = [start, salt_and_start, check.to_vec()].concat();
            extra.extend([vint(record.len() as u64), record].concat());
        }
        // All of the data is in the first part.
        let stored: &[u8] = match e {
            _ if e.split & 8 != 0 => &[],
            _ if e.locked && !e.data.is_empty() && e.other => &OTHER_RAR5,
            _ if e.locked && !e.data.is_empty() => &LOCKED_RAR5,
            _ => e.data,
        };
        let crc = crc32fast::hash(e.data).to_le_bytes();
        let is_dir = e.attr & 0o170000 == 0o040000;
        let header = [
            vec![2, 1 | 2 | e.split],
            vint(extra.len() as u64),
            vint(stored.len() as u64),
            // The date is present, and mostly the checksum.
            vec![2 | u8::from(e.checks) << 2 | u8::from(is_dir)],
            vint(e.data.len() as u64),
            vint(e.attr),
            (DATE as u32).to_le_bytes().to_vec(),
            if e.checks { crc.to_vec() } else { Vec::new() },
            vint(e.method),
            vint(e.host),
            vint(e.name.len() as u64),
            e.name.as_bytes().to_vec(),
            extra,
        ]
        .concat();
        out.extend(rar5_block(&header));
        out.extend(stored);
    }
    out.extend(rar5_block(&[5, 0, end_flags]));
    out
}

/// A file of the older format.
#[derive(Clone, Copy)]
struct Rar4File<'a> {
    name: &'a str,
    flags: u16,
    /// The content as it is stored, which can be encrypted or a part of the whole.
    stored: &'a [u8],
    size: usize,
    crc: u32,
    mode: u32,
}

impl<'a> Rar4File<'a> {
    fn open(name: &'a str, data: &'a [u8]) -> Self {
        let crc = crc32fast::hash(data);
        Self {
            name,
            flags: 0,
            stored: data,
            size: data.len(),
            crc,
            mode: 0o100755,
        }
    }

    /// Holds `LOCKED`.
    fn locked(name: &'a str) -> Self {
        // Encrypted, with a salt.
        Self {
            flags: 0x0404,
            stored: &LOCKED_RAR4,
            ..Self::open(name, LOCKED)
        }
    }

    fn locked_empty(name: &'a str) -> Self {
        Self {
            flags: 0x0404,
            ..Self::open(name, b"")
        }
    }

    /// The library does not look at the content of a link in test mode.
    fn locked_link(name: &'a str) -> Self {
        Self {
            mode: 0o120777,
            ..Self::locked(name)
        }
    }

    fn locked_folder(name: &'a str) -> Self {
        Self {
            flags: 0x04e4,
            mode: 0o040755,
            ..Self::open(name, b"")
        }
    }
}

/// The content of the encrypted entries. The password is "right".
const LOCKED: &[u8] = b"some data";
/// `LOCKED` with the encryption of RAR 3 and 4, and the salt 1, 2, ... 8.
const LOCKED_RAR4: [u8; 16] = 0x585dd11ba74d5bb2edd158e03a22d0a1u128.to_be_bytes();
/// `LOCKED` with the encryption of RAR 5, the salt 1, 2, ... 16, the start value 17, 18, ... 32 and
/// 2^5 rounds.
const LOCKED_RAR5: [u8; 16] = 0x5d1eb5418c472f31e7755afee905d473u128.to_be_bytes();
/// Tells whether the password is right, with a checksum.
const RAR5_CHECK: [u8; 12] = [
    0x66, 0xd0, 0x41, 0x46, 2, 0x34, 0xc8, 0x8c, 0xb9, 0x54, 0x97, 0x5b,
];

/// The same three with the password "other".
const OTHER_RAR4: [u8; 16] = 0xcda1eb65c91fa9b8c6c98b5efd534b56u128.to_be_bytes();
const OTHER_RAR5: [u8; 16] = 0x41aa14b4e1b987d7b6fe6120d7d8bb91u128.to_be_bytes();
const OTHER_CHECK: [u8; 12] = [
    0x2e, 0xc4, 0x0b, 0x4a, 0x2e, 0x72, 0x6b, 0xe2, 0x79, 0xe1, 0x79, 0xb4,
];

/// The files `a` and `b` with `LOCKED`, in the older format with encrypted headers.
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

/// An archive of the older format, or one volume of it. The files are stored without compression.
fn rar4(flags: u16, files: &[Rar4File<'_>], end_flags: u16) -> Vec<u8> {
    let block = |body: Vec<u8>| {
        let crc = crc32fast::hash(&body) as u16;
        [crc.to_le_bytes().to_vec(), body].concat()
    };
    let main = [
        &[0x73][..],
        &flags.to_le_bytes(),
        &[13, 0, 0, 0, 0, 0, 0, 0],
    ]
    .concat();
    let mut out = [b"Rar!\x1a\x07\x00".to_vec(), block(main)].concat();
    for file in files {
        let salt: &[u8] = if file.flags & 0x0400 != 0 {
            &[1, 2, 3, 4, 5, 6, 7, 8]
        } else {
            &[]
        };
        let header = [
            &[0x74][..],
            &(0x8000 | file.flags).to_le_bytes(),
            &((32 + file.name.len() + salt.len()) as u16).to_le_bytes(),
            &(file.stored.len() as u32).to_le_bytes(),
            &(file.size as u32).to_le_bytes(),
            &[3],
            &file.crc.to_le_bytes(),
            &0x5021_0000u32.to_le_bytes(),
            &[29, 0x30],
            &(file.name.len() as u16).to_le_bytes(),
            &file.mode.to_le_bytes(),
            file.name.as_bytes(),
            salt,
        ]
        .concat();
        out.extend(block(header));
        out.extend(file.stored);
    }
    out.extend(block(
        [&[0x7b][..], &(0x4000 | end_flags).to_le_bytes(), &[7, 0]].concat(),
    ));
    out
}

/// One symbolic link: in the older format the target is the content of the entry.
fn rar4_symlink(name: &str, target: &str) -> Vec<u8> {
    let link = Rar4File {
        mode: 0o120777,
        ..Rar4File::open(name, target.as_bytes())
    };
    rar4(0, &[link], 0)
}

#[test]
fn a_rar_password_error_comes_before_any_change() {
    const SOLID: u16 = 8;
    let fx = Fixture::new();
    let files = || [Rar4File::open("a", b"open"), Rar4File::locked("b")];
    let old = rar4(0, &files(), 0);
    assert_password_comes_first(&fx.write("old.rar", &old), 2);
    assert_password_comes_first(&fx.write("solid.rar", &rar4(SOLID, &files(), 0)), 2);
    let both = [Rar4File::locked("a"), Rar4File::locked("b")];
    assert_password_comes_first(&fx.write("both.rar", &rar4(0, &both, 0)), 2);
    let new = rar5(&[
        RarEntry::file("a", b"open"),
        RarEntry {
            locked: true,
            ..RarEntry::file("b", LOCKED)
        },
    ]);
    assert_password_comes_first(&fx.write("new.rar", &new), 2);

    // Volumes: `a` is split, and `b` is in the second one.
    let start = Rar4File {
        flags: 2,
        stored: b"op",
        crc: crc32fast::hash(b"op"),
        ..Rar4File::open("a", b"open")
    };
    let end = Rar4File {
        flags: 1,
        stored: b"en",
        ..Rar4File::open("a", b"open")
    };
    let first = fx.write("v.part1.rar", &rar4(0x0111, &[start], 1));
    fx.write(
        "v.part2.rar",
        &rar4(0x0011, &[end, Rar4File::locked("b")], 0),
    );
    assert_password_comes_first(&first, 2);

    // An archive that was cut into pieces.
    let first = fx.write("cut.rar.001", &old[..60]);
    fx.write("cut.rar.002", &old[60..]);
    assert_password_comes_first(&first, 2);
}

#[test]
fn a_rar_password_is_only_needed_for_wanted_entries() {
    let fx = Fixture::new();
    let files = || [Rar4File::open("a", b"open"), Rar4File::locked("b")];
    let mut opts = fx.opts(&fx.write("t.rar", &rar4(0, &files(), 0)), None);
    opts.selected_entries = vec!["a".to_owned()];
    let tracker = ProgressTracker::noop("extract");
    extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None).unwrap();
    assert_eq!(fx.names(), ["a"]);

    // The library unpacks all of a solid archive, also what is skipped.
    opts.archive_path = fx.write("solid.rar", &rar4(8, &files(), 0));
    fs::write(fx.out().join("a"), "my newer notes").unwrap();
    let res = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None);
    assert!(
        matches!(res, Err(RustyRarError::PasswordRequired)),
        "{res:?}"
    );
    assert_eq!(fx.read("a"), "my newer notes");
}

/// In test mode the library passes some entries without comparing a checksum. If one of them comes
/// first, or is the smallest, it must not count as proof that the password is right.
#[test]
fn a_rar_entry_that_verifies_nothing_does_not_prove_the_password() {
    let fx = Fixture::new();
    let mut archives = Vec::new();
    for solid in [0, 8] {
        for (name, first) in [
            ("link", Rar4File::locked_link("0")),
            ("folder", Rar4File::locked_folder("0")),
            ("empty", Rar4File::locked_empty("0")),
        ] {
            let mixed = [first, Rar4File::open("a", b"open"), Rar4File::locked("b")];
            archives.push((format!("{name}{solid}.rar"), rar4(solid, &mixed, 0)));
        }
        let all = [
            Rar4File::locked_link("0"),
            Rar4File::locked_empty("a"),
            Rar4File::locked("b"),
        ];
        archives.push((format!("all{solid}.rar"), rar4(solid, &all, 0)));
    }
    for solid in [0, 4] {
        let first = RarEntry {
            checks: false,
            ..RarEntry::locked("0")
        };
        let mixed = [first, RarEntry::file("a", b"open"), RarEntry::locked("b")];
        archives.push((format!("no-checksum{solid}.rar"), rar5_with(solid, &mixed)));
    }
    for (name, bytes) in archives {
        assert_password_comes_first(&fx.write(&name, &bytes), 1);
    }
}

/// The size and the checksum in a header do not say that the library compares any content.
#[test]
fn a_rar_entry_that_only_claims_content_does_not_prove_the_password() {
    let fx = Fixture::new();
    // The library ignores the name in front of the last `/` if it has only dots, and then it does
    // not unpack the entry, or it unpacks it in a solid archive without a check.
    let no_data = Rar4File {
        stored: b"",
        crc: 0,
        ..Rar4File::locked("0")
    };
    for (case, first) in [
        ("no data", no_data),
        ("dots", Rar4File::locked(".../")),
        ("no name", Rar4File::locked("")),
    ] {
        for solid in [0, 8] {
            let files = [first, Rar4File::open("a", b"open"), Rar4File::locked("b")];
            let archive = fx.write(&format!("{case}{solid}.rar"), &rar4(solid, &files, 0));
            assert_password_comes_first(&archive, 1);
        }
    }

    // A name that is cut off before its last `/`.
    let long = ".../".repeat(300);
    let files = [
        Rar4File::locked(&long),
        Rar4File::open("a", b"open"),
        Rar4File::locked("b"),
    ];
    let mut opts = fx.opts(&fx.write("long.rar", &rar4(8, &files, 0)), Some("wrong"));
    opts.selected_entries = vec!["a".to_owned(), "b".to_owned()];
    let tracker = ProgressTracker::noop("extract");
    let ask = |_: &Path| -> ConflictChoice { panic!("asked") };
    fs::create_dir(fx.out()).unwrap();
    fs::write(fx.out().join("a"), "my newer notes").unwrap();
    let res = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), Some(&ask));
    assert!(
        matches!(res, Err(RustyRarError::InvalidPassword)),
        "{res:?}"
    );
}

/// RAR 5 can tell for each entry whether the password is right, also without content.
#[test]
fn a_rar_5_entry_without_content_can_check_the_password() {
    let fx = Fixture::new();
    for solid in [0, 4] {
        for (name, entry) in [
            ("symlink", RarEntry::redirect("z", 1, "a")),
            ("hardlink", RarEntry::redirect("z", 4, "a")),
            ("copy", RarEntry::redirect("z", 5, "a")),
            (
                "folder",
                RarEntry {
                    attr: 0o040755,
                    ..RarEntry::file("z", b"")
                },
            ),
            ("empty", RarEntry::file("z", b"")),
        ] {
            let locked = RarEntry {
                locked: true,
                ..entry
            };
            let files = [
                RarEntry::file("a", b"open"),
                RarEntry::file("b", b"open"),
                locked,
            ];
            let archive = fx.write(&format!("{name}{solid}.rar"), &rar5_with(solid, &files));
            assert_password_comes_first(&archive, 1);
        }
    }
}

/// Then no password can be told from the right one, but the result does not depend on it.
#[test]
fn a_rar_with_only_empty_encrypted_entries_needs_a_password() {
    for solid in [0, 8] {
        for locked in [
            Rar4File::locked_link("z"),
            Rar4File::locked_folder("z"),
            Rar4File::locked_empty("z"),
        ] {
            let fx = Fixture::new();
            let is_link = locked.mode == 0o120777;
            let archive = fx.write(
                "t.rar",
                &rar4(solid, &[Rar4File::open("a", b"open"), locked], 0),
            );
            fs::create_dir(fx.out()).unwrap();
            fs::write(fx.out().join("a"), "my newer notes").unwrap();
            let ask = |_: &Path| ConflictChoice::Replace;
            let res = fx.extract_with(&archive, None, Some(&ask));
            assert!(
                matches!(res, Err(RustyRarError::PasswordRequired)),
                "{res:?}"
            );
            assert_eq!(fx.read("a"), "my newer notes");
            assert_eq!(fx.names(), ["a"]);
            fx.extract_with(&archive, Some("any"), Some(&ask)).unwrap();
            assert_eq!(fx.read("a"), "open");
            assert_eq!(fx.names(), if is_link { vec!["a"] } else { vec!["a", "z"] });
        }
    }
}

/// With a wrong password the content would be noise, and nothing would show it.
#[test]
fn a_rar_that_cannot_show_a_wrong_password_changes_nothing() {
    let without = RarEntry {
        checks: false,
        ..RarEntry::locked("b")
    };
    let with = RarEntry {
        silent: true,
        ..RarEntry::locked("b")
    };
    let open = RarEntry::file("a", b"open");
    // For an entry in several volumes the library needs a checksum in the first and last part. It
    // also takes the next entry for the rest if that does not say that it is one.
    let split = |solid: u8, first: RarEntry<'_>, last: RarEntry<'_>, flag: u8| {
        let first = RarEntry { split: 16, ..first };
        let last = RarEntry {
            split: flag,
            ..last
        };
        vec![
            (
                "t.part1.rar",
                rar5_volume(&[1, 0, 1 | solid], &[open, first], 1),
            ),
            (
                "t.part2.rar",
                rar5_volume(&[1, 0, 1 | 2 | solid, 1], &[last], 0),
            ),
        ]
    };
    let mut cases = Vec::new();
    for solid in [0, 4] {
        cases.push(vec![("t.rar", rar5_with(solid, &[open, without]))]);
        cases.push(split(solid, with, without, 8));
        cases.push(split(solid, without, with, 8));
        cases.push(split(solid, with, without, 0));
    }
    for (case, volumes) in cases.iter().enumerate() {
        let fx = Fixture::new();
        for (name, bytes) in volumes {
            fx.write(name, bytes);
        }
        let archive = fx.path(volumes[0].0);
        fs::create_dir(fx.out()).unwrap();
        for name in ["a", "b"] {
            fs::write(fx.out().join(name), "my newer notes").unwrap();
        }
        let ask = |_: &Path| -> ConflictChoice { panic!("asked") };
        for password in [None, Some("wrong"), Some("right")] {
            let error = fx.extract_with(&archive, password, Some(&ask)).unwrap_err();
            match password {
                None => assert!(
                    matches!(error, RustyRarError::PasswordRequired),
                    "{error:?}"
                ),
                _ => {
                    let error = error.to_string();
                    assert!(error.contains("cannot be checked"), "case {case}: {error}");
                }
            }
            assert_eq!([fx.read("a"), fx.read("b")], ["my newer notes"; 2]);
        }
    }
}

#[test]
fn a_wrong_password_for_encrypted_rar_headers_is_named() {
    let fx = Fixture::new();
    let archive = fx.write("headers.rar", LOCKED_HEADERS);
    assert_password_comes_first(&archive, 2);
    // With "probe 6" the library takes the noise for a header without a checksum, and then for the
    // end of the archive. That happens for about one wrong password in 100.
    for password in [Some("wrong"), Some("probe 6")] {
        let res = list_archive(&archive, password);
        assert!(
            matches!(res, Err(RustyRarError::InvalidPassword)),
            "{res:?}"
        );
        let res = preview_entry(&archive, "a", password);
        assert!(
            matches!(res, Err(RustyRarError::InvalidPassword)),
            "{res:?}"
        );
        let res = fx.extract_with(&archive, password, None);
        assert!(
            matches!(res, Err(RustyRarError::InvalidPassword)),
            "{res:?}"
        );
    }

    // The headers before the damage show that the password is right.
    let mut bytes = LOCKED_HEADERS.to_vec();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let damaged = fx.write("late.rar", &bytes);
    for error in [
        list_archive(&damaged, Some("right")).unwrap_err(),
        fx.extract_with(&damaged, Some("right"), None).unwrap_err(),
        preview_entry(&damaged, "missing", Some("right")).unwrap_err(),
    ] {
        assert!(matches!(error, RustyRarError::Damaged(_)), "{error:?}");
        assert!(!error.to_string().contains("password"), "{error}");
    }
    let res = list_archive(&damaged, Some("wrong"));
    assert!(
        matches!(res, Err(RustyRarError::InvalidPassword)),
        "{res:?}"
    );

    // Without encrypted headers it is damage, also with a password.
    let mut bytes = rar4(0, &[Rar4File::open("a", b"open"), Rar4File::locked("b")], 0);
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let damaged = fx.write("damaged.rar", &bytes);
    let res = fx.extract_with(&damaged, Some("right"), None);
    assert!(matches!(res, Err(RustyRarError::Damaged(_))), "{res:?}");
    let res = list_archive(&damaged, Some("right"));
    assert!(matches!(res, Err(RustyRarError::Damaged(_))), "{res:?}");
}

#[test]
fn rar_keeps_details() {
    let fx = Fixture::new();
    let archive = fx.write(
        "t.rar",
        &rar5(&[
            RarEntry {
                attr: 0o104755,
                ..RarEntry::file("run.sh", b"#!/bin/sh\n")
            },
            RarEntry {
                attr: 0o120777,
                ..RarEntry::redirect("link", 1, "run.sh")
            },
            RarEntry {
                attr: 0o040555,
                ..RarEntry::file("ro", b"")
            },
            RarEntry::file("ro/f.txt", b"inside"),
        ]),
    );
    fx.assert_details(&archive);
}

#[test]
fn rar_links_are_created_or_reported() {
    let fx = Fixture::new();
    let archive = fx.write(
        "t.rar",
        &rar5(&[
            RarEntry::file("d/f", b"data"),
            RarEntry::redirect("hard", 4, "d/f"),
            RarEntry::redirect("copy", 5, "d/f"),
            RarEntry::redirect("up", 1, "../secret"),
            RarEntry::redirect("root", 1, "/etc/passwd"),
            RarEntry {
                host: WINDOWS,
                ..RarEntry::redirect("win", 2, "d\\f")
            },
            RarEntry {
                host: WINDOWS,
                ..RarEntry::redirect("junction", 3, "/??/C:/x")
            },
        ]),
    );
    let summary = fx.extract(&archive).unwrap();
    let mut reported = skipped(&summary);
    reported.sort();
    assert_eq!(reported, ["copy", "junction", "root", "up"]);
    assert_eq!(fx.names(), ["d", "hard", "win"]);
    let ino = |name: &str| fs::metadata(fx.out().join(name)).unwrap().ino();
    assert_eq!(ino("d/f"), ino("hard"));
    fx.assert_link("win", "d/f");
}

#[test]
fn a_damaged_rar_removes_the_finished_files() {
    let fx = Fixture::new();
    let data = noise(100_000);
    let mut bytes = rar5(&[
        RarEntry::file("d/first", b"good"),
        RarEntry::file("last", &data),
    ]);
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    let mut opts = fx.opts(&fx.write("t.rar", &bytes), None);
    let tracker = ProgressTracker::noop("extract");
    let res = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None);
    assert!(matches!(res, Err(RustyRarError::Damaged(_))), "{res:?}");
    assert_eq!(tracker.snapshot().files_done, 1);
    assert!(!fx.out().exists());

    // Without the damaged entry it is fine.
    opts.selected_entries = vec!["d".to_owned()];
    extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None).unwrap();
    assert_eq!(fx.names(), ["d"]);
}

/// The library refuses to unpack more than 4 GB of dictionary, and versions that it does not know.
#[test]
fn a_rar_that_needs_a_newer_program_or_more_memory_is_unsupported() {
    let fx = Fixture::new();
    // The version of the method, the method and the dictionary, here of 16 GB.
    for method in [5 | 1 << 7, 1 | 1 << 7 | 17 << 10] {
        let entry = RarEntry {
            method,
            ..RarEntry::file("a", b"some data")
        };
        let archive = fx.write("t.rar", &rar5(&[entry]));
        assert_eq!(list_archive(&archive, None).unwrap().entries.len(), 1);
        let tracker = ProgressTracker::noop("test");
        for error in [
            test_archive(&archive, None, &tracker, &CancelToken::new()).unwrap_err(),
            fx.extract(&archive).unwrap_err(),
            preview_entry(&archive, "a", None).unwrap_err(),
        ] {
            assert!(
                matches!(error, RustyRarError::UnsupportedFormat(_)),
                "{method}: {error:?}"
            );
        }
        assert!(!fx.out().exists());
    }
}

/// The library shows the target of such a link only by creating it itself, unchecked.
#[test]
fn an_old_rar_symlink_is_reported() {
    let fx = Fixture::new();
    let archive = fx.write("t.rar", &rar4_symlink("link", "../secret"));
    let summary = fx.extract(&archive).unwrap();
    assert_eq!(skipped(&summary), ["link"]);
    assert!(fx.names().is_empty());
}

#[test]
fn a_rar_made_on_windows_gives_no_mode() {
    let fx = Fixture::new();
    let entry = RarEntry {
        host: WINDOWS,
        attr: 0x20,
        ..RarEntry::file("a", b"x")
    };
    // 9 is no known system, which the library reports as Unix.
    let unknown = RarEntry {
        host: 9,
        name: "b",
        ..entry
    };
    fx.extract(&fx.write("t.rar", &rar5(&[entry, unknown])))
        .unwrap();
    fs::write(fx.out().join("normal"), "").unwrap();
    assert_eq!(fx.mode("a"), fx.mode("normal"));
    assert_eq!(fx.mode("b"), fx.mode("normal"));
    fx.assert_date("a");
}

/// A tracker that calls `act` once, when the first bytes of an entry are done, and stores how many
/// those were. Progress is throttled, hence the sleeps.
fn act_mid_entry(act: impl Fn() + Send + Sync + 'static) -> (ProgressTracker, Arc<AtomicU64>) {
    let at = Arc::new(AtomicU64::new(0));
    let seen = at.clone();
    let tracker = ProgressTracker::new("test", 0, 0, move |ev| {
        if ev.bytes_done == 0 {
            std::thread::sleep(GAP);
        } else if ev.files_done == 0 && seen.load(Ordering::SeqCst) == 0 {
            seen.store(ev.bytes_done, Ordering::SeqCst);
            act();
        }
    });
    std::thread::sleep(GAP);
    (tracker, at)
}

#[test]
fn rar_cancel_leaves_nothing() {
    let fx = Fixture::new();
    let data = vec![7u8; 32 * 1024 * 1024];
    let archive = fx.write("t.rar", &rar5(&[RarEntry::file("a", &data)]));
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let (tracker, at) = act_mid_entry(move || trigger.cancel());
    let res = extract_archive_with(&fx.opts(&archive, None), 1, &tracker, &cancel, None);
    let written = at.load(Ordering::SeqCst);
    assert!(
        written > 0 && written < data.len() as u64,
        "cancelled at {written}"
    );
    assert!(matches!(res, Err(RustyRarError::Cancelled)), "{res:?}");
    assert!(fx.names().is_empty());
}

/// The library calls back from C++, which a panic must not cross.
#[test]
fn a_panic_during_a_rar_entry_is_passed_on() {
    let fx = Fixture::new();
    let data = vec![7u8; 32 * 1024 * 1024];
    let archive = fx.write("t.rar", &rar5(&[RarEntry::file("a", &data)]));
    let (tracker, _) = act_mid_entry(|| panic!("expected by the test"));
    let cancel = CancelToken::new();
    let opts = fx.opts(&archive, None);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_archive_with(&opts, 1, &tracker, &cancel, None)
    }));
    assert_eq!(
        res.unwrap_err().downcast_ref::<&str>(),
        Some(&"expected by the test")
    );
    assert!(!fx.out().exists());
}

#[test]
fn testing_a_rar_waits_while_paused() {
    let fx = Fixture::new();
    let data = vec![7u8; 32 * 1024 * 1024];
    let archive = fx.write("t.rar", &rar5(&[RarEntry::file("a", &data)]));
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let (tracker, at) = act_mid_entry(move || trigger.pause());
    std::thread::scope(|scope| {
        let test = scope.spawn(|| test_archive(&archive, None, &tracker, &cancel));
        while !cancel.is_paused() && !test.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        let done = tracker.snapshot().bytes_done;
        cancel.resume();
        assert_eq!(done, at.load(Ordering::SeqCst), "went on while paused");
        assert!(test.join().unwrap().unwrap().ok);
    });
}

#[test]
fn the_preview_of_a_rar_shows_the_last_entry_of_a_name() {
    let fx = Fixture::new();
    let entries = [
        RarEntry::file("a", b"first"),
        RarEntry::file("a", b"second"),
        RarEntry::file("b", b"other"),
        RarEntry::file("./a", b"last"),
        RarEntry {
            attr: 0o040755,
            ..RarEntry::file("a", b"")
        },
        RarEntry::file("c", b"other"),
    ];
    for flags in [0, 4] {
        let archive = fx.write("t.rar", &rar5_with(flags, &entries));
        let preview = format!("{:?}", preview_entry(&archive, "a", None).unwrap());
        assert!(preview.contains("\"last\""), "{preview}");
    }
    // The entry goes on in the second volume, where it is not another one.
    let main =
        |number: &[u8]| [&[1, 0, 1 | if number.is_empty() { 0 } else { 2 }], number].concat();
    let part = |split, data| RarEntry {
        split,
        ..RarEntry::file("a", data)
    };
    let first = [RarEntry::file("a", b"first"), part(16, b"last")];
    let archive = fx.write("v.part1.rar", &rar5_volume(&main(&[]), &first, 1));
    fx.write(
        "v.part2.rar",
        &rar5_volume(&main(&[1]), &[part(8, b"last")], 0),
    );
    let preview = format!("{:?}", preview_entry(&archive, "a", None).unwrap());
    assert!(preview.contains("\"last\""), "{preview}");
}

/// Calls `on_event` with every event, and lets the next one come after the next block.
fn every_event(on_event: impl Fn(&ProgressEvent) + Send + Sync + 'static) -> ProgressTracker {
    let tracker = ProgressTracker::new("test", 0, 0, move |event| {
        on_event(&event);
        if event.percent < 50.0 {
            std::thread::sleep(GAP);
        }
    });
    std::thread::sleep(GAP);
    tracker
}

#[test]
fn progress_of_a_rar_counts_what_is_selected() {
    let fx = Fixture::new();
    let (large, small) = (vec![7u8; 16 << 20], vec![8u8; 1 << 20]);
    let entries = [
        RarEntry::file("large", &large),
        RarEntry::file("small", &small),
        RarEntry::file("other", &small),
    ];
    for solid in [false, true] {
        let archive = fx.write("t.rar", &rar5_with(if solid { 4 } else { 0 }, &entries));
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let tracker = every_event(move |event| seen.lock().unwrap().push(event.clone()));
        let mut opts = fx.opts(&archive, None);
        opts.selected_entries = vec!["small".to_owned()];
        let summary = extract_archive_with(&opts, 1, &tracker, &CancelToken::new(), None).unwrap();
        assert_eq!(
            (summary.files_processed, summary.bytes_processed),
            (1, 1 << 20)
        );
        let events = events.lock().unwrap();
        let last = events.last().unwrap();
        assert_eq!(
            (last.files_done, last.files_total),
            (1, 1),
            "solid: {solid}"
        );
        assert_eq!(
            (last.bytes_done, last.bytes_total),
            (1 << 20, 1 << 20),
            "solid: {solid}"
        );
        assert_eq!(last.percent, 100.0);
        // The library has to unpack the large file too, and that shows.
        let moved = events
            .iter()
            .any(|e| e.bytes_done == 0 && e.percent > 0.0 && e.percent < 95.0);
        assert_eq!(moved, solid);
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0].percent <= pair[1].percent)
        );
    }
}

#[test]
fn an_unwanted_entry_of_a_solid_rar_can_be_paused_and_cancelled() {
    let fx = Fixture::new();
    let large = vec![7u8; 32 << 20];
    let entries = [
        RarEntry::file("large", &large),
        RarEntry::file("small", b"text"),
    ];
    let archive = fx.write("t.rar", &rar5_with(4, &entries));
    let mut opts = fx.opts(&archive, None);
    opts.selected_entries = vec!["small".to_owned()];
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let tracker = every_event(move |event| {
        // More than all of the small file.
        if event.percent > 1.0 && event.percent < 90.0 {
            token.pause();
        }
    });
    std::thread::scope(|scope| {
        let job = scope.spawn(|| extract_archive_with(&opts, 1, &tracker, &cancel, None));
        while !cancel.is_paused() && !job.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(!job.is_finished(), "it went on while paused");
        let percent = tracker.snapshot().percent;
        assert!(percent > 1.0 && percent < 90.0, "{percent}");
        cancel.cancel();
        let result = job.join().unwrap();
        assert!(
            matches!(result, Err(RustyRarError::Cancelled)),
            "{result:?}"
        );
        assert_eq!(
            tracker.snapshot().percent,
            percent,
            "it went on after the cancel"
        );
    });
    assert!(!fx.out().exists());
}

/// Reading all of a large encrypted file takes a while, and the numbers stand still.
#[test]
fn checking_the_password_is_a_phase_of_its_own() {
    let fx = Fixture::new();
    let plain = fx.write("plain.rar", &rar5(&[RarEntry::file("a", b"text")]));
    let mut archives = vec![(plain, None)];
    archives.push((
        fx.write("t.rar", &rar5(&[RarEntry::locked("a")])),
        Some("right"),
    ));
    let names = SevenZAdvanced {
        encrypt_names: false,
        ..sevenz_defaults(CompressionLevel::Fast, 9)
    };
    for (name, format, password) in [
        ("t.zip", ArchiveFormat::Zip, Some("right")),
        ("t.7z", ArchiveFormat::SevenZ, Some("right")),
        ("plain.zip", ArchiveFormat::Zip, None),
        ("plain.7z", ArchiveFormat::SevenZ, None),
    ] {
        let input = fx.write("a", b"some data");
        let mut opts = create_opts(&fx.path(name), format, &[input], password);
        opts.advanced = Some(names.clone());
        let tracker = ProgressTracker::noop("create");
        let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
        archives.push((summary.output_path, password));
    }
    for (archive, password) in archives {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let tracker = ProgressTracker::new("extract", 0, 0, move |event| {
            seen.lock().unwrap().push(event)
        });
        extract_archive_with(
            &fx.opts(&archive, password),
            1,
            &tracker,
            &CancelToken::new(),
            None,
        )
        .unwrap();
        let events = events.lock().unwrap();
        let phases: Vec<_> = events.iter().map(|event| event.phase).collect();
        let is_first = phases.first() == Some(&Some(ProgressPhase::CheckingPassword));
        assert_eq!(
            is_first,
            password.is_some(),
            "{}: {phases:?}",
            archive.display()
        );
        assert!(phases.iter().skip(1).all(Option::is_none), "{phases:?}");
        // Other events look as they did before.
        let json = serde_json::to_value(events.last().unwrap()).unwrap();
        assert!(json.get("phase").is_none(), "{json}");
        if is_first {
            assert_eq!(
                serde_json::to_value(&events[0]).unwrap()["phase"],
                "checking_password"
            );
        }
    }
}
