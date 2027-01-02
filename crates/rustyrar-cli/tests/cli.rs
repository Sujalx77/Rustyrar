//! The command-line tool: its 7Z settings, and what it says about skipped entries.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustyrar"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

/// The error output of a command that has to succeed.
fn stderr(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
fn skipped_entries_are_printed() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/a"), "a").unwrap();
    symlink("../../secret", dir.join("src/outside")).unwrap();
    let made = Command::new("mkfifo")
        .arg(dir.join("src/pipe"))
        .status()
        .unwrap();
    assert!(made.success());

    let printed = stderr(dir, &["create", "t.7z", "src"]);
    assert!(
        printed.contains("\nnote: src/pipe: not a regular file\n"),
        "{printed}"
    );
    let printed = stderr(dir, &["extract", "t.7z", "-o", "out"]);
    assert!(printed.contains("\nnote: src/outside: "), "{printed}");
}

#[test]
fn settings_for_7z_are_used() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("name.txt"), "text ".repeat(1000)).unwrap();
    let settings = ["--dictionary", "1M", "--word", "64", "--solid-block", "0"];
    let create = ["create", "t.7z", "name.txt", "--level", "ultra", "-p", "pw"];
    stderr(
        dir,
        &[&create[..], &settings, &["--no-encrypt-names"]].concat(),
    );
    let listed = String::from_utf8(run(dir, &["list", "t.7z"]).stdout).unwrap();
    assert!(listed.contains("name.txt"), "{listed}");
    stderr(dir, &create);
    assert!(!run(dir, &["list", "t.7z"]).status.success());

    for (args, name) in [
        (
            ["create", "u.7z", "name.txt", "--dictionary", "1"],
            "dictionary size",
        ),
        (
            ["create", "u.7z", "name.txt", "--dictionary", "8G"],
            "dictionary size",
        ),
        (["create", "u.7z", "name.txt", "--word", "500"], "word size"),
        (
            ["create", "u.zip", "name.txt", "--word", "64"],
            "only for 7z",
        ),
    ] {
        let out = run(dir, &args);
        let printed = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && printed.contains(name),
            "{args:?}: {printed}"
        );
    }
}

#[test]
fn settings_that_store_ignores_are_reported() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("a"), "a").unwrap();
    let create = ["create", "t.7z", "a", "--level", "store"];
    let printed = stderr(dir, &[&create[..], &["--word", "64"]].concat());
    assert!(
        printed.contains("note: --word has no effect with --level store\n"),
        "{printed}"
    );
    let both = ["--dictionary", "1M", "--word", "64"];
    let printed = stderr(dir, &[&create[..], &both].concat());
    assert!(
        printed.contains("note: --dictionary and --word have no effect with"),
        "{printed}"
    );
    let printed = stderr(dir, &[&create[..], &["--solid-block", "1M"]].concat());
    assert!(!printed.contains("note: "), "{printed}");
}

#[test]
fn the_help_names_every_format_to_extract() {
    let tmp = TempDir::new().unwrap();
    let out = run(tmp.path(), &["extract", "--help"]);
    let help = String::from_utf8(out.stdout).unwrap();
    for format in [
        ".zip", ".rar", ".7z", ".tar", ".tar.gz", ".tar.zst", ".gz", ".zst",
    ] {
        let is_named = [",", ")"]
            .iter()
            .any(|end| help.contains(&format!(" {format}{end}")));
        assert!(
            is_named || help.contains(&format!("({format},")),
            "{format}: {help}"
        );
    }
}

/// A TAR with empty files.
fn tar_of(names: &[&str]) -> Vec<u8> {
    let mut tar = Vec::new();
    for name in names {
        let mut header = [0; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[124..135].copy_from_slice(b"00000000000");
        header[136..147].copy_from_slice(b"00000000000");
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        tar.extend(header);
    }
    tar.resize(tar.len() + 1024, 0);
    tar
}

#[test]
fn a_list_tells_how_many_entries_are_left_out() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    for (names, note) in [
        (&["ok"][..], ""),
        (
            &["ok", "../a"],
            "note: 1 entry with an unsafe path is not listed\n",
        ),
        (
            &["ok", "../a", "/b"],
            "note: 2 entries with unsafe paths are not listed\n",
        ),
    ] {
        fs::write(dir.join("t.tar"), tar_of(names)).unwrap();
        for args in [&["list", "t.tar"][..], &["list", "t.tar", "--json"]] {
            let out = run(dir, args);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8(out.stderr).unwrap(), note);
            let printed = String::from_utf8(out.stdout).unwrap();
            assert!(
                printed.contains("ok") && !printed.contains("note: "),
                "{printed}"
            );
        }
    }
}

