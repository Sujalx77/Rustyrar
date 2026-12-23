//! In-app preview window for a single archive entry.

use crate::fmt_bytes;
use crate::i18n::{core_error, tr, trf};
use base64::Engine;
use eframe::egui::{self, Color32, RichText, ScrollArea, Vec2};
use rustyrar_core::{preview_entry, PreviewContent};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;

/// Larger images are scaled down so they always fit into one GPU texture.
const MAX_TEXTURE_SIDE: u32 = 2048;

enum Loaded {
    Text { text: String, truncated: bool, size: u64 },
    Image { pixels: egui::ColorImage, width: u32, height: u32, size: u64 },
    Binary { hex: String, size: u64 },
}

enum State {
    Loading(Receiver<Result<Loaded, String>>),
    Text { text: String, truncated: bool, size: u64 },
    Image { texture: egui::TextureHandle, width: u32, height: u32, size: u64 },
    Binary { hex: String, size: u64 },
    Failed(String),
}

pub struct PreviewWindow {
    entry: String,
    state: State,
}

impl PreviewWindow {
    /// Read the entry on a worker thread, because solid archives can take a while.
    pub fn open(ctx: &egui::Context, archive: PathBuf, entry: String, password: Option<String>) -> Self {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let path = entry.clone();
        thread::spawn(move || {
            let result = preview_entry(&archive, &path, password.as_deref())
                .map_err(|e| core_error(&e))
                .and_then(decode);
            // The window may already be closed; there is nobody left to tell then.
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Self { entry, state: State::Loading(rx) }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let State::Loading(rx) = &self.state else {
            return;
        };
        self.state = match rx.try_recv() {
            Ok(Ok(Loaded::Text { text, truncated, size })) => State::Text { text, truncated, size },
            Ok(Ok(Loaded::Binary { hex, size })) => State::Binary { hex, size },
            Ok(Ok(Loaded::Image { pixels, width, height, size })) => State::Image {
                texture: ctx.load_texture("preview", pixels, egui::TextureOptions::LINEAR),
                width,
                height,
                size,
            },
            Ok(Err(e)) => State::Failed(e),
            Err(TryRecvError::Disconnected) => State::Failed(tr("Preview failed.").to_owned()),
            Err(TryRecvError::Empty) => return,
        };
    }

    /// Draw the window. Returns `false` once the user closed it.
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        self.poll(ctx);
        let mut open = true;
        let name = self.entry.rsplit('/').next().unwrap_or(&self.entry);
        let screen = ctx.screen_rect().size();
        egui::Window::new(trf("Preview: {0}", &[&name]))
            .id(egui::Id::new("preview_window"))
            .open(&mut open)
            .collapsible(false)
            .default_size([(screen.x * 0.7).min(820.0), (screen.y * 0.65).min(560.0)])
            .default_pos([screen.x * 0.14, 130.0])
            .show(ctx, |ui| match &self.state {
                State::Loading(_) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Loading preview..."));
                    });
                }
                State::Failed(e) => {
                    ui.label(RichText::new(e).color(Color32::from_rgb(248, 113, 113)));
                }
                State::Text { text, truncated, size } => {
                    let note = if *truncated {
                        trf("{0}  •  only the beginning is shown", &[&fmt_bytes(*size)])
                    } else {
                        fmt_bytes(*size)
                    };
                    ui.label(RichText::new(note).small().weak());
                    text_view(ui, text);
                }
                State::Binary { hex, size } => {
                    ui.label(RichText::new(fmt_bytes(*size)).small().weak());
                    ui.label(tr("This file cannot be shown as text or an image. Its first bytes are listed below."));
                    text_view(ui, hex);
                }
                State::Image { texture, width, height, size } => {
                    ui.label(RichText::new(format!("{width} × {height}  •  {}", fmt_bytes(*size))).small().weak());
                    let room = ui.available_size().max(Vec2::splat(64.0));
                    let full = texture.size_vec2();
                    let scale = (room.x / full.x).min(room.y / full.y).min(1.0);
                    ui.allocate_ui(room, |ui| {
                        ui.centered_and_justified(|ui| ui.image((texture.id(), full * scale)));
                    });
                }
            });
        open && !ctx.input(|i| i.key_pressed(egui::Key::Escape))
    }
}

/// Read-only text that can still be selected and copied.
fn text_view(ui: &mut egui::Ui, text: &str) {
    ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
        let mut shown = text;
        ui.add(
            egui::TextEdit::multiline(&mut shown)
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY),
        );
    });
}

fn decode(content: PreviewContent) -> Result<Loaded, String> {
    match content {
        PreviewContent::Text { text, truncated, total_size, .. } => {
            Ok(Loaded::Text { text, truncated, size: total_size })
        }
        PreviewContent::Binary { size, hex_head, .. } => Ok(Loaded::Binary { hex: hex_head, size }),
        PreviewContent::Image { mime, base64_data, size } => {
            let unsupported = || tr("This image format cannot be previewed.").to_owned();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(base64_data)
                .map_err(|_| unsupported())?;
            if mime == "image/svg+xml" {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                return Ok(Loaded::Text { text, truncated: false, size });
            }
            let img = image::load_from_memory(&bytes).map_err(|_| unsupported())?;
            let (width, height) = (img.width(), img.height());
            let img = if width.max(height) > MAX_TEXTURE_SIDE {
                img.thumbnail(MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE)
            } else {
                img
            };
            let rgba = img.to_rgba8();
            let dims = [rgba.width() as usize, rgba.height() as usize];
            let pixels = egui::ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw());
            Ok(Loaded::Image { pixels, width, height, size })
        }
    }
}
