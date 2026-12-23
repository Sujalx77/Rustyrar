mod i18n;

use clap::{Command, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use rust_i18n::t;
use rustyrar_core::{
    ArchiveFormat, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    ProgressTracker, create_archive, detect_by_extension, extract_archive, list_archive,
    preview_entry, test_archive,
};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

rust_i18n::i18n!("../../locales", fallback = "en");

#[derive(Parser)]
#[command(name = "rustyrar", author, version)]
struct Cli {
    /// Language code (e.g. en, pt-BR). Overrides environment variables.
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

fn localized_command() -> Command {
    Cli::command()
        .about(t!("cli.about").into_owned())
        .after_help(t!("cli.after_help").into_owned())
        .mut_arg("lang", |arg| arg.help(t!("cli.flags.lang").into_owned()))
        .mut_subcommand("list", |sub| {
            sub.about(t!("cli.commands.list").into_owned())
        })
        .mut_subcommand("create", |sub| {
            sub.about(t!("cli.commands.create").into_owned())
        })
        .mut_subcommand("extract", |sub| {
            sub.about(t!("cli.commands.extract").into_owned())
                .mut_arg("here", |arg| arg.help(t!("cli.flags.here").into_owned()))
                .mut_arg("to_folder", |arg| {
                    arg.help(t!("cli.flags.to_folder").into_owned())
                })
                .mut_arg("output", |arg| {
                    arg.help(t!("cli.flags.output").into_owned())
                })
                .mut_arg("entries", |arg| {
                    arg.help(t!("cli.flags.entry").into_owned())
                })
        })
        .mut_subcommand("test", |sub| {
            sub.about(t!("cli.commands.test").into_owned())
        })
        .mut_subcommand("preview", |sub| {
            sub.about(t!("cli.commands.preview").into_owned())
        })
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let flag_lang = i18n::extract_lang_flag(&raw_args[1..]);
    i18n::init_locale(flag_lang.as_deref());

    let matches = localized_command().get_matches_from(raw_args);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(parsed) => parsed,
        Err(err) => err.exit(),
    };
    if let Some(lang) = cli.lang.as_deref() {
        i18n::init_locale(Some(lang));
    }

    let cancel = CancelToken::new();

    match run(cli, &cancel) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let localized_err = i18n::format_error(err.as_ref());
            eprintln!("\n{}", t!("cli.error_prefix", error = localized_err));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, cancel: &CancelToken) -> Result<(), Box<dyn std::error::Error>> {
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
                println!(
                    "{}",
                    t!(
                        "cli.output.list_header",
                        path = listing.archive_path.display().to_string(),
                        format = listing.format_label,
                        files = listing.entry_count,
                        folders = listing.folder_count,
                        size = human_bytes(listing.total_uncompressed)
                    )
                );
                println!(
                    "{:<12} {:<12} {:<8} {:<5} {}",
                    t!("cli.output.col_size"),
                    t!("cli.output.col_packed"),
                    t!("cli.output.col_ratio"),
                    t!("cli.output.col_enc"),
                    t!("cli.output.col_path")
                );
                let dir_marker = t!("cli.output.dir_marker").into_owned();
                for e in listing.entries {
                    let size = if e.is_dir {
                        dir_marker.clone()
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
            let tracker = make_cli_tracker("create");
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
            println!(
                "{}",
                t!(
                    "cli.output.created_summary",
                    path = summary.output_path.display().to_string(),
                    format = summary.format.label(),
                    files = summary.files_processed,
                    size = human_bytes(summary.bytes_processed),
                    ms = summary.elapsed_ms,
                    speed = format!("{:.2}", summary.average_speed_mb_s)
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
            let target = if let Some(dir) = output {
                ExtractTarget::Custom(dir)
            } else if here {
                ExtractTarget::Here
            } else {
                let _ = to_folder;
                ExtractTarget::ToFolder
            };
            let tracker = make_cli_tracker("extract");
            let opts = ExtractOptions {
                archive_path: archive,
                target,
                password,
                selected_entries: entries,
                overwrite,
            };
            let summary = extract_archive(&opts, threads, &tracker, cancel)?;
            eprintln!();
            println!(
                "{}",
                t!(
                    "cli.output.extracted_summary",
                    path = summary.output_path.display().to_string(),
                    format = summary.format.label(),
                    files = summary.files_processed,
                    size = human_bytes(summary.bytes_processed),
                    ms = summary.elapsed_ms,
                    speed = format!("{:.2}", summary.average_speed_mb_s)
                )
            );
        }
        Commands::Test { archive, password } => {
            let tracker = make_cli_tracker("test");
            let summary = test_archive(&archive, password.as_deref(), &tracker, cancel)?;
            eprintln!();
            println!(
                "{}",
                t!(
                    "cli.output.tested_summary",
                    path = summary.archive_path.display().to_string(),
                    format = summary.format.label(),
                    files = summary.files_tested,
                    size = human_bytes(summary.bytes_verified),
                    ms = summary.elapsed_ms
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
                        println!(
                            "{}\n{text}",
                            t!(
                                "cli.output.preview_text_header",
                                language = language,
                                entry = entry
                            )
                        );
                    }
                    rustyrar_core::PreviewContent::Image { mime, size, .. } => {
                        println!(
                            "{}",
                            t!(
                                "cli.output.preview_image",
                                mime = mime,
                                size = human_bytes(size)
                            )
                        );
                    }
                    rustyrar_core::PreviewContent::Binary {
                        size,
                        hex_head,
                        message,
                    } => {
                        println!(
                            "{}\n{hex_head}",
                            t!(
                                "cli.output.preview_binary",
                                message = message,
                                size = human_bytes(size)
                            )
                        );
                    }
                }
            }
        }
    };
    Ok(())
}

fn make_cli_tracker(op: &str) -> ProgressTracker {
    ProgressTracker::new(op, 0, 0, |ev| {
        eprint!(
            "\r{}",
            t!(
                "cli.progress.status",
                percent = format!("{:.1}", ev.percent),
                done = ev.files_done,
                total = ev.files_total,
                speed = format!("{:.2}", ev.speed_mb_s),
                file = ev.current_file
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
