#[path = "../../rustyrar-native/src/i18n.rs"]
#[allow(dead_code)]
mod i18n;

use clap::{Command, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use i18n::{Language, tr, trf};
use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    ProgressTracker, RustyRarError, create_archive, detect_by_extension, extract_archive,
    list_archive, preview_entry, test_archive,
};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "rustyrar", author, version)]
struct Cli {
    /// Language code (e.g. en, es, tr, de, fr, pt, ru). Overrides environment variables.
    #[arg(long, global = true, value_name = "LANG")]
    lang: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Copy, Clone, ValueEnum)]
enum CliFormat {
    Zip,
    #[value(name = "7z")]
    SevenZ,
    Tar,
    #[value(name = "tar-gz", alias = "tgz")]
    TarGz,
    #[value(name = "tar-zst", alias = "tzst")]
    TarZst,
    Gz,
    Zst,
}

impl From<CliFormat> for ArchiveFormat {
    fn from(value: CliFormat) -> Self {
        match value {
            CliFormat::Zip => ArchiveFormat::Zip,
            CliFormat::SevenZ => ArchiveFormat::SevenZ,
            CliFormat::Tar => ArchiveFormat::Tar,
            CliFormat::TarGz => ArchiveFormat::TarGz,
            CliFormat::TarZst => ArchiveFormat::TarZst,
            CliFormat::Gz => ArchiveFormat::Gz,
            CliFormat::Zst => ArchiveFormat::Zst,
        }
    }
}

#[derive(Copy, Clone, ValueEnum)]
enum CliLevel {
    Store,
    Fast,
    Normal,
    Maximum,
}

impl From<CliLevel> for CompressionLevel {
    fn from(value: CliLevel) -> Self {
        match value {
            CliLevel::Store => CompressionLevel::Store,
            CliLevel::Fast => CompressionLevel::Fast,
            CliLevel::Normal => CompressionLevel::Normal,
            CliLevel::Maximum => CompressionLevel::Maximum,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    List {
        archive: PathBuf,
        #[arg(short, long)]
        password: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Create {
        output: PathBuf,
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        #[arg(short, long, value_enum)]
        format: Option<CliFormat>,
        #[arg(short, long, value_enum, default_value_t = CliLevel::Normal)]
        level: CliLevel,
        #[arg(short, long)]
        password: Option<String>,
        #[arg(short = 'j', long, default_value_t = 0)]
        threads: usize,
    },
    Extract {
        archive: PathBuf,
        #[arg(long, conflicts_with_all = ["to_folder", "output"])]
        here: bool,
        #[arg(long, conflicts_with_all = ["here", "output"])]
        to_folder: bool,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long = "entry")]
        entries: Vec<String>,
        #[arg(short, long)]
        password: Option<String>,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'j', long, default_value_t = 0)]
        threads: usize,
    },
    Test {
        archive: PathBuf,
        #[arg(short, long)]
        password: Option<String>,
    },
    Preview {
        archive: PathBuf,
        entry: String,
        #[arg(short, long)]
        password: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

/// Pre-scan OS arguments for `--lang <value>` or `--lang=<value>` before Clap
/// runs, without requiring non-option filesystem arguments to be valid UTF-8.
///
/// Tracks the last occurrence before `--` so global `--lang` precedence at the
/// subcommand level matches Clap's effective `cli.lang` value.
fn extract_lang_flag<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut last = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let os = arg.as_ref();
        if os == OsStr::new("--") {
            break;
        }
        if os == OsStr::new("--lang") {
            if let Some(value) = iter.next() {
                last = Some(value.as_ref().to_str().unwrap_or("").to_owned());
            }
            continue;
        }
        if let Some(rest) = os.as_encoded_bytes().strip_prefix(b"--lang=") {
            last = Some(std::str::from_utf8(rest).unwrap_or("").to_owned());
        }
    }
    last
}

fn resolve_language(flag: Option<&str>) -> Language {
    flag.and_then(Language::from_code)
        .unwrap_or_else(Language::detect)
}

