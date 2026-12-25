use crate::i18n::{Language, tr};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMenuStatus {
    pub supported: bool,
    pub enabled: bool,
    pub executable: Option<String>,
}

/// Archive extensions that get "Open with..." and the archive verbs in the
/// "RustyRAR" submenu. They are also the types the app offers to open.
const ARCHIVE_EXTS: [&str; 9] = [
    ".zip", ".rar", ".7z", ".tar", ".gz", ".tgz", ".zst", ".001", ".r00",
];

/// Key name and menu label of the submenu. The label is the same in every language.
const MENU_LABEL: &str = "RustyRAR";

/// Archive item verbs inside the submenu.
#[cfg(windows)]
const ARCHIVE_VERBS: [&str; 4] = ["open", "extract_here", "extract_folder", "test_archive"];

/// Verbs of the compress items on a file or a folder. "CompressRar" is written
/// only when WinRAR's Rar.exe path is known.
#[cfg(windows)]
const ITEM_VERBS: [&str; 5] = [
    "Compress",
    "Compress7z",
    "CompressRar",
    "CompressDelete",
    "AddToArchive",
];

/// Old per-extension submenu key, still removed on every write.
#[cfg(windows)]
fn submenu_key(ext: &str) -> String {
    format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\RustyRAR")
}

/// Registry key of the "RustyRAR" submenu that holds every item on a file.
#[cfg(windows)]
fn file_menu_key() -> &'static str {
    r"Software\Classes\*\shell\RustyRAR"
}

/// Registry key of the "RustyRAR" submenu that holds every item on a folder.
#[cfg(windows)]
fn dir_menu_key() -> &'static str {
    r"Software\Classes\Directory\shell\RustyRAR"
}

/// Registry key of one item in the old flat file menu. Kept so an old menu can
/// still be removed.
#[cfg(windows)]
fn file_item_key(verb: &str) -> String {
    format!(r"Software\Classes\*\shell\RustyRAR.{verb}")
}

/// Registry key of one item in the old flat folder menu.
#[cfg(windows)]
fn dir_item_key(verb: &str) -> String {
    format!(r"Software\Classes\Directory\shell\RustyRAR.{verb}")
}

/// Per-user file type of one extension, for example `RustyRAR.zip`. Windows
/// needs it to list the app under Settings > Default apps.
#[cfg(windows)]
fn prog_id(ext: &str) -> String {
    format!("RustyRAR{ext}")
}

/// Removes every key this module can write, so a language switch or a disable
/// never leaves a half-written menu behind.
#[cfg(windows)]
fn remove_all(hkcu: &winreg::RegKey) {
    // Flat items of an older version sit next to the submenu.
    let _ = hkcu.delete_subkey_all(file_menu_key());
    let _ = hkcu.delete_subkey_all(dir_menu_key());
    for verb in ITEM_VERBS {
        let _ = hkcu.delete_subkey_all(file_item_key(verb));
        let _ = hkcu.delete_subkey_all(dir_item_key(verb));
    }
    // Per-extension submenus from the previous layout.
    for ext in ARCHIVE_EXTS {
        for verb in ARCHIVE_VERBS {
            let _ = hkcu.delete_subkey_all(format!(
                r"Software\Classes\SystemFileAssociations\{ext}\shell\RustyRAR.{verb}"
            ));
        }
        let _ = hkcu.delete_subkey_all(submenu_key(ext));
    }
    // File types and the Default apps entry. Only this app's value is removed
    // from OpenWithProgids, other programs keep theirs.
    for ext in ARCHIVE_EXTS {
        let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\{}", prog_id(ext)));
        if let Ok(owp) = hkcu.open_subkey_with_flags(
            format!(r"Software\Classes\{ext}\OpenWithProgids"),
            winreg::enums::KEY_ALL_ACCESS,
        ) {
            let _ = owp.delete_value(prog_id(ext));
        }
    }
    let _ = hkcu.delete_subkey_all(r"Software\RustyRAR\Capabilities");
    if let Ok(reg) = hkcu.open_subkey_with_flags(
        r"Software\RegisteredApplications",
        winreg::enums::KEY_ALL_ACCESS,
    ) {
        let _ = reg.delete_value("RustyRAR");
    }
}

/// Writes one menu item: its label, its icon and the command that runs on click.
/// `many` lets Explorer pass every selected item to one program start.
#[cfg(windows)]
fn write_item(
    hkcu: &winreg::RegKey,
    key: &str,
    label: &str,
    icon: &str,
    command: &str,
    many: bool,
) -> Result<(), String> {
    let (item, _) = hkcu
        .create_subkey(key)
        .map_err(|e| format!("registry write error: {e}"))?;
    item.set_value("MUIVerb", &label)
        .map_err(|e| e.to_string())?;
    item.set_value("Icon", &icon).map_err(|e| e.to_string())?;
    if many {
        item.set_value("MultiSelectModel", &"Player")
            .map_err(|e| e.to_string())?;
    }
    let (cmd, _) = hkcu
        .create_subkey(format!(r"{key}\command"))
        .map_err(|e| e.to_string())?;
    cmd.set_value("", &command).map_err(|e| e.to_string())
}

