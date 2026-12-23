#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod context_menu;
mod dialogs;
mod i18n;
mod preview;
#[cfg(windows)]
mod updater;

use i18n::{core_error, decimal, percent, tr, trf, Lang};

use eframe::egui::{
    self, Align, Color32, Frame, Layout, Margin, RichText,
    Rounding, ScrollArea, Stroke, Vec2,
};
use rustyrar_core::{
    create_archive, extract_archive, list_archive, test_archive, ArchiveEntry, ArchiveFormat,
    ArchiveListing, CancelToken, CompressionLevel, CreateOptions, ExtractOptions, ExtractTarget,
    OperationSummary, ProgressTracker, TestSummary,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

const APP_TITLE: &str = "RustyRAR";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_URL: &str = "https://github.com/Sujalx77/Rustyrar";
const ACCENT: Color32 = Color32::from_rgb(234, 113, 40);

fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bf = b as f64;
    if bf >= GB {
        format!("{} GB", decimal(bf / GB, 2))
    } else if bf >= MB {
        format!("{} MB", decimal(bf / MB, 1))
    } else if bf >= KB {
        format!("{} KB", decimal(bf / KB, 1))
    } else {
        format!("{b} B")
    }
}

fn load_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../../../desktop/src-tauri/icons/128x128.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width: w,
        height: h,
    })
}

#[cfg(windows)]
fn setup_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe".into(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe".into());
    }
    if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\consola.ttf") {
        fonts
            .font_data
            .insert("consola".into(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consola".into());
    }
    ctx.set_fonts(fonts);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeMode {
    Dark,
    Light,
}

#[derive(Clone)]
enum LaunchMode {
    Normal(Option<PathBuf>),
    QuickExtract {
        archive: PathBuf,
        target: ExtractTarget,
    },
    QuickCreate {
        output: PathBuf,
        inputs: Vec<PathBuf>,
    },
}

fn parse_launch_mode() -> LaunchMode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        return LaunchMode::Normal(None);
    }
    if args[0].eq_ignore_ascii_case(std::ffi::OsStr::new("extract")) {
        let mut to_folder = false;
        let mut archive = None;
        for a in &args[1..] {
            if a == "--to-folder" {
                to_folder = true;
            } else if a == "--here" {
                to_folder = false;
            } else if !a.as_encoded_bytes().starts_with(b"--") {
                archive = Some(PathBuf::from(a));
            }
        }
        if let Some(p) = archive {
            let target = if to_folder {
                ExtractTarget::ToFolder
            } else {
                ExtractTarget::Here
            };
            return LaunchMode::QuickExtract { archive: p, target };
        }
    }
    if args[0].eq_ignore_ascii_case(std::ffi::OsStr::new("create")) && args.len() >= 3 {
        let output = PathBuf::from(&args[1]);
        let inputs = args[2..].iter().map(PathBuf::from).collect();
        return LaunchMode::QuickCreate { output, inputs };
    }
    let p = PathBuf::from(&args[0]);
    if p.exists() {
        LaunchMode::Normal(Some(p))
    } else {
        LaunchMode::Normal(None)
    }
}

enum OpResult {
    Extract(Result<OperationSummary, String>),
    Create(Result<OperationSummary, String>),
    Test(Result<TestSummary, String>),
    #[cfg(windows)]
    Update(Result<updater::UpdateInfo, String>),
}

struct SharedState {
    busy: bool,
    status: String,
    current_file: String,
    progress_pct: f32,
    result: Option<OpResult>,
    done: bool,
    had_error: bool,
}

struct RustyRarApp {
    theme: ThemeMode,
    mode: LaunchMode,
    logo_tex: Option<egui::TextureHandle>,

    // Open archive state
    listing: Option<ArchiveListing>,
    archive_password: String,
    filter: String,
    selected: Option<String>,
    preview: Option<preview::PreviewWindow>,
    last_error: Option<String>,
    toast: Option<String>,

    // Create archive modal
    show_create: bool,
    create_inputs: Vec<PathBuf>,
    create_format: ArchiveFormat,
    create_level: CompressionLevel,
    create_password: String,

    // Settings modal
    show_settings: bool,
    rar_exe_path: String,
    #[cfg(windows)]
    ctx_menu_enabled: bool,
    #[cfg(windows)]
    update_info: Option<updater::UpdateInfo>,
    #[cfg(windows)]
    update_checking: bool,
    #[cfg(windows)]
    update_error: Option<String>,
    #[cfg(windows)]
    update_available_dot: bool,

    // Background job state
    cancel: CancelToken,
    shared: Arc<Mutex<SharedState>>,
}