fn localized_command(lang: Language) -> Command {
    Cli::command()
        .about(tr(
            lang,
            "RustyRAR — fast, memory-safe, multi-threaded archive utility",
        ))
        .after_help(tr(lang, "Author: Sujalx7 — https://github.com/Sujalx77"))
        .mut_arg("lang", |arg| {
            arg.help(tr(
                lang,
                "Language code (e.g. en, es, tr, de, fr, pt, ru). Overrides environment variables.",
            ))
        })
        .mut_subcommand("list", |sub| {
            sub.about(tr(lang, "List archive entries without extracting"))
        })
        .mut_subcommand("create", |sub| {
            sub.about(tr(
                lang,
                "Create a new archive (.zip, .7z, .tar, .tar.gz, .tar.zst, .gz, .zst)",
            ))
        })
        .mut_subcommand("extract", |sub| {
            sub.about(tr(
                lang,
                "Extract an archive (.zip, .rar, .7z, .tar, .tar.gz, .gz, .zst)",
            ))
            .mut_arg("here", |arg| {
                arg.help(tr(lang, "Extract directly beside the archive"))
            })
            .mut_arg("to_folder", |arg| {
                arg.help(tr(
                    lang,
                    "Extract into a subfolder named after the archive",
                ))
            })
            .mut_arg("output", |arg| {
                arg.help(tr(lang, "Extract into a custom directory"))
            })
            .mut_arg("entries", |arg| {
                arg.help(tr(lang, "Optional specific archive entries to extract"))
            })
        })
        .mut_subcommand("test", |sub| {
            sub.about(tr(lang, "Verify archive integrity and checksums"))
        })
        .mut_subcommand("preview", |sub| {
            sub.about(tr(
                lang,
                "Preview a text, code, or image entry inside an archive",
            ))
        })
}

