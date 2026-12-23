//! Locale detection, normalization, and error translation for the CLI.
//!
//! Precedence order:
//! 1. `--lang <code>` CLI flag
//! 2. Environment variables (`LC_ALL`, `LC_MESSAGES`, `LANG`, `LANGUAGE`)
//! 3. Windows user UI language (`GetUserDefaultUILanguage`)
//! 4. Fallback to English (`"en"`)

use rust_i18n::{set_locale, t};
use rustyrar_core::RustyRarError;

pub const DEFAULT_LOCALE: &str = "en";
#[cfg(test)]
pub const SUPPORTED_LOCALES: &[&str] = &["en", "pt-BR"];

/// Normalize a POSIX or BCP-47 locale tag into one of `SUPPORTED_LOCALES`.
///
/// Examples:
/// - `"pt_BR.UTF-8"` -> `Some("pt-BR")`
/// - `"pt-br"` -> `Some("pt-BR")`
/// - `"pt"` -> `Some("pt-BR")`
/// - `"en_US.UTF-8"` -> `Some("en")`
/// - `"fr_FR"` -> `None`
pub fn normalize_locale(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_encoding = trimmed.split(['.', '@']).next().unwrap_or("");
    let normalized = without_encoding.replace('_', "-").to_ascii_lowercase();

    match normalized.as_str() {
        "en" | "c" | "posix" => Some("en"),
        "pt" | "pt-br" => Some("pt-BR"),
        _ => match normalized.split('-').next() {
            Some("en") => Some("en"),
            Some("pt") => Some("pt-BR"),
            _ => None,
        },
    }
}

/// Extract `--lang <value>` or `--lang=<value>` from raw CLI arguments
/// before `clap` parses the command, so `--help` and parse errors can be localized.
pub fn extract_lang_flag<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--" {
            break;
        }
        if s == "--lang" {
            return iter.next().map(|v| v.as_ref().to_owned());
        }
        if let Some(value) = s.strip_prefix("--lang=") {
            return Some(value.to_owned());
        }
    }
    None
}

/// Detect the preferred locale from environment variables and (on Windows)
/// the OS UI language. Returns `DEFAULT_LOCALE` when no match is found.
pub fn detect_system_locale() -> &'static str {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(value) = std::env::var(var)
            && let Some(locale) = normalize_locale(&value)
        {
            return locale;
        }
    }

    #[cfg(windows)]
    if let Some(code) = windows_ui_language()
        && let Some(locale) = normalize_locale(code)
    {
        return locale;
    }

    DEFAULT_LOCALE
}

/// Resolve the active locale from an optional `--lang` flag, falling back to
/// system detection and finally to English.
pub fn resolve_locale(cli_flag: Option<&str>) -> &'static str {
    if let Some(flag) = cli_flag
        && let Some(locale) = normalize_locale(flag)
    {
        return locale;
    }
    detect_system_locale()
}

/// Initialize the global `rust-i18n` locale and return the selected locale code.
pub fn init_locale(cli_flag: Option<&str>) -> &'static str {
    let locale = resolve_locale(cli_flag);
    set_locale(locale);
    locale
}