/// Run a command in a shell that has set its umask before.
fn with_umask(dir: &Path, umask: &str, args: &str) {
    let script = format!("umask {umask}; exec \"$0\" {args}");
    let out = Command::new("/bin/sh")
        .args(["-c", &script, env!("CARGO_BIN_EXE_rustyrar")])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn modes_from_an_archive_are_limited_by_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("src/open")).unwrap();
    for (name, mode) in [
        ("src/all", 0o777),
        ("src/rw", 0o666),
        ("src/ro", 0o444),
        ("src/open", 0o777),
    ] {
        if !dir.join(name).exists() {
            fs::write(dir.join(name), name).unwrap();
        }
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    for format in ["zip", "7z", "tar", "tar.gz"] {
        let archive = format!("t.{format}");
        stderr(dir, &["create", &archive, "src"]);
        for (umask, expected) in [
            ("022", [0o755, 0o644, 0o444, 0o755]),
            ("077", [0o700, 0o600, 0o400, 0o700]),
            ("000", [0o777, 0o666, 0o444, 0o777]),
        ] {
            let out = format!("out-{format}-{umask}");
            with_umask(dir, umask, &format!("extract {archive} -o {out}"));
            for (name, mode) in ["all", "rw", "ro", "open"].iter().zip(expected) {
                let meta = fs::metadata(dir.join(&out).join("src").join(name)).unwrap();
                assert_eq!(
                    meta.permissions().mode() & 0o7777,
                    mode,
                    "{format} {umask} {name}"
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn names_that_a_mac_does_not_tell_apart_are_extracted_by_default() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("t.tar"), tar_of(&["A.txt", "a.txt"])).unwrap();
    let printed = stderr(dir, &["extract", "t.tar"]);
    assert!(
        printed.contains("\nnote: a.txt: extracted as 'a 2.txt'"),
        "{printed}"
    );
    assert!(dir.join("t/A.txt").is_file() && dir.join("t/a 2.txt").is_file());
}

/// A creation that takes a while, once it has made its temporary file.
fn slow_creation(dir: &Path) -> std::process::Child {
    start_creation(dir, 400, Command::new(env!("CARGO_BIN_EXE_rustyrar")))
}

fn start_creation(dir: &Path, megabytes: u64, mut program: Command) -> std::process::Child {
    use std::process::Stdio;
    // Without content on the disk.
    fs::File::create(dir.join("zeros"))
        .unwrap()
        .set_len(megabytes << 20)
        .unwrap();
    let mut child = program
        .args(["create", "t.tar.gz", "zeros", "--level", "maximum"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while names_in(dir).len() < 2 {
        assert!(child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 60);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child
}

fn names_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn signal(child: &std::process::Child, name: &str) {
    let sent = Command::new("kill")
        .arg(name)
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(sent.success());
}

#[test]
fn a_signal_cancels_and_cleans_up() {
    for name in ["-INT", "-TERM"] {
        let tmp = TempDir::new().unwrap();
        let mut child = slow_creation(tmp.path());
        signal(&child, name);
        let status = child.wait().unwrap();
        assert_eq!(names_in(tmp.path()), ["zeros"], "{name}: {status}");
        assert_eq!(status.code(), Some(130), "{name}: {status}");
    }
}

#[test]
fn a_second_signal_ends_at_once() {
    use std::os::unix::process::ExitStatusExt;
    let tmp = TempDir::new().unwrap();
    let mut child = slow_creation(tmp.path());
    // Both arrive before the program can do anything about the first one.
    ["-STOP", "-INT", "-TERM", "-CONT"]
        .iter()
        .for_each(|name| signal(&child, name));
    let status = child.wait().unwrap();
    assert!(status.signal().is_some(), "{status}");
}

/// As the shell does for a program in the background.
#[test]
fn a_signal_that_is_ignored_stays_so() {
    let tmp = TempDir::new().unwrap();
    let mut shell = Command::new("/bin/sh");
    let script = "trap '' INT; exec \"$0\" \"$@\"";
    shell.args(["-c", script, env!("CARGO_BIN_EXE_rustyrar")]);
    let mut child = start_creation(tmp.path(), 40, shell);
    signal(&child, "-INT");
    let status = child.wait().unwrap();
    assert!(status.success() && tmp.path().join("t.tar.gz").is_file(), "{status}");
}

#[test]
fn a_test_prints_its_notes() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let mut tar = tar_of(&["a.txt"]);
    let printed = |tar: &[u8]| {
        fs::write(dir.join("t.tar"), tar).unwrap();
        stderr(dir, &["test", "t.tar"])
    };
    assert!(!printed(&tar).contains("note: "));
    tar.truncate(tar.len() - 1024);
    let text = printed(&tar);
    assert!(
        text.contains("\nnote: t.tar: the archive has no end mark"),
        "{text}"
    );
}
