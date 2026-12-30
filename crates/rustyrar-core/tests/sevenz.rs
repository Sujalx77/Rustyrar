//! 7Z archives: solid blocks, levels and settings, and what 7-Zip makes of them.
#![cfg(unix)]

use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    OperationSummary, PreviewContent, ProgressTracker, RustyRarError, SevenZAdvanced,
    create_archive, extract_archive, list_archive, preview_entry, sevenz_defaults, test_archive,
};
use sevenz_rust2::{Archive, EncoderMethod, Password};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

const MIB: usize = 1 << 20;
const LEVELS: [CompressionLevel; 5] = [
    CompressionLevel::Store,
    CompressionLevel::Fast,
    CompressionLevel::Normal,
    CompressionLevel::Maximum,
    CompressionLevel::Ultra,
];

struct Fixture {
    tmp: TempDir,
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

    fn out(&self) -> PathBuf {
        self.path("out")
    }

    fn write(&self, name: &str, data: &[u8]) {
        fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        fs::write(self.path(name), data).unwrap();
    }

    /// Options to pack the folder `src` into `t.7z`.
    fn options(&self, level: CompressionLevel) -> CreateOptions {
        CreateOptions {
            inputs: vec![self.path("src")],
            output_path: self.path("t.7z"),
            format: ArchiveFormat::SevenZ,
            level,
            password: None,
            threads: 0,
            volume_size: None,
            advanced: None,
            overwrite: true,
        }
    }

    fn extract(
        &self,
        archive: &Path,
        password: Option<&str>,
        selected: &[&str],
    ) -> Result<OperationSummary, RustyRarError> {
        let opts = ExtractOptions {
            archive_path: archive.to_path_buf(),
            target: ExtractTarget::Custom(self.out()),
            password: password.map(str::to_owned),
            selected_entries: selected.iter().map(|s| s.to_string()).collect(),
            overwrite: true,
            name_encoding: Default::default(),
        };
        extract_archive(
            &opts,
            0,
            &ProgressTracker::noop("extract"),
            &CancelToken::new(),
        )
    }
}

fn create(opts: &CreateOptions) -> PathBuf {
    let tracker = ProgressTracker::noop("create");
    create_archive(opts, &tracker, &CancelToken::new())
        .unwrap()
        .output_path
}

fn with_password(opts: CreateOptions, password: Option<&str>) -> CreateOptions {
    CreateOptions {
        password: password.map(str::to_owned),
        ..opts
    }
}

fn with_blocks_of(opts: CreateOptions, solid_block_size: u64) -> CreateOptions {
    let defaults = sevenz_defaults(opts.level, u64::MAX);
    CreateOptions {
        advanced: Some(SevenZAdvanced {
            solid_block_size,
            ..defaults
        }),
        ..opts
    }
}

/// What the library reads of the header.
fn header(archive: &Path) -> Archive {
    Archive::read(&mut File::open(archive).unwrap(), &Password::empty()).unwrap()
}

/// The names in each block.
fn blocks(archive: &Archive) -> Vec<Vec<&str>> {
    let mut blocks = vec![Vec::new(); archive.blocks.len()];
    for (file, block) in archive
        .files
        .iter()
        .zip(&archive.stream_map.file_block_index)
    {
        if let Some(block) = block {
            blocks[*block].push(file.name());
        }
    }
    blocks
}

fn methods(archive: &Archive, block: usize) -> Vec<&'static str> {
    let coders = archive.blocks[block].coders.iter();
    coders
        .map(|c| EncoderMethod::by_id(c.encoder_method_id()).unwrap().name())
        .collect()
}

fn have_7z() -> bool {
    let found = Command::new("7z").output().is_ok();
    if !found {
        println!("note: 7z is not installed, so a part of this test did nothing");
    }
    found
}

