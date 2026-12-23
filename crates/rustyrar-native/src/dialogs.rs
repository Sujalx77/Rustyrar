#[cfg(any(windows, target_os = "linux"))]
use crate::i18n::tr;
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn run_ps(script: &str) -> Option<String> {
    // Windows PowerShell writes in the OEM code page by default, which corrupts file names
    // containing characters such as "ş", "ğ" or "ı" when they are read back as UTF-8.
    let script = format!(
        "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); {script}"
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-STA", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}

/// Quote text as a PowerShell single-quoted literal. PowerShell also accepts typographic
/// quotes as string delimiters, so those have to be doubled as well.
#[cfg(windows)]
fn ps_quote(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

#[cfg(windows)]
pub fn open_archive_dialog() -> Option<PathBuf> {
    let title = ps_quote(tr("Open Archive — RustyRAR"));
    let filter = ps_quote(&format!(
        "{} (*.zip;*.rar;*.7z;*.tar;*.gz;*.tgz;*.zst;*.tbz2)|*.zip;*.rar;*.7z;*.tar;*.gz;*.tgz;*.zst;*.tar.gz;*.tar.zst",
        tr("Supported Archives")
    ));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = {title}; \
         $d.Filter = {filter}; \
         if ($d.ShowDialog() -eq 'OK') {{ [Console]::Out.Write($d.FileName) }}"
    );
    run_ps(&script).map(PathBuf::from)
}

#[cfg(windows)]
pub fn pick_files_dialog() -> Vec<PathBuf> {
    let title = ps_quote(tr("Select Files to Compress"));
    let filter = ps_quote(&format!("{} (*.*)|*.*", tr("All Files")));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = {title}; \
         $d.Multiselect = $true; \
         $d.Filter = {filter}; \
         if ($d.ShowDialog() -eq 'OK') {{ $d.FileNames -join \"`n\" | Write-Output }}"
    );
    run_ps(&script)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).map(|l| PathBuf::from(l.trim())).collect())
        .unwrap_or_default()
}

#[cfg(windows)]
pub fn pick_folder_dialog(title: &str) -> Option<PathBuf> {
    let title = ps_quote(title);
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = {title}; \
         if ($d.ShowDialog() -eq 'OK') {{ [Console]::Out.Write($d.SelectedPath) }}"
    );
    run_ps(&script).map(PathBuf::from)
}

#[cfg(windows)]
pub fn save_archive_dialog(default_name: &str, ext: &str) -> Option<PathBuf> {
    let title = ps_quote(tr("Save Archive — RustyRAR"));
    let name = ps_quote(default_name);
    let filter = ps_quote(&format!(
        "{} (*.{ext})|*.{ext}|{} (*.*)|*.*",
        tr("Archive"),
        tr("All Files")
    ));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.SaveFileDialog; \
         $d.Title = {title}; \
         $d.FileName = {name}; \
         $d.Filter = {filter}; \
         if ($d.ShowDialog() -eq 'OK') {{ [Console]::Out.Write($d.FileName) }}"
    );
    run_ps(&script).map(PathBuf::from)
}

#[cfg(windows)]
pub fn pick_rar_exe_dialog() -> Option<PathBuf> {
    let title = ps_quote(tr("Select WinRAR Rar.exe"));
    let filter = ps_quote(&format!(
        "{} (Rar.exe)|Rar.exe;rar.exe|{} (*.exe)|*.exe|{} (*.*)|*.*",
        tr("RAR Encoder"),
        tr("Executables"),
        tr("All Files")
    ));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = {title}; \
         $d.Filter = {filter}; \
         if ($d.ShowDialog() -eq 'OK') {{ [Console]::Out.Write($d.FileName) }}"
    );
    run_ps(&script).map(PathBuf::from)
}

#[cfg(target_os = "linux")]
pub fn open_archive_dialog() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(tr("Open Archive — RustyRAR"))
        .add_filter(tr("Archives"), &["zip", "rar", "7z", "tar", "gz", "tgz", "zst"])
        .add_filter(tr("All Files"), &["*"])
        .pick_file()
}

#[cfg(target_os = "linux")]
pub fn pick_files_dialog() -> Vec<PathBuf> {
    rfd::FileDialog::new()
        .set_title(tr("Select Files to Compress"))
        .pick_files()
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn pick_folder_dialog(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

#[cfg(target_os = "linux")]
pub fn save_archive_dialog(default_name: &str, ext: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(tr("Save Archive — RustyRAR"))
        .set_file_name(default_name)
        .add_filter(tr("Archive"), &[ext])
        .save_file()
}

#[cfg(target_os = "linux")]
pub fn pick_rar_exe_dialog() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(tr("Select WinRAR Rar.exe"))
        .pick_file()
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn open_archive_dialog() -> Option<PathBuf> { None }
#[cfg(not(any(windows, target_os = "linux")))]
pub fn pick_files_dialog() -> Vec<PathBuf> { Vec::new() }
#[cfg(not(any(windows, target_os = "linux")))]
pub fn pick_folder_dialog(_title: &str) -> Option<PathBuf> { None }
#[cfg(not(any(windows, target_os = "linux")))]
pub fn save_archive_dialog(_default_name: &str, _ext: &str) -> Option<PathBuf> { None }
#[cfg(not(any(windows, target_os = "linux")))]
pub fn pick_rar_exe_dialog() -> Option<PathBuf> { None }