fn format_error(lang: Language, err: &(dyn std::error::Error + 'static)) -> String {
    if let Some(core_err) = err.downcast_ref::<RustyRarError>() {
        return match core_err {
            RustyRarError::Io(e) => trf(lang, "I/O error: {}", &[&e.to_string()]),
            RustyRarError::Zip(e) => trf(lang, "ZIP archive error: {}", &[&e.to_string()]),
            RustyRarError::SevenZ(detail) => trf(lang, "7z archive error: {}", &[detail]),
            RustyRarError::Rar(detail) => trf(lang, "RAR archive error: {}", &[detail]),
            RustyRarError::UnsupportedFormat(detail) => {
                trf(lang, "unsupported archive format: {}", &[detail])
            }
            RustyRarError::UnsafePath { entry, reason } => trf(
                lang,
                "unsafe path blocked (Zip-Slip protection) for entry '{}': {}",
                &[entry, reason],
            ),
            RustyRarError::PasswordRequired => {
                tr(lang, "password required to open or extract this archive").to_owned()
            }
            RustyRarError::InvalidPassword => {
                tr(lang, "incorrect password for encrypted archive").to_owned()
            }
            RustyRarError::EntryNotFound(detail) => {
                trf(lang, "entry not found inside archive: {}", &[detail])
            }
            RustyRarError::AlreadyExists(detail) => {
                trf(lang, "destination file already exists: {}", &[detail])
            }
            RustyRarError::InvalidInput(detail) => trf(lang, "invalid input: {}", &[detail]),
            RustyRarError::Cancelled => tr(lang, "operation cancelled by user").to_owned(),
            RustyRarError::Other(msg) => msg.clone(),
        };
    }
    err.to_string()
}

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let flag_lang = extract_lang_flag(&raw_args[1..]);
    let mut lang = resolve_language(flag_lang.as_deref());

    let matches = localized_command(lang).get_matches_from(raw_args);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(parsed) => parsed,
        Err(err) => err.exit(),
    };
    if let Some(flag) = cli.lang.as_deref() {
        lang = resolve_language(Some(flag));
    }

    let cancel = CancelToken::new();

    match run(cli, lang, &cancel) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let localized_err = format_error(lang, err.as_ref());
            eprintln!("\n{}", trf(lang, "rustyrar error: {}", &[&localized_err]));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, lang: Language, cancel: &CancelToken) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::List {
            archive,
            password,
            json,
        } => {
            let listing = list_archive(&archive, password.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&listing)?);
            } else {
                let path = listing.archive_path.display().to_string();
                let files = listing.entry_count.to_string();
                let folders = listing.folder_count.to_string();
                let total_size = human_bytes(listing.total_uncompressed);
                println!(
                    "{}",
                    trf(
                        lang,
                        "{} ({}) — {} files, {} folders, {} uncompressed",
                        &[&path, &listing.format_label, &files, &folders, &total_size]
                    )
                );
                println!(
                    "{:<12} {:<12} {:<8} {:<5} {}",
                    tr(lang, "Size"),
                    tr(lang, "Packed"),
                    tr(lang, "Ratio"),
                    tr(lang, "Enc"),
                    tr(lang, "Path")
                );
                let dir_marker = tr(lang, "<DIR>");
                for e in listing.entries {
                    let size = if e.is_dir {
                        dir_marker.to_owned()
                    } else {
                        human_bytes(e.size)
                    };
                    let packed = e
                        .compressed_size
                        .map(human_bytes)
                        .unwrap_or_else(|| "-".to_owned());
                    let ratio = e
                        .ratio
                        .map(|r| format!("{r:.1}%"))
                        .unwrap_or_else(|| "-".to_owned());
                    let enc = if e.encrypted { "AES" } else { "-" };
                    println!("{size:<12} {packed:<12} {ratio:<8} {enc:<5} {}", e.path);
                }
            }
        }
        Commands::Create {
            output,
            inputs,
            format,
            level,
            password,
            threads,
        } => {
            let resolved_fmt = match format {
                Some(f) => f.into(),
                None => detect_by_extension(&output)?,
            };
            let tracker = make_cli_tracker("create", lang);
            let opts = CreateOptions {
                inputs,
                output_path: output,
                format: resolved_fmt,
                level: level.into(),
                password,
                threads,
            };
            let summary = create_archive(&opts, &tracker, cancel)?;
            eprintln!();
            let path = summary.output_path.display().to_string();
            let files = summary.files_processed.to_string();
            let size = human_bytes(summary.bytes_processed);
            let ms = summary.elapsed_ms.to_string();
            let speed = format!("{:.2}", summary.average_speed_mb_s);
            println!(
                "{}",
                trf(
                    lang,
                    "Created {} ({}) — {} files ({}) in {} ms ({} MB/s)",
                    &[&path, summary.format.label(), &files, &size, &ms, &speed]
                )
            );
        }
        Commands::Extract {
            archive,
            here,
            to_folder,
            output,
            entries,
            password,
            overwrite,
            threads,
        } => {
            let target = match (output, here, to_folder) {
                (Some(dir), _, _) => ExtractTarget::Custom(dir),
                (None, true, _) => ExtractTarget::Here,
                (None, false, true) | (None, false, false) => ExtractTarget::ToFolder,
            };
            let tracker = make_cli_tracker("extract", lang);
            let opts = ExtractOptions {
                archive_path: archive,
                target,
                password,
                selected_entries: entries,
                overwrite,
            };
            let summary = extract_archive(&opts, threads, &tracker, cancel)?;
            eprintln!();
            let path = summary.output_path.display().to_string();
            let files = summary.files_processed.to_string();
            let size = human_bytes(summary.bytes_processed);
            let ms = summary.elapsed_ms.to_string();
            let speed = format!("{:.2}", summary.average_speed_mb_s);
            println!(
                "{}",
                trf(
                    lang,
                    "Extracted to {} ({}) — {} files ({}) in {} ms ({} MB/s)",
                    &[&path, summary.format.label(), &files, &size, &ms, &speed]
                )
            );
        }
        Commands::Test { archive, password } => {
            let tracker = make_cli_tracker("test", lang);
            let summary = test_archive(&archive, password.as_deref(), &tracker, cancel)?;
            eprintln!();
            let path = summary.archive_path.display().to_string();
            let files = summary.files_tested.to_string();
            let size = human_bytes(summary.bytes_verified);
            let ms = summary.elapsed_ms.to_string();
            println!(
                "{}",
                trf(
                    lang,
                    "Verified {} ({}) — {} files ({}) OK in {} ms",
                    &[&path, summary.format.label(), &files, &size, &ms]
                )
            );
        }
        Commands::Preview {
            archive,
            entry,
            password,
            json,
        } => {
            let content = preview_entry(&archive, &entry, password.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&content)?);
            } else {
                match content {
                    rustyrar_core::PreviewContent::Text { text, language, .. } => {
                        println!("--- [{language}] {entry} ---\n{text}");
                    }
                    rustyrar_core::PreviewContent::Image { mime, size, .. } => {
                        let size = human_bytes(size);
                        println!("{}", trf(lang, "Image ({}, {})", &[&mime, &size]));
                    }
                    rustyrar_core::PreviewContent::Binary {
                        size,
                        hex_head,
                        message,
                    } => {
                        println!("{message} ({})\n{hex_head}", human_bytes(size));
                    }
                }
            }
        }
    };
    Ok(())
}