fn run_7z(dir: &Path, args: &[&str]) {
    let out = Command::new("7z")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Bytes that no format can make smaller.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ seed;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// The start of an ELF program for x86-64, and some data.
fn x86_program() -> Vec<u8> {
    let mut program = b"\x7fELF\x02\x01".to_vec();
    program.resize(18, 0);
    program.extend([62, 0]);
    program.extend(noise(20_000, 5));
    // Calls, which the filter changes.
    for i in 0..2000u32 {
        program.extend([0xe8]);
        program.extend((100_000 - i * 5).to_le_bytes());
    }
    program
}

// ---- Compression ----

#[test]
fn blocks_are_solid_and_sorted() {
    let fx = Fixture::new();
    fx.write("src/b.txt", b"text b");
    fx.write("src/x/a.txt", b"text a");
    fx.write("src/c.rs", b"code");
    fx.write("src/program", &x86_program());
    fx.write("src/none", b"");
    // Ultra puts files of one type together, the other levels files with similar paths.
    let by_path = vec!["src/b.txt", "src/c.rs", "src/x/a.txt"];
    let by_extension = vec!["src/c.rs", "src/x/a.txt", "src/b.txt"];
    for (level, sorted) in [
        (CompressionLevel::Fast, &by_path),
        (CompressionLevel::Normal, &by_path),
        (CompressionLevel::Maximum, &by_path),
        (CompressionLevel::Ultra, &by_extension),
    ] {
        let archive = create(&fx.options(level));
        let read = header(&archive);
        assert_eq!(
            blocks(&read),
            [sorted.clone(), vec!["src/program"]],
            "{level:?}"
        );
        assert!(!methods(&read, 0).contains(&"BCJ_X86"));
        assert!(methods(&read, 1).contains(&"BCJ_X86"));
        fx.extract(&archive, None, &[]).unwrap();
        assert!(fs::read(fx.out().join("src/program")).unwrap() == x86_program());
        assert_eq!(fs::read(fx.out().join("src/none")).unwrap(), b"");
    }

    // A small limit splits them.
    let archive = create(&with_blocks_of(fx.options(CompressionLevel::Normal), 10));
    let expected = [
        vec!["src/b.txt", "src/c.rs"],
        vec!["src/x/a.txt"],
        vec!["src/program"],
    ];
    assert_eq!(blocks(&header(&archive)), expected);
}

#[test]
fn the_archive_does_not_depend_on_the_order_of_the_inputs() {
    let fx = Fixture::new();
    for name in ["d.txt", "a.txt", "c.rs"] {
        fx.write(name, name.as_bytes());
    }
    fx.write("program", &x86_program());
    fx.write("empty2", b"");
    fx.write("empty1", b"");
    for name in ["folder2", "folder1"] {
        fs::create_dir(fx.path(name)).unwrap();
    }
    let names = [
        "folder2", "d.txt", "empty2", "program", "a.txt", "folder1", "empty1", "c.rs",
    ];
    for level in LEVELS {
        for solid in [0, 10, 1 << 20] {
            let found = [false, true].map(|reversed| {
                let mut opts = with_blocks_of(fx.options(level), solid);
                opts.inputs = names.iter().map(|name| fx.path(name)).collect();
                if reversed {
                    opts.inputs.reverse();
                }
                let read = header(&create(&opts));
                let names = read.files.iter().map(|f| f.name().to_owned());
                (names.collect::<Vec<_>>(), read.blocks.len())
            });
            assert_eq!(found[0], found[1], "{level:?} {solid}");
            let without_data = ["empty1", "empty2", "folder1", "folder2"];
            assert_eq!(found[0].0[..4], without_data, "{level:?} {solid}");
            if solid == 0 && level == CompressionLevel::Store {
                assert_eq!(found[0].0[4..], ["a.txt", "c.rs", "d.txt", "program"]);
            }
        }
    }
}

#[test]
fn levels_have_the_settings_of_the_table() {
    // On a computer with 6 GB of memory or more.
    let mib = 1u64 << 20;
    let table = [
        (CompressionLevel::Fast, 1, 1, 32, 16),
        (CompressionLevel::Normal, 5, 16, 32, 256),
        (CompressionLevel::Maximum, 9, 64, 64, 512),
        (CompressionLevel::Ultra, 9, 256, 273, 1024),
    ];
    for (level, preset, dictionary, word, solid) in table {
        let settings = sevenz_defaults(level, u64::MAX);
        assert_eq!(level.sevenz_level(), preset);
        assert_eq!(
            u64::from(settings.dictionary_size),
            dictionary * mib,
            "{level:?}"
        );
        assert_eq!(settings.word_size, word, "{level:?}");
        assert_eq!(settings.solid_block_size, solid * mib, "{level:?}");
        assert!(settings.encrypt_names);
    }
}

#[test]
fn dictionary_never_exceeds_the_data() {
    for level in [
        CompressionLevel::Normal,
        CompressionLevel::Maximum,
        CompressionLevel::Ultra,
    ] {
        assert_eq!(
            sevenz_defaults(level, 10_000_000).dictionary_size,
            16 << 20,
            "{level:?}"
        );
        assert_eq!(
            sevenz_defaults(level, 10).dictionary_size,
            1 << 20,
            "{level:?}"
        );
    }
    // Also in the archive, and for a dictionary of the caller.
    let fx = Fixture::new();
    fx.write("src/a", b"text");
    for opts in [
        fx.options(CompressionLevel::Ultra),
        with_blocks_of(fx.options(CompressionLevel::Ultra), 1 << 30),
    ] {
        let read = header(&create(&opts));
        // 16 stands for 1 MiB.
        assert_eq!(read.blocks[0].coders[0].properties(), [16]);
    }
}

#[test]
fn any_allowed_dictionary_can_be_read_again() {
    // The second half repeats the first one from as far back as the dictionary reaches.
    let fx = Fixture::new();
    let half = noise(1_400_000, 1);
    fx.write("src/a", &[half.as_slice(), half.as_slice()].concat());
    for dictionary_size in [64 << 10, 100_000, 1_500_000, 1_600_000, 768 << 20] {
        let mut opts = fx.options(CompressionLevel::Fast);
        let defaults = sevenz_defaults(opts.level, u64::MAX);
        opts.advanced = Some(SevenZAdvanced {
            dictionary_size,
            word_size: 8,
            ..defaults
        });
        fx.extract(&create(&opts), None, &[]).unwrap();
        let same = fs::read(fx.out().join("src/a")).unwrap() == fs::read(fx.path("src/a")).unwrap();
        assert!(same, "{dictionary_size}");
    }
}

#[test]
fn impossible_settings_are_named() {
    let fx = Fixture::new();
    fx.write("src/a", b"text");
    fx.write("t.7z", b"old");
    let good = sevenz_defaults(CompressionLevel::Normal, u64::MAX);
    for (dictionary_size, word_size, name) in [
        (0, 32, "dictionary size"),
        ((64 << 10) - 1, 32, "dictionary size"),
        ((768 << 20) + 1, 32, "dictionary size"),
        (u32::MAX, 32, "dictionary size"),
        (1 << 20, 0, "word size"),
        (1 << 20, 7, "word size"),
        (1 << 20, 274, "word size"),
    ] {
        let mut opts = fx.options(CompressionLevel::Normal);
        opts.advanced = Some(SevenZAdvanced {
            dictionary_size,
            word_size,
            ..good.clone()
        });
        let res = create_archive(&opts, &ProgressTracker::noop("create"), &CancelToken::new());
        match res {
            Err(RustyRarError::InvalidInput(message)) => {
                assert!(message.contains(name), "{message}");
            }
            other => panic!("{dictionary_size} {word_size}: {other:?}"),
        }
        assert_eq!(fs::read(fx.path("t.7z")).unwrap(), b"old");
    }
}

#[test]
fn ultra_beats_todays_maximum_by_15_percent() {
    let fx = Fixture::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let crates = ["cli", "core", "native", "shell"].map(|c| format!("crates/rustyrar-{c}/src"));
    for dir in crates.iter().map(String::as_str).chain(["desktop/src"]) {
        let target = fx.path("src").join(dir);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let status = Command::new("cp")
            .arg("-R")
            .arg(root.join(dir))
            .arg(&target)
            .status();
        assert!(status.unwrap().success());
    }
    let size = |opts: &CreateOptions| fs::metadata(create(opts)).unwrap().len();
    let ultra = size(&fx.options(CompressionLevel::Ultra));
    // Until 0.3.1 every file was compressed on its own.
    let before = size(&with_blocks_of(fx.options(CompressionLevel::Maximum), 0));
    println!("ultra {ultra}, maximum of 0.3.1 {before}");
    assert!(ultra * 100 <= before * 85, "ultra {ultra}, before {before}");
}

#[test]
fn store_does_not_compress() {
    let fx = Fixture::new();
    fx.write("src/a.txt", &b"text ".repeat(20_000));
    fx.write("src/b.txt", b"b");
    let archive = create(&fx.options(CompressionLevel::Store));
    assert!(fs::metadata(&archive).unwrap().len() > 100_000);
    let read = header(&archive);
    assert!(blocks(&read).iter().all(|names| names.len() == 1));
    assert_eq!(methods(&read, 0), ["COPY"]);
    let listing = list_archive(&archive, None).unwrap();
    let entry = listing
        .entries
        .iter()
        .find(|e| e.path == "src/a.txt")
        .unwrap();
    assert_eq!(entry.method.as_deref(), Some("7z/COPY"));
    fx.extract(&archive, None, &[]).unwrap();
    assert_eq!(fs::read(fx.out().join("src/a.txt")).unwrap().len(), 100_000);
}

// ---- 7-Zip ----

#[test]
fn seven_zip_accepts_every_level() {
    if !have_7z() {
        return;
    }
    for level in LEVELS {
        for password in [None, Some("pw")] {
            for (threads, block) in [(1, None), (4, Some(30_000))] {
                let fx = Fixture::new();
                fx.write("src/a.txt", &b"some text ".repeat(5000));
                fx.write("src/b.bin", &noise(50_000, 2));
                fx.write("src/program", &x86_program());
                fx.write("src/none", b"");
                fs::create_dir(fx.path("src/empty")).unwrap();
                symlink("a.txt", fx.path("src/link")).unwrap();
                let mut opts = with_password(fx.options(level), password);
                opts.threads = threads;
                if let Some(block) = block {
                    opts = with_blocks_of(opts, block);
                }
                create(&opts);
                run_7z(fx.tmp.path(), &["t", "-ppw", "t.7z"]);
                run_7z(fx.tmp.path(), &["x", "-ppw", "-oout", "t.7z"]);
                for name in ["a.txt", "b.bin", "program", "none"] {
                    let read = |dir| fs::read(fx.path(dir).join(name)).unwrap();
                    assert!(
                        read("src") == read("out/src"),
                        "{level:?} {password:?} {name}"
                    );
                }
            }
        }
    }
}

#[test]
fn archives_of_seven_zip_can_be_read() {
    if !have_7z() {
        return;
    }
    let fx = Fixture::new();
    fx.write("src/a.txt", &b"some text ".repeat(5000));
    fx.write("src/b.bin", &x86_program());
    let split = [
        "-m0=BCJ2", "-m1=LZMA", "-m2=LZMA", "-m3=LZMA", "-mb0:1", "-mb0s1:2", "-mb0s2:3",
    ];
    let cases: [(&str, &[&str]); 14] = [
        ("lzma", &["-m0=LZMA"]),
        ("lzma2", &["-m0=LZMA2"]),
        ("bcj", &["-m0=BCJ", "-m1=LZMA"]),
        ("bcj2", &split),
        ("ppmd", &["-m0=PPMd"]),
        ("bzip2", &["-m0=BZip2"]),
        ("deflate", &["-m0=Deflate"]),
        ("copy", &["-mx=0"]),
        ("delta", &["-m0=Delta:4", "-m1=LZMA2"]),
        ("best", &["-mx=9"]),
        ("single", &["-ms=off"]),
        ("password", &["-ppw"]),
        ("names", &["-ppw", "-mhe=on"]),
        ("names-ppmd", &["-ppw", "-mhe=on", "-m0=PPMd"]),
    ];
    for (name, options) in cases {
        let file = format!("{name}.7z");
        run_7z(
            fx.tmp.path(),
            &[&["a"], options, &[file.as_str(), "src"]].concat(),
        );
        let archive = fx.path(&file);
        let password = options.contains(&"-ppw").then_some("pw");
        let listing = list_archive(&archive, password).unwrap();
        assert_eq!(listing.entry_count, 2, "{name}");
        println!(
            "{name}: {:?}",
            listing
                .entries
                .iter()
                .map(|e| &e.method)
                .collect::<Vec<_>>()
        );
        fx.extract(&archive, password, &[])
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        for file in ["src/a.txt", "src/b.bin"] {
            let same = fs::read(fx.out().join(file)).unwrap() == fs::read(fx.path(file)).unwrap();
            assert!(same, "{name}: {file}");
        }
        fs::remove_dir_all(fx.out()).unwrap();
        let tracker = ProgressTracker::noop("test");
        test_archive(&archive, password, &tracker, &CancelToken::new()).unwrap();
        preview_entry(&archive, "src/a.txt", password).unwrap();
        if password.is_some() {
            continue;
        }

        // The same method with a password and readable names. A decoder can take the garbage of a
        // wrong password for good at first, so try several.
        let file = format!("{name}-locked.7z");
        run_7z(
            fx.tmp.path(),
            &[&["a", "-ppw"], options, &[file.as_str(), "src"]].concat(),
        );
        for i in 0..10 {
            let wrong = format!("wrong {i}");
            let res = fx.extract(&fx.path(&file), Some(&wrong), &[]);
            assert!(
                matches!(res, Err(RustyRarError::InvalidPassword)),
                "{name}, {wrong}: {res:?}"
            );
            assert!(!fx.out().exists(), "{name}");
        }
        fx.extract(&fx.path(&file), Some("pw"), &[]).unwrap();
        fs::remove_dir_all(fx.out()).unwrap();
    }
}

#[test]
fn damage_is_described_with_the_name_of_the_file() {
    let fx = Fixture::new();
    fx.write("src/a.bin", &noise(10_000, 1));
    fx.write("src/b.bin", &noise(10_000, 2));
    let archive = create(&fx.options(CompressionLevel::Store));
    let good = fs::read(&archive).unwrap();
    let message = |bytes: &[u8], password| {
        fs::write(&archive, bytes).unwrap();
        let extracted = fx.extract(&archive, password, &[]).unwrap_err().to_string();
        assert!(!fx.out().exists());
        let tracker = ProgressTracker::noop("test");
        let tested = test_archive(&archive, password, &tracker, &CancelToken::new());
        assert_eq!(tested.unwrap_err().to_string(), extracted);
        extracted
    };
    let mut bytes = good.clone();
    bytes[15_000] ^= 1;
    let expected =
        "7z archive error: 'src/b.bin' is damaged: its content does not match its checksum";
    assert_eq!(message(&bytes, None), expected);
    // A password that is not needed is not to blame.
    assert_eq!(message(&bytes, Some("pw")), expected);
    for password in [None, Some("pw")] {
        assert_eq!(
            message(&good[..15_000], password),
            "7z archive error: the archive is damaged: its list of files cannot be read"
        );
    }

    if !have_7z() {
        return;
    }
    // The start of the data, without which the decoder does not even begin.
    run_7z(fx.tmp.path(), &["a", "-m0=PPMd", "ppmd.7z", "src"]);
    let mut bytes = fs::read(fx.path("ppmd.7z")).unwrap();
    bytes[32] ^= 0xff;
    for password in [None, Some("pw")] {
        assert_eq!(
            message(&bytes, password),
            "7z archive error: 'src/a.bin' is damaged: its data cannot be decoded"
        );
    }
}

#[test]
fn the_last_entry_of_a_name_wins_also_when_it_is_older_and_empty() {
    let fx = Fixture::new();
    let contents: [&[&[u8]]; 4] = [
        &[b"", b"new"],
        &[b"old", b""],
        &[b"x", b"", b"new"],
        &[b"", b""],
    ];
    for contents in contents {
        let archive = fx.path("t.7z");
        let mut writer = sevenz_rust2::ArchiveWriter::create(&archive).unwrap();
        for data in contents {
            let entry = sevenz_rust2::ArchiveEntry::new_file("a");
            writer
                .push_archive_entry(entry, (!data.is_empty()).then_some(*data))
                .unwrap();
        }
        writer.finish().unwrap();
        fx.extract(&archive, None, &[]).unwrap();
        let last = *contents.last().unwrap();
        assert_eq!(fs::read(fx.out().join("a")).unwrap(), last);
        let preview = preview_entry(&archive, "a", None).unwrap();
        let PreviewContent::Text { text, .. } = preview else {
            panic!("{preview:?}")
        };
        assert_eq!(text.as_bytes(), last);
    }
}

#[test]
fn a_mark_to_delete_a_file_is_skipped_and_reported() {
    if !have_7z() {
        return;
    }
    let fx = Fixture::new();
    for name in ["src/gone", "src/folder/x", "src/keep"] {
        fx.write(name, b"old");
    }
    run_7z(fx.tmp.path(), &["a", "t.7z", "src"]);
    fs::remove_file(fx.path("src/gone")).unwrap();
    fs::remove_dir_all(fx.path("src/folder")).unwrap();
    // An update that holds only what changed.
    run_7z(
        fx.tmp.path(),
        &["u", "t.7z", "src", "-u-", "-up0q3r2x2y2z0w2!update.7z"],
    );
    let update = fx.path("update.7z");
    assert_eq!(
        header(&update)
            .files
            .iter()
            .filter(|f| f.is_anti_item())
            .count(),
        3
    );

    fx.extract(&fx.path("t.7z"), None, &[]).unwrap();
    let summary = fx.extract(&update, None, &[]).unwrap();
    for name in ["src/gone", "src/folder/x"] {
        assert_eq!(fs::read(fx.out().join(name)).unwrap(), b"old", "{name}");
    }
    let mut skipped: Vec<_> = summary.skipped.iter().map(|s| s.path.as_str()).collect();
    skipped.sort();
    assert_eq!(skipped, ["src/folder", "src/folder/x", "src/gone"]);
    let reason = "it only marks something to delete, and nothing is deleted";
    assert!(
        summary.skipped.iter().all(|s| s.reason == reason),
        "{:?}",
        summary.skipped
    );
    let listing = list_archive(&update, None).unwrap();
    assert!(
        listing.entries.iter().all(|e| !e.path.contains("gone")),
        "{:?}",
        listing.entries
    );
    assert!(
        listing.entries.iter().all(|e| !e.path.contains("folder")),
        "{:?}",
        listing.entries
    );
    let res = preview_entry(&update, "src/gone", None);
    assert!(
        matches!(res, Err(RustyRarError::EntryNotFound(_))),
        "{res:?}"
    );
}

#[test]
fn archives_of_older_versions_can_be_read() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    for (name, password) in [
        ("made-by-0.3.1.7z", None),
        ("made-by-0.3.1-password.7z", Some("secret")),
    ] {
        let fx = Fixture::new();
        fx.extract(&data.join(name), password, &[]).unwrap();
        let read = |name: &str| fs::read_to_string(fx.out().join(name)).unwrap();
        assert_eq!(read("old/a.txt"), "hello from the old version\n");
        assert!(read("old/sub/b.txt").ends_with("line 200 of a longer text\n"));
        assert_eq!(read("old/none"), "");
        assert!(fx.out().join("old/empty").is_dir());
        let listing = list_archive(&data.join(name), password).unwrap();
        assert!(
            listing
                .entries
                .iter()
                .any(|e| e.path == "old/empty" && e.is_dir)
        );
    }
}

