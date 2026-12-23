//! Lightweight UI localization.
//!
//! The English source text is the lookup key, so untranslated strings simply fall back to
//! English. To add a language: extend [`Lang`], add a lookup table next to [`turkish`], and
//! the `every_ui_string_is_translated` test will list anything that is still missing.

use rustyrar_core::RustyRarError;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Lang {
    English = 0,
    Turkish = 1,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::English, Lang::Turkish];

    /// Language name as written in that language.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::English => "English",
            Lang::Turkish => "Türkçe",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Lang::English => "en",
            Lang::Turkish => "tr",
        }
    }

    /// Accepts bare codes and locale names such as `tr`, `tr-TR` or `tr_TR.UTF-8`.
    fn from_code(raw: &str) -> Option<Lang> {
        let code = raw.trim().trim_start_matches('\u{feff}');
        let primary = code.split(['-', '_', '.', '@']).next()?;
        Lang::ALL
            .into_iter()
            .find(|l| primary.eq_ignore_ascii_case(l.code()))
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Lang::English as u8);

pub fn current() -> Lang {
    if CURRENT.load(Ordering::Relaxed) == Lang::Turkish as u8 {
        Lang::Turkish
    } else {
        Lang::English
    }
}

/// Select the saved language, or the system language when nothing was saved yet.
pub fn init() {
    let saved = preference_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| Lang::from_code(&s));
    let lang = saved.unwrap_or_else(system_language);
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Switch the UI language immediately and remember it for the next launch.
pub fn set(lang: Lang) -> std::io::Result<()> {
    CURRENT.store(lang as u8, Ordering::Relaxed);
    let Some(path) = preference_file() else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, lang.code())
}

#[cfg(windows)]
fn preference_file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("RustyRAR").join("language.txt"))
}

#[cfg(not(windows))]
fn preference_file() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|d| d.join("rustyrar").join("language.txt"))
}

#[cfg(windows)]
fn system_language() -> Lang {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
        fn GetUserDefaultLCID() -> u32;
    }
    const LANG_TURKISH: u32 = 0x1f;
    // SAFETY: both functions take no arguments and only return an identifier.
    let (ui, region) = unsafe { (u32::from(GetUserDefaultUILanguage()), GetUserDefaultLCID()) };
    // The low 10 bits hold the primary language. The regional format counts too, because
    // Windows is often installed in another display language on Turkish machines.
    if ui & 0x3ff == LANG_TURKISH || region & 0x3ff == LANG_TURKISH {
        Lang::Turkish
    } else {
        Lang::English
    }
}

#[cfg(not(windows))]
fn system_language() -> Lang {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .and_then(|v| Lang::from_code(&v))
        .unwrap_or(Lang::English)
}