impl RustyRarApp {
    fn new(cc: &eframe::CreationContext<'_>, mode: LaunchMode) -> Self {
        #[cfg(windows)]
        setup_fonts(&cc.egui_ctx);
        let logo_tex = {
            let bytes = include_bytes!("../../../desktop/src-tauri/icons/128x128.png");
            image::load_from_memory(bytes).ok().map(|img| {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color_image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                cc.egui_ctx
                    .load_texture("logo", color_image, egui::TextureOptions::LINEAR)
            })
        };

        #[cfg(windows)]
        let ctx_menu_enabled = context_menu::status().enabled;
        let saved_rar = Self::load_rar_exe_path()
            .or_else(|| Self::detect_rar_exe().map(|p| p.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let mut app = Self {
            theme: ThemeMode::Dark,
            mode: mode.clone(),
            logo_tex,
            listing: None,
            archive_password: String::new(),
            filter: String::new(),
            selected: None,
            preview: None,
            last_error: None,
            toast: None,
            show_create: false,
            create_inputs: Vec::new(),
            create_format: ArchiveFormat::Zip,
            create_level: CompressionLevel::Normal,
            create_password: String::new(),
            show_settings: false,
            rar_exe_path: saved_rar,
            #[cfg(windows)]
            ctx_menu_enabled,
            #[cfg(windows)]
            update_info: None,
            #[cfg(windows)]
            update_checking: false,
            #[cfg(windows)]
            update_error: None,
            #[cfg(windows)]
            update_available_dot: false,
            cancel: CancelToken::new(),
            shared: Arc::new(Mutex::new(SharedState {
                busy: false,
                status: String::new(),
                current_file: String::new(),
                progress_pct: 0.0,
                result: None,
                done: false,
                had_error: false,
            })),
        };

        match mode {
            LaunchMode::Normal(Some(p)) => app.open_archive(p),
            LaunchMode::QuickExtract { archive, target } => {
                app.start_extract(archive, target, Vec::new(), true);
            }
            LaunchMode::QuickCreate { output, inputs } => {
                app.start_create_direct(inputs, output, ArchiveFormat::Zip, CompressionLevel::Normal, None);
            }
            LaunchMode::Normal(None) => {
                // Silent background update check on startup
                #[cfg(windows)]
                app.trigger_update_check(cc.egui_ctx.clone());
            }
        }
        app
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        let mut visuals = match self.theme {
            ThemeMode::Dark => egui::Visuals::dark(),
            ThemeMode::Light => egui::Visuals::light(),
        };
        if self.theme == ThemeMode::Dark {
            visuals.panel_fill = Color32::from_rgb(18, 18, 22);
            visuals.window_fill = Color32::from_rgb(24, 24, 29);
            visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(26, 27, 32);
            visuals.widgets.inactive.bg_fill = Color32::from_rgb(36, 37, 44);
            visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 50, 58);
            visuals.widgets.active.bg_fill = ACCENT;
        }
        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(234, 113, 40, 80);
        visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
        ctx.set_visuals(visuals);
    }

    fn change_language(&mut self, lang: Lang) {
        // Drop messages that were already rendered in the previous language.
        self.toast = None;
        self.last_error = None;
        if let Err(e) = i18n::set(lang) {
            self.last_error = Some(trf("Could not save the language preference: {0}", &[&e]));
        }
        // The Explorer menu labels live in the registry, so write them again.
        #[cfg(windows)]
        if self.ctx_menu_enabled {
            if let Err(e) = context_menu::set_enabled(true) {
                self.last_error = Some(e);
            }
        }
    }

    fn open_archive(&mut self, path: PathBuf) {
        let pw = (!self.archive_password.is_empty()).then_some(self.archive_password.as_str());
        match list_archive(&path, pw) {
            Ok(listing) => {
                self.toast = Some(trf(
                    "Opened {0} ({1} files)",
                    &[
                        &path.file_name().unwrap_or_default().to_string_lossy(),
                        &listing.entry_count,
                    ],
                ));
                self.listing = Some(listing);
                self.selected = None;
                self.preview = None;
                self.last_error = None;
            }
            Err(e) => {
                self.last_error = Some(core_error(&e));
            }
        }
    }

    /// Whether the selected row is a file that can be previewed.
    fn can_preview(&self) -> bool {
        match (&self.listing, &self.selected) {
            (Some(l), Some(sel)) => l.entries.iter().any(|e| !e.is_dir && e.path == *sel),
            _ => false,
        }
    }

    fn preview_selected(&mut self, ctx: &egui::Context) {
        if !self.can_preview() {
            return;
        }
        if let (Some(l), Some(entry)) = (&self.listing, &self.selected) {
            let password = (!self.archive_password.is_empty()).then(|| self.archive_password.clone());
            self.preview = Some(preview::PreviewWindow::open(
                ctx,
                l.archive_path.clone(),
                entry.clone(),
                password,
            ));
        }
    }

    fn make_tracker(op: &str, shared: Arc<Mutex<SharedState>>) -> ProgressTracker {
        ProgressTracker::new(op, 0, 0, move |ev| {
            if let Ok(mut s) = shared.lock() {
                s.progress_pct = ev.percent as f32;
                s.current_file = ev.current_file;
            }
        })
    }

    fn start_extract(
        &mut self,
        archive_path: PathBuf,
        target: ExtractTarget,
        selected_entries: Vec<String>,
        overwrite: bool,
    ) {
        self.cancel = CancelToken::new();
        let cancel = self.cancel.clone();
        let shared = self.shared.clone();
        let password = (!self.archive_password.is_empty()).then(|| self.archive_password.clone());
        {
            let mut s = shared.lock().unwrap();
            s.busy = true;
            s.done = false;
            s.had_error = false;
            s.progress_pct = 0.0;
            s.current_file.clear();
            s.status = trf(
                "Extracting {0}...",
                &[&archive_path.file_name().unwrap_or_default().to_string_lossy()],
            );
        }
        thread::spawn(move || {
            let tracker = Self::make_tracker("extract", shared.clone());
            let opts = ExtractOptions {
                archive_path,
                target,
                password,
                selected_entries,
                overwrite,
            };
            let res = extract_archive(&opts, 0, &tracker, &cancel).map_err(|e| core_error(&e));
            let mut s = shared.lock().unwrap();
            s.busy = false;
            s.done = true;
            s.had_error = res.is_err();
            if res.is_ok() {
                s.progress_pct = 100.0;
            }
            s.status = match &res {
                Ok(sum) => trf(
                    "Extracted {0} files ({1}) in {2}s",
                    &[
                        &sum.files_processed,
                        &fmt_bytes(sum.bytes_processed),
                        &decimal(sum.elapsed_ms as f64 / 1000.0, 2),
                    ],
                ),
                Err(err) => err.clone(),
            };
            s.result = Some(OpResult::Extract(res));
        });
    }

    fn settings_file() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            return std::env::var_os("LOCALAPPDATA")
                .map(|b| PathBuf::from(b).join("RustyRAR").join("native_settings.json"));
        }
        #[cfg(not(windows))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
                return Some(PathBuf::from(xdg).join("rustyrar").join("native_settings.json"));
            }
            return std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".config").join("rustyrar").join("native_settings.json"));
        }
    }

    fn load_rar_exe_path() -> Option<String> {
        let p = Self::settings_file()?;
        let txt = std::fs::read_to_string(p).ok()?;
        let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
        v.get("rar_exe_path")
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_owned())
    }

    fn save_rar_exe_path(path: &str) {
        if let Some(p) = Self::settings_file() {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let v = serde_json::json!({ "rar_exe_path": path.trim() });
            if let Ok(s) = serde_json::to_string_pretty(&v) {
                let _ = std::fs::write(p, s);
            }
        }
    }

    fn detect_rar_exe() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            for cand in [
                r"C:\Program Files\WinRAR\Rar.exe",
                r"C:\Program Files (x86)\WinRAR\Rar.exe",
            ] {
                let p = PathBuf::from(cand);
                if p.is_file() {
                    return Some(p);
                }
            }
            use std::os::windows::process::CommandExt;
            if let Ok(out) = std::process::Command::new("where.exe")
                .arg("rar.exe")
                .creation_flags(0x0800_0000)
                .output()
            {
                if out.status.success() {
                    if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().next() {
                        let p = PathBuf::from(line.trim());
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Ok(out) = std::process::Command::new("which").arg("rar").output() {
                if out.status.success() {
                    if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().next() {
                        let p = PathBuf::from(line.trim());
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }
        None
    }

    fn create_rar_external(
        rar_exe: &std::path::Path,
        inputs: &[PathBuf],
        output_path: &std::path::Path,
        level: CompressionLevel,
        password: Option<&str>,
    ) -> Result<OperationSummary, String> {
        let started = std::time::Instant::now();
        let m_flag = match level {
            CompressionLevel::Store => "-m0",
            CompressionLevel::Fast => "-m1",
            CompressionLevel::Normal => "-m3",
            CompressionLevel::Maximum => "-m5",
        };
        let mut cmd = std::process::Command::new(rar_exe);
        cmd.args(["a", "-r", "-ep1", "-y", m_flag]);
        if let Some(pw) = password.filter(|s| !s.is_empty()) {
            cmd.arg(format!("-p{pw}"));
        }
        cmd.arg(output_path);
        for inp in inputs {
            cmd.arg(inp);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd
            .output()
            .map_err(|e| trf("Failed to launch Rar.exe: {0}", &[&e]))?;
        if !out.status.success() {
            let err_txt = String::from_utf8_lossy(&out.stderr);
            let std_txt = String::from_utf8_lossy(&out.stdout);
            let detail = if !err_txt.trim().is_empty() {
                err_txt.trim()
            } else {
                std_txt.trim()
            };
            return Err(trf(
                "Rar.exe failed (exit {0}): {1}",
                &[
                    &out.status.code().unwrap_or(-1),
                    &detail.lines().last().unwrap_or(tr("unknown error")),
                ],
            ));
        }
        let bytes = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let secs = (elapsed_ms as f64 / 1000.0).max(0.001);
        Ok(OperationSummary {
            output_path: output_path.to_path_buf(),
            format: ArchiveFormat::Rar,
            files_processed: inputs.len() as u64,
            bytes_processed: bytes,
            elapsed_ms,
            average_speed_mb_s: (bytes as f64 / (1024.0 * 1024.0)) / secs,
        })
    }

    fn start_create_direct(
        &mut self,
        inputs: Vec<PathBuf>,
        output_path: PathBuf,
        format: ArchiveFormat,
        level: CompressionLevel,
        password: Option<String>,
    ) {
        self.cancel = CancelToken::new();
        let cancel = self.cancel.clone();
        let shared = self.shared.clone();
        let rar_exe = (!self.rar_exe_path.trim().is_empty())
            .then(|| PathBuf::from(self.rar_exe_path.trim()));
        {
            let mut s = shared.lock().unwrap();
            s.busy = true;
            s.done = false;
            s.had_error = false;
            s.progress_pct = 0.0;
            s.current_file.clear();
            s.status = trf(
                "Creating {0}...",
                &[&output_path.file_name().unwrap_or_default().to_string_lossy()],
            );
        }
        thread::spawn(move || {
            let res = if format == ArchiveFormat::Rar {
                match rar_exe {
                    Some(exe) if exe.is_file() => Self::create_rar_external(
                        &exe,
                        &inputs,
                        &output_path,
                        level,
                        password.as_deref(),
                    ),
                    _ => Err(tr("External Rar.exe not configured. Set its path in Settings.").to_owned()),
                }
            } else {
                let tracker = Self::make_tracker("create", shared.clone());
                let opts = CreateOptions {
                    inputs,
                    output_path,
                    format,
                    level,
                    password,
                    threads: 0,
                };
                create_archive(&opts, &tracker, &cancel).map_err(|e| core_error(&e))
            };
            let mut s = shared.lock().unwrap();
            s.busy = false;
            s.done = true;
            s.had_error = res.is_err();
            if res.is_ok() {
                s.progress_pct = 100.0;
            }
            s.status = match &res {
                Ok(sum) => trf(
                    "Created {0} ({1} files, {2}) in {3}s",
                    &[
                        &sum.output_path.file_name().unwrap_or_default().to_string_lossy(),
                        &sum.files_processed,
                        &fmt_bytes(sum.bytes_processed),
                        &decimal(sum.elapsed_ms as f64 / 1000.0, 2),
                    ],
                ),
                Err(err) => err.clone(),
            };
            s.result = Some(OpResult::Create(res));
        });
    }

    fn start_test(&mut self, archive_path: PathBuf) {
        self.cancel = CancelToken::new();
        let cancel = self.cancel.clone();
        let shared = self.shared.clone();
        let password = (!self.archive_password.is_empty()).then(|| self.archive_password.clone());
        {
            let mut s = shared.lock().unwrap();
            s.busy = true;
            s.progress_pct = 0.0;
            s.current_file.clear();
            s.status = tr("Testing archive integrity...").into();
        }
        thread::spawn(move || {
            let tracker = Self::make_tracker("test", shared.clone());
            let res = test_archive(&archive_path, password.as_deref(), &tracker, &cancel)
                .map_err(|e| core_error(&e));
            let mut s = shared.lock().unwrap();
            s.busy = false;
            s.result = Some(OpResult::Test(res));
        });
    }

    #[cfg(windows)]
    fn trigger_update_check(&mut self, ctx: egui::Context) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        self.update_error = None;
        let shared = self.shared.clone();
        thread::spawn(move || {
            let res = updater::check_for_update();
            let mut s = shared.lock().unwrap();
            s.result = Some(OpResult::Update(res));
            ctx.request_repaint();
        });
    }

    fn poll_shared(&mut self) {
        let taken = {
            let mut s = self.shared.lock().unwrap();
            s.result.take()
        };
        if let Some(res) = taken {
            match res {
                OpResult::Extract(Ok(sum)) => {
                    self.toast = Some(trf(
                        "Extracted {0} files ({1}) in {2}s",
                        &[
                            &sum.files_processed,
                            &fmt_bytes(sum.bytes_processed),
                            &decimal(sum.elapsed_ms as f64 / 1000.0, 2),
                        ],
                    ));
                    self.last_error = None;
                }
                OpResult::Extract(Err(e)) => self.last_error = Some(e),
                OpResult::Create(Ok(sum)) => {
                    self.toast = Some(trf(
                        "Created {0} ({1})",
                        &[
                            &sum.output_path.file_name().unwrap_or_default().to_string_lossy(),
                            &fmt_bytes(sum.bytes_processed),
                        ],
                    ));
                    self.show_create = false;
                    self.open_archive(sum.output_path);
                }
                OpResult::Create(Err(e)) => self.last_error = Some(e),
                OpResult::Test(Ok(sum)) => {
                    self.toast = Some(trf(
                        "Integrity OK: {0} files verified ({1})",
                        &[&sum.files_tested, &fmt_bytes(sum.bytes_verified)],
                    ));
                    self.last_error = None;
                }
                OpResult::Test(Err(e)) => self.last_error = Some(e),
                #[cfg(windows)]
                OpResult::Update(Ok(info)) => {
                    self.update_checking = false;
                    self.update_available_dot = info.update_available;
                    self.update_info = Some(info);
                }
                #[cfg(windows)]
                OpResult::Update(Err(e)) => {
                    self.update_checking = false;
                    self.update_error = Some(e);
                }
            }
        }
    }

    fn draw_quick_mode(&mut self, ctx: &egui::Context) {
        let (busy, status, done, had_error, pct, cur_file) = {
            let s = self.shared.lock().unwrap();
            (s.busy, s.status.clone(), s.done, s.had_error, s.progress_pct, s.current_file.clone())
        };
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(14.0);
                ui.heading(
                    RichText::new(if matches!(self.mode, LaunchMode::QuickCreate { .. }) {
                        tr("RustyRAR — Creating Archive")
                    } else {
                        tr("RustyRAR — Extracting")
                    })
                    .size(18.0)
                    .strong(),
                );
                ui.add_space(8.0);
                ui.label(RichText::new(status).color(if had_error {
                    Color32::from_rgb(248, 113, 113)
                } else {
                    Color32::GRAY
                }));
                ui.add_space(12.0);
                let frac = (pct / 100.0).clamp(0.0, 1.0);
                let shown = if done && !had_error { 1.0 } else { frac };
                ui.add(
                    egui::ProgressBar::new(shown)
                        .desired_width(400.0)
                        .fill(ACCENT)
                        .text(RichText::new(percent((shown * 100.0).floor().into(), 0)).color(Color32::WHITE)),
                );
                if !cur_file.is_empty() && busy {
                    ui.add_space(4.0);
                    ui.label(RichText::new(cur_file).small().weak());
                }
                ui.add_space(14.0);
                if busy {
                    if ui.button(tr("Cancel")).clicked() {
                        self.cancel.cancel();
                    }
                } else if ui.button(tr("Close")).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        }
    }

    fn smart_extract_target(listing: &ArchiveListing) -> ExtractTarget {
        let mut top = std::collections::HashSet::new();
        for e in &listing.entries {
            let clean = e.path.trim_start_matches(['/', '\\']);
            if let Some(first) = clean.split(['/', '\\']).find(|s| !s.is_empty()) {
                top.insert(first.to_owned());
            }
        }
        if top.len() <= 1 {
            ExtractTarget::Here
        } else {
            ExtractTarget::ToFolder
        }
    }

    fn toolbar_btn(ui: &mut egui::Ui, label: &str, glyph: &str, glyph_color: Color32, enabled: bool) -> bool {
        let desired = Vec2::new(66.0, 56.0);
        let (rect, resp) = ui.allocate_exact_size(
            desired,
            if enabled {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        let bg = if enabled && resp.hovered() {
            ui.visuals().widgets.hovered.bg_fill
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if enabled && resp.hovered() {
            Stroke::new(1.0_f32, ACCENT)
        } else {
            Stroke::NONE
        };
        ui.painter().rect(rect, Rounding::same(4.0), bg, stroke);
        let gcol = if enabled { glyph_color } else { Color32::from_gray(110) };
        let tcol = if enabled { ui.visuals().text_color() } else { Color32::from_gray(110) };
        ui.painter().text(
            rect.center_top() + Vec2::new(0.0, 20.0),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::proportional(20.0),
            gcol,
        );
        ui.painter().text(
            rect.center_bottom() - Vec2::new(0.0, 11.0),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(11.5),
            tcol,
        );
        enabled && resp.clicked()
    }

    fn draw_main_ui(&mut self, ctx: &egui::Context) {
        let busy = self.shared.lock().unwrap().busy;
        let has_listing = self.listing.is_some();
        let dark = self.theme == ThemeMode::Dark;
        let chrome_bg = if dark {
            Color32::from_rgb(24, 24, 28)
        } else {
            Color32::from_rgb(246, 246, 246)
        };
        let border_col = if dark {
            Color32::from_rgb(48, 50, 56)
        } else {
            Color32::from_rgb(212, 212, 216)
        };

        // 1. Classic WinRAR Menu Bar
        egui::TopBottomPanel::top("menu_bar")
            .frame(Frame::none().fill(chrome_bg).inner_margin(Margin::symmetric(6.0, 2.0)))
            .show(ctx, |ui| {
                egui::menu::bar(ui, |ui| {
                    ui.menu_button(tr("File"), |ui| {
                        if ui.button(tr("Open Archive...")).clicked() {
                            ui.close_menu();
                            if let Some(p) = dialogs::open_archive_dialog() {
                                self.open_archive(p);
                            }
                        }
                        if ui.button(tr("Create Archive...")).clicked() {
                            ui.close_menu();
                            self.show_create = true;
                        }
                        ui.separator();
                        if ui.button(tr("Exit")).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                    ui.menu_button(tr("Commands"), |ui| {
                        if ui.add_enabled(has_listing && !busy, egui::Button::new(tr("Extract Here"))).clicked() {
                            ui.close_menu();
                            if let Some(l) = self.listing.clone() {
                                self.start_extract(l.archive_path, ExtractTarget::Here, Vec::new(), true);
                            }
                        }
                        if ui.add_enabled(has_listing && !busy, egui::Button::new(tr("Extract to Folder"))).clicked() {
                            ui.close_menu();
                            if let Some(l) = self.listing.clone() {
                                self.start_extract(l.archive_path, ExtractTarget::ToFolder, Vec::new(), true);
                            }
                        }
                        if ui.add_enabled(has_listing && !busy, egui::Button::new(tr("Smart Extract (BandiZip-style)"))).clicked() {
                            ui.close_menu();
                            if let Some(l) = self.listing.clone() {
                                let tgt = Self::smart_extract_target(&l);
                                self.start_extract(l.archive_path, tgt, Vec::new(), true);
                            }
                        }
                        if ui.add_enabled(has_listing && !busy, egui::Button::new(tr("Extract To..."))).clicked() {
                            ui.close_menu();
                            if let Some(l) = self.listing.clone() {
                                if let Some(dir) = dialogs::pick_folder_dialog(tr("Select Extract Folder")) {
                                    self.start_extract(l.archive_path, ExtractTarget::Custom(dir), Vec::new(), true);
                                }
                            }
                        }
                        ui.separator();
                        if ui.add_enabled(self.can_preview(), egui::Button::new(tr("Preview File"))).clicked() {
                            ui.close_menu();
                            self.preview_selected(ctx);
                        }
                        if ui.add_enabled(has_listing && !busy, egui::Button::new(tr("Test Archive"))).clicked() {
                            ui.close_menu();
                            if let Some(l) = self.listing.clone() {
                                self.start_test(l.archive_path);
                            }
                        }
                    });
                    ui.menu_button(tr("Tools"), |ui| {
                        if ui.button(tr("Clear Current View")).clicked() {
                            ui.close_menu();
                            self.listing = None;
                            self.selected = None;
                            self.preview = None;
                            self.filter.clear();
                        }
                    });
                    ui.menu_button(tr("Options"), |ui| {
                        if ui.button(tr("Settings...")).clicked() {
                            ui.close_menu();
                            self.show_settings = true;
                        }
                        ui.separator();
                        if ui.selectable_label(self.theme == ThemeMode::Light, tr("Light Theme (Classic WinRAR)")).clicked() {
                            self.theme = ThemeMode::Light;
                            ui.close_menu();
                        }
                        if ui.selectable_label(self.theme == ThemeMode::Dark, tr("Dark Theme")).clicked() {
                            self.theme = ThemeMode::Dark;
                            ui.close_menu();
                        }
                    });
                    ui.menu_button(tr("Help"), |ui| {
                        if ui.button(tr("GitHub Repository")).clicked() {
                            ui.close_menu();
                            ctx.open_url(egui::OpenUrl::new_tab("https://github.com/Sujalx77/Rustyrar"));
                        }
                        ui.label(RichText::new(trf("RustyRAR v{0} by Sujalx7", &[&APP_VERSION])).small().weak());
                    });
                });
            });

        // 2. Classic WinRAR Big Icon Toolbar
        egui::TopBottomPanel::top("toolbar")
            .frame(
                Frame::none()
                    .fill(chrome_bg)
                    .stroke(Stroke::new(1.0_f32, border_col))
                    .inner_margin(Margin::symmetric(8.0, 4.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if Self::toolbar_btn(ui, tr("Add"), "➕", ACCENT, !busy) {
                        self.show_create = true;
                    }
                    if Self::toolbar_btn(ui, tr("Open"), "📂", Color32::from_rgb(234, 179, 8), !busy) {
                        if let Some(p) = dialogs::open_archive_dialog() {
                            self.open_archive(p);
                        }
                    }
                    ui.separator();
                    if Self::toolbar_btn(ui, tr("Extract To"), "📤", Color32::from_rgb(59, 130, 246), has_listing && !busy) {
                        if let Some(l) = self.listing.clone() {
                            if let Some(dir) = dialogs::pick_folder_dialog(tr("Select Extract Folder")) {
                                self.start_extract(l.archive_path, ExtractTarget::Custom(dir), Vec::new(), true);
                            }
                        }
                    }
                    if Self::toolbar_btn(ui, tr("Smart"), "⚡", Color32::from_rgb(34, 197, 94), has_listing && !busy) {
                        if let Some(l) = self.listing.clone() {
                            let tgt = Self::smart_extract_target(&l);
                            let mode_lbl = match tgt {
                                ExtractTarget::Here => tr("Here (single root item)"),
                                ExtractTarget::ToFolder => tr("New subfolder (multiple items)"),
                                ExtractTarget::Custom(_) => tr("Custom"),
                            };
                            self.toast = Some(trf("Smart Extract → {0}", &[&mode_lbl]));
                            self.start_extract(l.archive_path, tgt, Vec::new(), true);
                        }
                    }
                    if Self::toolbar_btn(ui, tr("Test"), "✔", Color32::from_rgb(16, 185, 129), has_listing && !busy) {
                        if let Some(l) = self.listing.clone() {
                            self.start_test(l.archive_path);
                        }
                    }
                    ui.separator();
                    if Self::toolbar_btn(ui, tr("View"), "👁", Color32::from_rgb(192, 132, 252), self.can_preview()) {
                        self.preview_selected(ctx);
                    }
                    if Self::toolbar_btn(ui, tr("Find"), "🔍", Color32::from_rgb(96, 165, 250), has_listing) {
                        // Focus stays on filter box in address bar
                        self.toast = Some(tr("Type in the Filter box on the right to search entries.").into());
                    }
                    if Self::toolbar_btn(ui, tr("Info"), "ℹ", Color32::from_rgb(56, 189, 248), true) {
                        self.show_settings = true;
                    }
                    #[cfg(not(windows))]
                    let set_lbl = tr("Settings");
                    #[cfg(windows)]
                    let set_lbl_owned = format!(
                        "{}{}",
                        tr("Settings"),
                        if self.update_available_dot { "*" } else { "" }
                    );
                    #[cfg(windows)]
                    let set_lbl = set_lbl_owned.as_str();
                    if Self::toolbar_btn(ui, set_lbl, "⚙", Color32::from_rgb(156, 163, 175), true) {
                        self.show_settings = true;
                    }
                });
            });

        // 3. Classic Address Bar Row
        egui::TopBottomPanel::top("addr_bar")
            .frame(
                Frame::none()
                    .fill(chrome_bg)
                    .stroke(Stroke::new(1.0_f32, border_col))
                    .inner_margin(Margin::symmetric(8.0, 4.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(tex) = &self.logo_tex {
                        ui.image((tex.id(), Vec2::splat(20.0)));
                    }
                    let mut path_txt = self
                        .listing
                        .as_ref()
                        .map(|l| l.archive_path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| tr("Drop an archive here or click Open...").to_owned());
                    let filter_w = 190.0;
                    let addr_w = (ui.available_width() - filter_w - 22.0).max(160.0);
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut path_txt).desired_width(addr_w),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .desired_width(filter_w)
                            .hint_text(tr("Filter entries...")),
                    );
                });
            });

        // 4. Classic Bottom Status Bar
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                Frame::none()
                    .fill(chrome_bg)
                    .stroke(Stroke::new(1.0_f32, border_col))
                    .inner_margin(Margin::symmetric(10.0, 4.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if busy {
                        let (pct, cur_file) = {
                            let s = self.shared.lock().unwrap();
                            (s.progress_pct, s.current_file.clone())
                        };
                        let frac = (pct / 100.0).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(220.0)
                                .fill(ACCENT)
                                .text(RichText::new(percent((frac * 100.0).floor().into(), 0)).color(Color32::WHITE)),
                        );
                        ui.label(cur_file);
                        if ui.button(tr("Cancel")).clicked() {
                            self.cancel.cancel();
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(60));
                    } else if let Some(err) = &self.last_error {
                        ui.label(RichText::new(err).color(Color32::from_rgb(248, 113, 113)).small());
                    } else if let Some(msg) = &self.toast {
                        ui.label(RichText::new(msg).color(Color32::from_rgb(34, 197, 94)).small());
                    } else if let Some(l) = &self.listing {
                        ui.label(
                            RichText::new(trf(
                                "Total {0} folders and {1} files  •  {2} unpacked ({3} packed, {4})",
                                &[
                                    &l.folder_count,
                                    &l.entry_count,
                                    &fmt_bytes(l.total_uncompressed),
                                    &fmt_bytes(l.archive_size),
                                    &l.format_label,
                                ],
                            ))
                            .small(),
                        );
                    } else {
                        ui.label(
                            RichText::new(trf(
                                "RustyRAR v{0}  •  ZIP / RAR / 7Z / TAR / ZST  •  Zero WebView2",
                                &[&APP_VERSION],
                            ))
                                .small()
                                .weak(),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(tr("Made by Sujal🌸")).small().weak());
                    });
                });
            });

        // Handle drag-and-drop archive opening
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first) = dropped.first() {
            self.open_archive(first.clone());
        }

        // 5. Classic Tight File List Table
        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(listing) = self.listing.clone() {
                let filter_lower = self.filter.trim().to_lowercase();
                let entries: Vec<&ArchiveEntry> = listing
                    .entries
                    .iter()
                    .filter(|e| {
                        filter_lower.is_empty() || e.path.to_lowercase().contains(&filter_lower)
                    })
                    .collect();

                ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                    egui::Grid::new("entries_grid")
                        .num_columns(7)
                        .striped(true)
                        .spacing([18.0, 3.0])
                        .min_col_width(68.0)
                        .show(ui, |ui| {
                            ui.strong(tr("Name"));
                            ui.strong(tr("Size"));
                            ui.strong(tr("Type"));
                            ui.strong(tr("Packed"));
                            ui.strong(tr("Ratio"));
                            ui.strong(tr("Modified"));
                            ui.strong(tr("Method"));
                            ui.end_row();

                            for e in entries.iter().take(3000) {
                                let icon = if e.is_dir { "📁 " } else { "📄 " };
                                let lock = if e.encrypted { " 🔒" } else { "" };
                                let is_selected = self.selected.as_deref() == Some(e.path.as_str());
                                let mut name = RichText::new(format!("{icon}{}{lock}", e.path));
                                if is_selected {
                                    name = name.color(ui.visuals().strong_text_color());
                                }
                                let row = ui.selectable_label(is_selected, name);
                                if row.clicked() {
                                    self.selected = Some(e.path.clone());
                                }
                                if row.double_clicked() {
                                    self.preview_selected(ctx);
                                }
                                ui.label(if e.is_dir {
                                    "".into()
                                } else {
                                    fmt_bytes(e.size)
                                });
                                let ext_type = if e.is_dir {
                                    tr("File folder").to_owned()
                                } else {
                                    e.name
                                        .rsplit_once('.')
                                        .map(|(_, ext)| trf("{0} File", &[&ext.to_ascii_uppercase()]))
                                        .unwrap_or_else(|| tr("File").to_owned())
                                };
                                ui.label(ext_type);
                                ui.label(
                                    e.compressed_size
                                        .map(fmt_bytes)
                                        .unwrap_or_else(|| "".into()),
                                );
                                ui.label(
                                    e.ratio
                                        .map(|r| percent(r, 1))
                                        .unwrap_or_else(|| "".into()),
                                );
                                ui.label(
                                    e.modified
                                        .as_deref()
                                        .map(|m| m.chars().take(16).collect::<String>().replace('T', " "))
                                        .unwrap_or_else(|| "".into()),
                                );
                                ui.label(e.method.as_deref().unwrap_or(""));
                                ui.end_row();
                            }
                        });
                });
            } else {
                ui.vertical_centered(|ui| {
                    ui.add_space(120.0);
                    if let Some(tex) = &self.logo_tex {
                        ui.image((tex.id(), Vec2::splat(96.0)));
                    }
                    ui.add_space(14.0);
                    ui.heading(RichText::new(tr("Drop an archive here to open")).size(22.0).strong());
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(tr("Supports ZIP, RAR (extract), 7Z, TAR, TAR.GZ, TAR.ZST, GZ, and ZST"))
                            .weak(),
                    );
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.add_space(ui.available_width() / 2.0 - 115.0);
                        if ui.button(tr("Open Archive")).clicked() {
                            if let Some(p) = dialogs::open_archive_dialog() {
                                self.open_archive(p);
                            }
                        }
                        if ui.button(tr("Create Archive")).clicked() {
                            self.show_create = true;
                        }
                    });
                });
            }
        });

        if let Some(window) = &mut self.preview {
            if !window.show(ctx) {
                self.preview = None;
            }
        }

        // Create Archive modal
        if self.show_create {
            let mut open = self.show_create;
            egui::Window::new(tr("Create Archive"))
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(480.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button(tr("Add Files")).clicked() {
                            self.create_inputs.extend(dialogs::pick_files_dialog());
                        }
                        if ui.button(tr("Add Folder")).clicked() {
                            if let Some(d) = dialogs::pick_folder_dialog(tr("Select Folder to Compress")) {
                                self.create_inputs.push(d);
                            }
                        }
                        if ui.button(tr("Clear")).clicked() {
                            self.create_inputs.clear();
                        }
                    });
                    ui.add_space(6.0);
                    Frame::none()
                        .rounding(Rounding::same(6.0))
                        .stroke(Stroke::new(1.0_f32, Color32::from_gray(70)))
                        .inner_margin(Margin::same(8.0))
                        .show(ui, |ui| {
                            if self.create_inputs.is_empty() {
                                ui.label(RichText::new(tr("No files or folders selected.")).weak());
                            } else {
                                ScrollArea::vertical().max_height(130.0).show(ui, |ui| {
                                    for p in &self.create_inputs {
                                        ui.label(p.to_string_lossy());
                                    }
                                });
                            }
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(tr("Format:"));
                        for fmt in [
                            ArchiveFormat::Zip,
                            ArchiveFormat::SevenZ,
                            ArchiveFormat::Rar,
                            ArchiveFormat::TarGz,
                            ArchiveFormat::Tar,
                            ArchiveFormat::Zst,
                        ] {
                            ui.selectable_value(&mut self.create_format, fmt, fmt.label());
                        }
                    });
                    let rar_ready = !self.rar_exe_path.trim().is_empty()
                        && std::path::Path::new(self.rar_exe_path.trim()).is_file();
                    if self.create_format == ArchiveFormat::Rar {
                        if rar_ready {
                            ui.label(
                                RichText::new(trf("Using external Rar.exe: {0}", &[&self.rar_exe_path.trim()]))
                                    .small()
                                    .color(Color32::from_rgb(89, 195, 123)),
                            );
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(tr("Creating .rar requires WinRAR's external Rar.exe."))
                                        .small()
                                        .color(Color32::from_rgb(245, 158, 11)),
                                );
                                if ui.small_button(tr("Configure in Settings")).clicked() {
                                    self.show_settings = true;
                                }
                            });
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label(tr("Compression:"));
                        ui.selectable_value(&mut self.create_level, CompressionLevel::Store, tr("Store"));
                        ui.selectable_value(&mut self.create_level, CompressionLevel::Fast, tr("Fast"));
                        ui.selectable_value(&mut self.create_level, CompressionLevel::Normal, tr("Normal"));
                        ui.selectable_value(&mut self.create_level, CompressionLevel::Maximum, tr("Max"));
                    });
                    if self.create_format.supports_encryption() || self.create_format == ArchiveFormat::Rar {
                        ui.horizontal(|ui| {
                            ui.label(tr("Password (optional):"));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.create_password)
                                    .password(true)
                                    .desired_width(220.0),
                            );
                        });
                    }
                    ui.add_space(12.0);
                    let can_go = !self.create_inputs.is_empty()
                        && !busy
                        && (self.create_format != ArchiveFormat::Rar || rar_ready);
                    if ui
                        .add_enabled(
                            can_go,
                            egui::Button::new(RichText::new(tr("Create Archive")).color(Color32::WHITE))
                                .fill(ACCENT),
                        )
                        .clicked()
                    {
                        let ext = self.create_format.extension();
                        let stem = self
                            .create_inputs
                            .first()
                            .and_then(|p| p.file_stem())
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| tr("archive").into());
                        let default_name = format!("{stem}.{ext}");
                        if let Some(out) = dialogs::save_archive_dialog(&default_name, ext) {
                            let pw = (!self.create_password.is_empty())
                                .then(|| self.create_password.clone());
                            let inputs = self.create_inputs.clone();
                            self.start_create_direct(inputs, out, self.create_format, self.create_level, pw);
                        }
                    }
                });
            self.show_create = open;
        }

        // Settings modal
        if self.show_settings {
            let mut open = self.show_settings;
            egui::Window::new(tr("Settings"))
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(440.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(tr("Language:"));
                        let mut lang = i18n::current();
                        for l in Lang::ALL {
                            ui.selectable_value(&mut lang, l, l.native_name());
                        }
                        if lang != i18n::current() {
                            self.change_language(lang);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(tr("Color theme:"));
                        ui.selectable_value(&mut self.theme, ThemeMode::Dark, tr("Dark"));
                        ui.selectable_value(&mut self.theme, ThemeMode::Light, tr("Light"));
                    });
                    ui.add_space(8.0);
                    ui.separator();
                    ui.strong(tr("External RAR Encoder (optional, Total Commander style)"));
                    ui.label(
                        RichText::new(tr("Point to WinRAR's Rar.exe to enable creating .rar archives without bundling proprietary code."))
                            .small()
                            .weak(),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.rar_exe_path)
                                    .desired_width(260.0)
                                    .hint_text(r"C:\Program Files\WinRAR\Rar.exe"),
                            )
                            .changed()
                        {
                            Self::save_rar_exe_path(&self.rar_exe_path);
                        }
                        if ui.button(tr("Browse...")).clicked() {
                            if let Some(p) = dialogs::pick_rar_exe_dialog() {
                                self.rar_exe_path = p.to_string_lossy().into_owned();
                                Self::save_rar_exe_path(&self.rar_exe_path);
                            }
                        }
                        if ui.button(tr("Auto-detect")).clicked() {
                            if let Some(p) = Self::detect_rar_exe() {
                                self.rar_exe_path = p.to_string_lossy().into_owned();
                                Self::save_rar_exe_path(&self.rar_exe_path);
                                self.toast = Some(trf("Found Rar.exe: {0}", &[&self.rar_exe_path]));
                            } else {
                                self.last_error = Some(tr("Rar.exe not found in default WinRAR paths or PATH.").to_owned());
                            }
                        }
                    });
                    let rar_ok = !self.rar_exe_path.trim().is_empty()
                        && std::path::Path::new(self.rar_exe_path.trim()).is_file();
                    ui.label(
                        RichText::new(if rar_ok {
                            tr("Status: Rar.exe found — creating .rar archives is enabled.")
                        } else {
                            tr("Status: Not configured (extracting .rar still works built-in).")
                        })
                        .small()
                        .color(if rar_ok {
                            Color32::from_rgb(89, 195, 123)
                        } else {
                            Color32::GRAY
                        }),
                    );
                    ui.separator();
                    #[cfg(windows)]
                    {
                        let mut enabled = self.ctx_menu_enabled;
                        if ui
                            .checkbox(&mut enabled, tr("Windows Explorer right-click menu (HKCU, no admin)"))
                            .changed()
                        {
                            match context_menu::set_enabled(enabled) {
                                Ok(st) => self.ctx_menu_enabled = st.enabled,
                                Err(e) => self.last_error = Some(e),
                            }
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.strong(tr("Updates"));
                            ui.label(RichText::new(trf("Current: v{0}", &[&APP_VERSION])).weak());
                            if ui
                                .add_enabled(!self.update_checking, egui::Button::new(tr("Check now")))
                                .clicked()
                            {
                                self.trigger_update_check(ctx.clone());
                            }
                        });
                        if self.update_checking {
                            ui.label(RichText::new(tr("Checking GitHub Releases...")).weak());
                        } else if let Some(err) = &self.update_error {
                            ui.label(RichText::new(err).color(Color32::from_rgb(248, 113, 113)).small());
                        } else if let Some(info) = self.update_info.clone() {
                            if info.update_available {
                                ui.label(
                                    RichText::new(trf("New version v{0} available!", &[&info.latest_version]))
                                        .color(ACCENT)
                                        .strong(),
                                );
                                if let (Some(url), Some(name)) = (info.installer_url, info.installer_name) {
                                    if ui.button(tr("Download & Install Update")).clicked() {
                                        if let Err(e) = updater::download_and_launch_installer(&url, &name) {
                                            self.update_error = Some(e);
                                        } else {
                                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                        }
                                    }
                                }
                            } else {
                                ui.label(
                                    RichText::new(tr("You are on the latest version."))
                                        .color(Color32::from_rgb(89, 195, 123)),
                                );
                            }
                        }
                        ui.separator();
                    }
                    ui.horizontal(|ui| {
                        ui.label(tr("About RustyRAR by Sujalx7 —"));
                        ui.hyperlink_to("github.com/Sujalx77/Rustyrar", GITHUB_URL);
                    });
                });
            self.show_settings = open;
        }
    }
}

impl eframe::App for RustyRarApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_theme(ctx);
        self.poll_shared();
        match self.mode {
            LaunchMode::QuickExtract { .. } | LaunchMode::QuickCreate { .. } => {
                self.draw_quick_mode(ctx);
            }
            LaunchMode::Normal(_) => {
                self.draw_main_ui(ctx);
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    i18n::init();
    let mode = parse_launch_mode();
    let is_quick = matches!(
        mode,
        LaunchMode::QuickExtract { .. } | LaunchMode::QuickCreate { .. }
    );
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_app_id("dev.rustyrar.app")
        .with_inner_size(if is_quick {
            [460.0, 175.0]
        } else {
            [1040.0, 680.0]
        })
        .with_min_inner_size(if is_quick {
            [400.0, 150.0]
        } else {
            [720.0, 460.0]
        });
    if let Some(icon) = load_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(move |cc| Ok(Box::new(RustyRarApp::new(cc, mode)))),
    )
}