// ---- Passwords ----

#[test]
fn the_password_check_ignores_entries_that_are_not_wanted() {
    let fx = Fixture::new();
    fx.write("src/a", b"abc");
    fx.write("src/b", &noise(800_000, 3));
    let mut opts = with_password(fx.options(CompressionLevel::Normal), Some("pw"));
    let defaults = sevenz_defaults(opts.level, u64::MAX);
    opts.advanced = Some(SevenZAdvanced {
        encrypt_names: false,
        ..defaults
    });
    let archive = create(&opts);
    assert_eq!(blocks(&header(&archive)), [["src/a", "src/b"]]);
    let mut bytes = fs::read(&archive).unwrap();
    bytes[600_000] ^= 0x55;
    fs::write(&archive, bytes).unwrap();
    fx.extract(&archive, Some("pw"), &["src/a"]).unwrap();
    assert_eq!(fs::read(fx.out().join("src/a")).unwrap(), b"abc");
    assert!(fx.extract(&archive, Some("pw"), &[]).is_err());
}

#[test]
fn encrypted_names_need_the_password_to_list() {
    let fx = Fixture::new();
    fx.write("src/secret-name.txt", b"text");
    fs::create_dir_all(fx.path("folder/secret-name")).unwrap();
    // Also with nothing to encrypt but the names.
    for input in ["src", "folder"] {
        let mut opts = with_password(fx.options(CompressionLevel::Normal), Some("pw"));
        opts.inputs = vec![fx.path(input)];
        let archive = create(&opts);
        let res = list_archive(&archive, None);
        assert!(
            matches!(res, Err(RustyRarError::PasswordRequired)),
            "{input}: {res:?}"
        );
        let res = list_archive(&archive, Some("wrong"));
        assert!(
            matches!(res, Err(RustyRarError::InvalidPassword)),
            "{input}: {res:?}"
        );
        let listing = list_archive(&archive, Some("pw")).unwrap();
        assert!(
            listing
                .entries
                .iter()
                .any(|e| e.name.starts_with("secret-name"))
        );
    }

    let mut opts = with_password(fx.options(CompressionLevel::Normal), Some("pw"));
    let defaults = sevenz_defaults(opts.level, u64::MAX);
    opts.advanced = Some(SevenZAdvanced {
        encrypt_names: false,
        ..defaults
    });
    let archive = create(&opts);
    let listing = list_archive(&archive, None).unwrap();
    assert!(listing.has_encrypted_entries);
    assert!(listing.entries.iter().any(|e| e.name == "secret-name.txt"));
    let res = fx.extract(&archive, None, &[]);
    assert!(
        matches!(res, Err(RustyRarError::PasswordRequired)),
        "{res:?}"
    );
}