/// Translate a fixed UI string.
pub fn tr(key: &'static str) -> &'static str {
    match current() {
        Lang::English => key,
        Lang::Turkish => turkish(key).unwrap_or(key),
    }
}

/// Translate a template and fill its `{0}`, `{1}`, … placeholders.
pub fn trf(key: &'static str, args: &[&dyn Display]) -> String {
    fill(tr(key), args)
}

fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16 * args.len());
    let mut rest = template;
    // Single pass, so braces inside an argument (e.g. a file name) are never expanded.
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        let arg = tail
            .find('}')
            .and_then(|end| Some((end, args.get(tail[..end].parse::<usize>().ok()?)?)));
        match arg {
            Some((end, value)) => {
                out.push_str(&value.to_string());
                rest = &tail[end + 1..];
            }
            None => {
                out.push('{');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Format a number with the decimal separator of the current language.
pub fn decimal(value: f64, precision: usize) -> String {
    let s = format!("{value:.precision$}");
    match current() {
        Lang::English => s,
        Lang::Turkish => s.replace('.', ","),
    }
}

pub fn percent(value: f64, precision: usize) -> String {
    match current() {
        Lang::English => format!("{}%", decimal(value, precision)),
        Lang::Turkish => format!("%{}", decimal(value, precision)),
    }
}

/// Localize an error raised by the archive engine.
pub fn core_error(err: &RustyRarError) -> String {
    use RustyRarError as E;
    if current() == Lang::English {
        return err.to_string();
    }
    if err.to_string().contains("operation cancelled") {
        return tr("operation cancelled by user").to_owned();
    }
    match err {
        E::Io(e) => trf("I/O error: {0}", &[e]),
        E::Zip(e) => trf("ZIP archive error: {0}", &[e]),
        E::SevenZ(e) => trf("7z archive error: {0}", &[e]),
        E::Rar(e) => trf("RAR archive error: {0}", &[e]),
        E::UnsupportedFormat(e) => trf("unsupported archive format: {0}", &[&detail(e)]),
        E::UnsafePath { entry, reason } => trf(
            "unsafe path blocked (Zip-Slip protection) for entry '{0}': {1}",
            &[entry, &detail(reason)],
        ),
        E::PasswordRequired => tr("password required to open or extract this archive").to_owned(),
        E::InvalidPassword => tr("incorrect password for encrypted archive").to_owned(),
        E::EntryNotFound(e) => trf("entry not found inside archive: {0}", &[e]),
        E::AlreadyExists(e) => trf("destination file already exists: {0}", &[e]),
        E::InvalidInput(e) => trf("invalid input: {0}", &[&detail(e)]),
        E::Cancelled => tr("operation cancelled by user").to_owned(),
        E::Other(e) => e.clone(),
    }
}

/// Translate the fixed explanation texts the engine embeds in its errors.
fn detail(text: &str) -> String {
    const FIXED: [&str; 10] = [
        "creating RAR archives is not supported",
        "empty entry path",
        "contains NUL byte",
        "absolute or drive-qualified path is forbidden",
        "non-UTF-8 path segment",
        "parent directory traversal ('..') is forbidden",
        "root or prefix component is forbidden",
        "destination path is a symbolic link",
        "single-stream .gz requires exactly one input file (use .tar.gz for folders or multiple files)",
        "at least one input file or folder is required",
    ];
    if let Some(key) = FIXED.into_iter().find(|k| *k == text) {
        return tr(key).to_owned();
    }
    if let Some(path) = text.strip_prefix("input path does not exist: ") {
        return trf("input path does not exist: {0}", &[&path]);
    }
    text.to_owned()
}

fn turkish(key: &str) -> Option<&'static str> {
    Some(match key {
        // Menu bar
        "File" => "Dosya",
        "Open Archive..." => "Arşiv Aç...",
        "Create Archive..." => "Arşiv Oluştur...",
        "Exit" => "Çıkış",
        "Commands" => "Komutlar",
        "Extract Here" => "Buraya Çıkart",
        "Extract to Folder" => "Klasöre Çıkart",
        "Smart Extract (BandiZip-style)" => "Akıllı Çıkart (BandiZip tarzı)",
        "Extract To..." => "Farklı Konuma Çıkart...",
        "Preview File" => "Dosyayı Önizle",
        "Test Archive" => "Arşivi Sına",
        "Tools" => "Araçlar",
        "Clear Current View" => "Görünümü Temizle",
        "Options" => "Seçenekler",
        "Settings..." => "Ayarlar...",
        "Light Theme (Classic WinRAR)" => "Açık Tema (Klasik WinRAR)",
        "Dark Theme" => "Koyu Tema",
        "Help" => "Yardım",
        "GitHub Repository" => "GitHub Deposu",
        "RustyRAR v{0} by Sujalx7" => "RustyRAR v{0} - Sujalx7",

        // Toolbar (labels must stay short: each button is 66 px wide)
        "Add" => "Ekle",
        "Open" => "Aç",
        "Extract To" => "Çıkart",
        "Smart" => "Akıllı",
        "Test" => "Sına",
        "View" => "Göster",
        "Find" => "Bul",
        "Info" => "Bilgi",
        "Settings" => "Ayarlar",
        "Type in the Filter box on the right to search entries." => {
            "Arama yapmak için sağdaki filtre kutusuna yazın."
        }
        "Smart Extract → {0}" => "Akıllı Çıkart → {0}",
        "Here (single root item)" => "Buraya (tek kök öğe)",
        "New subfolder (multiple items)" => "Yeni alt klasöre (birden çok öğe)",
        "Custom" => "Özel",

        // Address bar, file list and start page
        "Drop an archive here or click Open..." => "Buraya bir arşiv bırakın veya Aç'a tıklayın...",
        "Filter entries..." => "Öğeleri filtrele...",
        "Name" => "Ad",
        "Size" => "Boyut",
        "Type" => "Tür",
        "Packed" => "Sıkıştırılmış",
        "Ratio" => "Oran",
        "Modified" => "Değiştirilme",
        "Method" => "Yöntem",
        "File folder" => "Dosya klasörü",
        "{0} File" => "{0} Dosyası",
        "Drop an archive here to open" => "Açmak için buraya bir arşiv bırakın",
        "Supports ZIP, RAR (extract), 7Z, TAR, TAR.GZ, TAR.ZST, GZ, and ZST" => {
            "Desteklenenler: ZIP, RAR (çıkartma), 7Z, TAR, TAR.GZ, TAR.ZST, GZ ve ZST"
        }
        "Open Archive" => "Arşiv Aç",
        "Create Archive" => "Arşiv Oluştur",

        // Preview window
        "Preview: {0}" => "Önizleme: {0}",
        "Loading preview..." => "Önizleme yükleniyor...",
        "Preview failed." => "Önizleme başarısız oldu.",
        "{0}  •  only the beginning is shown" => "{0}  •  yalnızca baş kısmı gösteriliyor",
        "This file cannot be shown as text or an image. Its first bytes are listed below." => {
            "Bu dosya metin veya resim olarak gösterilemiyor. İlk baytları aşağıdadır."
        }
        "This image format cannot be previewed." => "Bu resim biçimi önizlenemiyor.",

        // Progress and status bar
        "RustyRAR — Creating Archive" => "RustyRAR — Arşiv Oluşturuluyor",
        "RustyRAR — Extracting" => "RustyRAR — Çıkartılıyor",
        "Cancel" => "İptal",
        "Close" => "Kapat",
        "Opened {0} ({1} files)" => "{0} açıldı ({1} dosya)",
        "Extracting {0}..." => "{0} çıkartılıyor...",
        "Extracted {0} files ({1}) in {2}s" => "{0} dosya ({1}) {2} saniyede çıkartıldı",
        "Creating {0}..." => "{0} oluşturuluyor...",
        "Created {0} ({1} files, {2}) in {3}s" => "{0} oluşturuldu ({1} dosya, {2}, {3} saniye)",
        "Created {0} ({1})" => "{0} oluşturuldu ({1})",
        "Testing archive integrity..." => "Arşiv bütünlüğü sınanıyor...",
        "Integrity OK: {0} files verified ({1})" => "Arşiv sağlam: {0} dosya doğrulandı ({1})",
        "Total {0} folders and {1} files  •  {2} unpacked ({3} packed, {4})" => {
            "Toplam {0} klasör ve {1} dosya  •  Açılmış {2} (sıkıştırılmış {3}, {4})"
        }
        "RustyRAR v{0}  •  ZIP / RAR / 7Z / TAR / ZST  •  Zero WebView2" => {
            "RustyRAR v{0}  •  ZIP / RAR / 7Z / TAR / ZST  •  WebView2 gerektirmez"
        }
        "Made by Sujal🌸" => "Geliştiren: Sujal🌸",

        // Create archive window
        "Add Files" => "Dosya Ekle",
        "Add Folder" => "Klasör Ekle",
        "Clear" => "Temizle",
        "No files or folders selected." => "Dosya veya klasör seçilmedi.",
        "Format:" => "Biçim:",
        "Compression:" => "Sıkıştırma:",
        "Store" => "Yok",
        "Fast" => "Hızlı",
        "Normal" => "Normal",
        "Max" => "En yüksek",
        "Password (optional):" => "Parola (isteğe bağlı):",
        "archive" => "arşiv",

        // Settings window
        "Language:" => "Dil:",
        "Could not save the language preference: {0}" => "Dil tercihi kaydedilemedi: {0}",
        "Color theme:" => "Renk teması:",
        "Dark" => "Koyu",
        "Light" => "Açık",
        "Windows Explorer right-click menu (HKCU, no admin)" => {
            "Dosya Gezgini sağ tık menüsü (HKCU, yönetici izni gerekmez)"
        }
        "Updates" => "Güncellemeler",
        "Current: v{0}" => "Geçerli: v{0}",
        "Check now" => "Şimdi denetle",
        "Checking GitHub Releases..." => "GitHub sürümleri denetleniyor...",
        "New version v{0} available!" => "Yeni sürüm v{0} hazır!",
        "Download & Install Update" => "Güncellemeyi İndir ve Kur",
        "You are on the latest version." => "En son sürümü kullanıyorsunuz.",
        "About RustyRAR by Sujalx7 —" => "RustyRAR hakkında (Sujalx7) —",

        // External RAR encoder
        "External Rar.exe not configured. Set its path in Settings." => "Harici Rar.exe ayarlanmamış. Yolunu Ayarlar'dan belirtin.",
        "Failed to launch Rar.exe: {0}" => "Rar.exe başlatılamadı: {0}",
        "Rar.exe failed (exit {0}): {1}" => "Rar.exe başarısız oldu (çıkış kodu {0}): {1}",
        "unknown error" => "bilinmeyen hata",
        "Using external Rar.exe: {0}" => "Harici Rar.exe kullanılıyor: {0}",
        "Creating .rar requires WinRAR's external Rar.exe." => ".rar oluşturmak için WinRAR'ın Rar.exe dosyası gerekir.",
        "Configure in Settings" => "Ayarlar'da belirt",
        "External RAR Encoder (optional, Total Commander style)" => "Harici RAR Kodlayıcı (isteğe bağlı, Total Commander tarzı)",
        "Point to WinRAR's Rar.exe to enable creating .rar archives without bundling proprietary code." => "Programa kapalı kaynak kod eklemeden .rar oluşturabilmek için WinRAR'ın Rar.exe dosyasını gösterin.",
        "Browse..." => "Gözat...",
        "Auto-detect" => "Otomatik bul",
        "Found Rar.exe: {0}" => "Rar.exe bulundu: {0}",
        "Rar.exe not found in default WinRAR paths or PATH." => "Rar.exe, varsayılan WinRAR klasörlerinde veya PATH içinde bulunamadı.",
        "Status: Rar.exe found — creating .rar archives is enabled." => "Durum: Rar.exe bulundu, .rar oluşturma etkin.",
        "Status: Not configured (extracting .rar still works built-in)." => "Durum: Ayarlanmamış (.rar çıkartma yine de çalışır).",
        "Select WinRAR Rar.exe" => "WinRAR Rar.exe Dosyasını Seçin",
        "RAR Encoder" => "RAR Kodlayıcı",
        "Executables" => "Programlar",

        // File dialogs
        "Open Archive — RustyRAR" => "Arşiv Aç — RustyRAR",
        "Save Archive — RustyRAR" => "Arşivi Kaydet — RustyRAR",
        "Select Files to Compress" => "Sıkıştırılacak Dosyaları Seçin",
        "Select Folder to Compress" => "Sıkıştırılacak Klasörü Seçin",
        "Select Extract Folder" => "Çıkartma Klasörünü Seçin",
        "Supported Archives" => "Desteklenen Arşivler",
        "Archives" => "Arşivler",
        "Archive" => "Arşiv",
        "All Files" => "Tüm Dosyalar",

        // Explorer context menu
        "Compress with RustyRAR" => "RustyRAR ile Sıkıştır",
        "Open with RustyRAR" => "RustyRAR ile Aç",
        "Extract Here (RustyRAR)" => "Buraya Çıkart (RustyRAR)",
        "Extract to Folder (RustyRAR)" => "Klasöre Çıkart (RustyRAR)",
        "unable to resolve current executable: {0}" => "çalışan program dosyası bulunamadı: {0}",
        "registry write error: {0}" => "kayıt defterine yazma hatası: {0}",

        // Updater
        "failed to launch update check: {0}" => "güncelleme denetimi başlatılamadı: {0}",
        "update check failed: {0}" => "güncelleme denetimi başarısız: {0}",
        "invalid release metadata: {0}" => "geçersiz sürüm bilgisi: {0}",
        "release tag missing" => "sürüm etiketi eksik",
        "refusing to download update from untrusted URL" => {
            "güvenilmeyen adresten güncelleme indirilmesi reddedildi"
        }
        "invalid installer filename" => "geçersiz kurulum dosyası adı",
        "failed to download update: {0}" => "güncelleme indirilemedi: {0}",
        "update download failed: {0}" => "güncelleme indirme işlemi başarısız: {0}",
        "failed to start updater: {0}" => "güncelleyici başlatılamadı: {0}",

        // Engine errors
        "I/O error: {0}" => "Okuma/yazma hatası: {0}",
        "ZIP archive error: {0}" => "ZIP arşivi hatası: {0}",
        "7z archive error: {0}" => "7z arşivi hatası: {0}",
        "RAR archive error: {0}" => "RAR arşivi hatası: {0}",
        "unsupported archive format: {0}" => "Desteklenmeyen arşiv biçimi: {0}",
        "unsafe path blocked (Zip-Slip protection) for entry '{0}': {1}" => {
            "'{0}' öğesinin güvensiz yolu engellendi (Zip-Slip koruması): {1}"
        }
        "password required to open or extract this archive" => {
            "Bu arşivi açmak veya çıkartmak için parola gerekiyor"
        }
        "incorrect password for encrypted archive" => "Şifreli arşiv için girilen parola yanlış",
        "entry not found inside archive: {0}" => "Öğe arşivde bulunamadı: {0}",
        "destination file already exists: {0}" => "Hedef dosya zaten var: {0}",
        "invalid input: {0}" => "Geçersiz girdi: {0}",
        "operation cancelled by user" => "İşlem kullanıcı tarafından iptal edildi",
        "creating RAR archives is not supported" => "RAR arşivi oluşturma desteklenmiyor",
        "empty entry path" => "öğe yolu boş",
        "contains NUL byte" => "NUL baytı içeriyor",
        "absolute or drive-qualified path is forbidden" => "mutlak veya sürücü harfli yola izin verilmiyor",
        "non-UTF-8 path segment" => "yolda UTF-8 olmayan bölüm var",
        "parent directory traversal ('..') is forbidden" => "üst klasöre çıkışa ('..') izin verilmiyor",
        "root or prefix component is forbidden" => "kök veya önek bileşenine izin verilmiyor",
        "destination path is a symbolic link" => "hedef yol bir sembolik bağlantı",
        "single-stream .gz requires exactly one input file (use .tar.gz for folders or multiple files)" => {
            "tek akışlı .gz yalnızca bir dosya alır (klasörler veya birden çok dosya için .tar.gz kullanın)"
        }
        "at least one input file or folder is required" => "en az bir dosya veya klasör gerekli",
        "input path does not exist: {0}" => "girdi yolu bulunamadı: {0}",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCES: [&str; 6] = [
        include_str!("preview.rs"),
        include_str!("main.rs"),
        include_str!("dialogs.rs"),
        include_str!("context_menu.rs"),
        include_str!("updater.rs"),
        include_str!("i18n.rs"),
    ];

    /// Collect the string literal of every `tr("…")` / `trf("…")` call.
    fn keys() -> Vec<String> {
        let mut out = Vec::new();
        for src in SOURCES {
            let src = src.split("mod tests {").next().unwrap();
            for call in ["tr(", "trf("] {
                for (i, _) in src.match_indices(call) {
                    let standalone = !src[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_');
                    let rest = src[i + call.len()..].trim_start();
                    if let (true, Some(lit)) = (standalone, rest.strip_prefix('"')) {
                        out.push(lit[..lit.find('"').unwrap()].to_owned());
                    }
                }
            }
        }
        out
    }

    fn placeholders(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s
            .split('{')
            .skip(1)
            .filter_map(|p| p.split('}').next())
            .collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn every_ui_string_is_translated() {
        let keys = keys();
        assert!(keys.len() > 80, "key scan is broken: found {}", keys.len());
        let missing: Vec<_> = keys.iter().filter(|k| turkish(k).is_none()).collect();
        assert!(missing.is_empty(), "missing Turkish strings: {missing:#?}");
        for k in &keys {
            assert_eq!(placeholders(k), placeholders(turkish(k).unwrap()), "{k}");
        }
    }

    #[test]
    fn locale_names_are_recognized() {
        for raw in ["tr", "tr-TR", "tr_TR.UTF-8", "TR\r\n", "\u{feff}tr"] {
            assert_eq!(Lang::from_code(raw), Some(Lang::Turkish), "{raw:?}");
        }
        assert_eq!(Lang::from_code("en_US.UTF-8"), Some(Lang::English));
        assert_eq!(Lang::from_code("de"), None);
        assert_eq!(Lang::from_code("trv"), None);
    }

    #[test]
    fn arguments_are_not_expanded_twice() {
        assert_eq!(fill("{1}: {0} {x}", &[&"{1}", &"a"]), "a: {1} {x}");
    }
}