fn make_cli_tracker(op: &str, lang: Language) -> ProgressTracker {
    ProgressTracker::new(op, 0, 0, move |ev| {
        let percent = format!("{:.1}", ev.percent);
        let done = ev.files_done.to_string();
        let total = ev.files_total.to_string();
        let speed = format!("{:.2}", ev.speed_mb_s);
        eprint!(
            "\r{}",
            trf(
                lang,
                "[{}%] {}/{} files · {} MB/s · {}",
                &[&percent, &done, &total, &speed, &ev.current_file]
            )
        );
        let _ = io::stderr().flush();
    })
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_lang_flag_variants_and_subcommand_precedence() {
        assert_eq!(
            extract_lang_flag(["--lang", "pt-BR", "--help"]),
            Some("pt-BR".to_owned())
        );
        assert_eq!(
            extract_lang_flag(["list", "a.zip", "--lang=es"]),
            Some("es".to_owned())
        );
        assert_eq!(
            extract_lang_flag(["--lang", "es", "list", "a.zip", "--lang", "de", "--help"]),
            Some("de".to_owned())
        );
        assert_eq!(
            extract_lang_flag(["--lang=es", "list", "a.zip", "--lang=de"]),
            Some("de".to_owned())
        );
        assert_eq!(extract_lang_flag(["list", "--", "--lang", "pt-BR"]), None);
        assert_eq!(extract_lang_flag(["list", "a.zip"]), None);

        // Verify Clap agrees on subcommand global-flag precedence.
        let parsed =
            Cli::try_parse_from(["rustyrar", "--lang", "es", "list", "a.zip", "--lang", "de"])
                .expect("valid CLI invocation");
        assert_eq!(parsed.lang.as_deref(), Some("de"));
    }

    #[test]
    fn preserves_non_unicode_os_arguments() {
        #[cfg(unix)]
        let non_utf8 = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b'a', 0xff, b'.', b'z', b'i', b'p'])
        };
        #[cfg(windows)]
        let non_utf8 = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[b'a' as u16, 0xD800, b'.' as u16, b'z' as u16])
        };

        let args = [
            OsString::from("rustyrar"),
            OsString::from("--lang"),
            OsString::from("pt-BR"),
            OsString::from("list"),
            non_utf8.clone(),
        ];
        assert_eq!(
            extract_lang_flag(&args[1..]),
            Some("pt-BR".to_owned())
        );

        let matches = localized_command(Language::Pt)
            .try_get_matches_from(args)
            .expect("Clap accepts non-Unicode PathBuf arguments");
        let cli = Cli::from_arg_matches(&matches).expect("Cli::from_arg_matches succeeds");
        match cli.command {
            Commands::List { archive, .. } => assert_eq!(archive.into_os_string(), non_utf8),
            _ => panic!("expected Commands::List"),
        }
    }

    #[test]
    fn formats_core_errors_across_languages() {
        let err = RustyRarError::PasswordRequired;
        assert_eq!(
            format_error(Language::En, &err),
            "password required to open or extract this archive"
        );
        assert_eq!(
            format_error(Language::Pt, &err),
            "senha necessária para abrir ou extrair este arquivo"
        );
        assert_eq!(
            format_error(Language::Es, &err),
            "se requiere contraseña para abrir o extraer este archivo"
        );
    }

    /// Collect every string literal passed as the key to `tr(lang, "...")` or
    /// `trf(lang, "...", ...)` in production code and verify it exists in every
    /// non-English translation table.
    #[test]
    fn every_cli_tr_call_site_is_in_translation_tables() {
        let src = include_str!("main.rs");
        let prod_src = src
            .split("\n#[cfg(test)]")
            .next()
            .expect("production source section");

        let mut keys = Vec::new();
        let bytes = prod_src.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let call_len = if prod_src[i..].starts_with("tr(")
                && (i == 0 || !is_ident_char(bytes[i - 1]))
            {
                Some(3)
            } else if prod_src[i..].starts_with("trf(")
                && (i == 0 || !is_ident_char(bytes[i - 1]))
            {
                Some(4)
            } else {
                None
            };

            let Some(advance) = call_len else {
                i += 1;
                continue;
            };
            i += advance;

            // Advance past the first argument (`lang,`) to the key string literal.
            let comma = prod_src[i..]
                .find(',')
                .unwrap_or_else(|| panic!("missing comma in tr/trf call near byte {i}"));
            i += comma + 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            assert_eq!(
                bytes.get(i).copied(),
                Some(b'"'),
                "expected string literal key in tr/trf call near: {:?}",
                &prod_src[i..prod_src.len().min(i + 40)]
            );
            i += 1;
            let mut key = String::new();
            let mut chars = prod_src[i..].char_indices();
            let mut closed = false;
            while let Some((offset, ch)) = chars.next() {
                if ch == '\\' {
                    let (_, esc) = chars.next().expect("escaped char in string literal");
                    key.push(match esc {
                        '"' => '"',
                        '\\' => '\\',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => panic!("unsupported escape \\{other} in CLI key"),
                    });
                } else if ch == '"' {
                    i += offset + 1;
                    closed = true;
                    break;
                } else {
                    key.push(ch);
                }
            }
            assert!(closed, "unterminated string literal in tr/trf call");
            keys.push(key);
        }

        assert!(
            keys.len() >= 35,
            "expected at least 35 CLI translation call sites, found {}",
            keys.len()
        );
        for lang in Language::ALL {
            if lang == Language::En {
                continue;
            }
            for key in &keys {
                assert!(
                    i18n::has_translation(lang, key),
                    "CLI key {key:?} is missing from {} translation table",
                    lang.code()
                );
            }
        }
    }

    fn is_ident_char(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }
}