/// Translate a `rustyrar-core` error at the CLI boundary while keeping the
/// core library's `Display` implementation in English for downstream consumers.
pub fn format_error(err: &(dyn std::error::Error + 'static)) -> String {
    if let Some(core_err) = err.downcast_ref::<RustyRarError>() {
        return match core_err {
            RustyRarError::Io(e) => t!("error.io", detail = e.to_string()).into_owned(),
            RustyRarError::Zip(e) => t!("error.zip", detail = e.to_string()).into_owned(),
            RustyRarError::SevenZ(detail) => t!("error.seven_z", detail = detail).into_owned(),
            RustyRarError::Rar(detail) => t!("error.rar", detail = detail).into_owned(),
            RustyRarError::UnsupportedFormat(detail) => {
                t!("error.unsupported_format", detail = detail).into_owned()
            }
            RustyRarError::UnsafePath { entry, reason } => {
                t!("error.unsafe_path", entry = entry, reason = reason).into_owned()
            }
            RustyRarError::PasswordRequired => t!("error.password_required").into_owned(),
            RustyRarError::InvalidPassword => t!("error.invalid_password").into_owned(),
            RustyRarError::EntryNotFound(detail) => {
                t!("error.entry_not_found", detail = detail).into_owned()
            }
            RustyRarError::AlreadyExists(detail) => {
                t!("error.already_exists", detail = detail).into_owned()
            }
            RustyRarError::InvalidInput(detail) => {
                t!("error.invalid_input", detail = detail).into_owned()
            }
            RustyRarError::Cancelled => t!("error.cancelled").into_owned(),
            RustyRarError::Other(msg) => msg.clone(),
        };
    }
    err.to_string()
}

#[cfg(windows)]
fn windows_ui_language() -> Option<&'static str> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // Low 10 bits of a Windows LANGID are the primary language id.
    let langid = unsafe { GetUserDefaultUILanguage() } & 0x03FF;
    match langid {
        0x16 => Some("pt-BR"),
        0x09 => Some("en"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_i18n::{available_locales, locale};
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn normalizes_locale_tags() {
        assert_eq!(normalize_locale("en"), Some("en"));
        assert_eq!(normalize_locale("en_US.UTF-8"), Some("en"));
        assert_eq!(normalize_locale("C"), Some("en"));
        assert_eq!(normalize_locale("POSIX"), Some("en"));
        assert_eq!(normalize_locale("pt-BR"), Some("pt-BR"));
        assert_eq!(normalize_locale("pt_BR.UTF-8"), Some("pt-BR"));
        assert_eq!(normalize_locale("pt-br"), Some("pt-BR"));
        assert_eq!(normalize_locale("pt"), Some("pt-BR"));
        assert_eq!(normalize_locale("  "), None);
        assert_eq!(normalize_locale("xx"), None);
    }

    #[test]
    fn extracts_lang_flag_variants() {
        assert_eq!(
            extract_lang_flag(["rustyrar", "--lang", "pt-BR", "--help"]),
            Some("pt-BR".to_owned())
        );
        assert_eq!(
            extract_lang_flag(["rustyrar", "list", "a.zip", "--lang=en"]),
            Some("en".to_owned())
        );
        assert_eq!(
            extract_lang_flag(["rustyrar", "list", "--", "--lang", "pt-BR"]),
            None
        );
        assert_eq!(extract_lang_flag(["rustyrar", "list", "a.zip"]), None);
    }

    #[test]
    fn supported_locales_are_loaded() {
        let loaded = available_locales!();
        for expected in SUPPORTED_LOCALES {
            assert!(
                loaded.iter().any(|l| l.as_ref() == *expected),
                "expected locale '{expected}' in loaded locales: {loaded:?}"
            );
        }
    }

    #[test]
    fn fallback_returns_key_for_missing_translation() {
        let _guard = LOCALE_LOCK.lock().unwrap();
        set_locale("pt-BR");
        assert_eq!(&*locale(), "pt-BR");
        assert_eq!(t!("cli.output.col_size"), "Tamanho");
        assert_eq!(
            t!("nonexistent.translation.key"),
            "nonexistent.translation.key"
        );
        set_locale("en");
        assert_eq!(t!("cli.output.col_size"), "Size");
    }

    #[test]
    fn formats_core_errors_in_selected_locale() {
        let _guard = LOCALE_LOCK.lock().unwrap();
        let err = RustyRarError::PasswordRequired;
        set_locale("en");
        assert_eq!(
            format_error(&err),
            "password required to open or extract this archive"
        );
        set_locale("pt-BR");
        assert_eq!(
            format_error(&err),
            "senha necessária para abrir ou extrair este arquivo"
        );
        set_locale("en");
    }
}