/// Writes one "RustyRAR" submenu and its items. The items show on hover, so the
/// top menu of Explorer stays short.
#[cfg(windows)]
fn write_submenu(
    hkcu: &winreg::RegKey,
    menu_key: &str,
    icon: &str,
    items: &[(&str, &str, String)],
    many: bool,
) -> Result<(), String> {
    let (menu, _) = hkcu
        .create_subkey(menu_key)
        .map_err(|e| format!("registry write error: {e}"))?;
    menu.set_value("MUIVerb", &MENU_LABEL)
        .map_err(|e| e.to_string())?;
    menu.set_value("Icon", &icon).map_err(|e| e.to_string())?;
    // An empty SubCommands value tells Explorer to use the "shell" subkey below.
    menu.set_value("SubCommands", &"")
        .map_err(|e| e.to_string())?;

    for (verb, label, cmd) in items {
        let item_key = format!(r"{menu_key}\shell\{verb}");
        write_item(hkcu, &item_key, label, icon, cmd, many)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn status() -> ContextMenuStatus {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    // Accept the old flat key too, so an existing menu still reads as "on".
    let enabled = hkcu.open_subkey(file_menu_key()).is_ok()
        || hkcu.open_subkey(file_item_key("Compress")).is_ok();
    let executable = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    ContextMenuStatus {
        supported: true,
        enabled,
        executable,
    }
}

/// Writes the Explorer menu labels in the chosen language. The registry key
/// names stay the same, so switching language never breaks the menu.
/// `rar_exe` adds the "Compress to RAR" item when the path is set.
#[cfg(windows)]
pub fn set_enabled(
    enable: bool,
    lang: Language,
    rar_exe: Option<&str>,
) -> Result<ContextMenuStatus, String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    if !enable {
        remove_all(&hkcu);
        let _ = hkcu.delete_subkey_all(r"Software\Classes\Applications\rustyrar-desktop.exe");
        return Ok(status());
    }

    // Old entries would show up next to the new ones, so drop them first.
    remove_all(&hkcu);
    let _ = hkcu.delete_subkey_all(r"Software\Classes\Applications\rustyrar-desktop.exe");

    let exe_path = std::env::current_exe()
        .map_err(|e| format!("unable to resolve current executable: {e}"))?;
    let exe_str = exe_path.to_string_lossy().into_owned();
    let icon_val = format!("{exe_str},0");

    // Items on a file. The first group compresses, the second group works on an
    // archive. `%*` holds every selected item, so a multi selection goes into one
    // archive. The archive name comes from the first item.
    let mut items: Vec<(&str, &str, String)> = vec![
        (
            "Compress",
            tr(lang, "Compress with RustyRAR"),
            format!("\"{exe_str}\" create \"%1.zip\" %*"),
        ),
        (
            "Compress7z",
            tr(lang, "Compress to 7Z"),
            format!("\"{exe_str}\" create \"%1.7z\" %*"),
        ),
        (
            "CompressDelete",
            tr(lang, "Compress and delete original"),
            format!("\"{exe_str}\" create --delete \"%1.zip\" %*"),
        ),
        (
            "AddToArchive",
            tr(lang, "Add to Archive..."),
            format!("\"{exe_str}\" add %*"),
        ),
        (
            "open",
            tr(lang, "Open with RustyRAR"),
            format!("\"{exe_str}\" \"%1\""),
        ),
        (
            "extract_here",
            tr(lang, "Extract Here"),
            format!("\"{exe_str}\" extract --here \"%1\""),
        ),
        (
            "extract_folder",
            tr(lang, "Extract to Folder"),
            format!("\"{exe_str}\" extract --to-folder \"%1\""),
        ),
        (
            "test_archive",
            tr(lang, "Test Archive"),
            format!("\"{exe_str}\" test \"%1\""),
        ),
    ];
    // RAR creation needs WinRAR's Rar.exe, so the item shows only when it is set.
    if let Some(rar) = rar_exe.map(str::trim).filter(|p| !p.is_empty()) {
        if std::path::Path::new(rar).is_file() {
            items.insert(
                2,
                (
                    "CompressRar",
                    tr(lang, "Compress to RAR"),
                    format!("\"{exe_str}\" create \"%1.rar\" %*"),
                ),
            );
        }
    }
    // Every item on a file or a folder sits in one "RustyRAR" submenu.
    write_submenu(&hkcu, file_menu_key(), &icon_val, &items, true)?;

    // A folder holds no archive verbs: only the compress items.
    let dir_items: Vec<(&str, &str, String)> = items
        .iter()
        .filter(|(verb, _, _)| ITEM_VERBS.contains(verb))
        .cloned()
        .collect();
    write_submenu(&hkcu, dir_menu_key(), &icon_val, &dir_items, true)?;

    // Register in the Windows "Open with..." menu for supported archive extensions.
    let (app_key, _) = hkcu
        .create_subkey(r"Software\Classes\Applications\rustyrar-desktop.exe")
        .map_err(|e| e.to_string())?;
    app_key
        .set_value("FriendlyAppName", &"RustyRAR")
        .map_err(|e| e.to_string())?;
    let (app_icon, _) = hkcu
        .create_subkey(r"Software\Classes\Applications\rustyrar-desktop.exe\DefaultIcon")
        .map_err(|e| e.to_string())?;
    app_icon.set_value("", &icon_val).map_err(|e| e.to_string())?;
    let (app_cmd, _) = hkcu
        .create_subkey(r"Software\Classes\Applications\rustyrar-desktop.exe\shell\open\command")
        .map_err(|e| e.to_string())?;
    app_cmd
        .set_value("", &format!("\"{exe_str}\" \"%1\""))
        .map_err(|e| e.to_string())?;
    let (supported, _) = hkcu
        .create_subkey(r"Software\Classes\Applications\rustyrar-desktop.exe\SupportedTypes")
        .map_err(|e| e.to_string())?;
    for ext in ARCHIVE_EXTS {
        supported.set_value(ext, &"").map_err(|e| e.to_string())?;
    }

    // One file type per extension. Windows Settings > Default apps needs it, and
    // it gives the file the RustyRAR icon after the user picks the app.
    for ext in ARCHIVE_EXTS {
        let pid = prog_id(ext);
        let base = format!(r"Software\Classes\{pid}");
        let (type_key, _) = hkcu.create_subkey(&base).map_err(|e| e.to_string())?;
        type_key
            .set_value("", &format!("{pid} archive"))
            .map_err(|e| e.to_string())?;
        let (type_icon, _) = hkcu
            .create_subkey(format!(r"{base}\DefaultIcon"))
            .map_err(|e| e.to_string())?;
        type_icon.set_value("", &icon_val).map_err(|e| e.to_string())?;
        let (type_cmd, _) = hkcu
            .create_subkey(format!(r"{base}\shell\open\command"))
            .map_err(|e| e.to_string())?;
        type_cmd
            .set_value("", &format!("\"{exe_str}\" \"%1\""))
            .map_err(|e| e.to_string())?;
        // Offer RustyRAR in "Open with" without taking the current default.
        let (offer, _) = hkcu
            .create_subkey(format!(r"Software\Classes\{ext}\OpenWithProgids"))
            .map_err(|e| e.to_string())?;
        offer.set_value(&pid, &"").map_err(|e| e.to_string())?;
    }

    // These two keys make the app appear in Settings > Default apps.
    let (registered, _) = hkcu
        .create_subkey(r"Software\RegisteredApplications")
        .map_err(|e| e.to_string())?;
    registered
        .set_value("RustyRAR", &r"Software\RustyRAR\Capabilities")
        .map_err(|e| e.to_string())?;
    let (caps, _) = hkcu
        .create_subkey(r"Software\RustyRAR\Capabilities")
        .map_err(|e| e.to_string())?;
    caps.set_value("ApplicationName", &"RustyRAR")
        .map_err(|e| e.to_string())?;
    caps.set_value("ApplicationDescription", &"RustyRAR archive manager")
        .map_err(|e| e.to_string())?;
    let (file_types, _) = hkcu
        .create_subkey(r"Software\RustyRAR\Capabilities\FileAssociations")
        .map_err(|e| e.to_string())?;
    for ext in ARCHIVE_EXTS {
        file_types
            .set_value(ext, &prog_id(ext))
            .map_err(|e| e.to_string())?;
    }

    // One "RustyRAR" submenu per extension is gone: the file submenu above now
    // holds the archive verbs too, so Explorer shows a single entry.

    Ok(status())
}

#[cfg(not(windows))]
pub fn status() -> ContextMenuStatus {
    ContextMenuStatus {
        supported: false,
        enabled: false,
        executable: None,
    }
}

#[cfg(not(windows))]
pub fn set_enabled(
    _enable: bool,
    lang: Language,
    _rar_exe: Option<&str>,
) -> Result<ContextMenuStatus, String> {
    Err(tr(lang, "Windows Explorer context menu is available only on Windows.").to_owned())
}