#[test]
fn wrong_password_leaves_nothing() {
    for encrypt_names in [true, false] {
        for level in LEVELS {
            let fx = Fixture::new();
            fx.write("src/a.txt", &b"some text ".repeat(5000));
            fx.write("src/b.bin", &noise(1000, 3));
            fs::create_dir(fx.path("src/empty")).unwrap();
            let mut opts = with_password(fx.options(level), Some("right"));
            let defaults = sevenz_defaults(level, u64::MAX);
            opts.advanced = Some(SevenZAdvanced {
                encrypt_names,
                ..defaults
            });
            let archive = create(&opts);
            let res = fx.extract(&archive, Some("wrong"), &[]);
            let what = format!("{level:?}, names {encrypt_names}: {res:?}");
            assert!(matches!(res, Err(RustyRarError::InvalidPassword)), "{what}");
            assert!(!fx.out().exists(), "{what}");
            fx.extract(&archive, Some("right"), &[]).unwrap();
        }
    }
}

// ---- Content ----

#[test]
fn details_survive_7z() {
    let date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_801);
    for password in [None, Some("pw")] {
        let fx = Fixture::new();
        fx.write("src/run.sh", b"#!/bin/sh\n");
        fx.write("src/none", b"");
        fx.write("src/ro/f.txt", b"inside");
        let links = [
            ("to-file", "run.sh"),
            ("to-folder", "ro"),
            ("gone", "nowhere"),
            ("odd", "./ro//f.txt"),
        ];
        for (name, target) in links {
            symlink(target, fx.path("src").join(name)).unwrap();
        }
        for (name, mode) in [("run.sh", 0o4755), ("none", 0o600), ("ro", 0o555)] {
            let file = File::open(fx.path("src").join(name)).unwrap();
            file.set_modified(date).unwrap();
            file.set_permissions(fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let archive = create(&with_password(
            fx.options(CompressionLevel::Normal),
            password,
        ));
        for file in &header_with(&archive, password).files {
            assert_eq!(
                file.windows_attributes() >> 16 & 0o7000,
                0,
                "{}",
                file.name()
            );
        }
        let summary = fx.extract(&archive, password, &[]).unwrap();
        assert!(summary.skipped.is_empty(), "{:?}", summary.skipped);
        assert_eq!(summary.files_processed, 7);
        let mut outputs = vec![fx.out()];
        if have_7z() {
            run_7z(fx.tmp.path(), &["x", "-ppw", "-osystem", "t.7z"]);
            outputs.push(fx.path("system"));
        }
        for dir in outputs {
            // p7zip lets the owner write to every folder.
            let extra = if dir == fx.out() { 0 } else { 0o200 };
            let meta = |name: &str| fs::symlink_metadata(dir.join("src").join(name)).unwrap();
            for (name, mode) in [("run.sh", 0o755), ("none", 0o600), ("ro", 0o555 | extra)] {
                assert_eq!(meta(name).mode() & 0o7777, mode, "{dir:?} {name}");
                assert_eq!(meta(name).mtime(), 1_577_836_801, "{dir:?} {name}");
            }
            assert_eq!(fs::read(dir.join("src/ro/f.txt")).unwrap(), b"inside");
            for (name, target) in links {
                let found = fs::read_link(dir.join("src").join(name)).unwrap();
                assert_eq!(found, Path::new(target), "{dir:?}");
            }
        }
        // Read-only folders would stop the temporary folder from being deleted.
        for dir in ["src", "out/src", "system/src"] {
            let _ = fs::set_permissions(fx.path(dir).join("ro"), fs::Permissions::from_mode(0o755));
        }
    }
}

fn header_with(archive: &Path, password: Option<&str>) -> Archive {
    let password = Password::from(password.unwrap_or_default());
    Archive::read(&mut File::open(archive).unwrap(), &password).unwrap()
}

#[test]
fn one_file_from_a_solid_block() {
    let fx = Fixture::new();
    for i in 0..20 {
        fx.write(
            &format!("src/{i:02}.txt"),
            format!("file {i} ").repeat(1000).as_bytes(),
        );
    }
    let archive = create(&fx.options(CompressionLevel::Normal));
    assert_eq!(header(&archive).blocks.len(), 1);
    // The first, the last, and one between.
    for name in ["src/00.txt", "src/19.txt", "src/07.txt"] {
        let summary = fx.extract(&archive, None, &[name]).unwrap();
        assert_eq!(summary.files_processed, 1);
        let found: Vec<_> = fs::read_dir(fx.out().join("src")).unwrap().collect();
        assert_eq!(found.len(), 1, "{name}");
        assert_eq!(
            fs::read(fx.out().join(name)).unwrap(),
            fs::read(fx.path(name)).unwrap()
        );
        fs::remove_dir_all(fx.out()).unwrap();
        preview_entry(&archive, name, None).unwrap();
    }
}

#[test]
fn more_files_than_may_be_open_fit_in_a_block() {
    let fx = Fixture::new();
    // The usual limit for a process is 256 on a Mac, and 1024 on Linux.
    for i in 0..1500 {
        fx.write(&format!("src/{i}"), b"x");
    }
    let archive = create(&fx.options(CompressionLevel::Fast));
    assert_eq!(blocks(&header(&archive))[0].len(), 1500);
}

// ---- Progress, pause and cancel ----

/// Eight files that take a while, in one block or in several that are compressed together.
fn slow_job(fx: &Fixture, several: bool) -> CreateOptions {
    for i in 0..8 {
        fx.write(&format!("src/{i}"), &noise(2 * MIB, i));
    }
    let mut opts = fx.options(CompressionLevel::Maximum);
    if several {
        opts = with_blocks_of(opts, 4 * MIB as u64);
        opts.threads = 4;
    }
    opts
}

#[test]
fn progress_moves_while_blocks_are_compressed() {
    for several in [false, true] {
        let fx = Fixture::new();
        let opts = slow_job(&fx, several);
        let seen = Arc::new(Mutex::new(BTreeSet::new()));
        let events = seen.clone();
        let tracker = ProgressTracker::new("create", 0, 0, move |ev| {
            events.lock().unwrap().insert(ev.bytes_done);
        });
        let summary = create_archive(&opts, &tracker, &CancelToken::new()).unwrap();
        let total = 16 * MIB as u64;
        assert_eq!(
            (summary.files_processed, summary.bytes_processed),
            (8, total)
        );
        let seen = seen.lock().unwrap();
        let largest_step = seen
            .iter()
            .zip(seen.iter().skip(1))
            .map(|(a, b)| b - a)
            .max()
            .unwrap();
        assert!(
            seen.len() > 3 && largest_step < total / 2,
            "{several}: {seen:?}"
        );
    }
}

#[test]
fn cancel_and_pause_stop_the_compression() {
    for several in [false, true] {
        let fx = Fixture::new();
        let opts = slow_job(&fx, several);
        fx.write("t.7z", b"old");
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let tracker = ProgressTracker::new("create", 0, 0, move |ev| {
            if ev.bytes_done > 0 && !trigger.is_cancelled() {
                trigger.pause();
            }
        });
        std::thread::scope(|scope| {
            let job = scope.spawn(|| create_archive(&opts, &tracker, &cancel));
            while !cancel.is_paused() && !job.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            // What was already read may still be compressed.
            std::thread::sleep(Duration::from_millis(100));
            let done = tracker.snapshot().bytes_done;
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(tracker.snapshot().bytes_done, done, "went on while paused");
            assert!(done < 16 * MIB as u64, "{several}: {done}");

            let start = Instant::now();
            cancel.cancel();
            let res = job.join().unwrap();
            assert!(
                matches!(res, Err(RustyRarError::Cancelled)),
                "{several}: {res:?}"
            );
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "{:?}",
                start.elapsed()
            );
        });
        assert_eq!(fs::read(fx.path("t.7z")).unwrap(), b"old");
        assert_eq!(fs::read_dir(fx.tmp.path()).unwrap().count(), 2);
    }
}

#[test]
fn an_unreadable_file_stops_all_blocks() {
    let fx = Fixture::new();
    let opts = slow_job(&fx, true);
    fx.write("src/locked", b"locked");
    fs::set_permissions(fx.path("src/locked"), fs::Permissions::from_mode(0o000)).unwrap();
    fx.write("t.7z", b"old");
    let res = create_archive(&opts, &ProgressTracker::noop("create"), &CancelToken::new());
    let message = res.unwrap_err().to_string();
    assert!(message.contains("src/locked"), "{message}");
    assert_eq!(fs::read(fx.path("t.7z")).unwrap(), b"old");
}
