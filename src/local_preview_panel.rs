//! Read-only source-bound previews, with one worker and one current inspector page.
use crate::preview_navigation::{match_background, ImageZoom, SourceMatches};
use crate::preview_syntax::{
    format_byte_size, parse_markdown_blocks, tokenize_single_line, Language, MdBlock,
};
use companion_host::{CancelKeyAction, CancelKeyLease};
use jterm_core::link::SourceLocation;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct ReadTarget {
    path: PathBuf,
    location: ReadLocation,
    remote: Option<RemoteRead>,
}

#[derive(Clone)]
enum ReadLocation {
    None,
    Exact(SourceLocation),
    Fallback(PathBuf, SourceLocation),
}

#[derive(Clone)]
struct RemoteRead {
    host: jterm_core::jsh_remote::RemoteHostConfig,
    label: String,
    #[cfg_attr(not(test), allow(dead_code, reason = "Native Files intent validation"))]
    context: crate::sidebar::FilesIntentContext,
}

impl ReadTarget {
    fn exact(path: PathBuf) -> Self {
        Self {
            path,
            location: ReadLocation::None,
            remote: None,
        }
    }

    fn reference(
        target: &str,
        cwd: &Path,
        explicit: Option<SourceLocation>,
    ) -> Result<Self, String> {
        let candidate = crate::local_reference::parse_candidate(target)
            .ok_or_else(|| "Unsupported local file reference".to_string())?;
        if !cwd.is_absolute() {
            return Err("Local working directory must be absolute".into());
        }
        let join = |text: &str| -> Result<PathBuf, String> {
            if let Some(rest) = text.strip_prefix("~/") {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or_else(|| "Local home directory unavailable".to_string())?;
                Ok(home.join(rest))
            } else {
                Ok(cwd.join(text))
            }
        };
        let path = join(&candidate.exact_path)?;
        let location = match (explicit, candidate.source_location) {
            (Some(location), _) => ReadLocation::Exact(location),
            (None, Some(location)) => ReadLocation::Fallback(
                join(&location.path)?,
                SourceLocation {
                    line: location.line.get() as usize,
                    column: location.column.map(|column| column.get() as usize),
                },
            ),
            (None, None) => ReadLocation::None,
        };
        Ok(Self {
            path,
            location,
            remote: None,
        })
    }

    fn resolve(self) -> Result<(PathBuf, Option<SourceLocation>), String> {
        if self.remote.is_some() {
            return Ok((self.path, None));
        }
        match (std::fs::symlink_metadata(&self.path), self.location) {
            (Ok(_), ReadLocation::Exact(location)) => Ok((self.path, Some(location))),
            (Ok(_), _) => Ok((self.path, None)),
            (Err(error), ReadLocation::Fallback(path, location))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok((path, Some(location)))
            }
            (Err(error), _) if error.kind() == std::io::ErrorKind::NotFound => {
                Err("Local file not found".into())
            }
            (Err(error), _) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                Err("Permission denied reading the local file".into())
            }
            (Err(_), _) => Err("Cannot inspect local file".into()),
        }
    }
}

struct LoadedPreview {
    path: PathBuf,
    location: Option<SourceLocation>,
    content: crate::local_preview::PreviewContent,
    remote: Option<RemoteRead>,
}

struct PreviewText {
    source: String,
    starts: Vec<usize>,
}

impl PreviewText {
    fn new(source: String) -> Self {
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        Self { source, starts }
    }

    fn line(&self, index: usize) -> &str {
        let start = self.starts[index];
        let end = self
            .starts
            .get(index + 1)
            .copied()
            .unwrap_or(self.source.len());
        self.source[start..end].trim_end_matches(['\r', '\n'])
    }
}

#[derive(PartialEq)]
struct WrappedSourceStyle {
    width: f32,
    font: egui::FontId,
    row_spacing: f32,
    pixels_per_point: f32,
}

struct WrappedSourceRows {
    style: WrappedSourceStyle,
    /// Start of each logical line followed by the end of the final row.
    offsets: Vec<f32>,
}

impl WrappedSourceRows {
    fn measure(
        ui: &egui::Ui,
        text: &PreviewText,
        digits: usize,
        style: WrappedSourceStyle,
    ) -> Self {
        let offsets = ui.fonts_mut(|fonts| {
            let gutter = fonts
                .layout_no_wrap(
                    source_gutter(0, digits),
                    style.font.clone(),
                    egui::Color32::WHITE,
                )
                .size();
            let ascii_width = (b' '..=b'~')
                .map(|byte| fonts.glyph_width(&style.font, char::from(byte)))
                .fold(0.0_f32, f32::max);
            let mut offsets = Vec::with_capacity(text.starts.len() + 1);
            offsets.push(0.0);
            let mut offset = 0.0;
            for index in 0..text.starts.len() {
                let line = text.line(index);
                // Most source lines fit without shaping. Measure longer rows
                // and font fallback using the same wrap width as their labels.
                let fits_ascii = gutter.x + line.len() as f32 * ascii_width + 2.0 <= style.width
                    && line.bytes().all(|byte| (b' '..=b'~').contains(&byte));
                let height = if fits_ascii {
                    gutter.y
                } else {
                    fonts
                        .layout_job(wrapped_source_job(line, index + 1, digits, &style))
                        .size()
                        .y
                };
                offset += height + style.row_spacing;
                offsets.push(offset);
            }
            offsets
        });
        Self { style, offsets }
    }

    fn visible(&self, viewport: egui::Rect) -> std::ops::Range<usize> {
        let count = self.offsets.len() - 1;
        let start = self
            .offsets
            .partition_point(|&offset| offset <= viewport.min.y)
            .saturating_sub(1)
            .min(count - 1);
        let end = self
            .offsets
            .partition_point(|&offset| offset < viewport.max.y)
            .clamp(start + 1, count);
        start..end
    }
}

fn source_gutter(line: usize, digits: usize) -> String {
    format!("{line:>digits$} │ ")
}

fn wrapped_source_job(
    line: &str,
    row: usize,
    digits: usize,
    style: &WrappedSourceStyle,
) -> egui::text::LayoutJob {
    let mut text = source_gutter(row, digits);
    text.push_str(line);
    egui::text::LayoutJob::simple(text, style.font.clone(), egui::Color32::WHITE, style.width)
}

type PreviewResult = Result<LoadedPreview, String>;

#[derive(Clone, Copy)]
enum PreviewShortcut {
    Find,
    GoToLine,
    Reload,
    Step { previous: bool },
}

pub struct LocalPreviewPanel {
    session_id: String,
    path: PathBuf,
    visible: bool,
    owns_escape: bool,
    #[allow(dead_code, reason = "Native preview Escape routing state")]
    escape_key: CancelKeyLease,
    pending_shortcut: Option<(u64, PreviewShortcut)>,
    pending: Option<(u64, Receiver<PreviewResult>)>,
    text: Option<PreviewText>,
    wrapped_source_rows: Option<WrappedSourceRows>,
    texture: Option<egui::TextureHandle>,
    texture_nearest: Option<egui::TextureHandle>,
    error: Option<String>,
    candidate: Option<ReadTarget>,
    last_request: Option<ReadTarget>,
    location: Option<SourceLocation>,
    seek_pending: bool,
    line_input: String,
    selected_line: Option<usize>,
    line_error: Option<String>,
    find_open: bool,
    find_query: String,
    ignore_case: bool,
    matches: SourceMatches,
    zoom: ImageZoom,
    wrap_enabled: bool,
    markdown_rendered: bool,
    checkerboard: bool,
    copied_feedback: Option<(&'static str, Instant)>,
    content_revision: u64,
}

impl Default for LocalPreviewPanel {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            path: PathBuf::new(),
            visible: false,
            owns_escape: false,
            escape_key: CancelKeyLease::default(),
            pending_shortcut: None,
            pending: None,
            text: None,
            wrapped_source_rows: None,
            texture: None,
            texture_nearest: None,
            error: None,
            candidate: None,
            last_request: None,
            location: None,
            seek_pending: false,
            line_input: String::new(),
            selected_line: None,
            line_error: None,
            find_open: false,
            find_query: String::new(),
            ignore_case: false,
            matches: SourceMatches::default(),
            zoom: ImageZoom::Fit,
            wrap_enabled: false,
            markdown_rendered: false,
            checkerboard: true,
            copied_feedback: None,
            content_revision: 0,
        }
    }
}

impl LocalPreviewPanel {
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Public library local preview entry point")
    )]
    pub fn open(&mut self, session_id: String, target: String, cwd: PathBuf) -> Result<(), String> {
        self.open_reference(session_id, &target, &cwd, None)
    }

    pub(crate) fn open_reference(
        &mut self,
        session_id: String,
        target: &str,
        cwd: &Path,
        location: Option<SourceLocation>,
    ) -> Result<(), String> {
        let target = ReadTarget::reference(target, cwd, location)?;
        self.present(session_id, &target.path);
        self.candidate = Some(target);
        Ok(())
    }

    pub fn open_tree_file(&mut self, session_id: String, path: PathBuf) {
        if !path.is_absolute() {
            return;
        }
        self.present(session_id, &path);
        self.last_request = Some(ReadTarget::exact(path));
        self.start_read();
    }

    #[allow(dead_code, reason = "Native sidebar opens remote preview requests")]
    pub(crate) fn open_remote_tree_file(
        &mut self,
        session_id: String,
        path: PathBuf,
        host: jterm_core::jsh_remote::RemoteHostConfig,
        label: String,
        context: crate::sidebar::FilesIntentContext,
    ) {
        if !path.is_absolute() {
            return;
        }
        self.present(session_id, &path);
        self.last_request = Some(ReadTarget {
            path,
            location: ReadLocation::None,
            remote: Some(RemoteRead {
                host,
                label,
                context,
            }),
        });
        self.start_read();
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native sidebar validates the preview owner")
    )]
    pub(crate) fn validate_files_source(&mut self, sidebar: &crate::sidebar::Sidebar) {
        let stale = self
            .last_request
            .as_ref()
            .and_then(|target| target.remote.as_ref())
            .is_some_and(|remote| !sidebar.files_intent_is_current(&remote.context));
        if stale {
            self.close();
        }
    }

    fn present(&mut self, session_id: String, path: &Path) {
        self.close();
        self.session_id = session_id;
        self.path = path.to_path_buf();
        self.visible = true;
        self.owns_escape = true;
    }

    fn start_read(&mut self) {
        if self.pending.is_some() {
            self.error = Some("Another preview is still reading. Try again shortly.".into());
            return;
        }
        let Some(target) = self
            .candidate
            .as_ref()
            .or(self.last_request.as_ref())
            .cloned()
        else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let worker_target = target.clone();
        if std::thread::Builder::new()
            .name("local-file-preview".into())
            .spawn(move || {
                let result = if let Some(remote) = worker_target.remote.clone() {
                    let path = worker_target.path;
                    crate::remote_fs::read_preview(
                        &remote.host,
                        &path,
                        crate::local_preview::MAX_IMAGE_BYTES,
                    )
                    .map_err(|error| error.to_string())
                    .and_then(crate::local_preview::decode_bytes)
                    .map(|content| LoadedPreview {
                        path,
                        location: None,
                        content,
                        remote: Some(remote),
                    })
                } else {
                    worker_target.resolve().and_then(|(path, location)| {
                        crate::local_preview::load(&path).map(|content| LoadedPreview {
                            path,
                            location,
                            content,
                            remote: None,
                        })
                    })
                };
                let _ = tx.send(result);
            })
            .is_err()
        {
            self.error = Some("Could not start the preview reader".into());
            return;
        }
        self.candidate = None;
        self.last_request = Some(target);
        self.pending = Some((self.content_revision, rx));
        self.error = None;
    }

    pub fn is_visible_for(&self, session_id: &str) -> bool {
        self.visible && self.session_id == session_id
    }

    #[allow(dead_code, reason = "Native preview Escape ownership hook")]
    pub(crate) fn set_escape_owner(&mut self, owns_escape: bool) {
        self.owns_escape = owns_escape;
    }

    #[allow(dead_code, reason = "Native preview Escape routing hook")]
    pub(crate) fn route_escape(
        &mut self,
        event: &egui::Event,
        available: bool,
        focused: bool,
    ) -> CancelKeyAction {
        match event {
            egui::Event::WindowFocused(false) => self.escape_key.focus_lost(),
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: true,
                repeat,
                modifiers,
                ..
            } => {
                return self.escape_key.press(
                    available && self.owns_escape && focused && modifiers.is_none(),
                    *repeat,
                );
            }
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: false,
                ..
            } if self.escape_key.release(focused) => return CancelKeyAction::Suppress,
            egui::Event::Key { pressed: true, .. }
            | egui::Event::PointerButton { pressed: true, .. } => self.escape_key.other_input(),
            _ => {}
        }
        CancelKeyAction::Pass
    }

    #[allow(
        dead_code,
        reason = "Native application routes preview shortcuts before PTY input"
    )]
    pub(crate) fn route_shortcut(&mut self, event: &egui::Event, frame: u64) -> bool {
        let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            ..
        } = event
        else {
            return false;
        };
        if self.reading_current_content() {
            return false;
        }
        let text = self.text.is_some();
        let command = (modifiers.ctrl || modifiers.command) && !modifiers.alt && !modifiers.shift;
        let shortcut = match key {
            egui::Key::F if command && text => PreviewShortcut::Find,
            egui::Key::G if command && text => PreviewShortcut::GoToLine,
            egui::Key::R if command && (text || self.texture.is_some()) => PreviewShortcut::Reload,
            egui::Key::F3 if self.find_open && (modifiers.is_none() || modifiers.shift_only()) => {
                PreviewShortcut::Step {
                    previous: modifiers.shift,
                }
            }
            _ => return false,
        };
        if self
            .pending_shortcut
            .is_none_or(|(pending, _)| pending != frame)
        {
            self.pending_shortcut = Some((frame, shortcut));
        }
        true
    }

    fn reading_current_content(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(revision, _)| *revision == self.content_revision)
    }

    pub fn close(&mut self) {
        // Keep the receiver until completion so a blocked read still holds the worker slot.
        self.content_revision = self.content_revision.wrapping_add(1);
        self.visible = false;
        self.owns_escape = false;
        self.pending_shortcut = None;
        self.path.clear();
        self.candidate = None;
        self.last_request = None;
        self.text = None;
        self.wrapped_source_rows = None;
        self.texture = None;
        self.texture_nearest = None;
        self.error = None;
        self.location = None;
        self.seek_pending = false;
        self.line_input.clear();
        self.selected_line = None;
        self.line_error = None;
        self.find_open = false;
        self.find_query.clear();
        self.ignore_case = false;
        self.matches = SourceMatches::default();
        self.zoom = ImageZoom::Fit;
        self.markdown_rendered = false;
        self.copied_feedback = None;
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some((revision, receiver)) = &self.pending else {
            return;
        };
        let revision = *revision;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err("Preview reader stopped".into()),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
        };
        self.pending = None;
        if !self.visible || revision != self.content_revision {
            return;
        }
        match result {
            Ok(loaded) => {
                self.path = loaded.path;
                self.last_request = Some(ReadTarget {
                    path: self.path.clone(),
                    location: ReadLocation::None,
                    remote: loaded.remote,
                });
                if let Some(location) = loaded.location {
                    self.selected_line = Some(location.line);
                    self.location = Some(location);
                }
                match loaded.content {
                    crate::local_preview::PreviewContent::Text(text) => {
                        if self.text.is_none() {
                            if let Some(line) = self.selected_line {
                                self.line_input = line.to_string();
                                self.seek_pending = true;
                            }
                        }
                        self.texture = None;
                        self.texture_nearest = None;
                        self.matches
                            .update(&text, &self.find_query, !self.ignore_case);
                        if self
                            .text
                            .as_ref()
                            .is_none_or(|previous| previous.source != text)
                        {
                            self.text = Some(PreviewText::new(text));
                            self.wrapped_source_rows = None;
                        }
                    }
                    crate::local_preview::PreviewContent::Image(image) => {
                        self.text = None;
                        self.wrapped_source_rows = None;
                        self.markdown_rendered = false;
                        self.matches = SourceMatches::default();
                        let nearest = ctx.load_texture(
                            "local-file-preview-nearest",
                            image.clone(),
                            egui::TextureOptions::NEAREST,
                        );
                        self.texture = Some(ctx.load_texture(
                            "local-file-preview",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                        self.texture_nearest = Some(nearest);
                    }
                }
            }
            Err(error) => {
                self.error = Some(if self.text.is_some() || self.texture.is_some() {
                    format!("Reload failed. Showing the last preview.\n{error}")
                } else {
                    error
                });
            }
        }
    }

    fn is_copied_active(&mut self, key: &'static str) -> bool {
        if let Some((active, at)) = self.copied_feedback {
            if at.elapsed() < Duration::from_millis(1200) {
                return active == key;
            }
            self.copied_feedback = None;
        }
        false
    }

    fn mark_copied(&mut self, ctx: &egui::Context, key: &'static str) {
        self.copied_feedback = Some((key, Instant::now()));
        ctx.request_repaint_after(Duration::from_millis(1250));
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let remote = self
            .last_request
            .as_ref()
            .and_then(|target| target.remote.as_ref())
            .cloned();
        let path = display_path(&self.path);
        let filename = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if remote.is_some() {
                    "Remote file preview".into()
                } else {
                    "Local file preview".into()
                }
            });

        // Header row: filename + source pill + right-aligned Close button.
        let close = ui
            .horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&filename)
                            .strong()
                            .size(12.5)
                            .color(egui::Color32::from_rgb(236, 242, 252)),
                    )
                    .truncate(),
                )
                .on_hover_text(&path);
                let pill_text = remote
                    .as_ref()
                    .map(|r| {
                        format!(
                            "Remote · {}",
                            crate::review_text::visible_bounded(&r.label, 18)
                        )
                    })
                    .unwrap_or_else(|| "Local".into());
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(28, 45, 74))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(56, 84, 130)))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(6, 1))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(pill_text)
                                .size(9.5)
                                .color(egui::Color32::from_rgb(168, 198, 255)),
                        );
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let close = ui.button("Close").on_hover_text("Close preview (Esc)");
                    crate::ui::remember_inspector_control(ui, &close);
                    close.clicked()
                })
                .inner
            })
            .inner;
        if close {
            self.close();
            return true;
        }
        if self.candidate.is_none() {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&path)
                        .monospace()
                        .size(9.5)
                        .color(egui::Color32::from_rgb(142, 160, 188)),
                )
                .truncate(),
            )
            .on_hover_text(&path);
        }

        let lang = Language::detect(&self.path);
        let ready_text = self.text.is_some();
        let ready_image = self.texture.is_some();
        let ready = ready_text || ready_image;
        if ready {
            ui.horizontal_wrapped(|ui| {
                if let Some(text) = &self.text {
                    draw_meta_chip(ui, lang.label(&self.path), true);
                    draw_meta_chip(ui, &format_byte_size(text.source.len()), false);
                    draw_meta_chip(ui, &format!("{} lines", text.starts.len()), false);
                } else if let Some(texture) = &self.texture {
                    let ext = self
                        .path
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_uppercase())
                        .unwrap_or_else(|| "IMAGE".into());
                    let size = texture.size();
                    draw_meta_chip(ui, &ext, true);
                    draw_meta_chip(ui, &format!("{} × {} px", size[0], size[1]), false);
                }
            });
        }
        ui.separator();

        let reading = self.reading_current_content();
        if let Some(target) = &self.candidate {
            let confirmed = egui::ScrollArea::vertical()
                .id_salt(("local_preview_confirmation", self.content_revision))
                .show(ui, |ui| {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(28, 36, 52))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(98, 82, 48)))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.label("Confirm that the terminal reference belongs to this computer before reading.");
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new(&path).monospace().color(egui::Color32::from_rgb(220, 232, 248)));
                            match &target.location {
                                ReadLocation::Exact(location) => {
                                    ui.label(location_label(location));
                                }
                                ReadLocation::Fallback(fallback, location) => {
                                    ui.label(format!(
                                        "If this filename is missing, read {} ({})",
                                        display_path(fallback),
                                        location_label(location),
                                    ));
                                }
                                ReadLocation::None => {}
                            }
                            if let Some(error) = &self.error {
                                ui.colored_label(ui.visuals().error_fg_color, error);
                            }
                            ui.add_space(6.0);
                            let confirm = ui.button("Preview local file");
                            crate::ui::remember_inspector_control(ui, &confirm);
                            confirm.clicked()
                        })
                        .inner
                })
                .inner;
            if confirmed {
                self.start_read();
                ui.ctx().request_repaint();
            }
            return false;
        }

        // A workspace change may hide the preview before it is drawn.
        let shortcut = self.pending_shortcut.take().and_then(|(frame, shortcut)| {
            (frame == ui.ctx().cumulative_frame_nr()).then_some(shortcut)
        });
        let focus_find_shortcut = matches!(shortcut, Some(PreviewShortcut::Find));
        let focus_line_shortcut = matches!(shortcut, Some(PreviewShortcut::GoToLine));
        let trigger_reload = matches!(shortcut, Some(PreviewShortcut::Reload));
        let step_shortcut = shortcut.and_then(|shortcut| match shortcut {
            PreviewShortcut::Step { previous } => Some(previous),
            _ => None,
        });
        if focus_find_shortcut || focus_line_shortcut {
            self.markdown_rendered = false;
        }
        if focus_find_shortcut {
            self.find_open = true;
        }

        {
            let mut copy_clicked: Option<(&'static str, String)> = None;
            let copied_path = self.is_copied_active("path");
            let copied_text = self.is_copied_active("text");
            let copied_line = self.is_copied_active("line");
            ui.horizontal_wrapped(|ui| {
                let label = if ready || reading { "Reload" } else { "Retry" };
                let reload = ui
                    .add_enabled(!reading, egui::Button::new(label))
                    .on_hover_text("Reload file (Ctrl+R)");
                crate::ui::remember_inspector_control(ui, &reload);
                if reload.clicked() || trigger_reload {
                    self.start_read();
                    ui.ctx().request_repaint();
                }
                if ready {
                    if let Some(text) = &self.text {
                        if !text.source.is_empty() {
                            if lang.is_markdown() {
                                let md_btn = ui
                                    .toggle_value(&mut self.markdown_rendered, "Rendered")
                                    .on_hover_text("Toggle inert rendered Markdown view");
                                crate::ui::remember_inspector_control(ui, &md_btn);
                            }
                            if !self.markdown_rendered {
                                let wrap_btn = ui
                                    .toggle_value(&mut self.wrap_enabled, "Wrap")
                                    .on_hover_text("Toggle soft line wrapping");
                                crate::ui::remember_inspector_control(ui, &wrap_btn);
                                if wrap_btn.changed() && self.selected_line.is_some() {
                                    self.seek_pending = true;
                                }
                            }
                        }
                    }
                    let copy_path = copy_action_button(ui, true, copied_path, "Copy path");
                    crate::ui::remember_inspector_control(ui, &copy_path);
                    if copy_path.clicked() {
                        copy_clicked = Some(("path", path.clone()));
                    }
                    if let Some(text) = &self.text {
                        let copy = copy_action_button(ui, true, copied_text, "Copy text");
                        crate::ui::remember_inspector_control(ui, &copy);
                        if copy.clicked() {
                            copy_clicked = Some(("text", text.source.clone()));
                        }
                        let line = self.selected_line.filter(|&line| {
                            !text.source.is_empty() && (1..=text.starts.len()).contains(&line)
                        });
                        let copy_line =
                            copy_action_button(ui, line.is_some(), copied_line, "Copy line")
                                .on_hover_text("Copy the highlighted line without its line number");
                        crate::ui::remember_inspector_control(ui, &copy_line);
                        if let Some(line) = line.filter(|_| copy_line.clicked()) {
                            copy_clicked = Some(("line", text.line(line - 1).to_owned()));
                        }
                    }
                }
            });
            if let Some((key, payload)) = copy_clicked {
                ui.ctx().copy_text(payload);
                self.mark_copied(ui.ctx(), key);
            }
        }
        if reading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if self.text.is_some() || self.texture.is_some() {
                    "Reloading file…"
                } else {
                    "Reading file…"
                });
            });
        }
        if let Some(error) = &self.error {
            egui::Frame::new()
                .fill(egui::Color32::from_rgb(46, 24, 34))
                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(122, 54, 74)))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.colored_label(egui::Color32::from_rgb(255, 180, 196), error);
                });
        }
        if self.text.is_some() {
            if self.markdown_rendered && lang.is_markdown() {
                self.show_markdown(ui);
            } else {
                self.show_source(
                    ui,
                    lang,
                    focus_find_shortcut,
                    focus_line_shortcut,
                    step_shortcut,
                );
            }
        }
        if let Some(texture) = self.texture.clone() {
            let size = texture.size();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{} × {} pixels", size[0], size[1]));
                let zoom_out = ui.button("−").on_hover_text("Zoom out");
                crate::ui::remember_inspector_control(ui, &zoom_out);
                if zoom_out.clicked() {
                    self.zoom = self.zoom.zoom_out();
                }
                let zoom = egui::ComboBox::from_id_salt("local_preview_zoom")
                    .selected_text(self.zoom.to_string())
                    .show_ui(ui, |ui| {
                        for option in ImageZoom::OPTIONS {
                            ui.selectable_value(&mut self.zoom, option, option.to_string());
                        }
                    });
                crate::ui::remember_inspector_control(
                    ui,
                    &zoom.response.on_hover_text("Image zoom"),
                );
                let zoom_in = ui.button("+").on_hover_text("Zoom in");
                crate::ui::remember_inspector_control(ui, &zoom_in);
                if zoom_in.clicked() {
                    self.zoom = self.zoom.zoom_in();
                }
                let grid = ui
                    .toggle_value(&mut self.checkerboard, "Grid")
                    .on_hover_text("Toggle transparency checkerboard");
                crate::ui::remember_inspector_control(ui, &grid);
            });
            let active_tex = if matches!(self.zoom, ImageZoom::Percent(p) if p >= 200) {
                self.texture_nearest.as_ref().unwrap_or(&texture)
            } else {
                &texture
            };
            self.show_image(ui, active_tex);
        }
        false
    }

    fn show_markdown(&self, ui: &mut egui::Ui) {
        let Some(text) = &self.text else {
            return;
        };
        let blocks = parse_markdown_blocks(&text.source);
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(11, 18, 30))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(38, 54, 78)))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("local_preview_markdown", self.content_revision))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for block in blocks {
                            match block {
                                MdBlock::Heading { level, text } => {
                                    let size = match level {
                                        1 => 16.0,
                                        2 => 14.0,
                                        _ => 12.5,
                                    };
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(text)
                                            .strong()
                                            .size(size)
                                            .color(egui::Color32::from_rgb(238, 244, 255)),
                                    );
                                    if level <= 2 {
                                        ui.separator();
                                    }
                                }
                                MdBlock::Paragraph(body) => {
                                    ui.label(
                                        egui::RichText::new(body)
                                            .size(11.5)
                                            .color(egui::Color32::from_rgb(204, 217, 236)),
                                    );
                                    ui.add_space(4.0);
                                }
                                MdBlock::Bullet(item) => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(
                                            egui::RichText::new(format!("•  {item}"))
                                                .size(11.5)
                                                .color(egui::Color32::from_rgb(204, 217, 236)),
                                        );
                                    });
                                }
                                MdBlock::Ordered { marker, text } => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(
                                            egui::RichText::new(format!("{marker}  {text}"))
                                                .size(11.5)
                                                .color(egui::Color32::from_rgb(204, 217, 236)),
                                        );
                                    });
                                }
                                MdBlock::Quote(quote) => {
                                    egui::Frame::new()
                                        .fill(egui::Color32::from_rgb(18, 30, 48))
                                        .stroke(egui::Stroke::new(
                                            1.0,
                                            egui::Color32::from_rgb(76, 112, 186),
                                        ))
                                        .corner_radius(egui::CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(8, 5))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(quote)
                                                    .size(11.0)
                                                    .color(egui::Color32::from_rgb(168, 188, 214)),
                                            );
                                        });
                                    ui.add_space(4.0);
                                }
                                MdBlock::Code { lang, code } => {
                                    egui::Frame::new()
                                        .fill(egui::Color32::from_rgb(8, 13, 22))
                                        .stroke(egui::Stroke::new(
                                            1.0,
                                            egui::Color32::from_rgb(40, 56, 82),
                                        ))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            if !lang.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(&lang).size(9.5).color(
                                                        egui::Color32::from_rgb(124, 148, 184),
                                                    ),
                                                );
                                            }
                                            ui.label(
                                                egui::RichText::new(code)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(egui::Color32::from_rgb(204, 222, 248)),
                                            );
                                        });
                                    ui.add_space(4.0);
                                }
                                MdBlock::Rule => {
                                    ui.separator();
                                }
                            }
                        }
                    });
            });
    }

    fn show_source(
        &mut self,
        ui: &mut egui::Ui,
        lang: Language,
        focus_find_shortcut: bool,
        focus_line_shortcut: bool,
        step_shortcut: Option<bool>,
    ) {
        let Some(text) = &self.text else {
            return;
        };
        if text.source.is_empty() {
            ui.label("Empty file");
            return;
        }
        let count = text.starts.len();
        let mut jump = false;
        let mut focus_find = focus_find_shortcut;
        ui.horizontal_wrapped(|ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.line_input)
                    .hint_text("Line")
                    .char_limit(10)
                    .desired_width(57.0),
            );
            crate::ui::remember_inspector_control(ui, &input);
            if focus_line_shortcut {
                input.request_focus();
            }
            let button = ui.button("Go to line");
            crate::ui::remember_inspector_control(ui, &button);
            jump = button.clicked()
                || (input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
            let find = ui.toggle_value(&mut self.find_open, "Find");
            crate::ui::remember_inspector_control(ui, &find);
            focus_find |= find.clicked() && self.find_open;
        });
        if jump {
            match self.line_input.trim().parse::<usize>() {
                Ok(line) if (1..=count).contains(&line) => {
                    self.selected_line = Some(line);
                    self.matches.clear_active();
                    self.location = None;
                    self.seek_pending = true;
                    self.line_error = None;
                }
                _ => self.line_error = Some(format!("Choose a line from 1 to {count}.")),
            }
        }
        if self.find_open {
            let step = ui
                .horizontal_wrapped(|ui| {
                    let input = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.find_query)
                                .hint_text("Find text")
                                .char_limit(256)
                                .desired_width(96.0),
                        )
                        .on_hover_text("Search literal text (Enter: next, Shift+Enter: prev)");
                    crate::ui::remember_inspector_control(ui, &input);
                    if focus_find {
                        input.request_focus();
                    }
                    let mut match_case = !self.ignore_case;
                    let case = ui.checkbox(&mut match_case, "Match case");
                    crate::ui::remember_inspector_control(ui, &case);
                    if input.changed() || case.changed() {
                        self.ignore_case = !match_case;
                        self.matches.clear_active();
                        self.matches
                            .update(&text.source, &self.find_query, match_case);
                    }
                    let available = !self.matches.is_empty();
                    let previous = ui
                        .add_enabled(available, egui::Button::new("Prev"))
                        .on_hover_text("Previous match (Shift+F3)");
                    let next = ui
                        .add_enabled(available, egui::Button::new("Next"))
                        .on_hover_text("Next match (F3)");
                    for control in [&previous, &next] {
                        crate::ui::remember_inspector_control(ui, control);
                    }
                    let (enter, shift) =
                        ui.input(|i| (i.key_pressed(egui::Key::Enter), i.modifiers.shift));
                    if previous.clicked() {
                        Some(true)
                    } else if next.clicked() {
                        Some(false)
                    } else if input.lost_focus() && enter {
                        // Keep focus in Find box so repeated Enter steps smoothly through matches.
                        input.request_focus();
                        Some(shift)
                    } else {
                        step_shortcut
                    }
                })
                .inner;
            if let Some(hit) =
                step.and_then(|previous| self.matches.step(self.selected_line, previous))
            {
                self.selected_line = Some(hit.line);
                self.line_input = hit.line.to_string();
                self.location = None;
                self.seek_pending = true;
                self.line_error = None;
            }
            if !self.find_query.is_empty() {
                ui.small(self.matches.status());
            }
        }
        let target = self.selected_line.filter(|line| (1..=count).contains(line));
        if let Some(error) = &self.line_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        } else if self.selected_line.is_some() && target.is_none() {
            ui.label(format!(
                "Requested line is outside this file · {count} lines"
            ));
        } else if let Some(location) = &self.location {
            ui.label(format!("{} · {count} lines", location_label(location)));
        } else {
            ui.label(match target {
                Some(line) => format!("Line {line} · {count} lines"),
                None => format!("{count} lines"),
            });
        }
        let font = egui::FontId::monospace(
            ui.style().text_styles[&egui::TextStyle::Monospace]
                .size
                .max(11.5),
        );
        let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
        let digits = count.to_string().len().max(2);
        let wrap = self.wrap_enabled;
        let mut scroll = if wrap {
            egui::ScrollArea::vertical()
        } else {
            egui::ScrollArea::both()
        }
        .id_salt(("local_preview_content", self.content_revision, wrap))
        .auto_shrink([false, false]);
        let active = self.find_open.then(|| self.matches.active()).flatten();
        let seek = std::mem::take(&mut self.seek_pending).then_some(target.unwrap_or(1) - 1);
        if let Some(index) = seek.filter(|_| !wrap) {
            let x = active
                .filter(|hit| hit.line == index + 1)
                .map_or(0.0, |hit| {
                    let line = text.line(index);
                    let start = clamp_char_boundary(line, hit.start);
                    let prefix = source_gutter(hit.line, digits) + &line[..start];
                    let width = ui.fonts_mut(|fonts| {
                        fonts
                            .layout_no_wrap(prefix, font.clone(), egui::Color32::WHITE)
                            .size()
                            .x
                    });
                    (width - ui.available_width() * 0.2).max(0.0)
                });
            let stride = row_height + ui.spacing().item_spacing.y;
            let context = (ui.available_height() - stride).max(0.0) / 2.0;
            scroll = scroll
                .horizontal_scroll_offset(x)
                .vertical_scroll_offset((index as f32 * stride - context).max(0.0));
        }
        let mut clicked_row = None;
        let gutter_color = egui::Color32::from_rgb(104, 122, 148);
        let selected_bg = egui::Color32::from_rgba_unmultiplied(64, 98, 168, 72);
        let mut draw_row = |ui: &mut egui::Ui, index: usize| {
            let row = index + 1;
            let is_selected = target == Some(row);
            let background = if is_selected {
                selected_bg
            } else {
                egui::Color32::TRANSPARENT
            };
            let hits = if self.find_open {
                self.matches.hits(Some(row))
            } else {
                &[]
            };
            let base = egui::TextFormat {
                font_id: font.clone(),
                color: ui.visuals().text_color(),
                background,
                ..Default::default()
            };
            let gutter = egui::TextFormat {
                color: if is_selected {
                    egui::Color32::from_rgb(255, 209, 122)
                } else {
                    gutter_color
                },
                ..base.clone()
            };
            let mut job = egui::text::LayoutJob::default();
            job.append(&source_gutter(row, digits), 0.0, gutter);
            append_highlighted_line(&mut job, text.line(index), lang, hits, active, &base);
            let response = ui.add(
                egui::Label::new(job)
                    .selectable(true)
                    .sense(egui::Sense::click())
                    .wrap_mode(if wrap {
                        egui::TextWrapMode::Wrap
                    } else {
                        egui::TextWrapMode::Extend
                    }),
            );
            if response.clicked() {
                clicked_row = Some(row);
            }
        };
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(10, 17, 29))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(38, 54, 78)))
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(egui::Margin::symmetric(6, 4))
            .show(ui, |ui| {
                if wrap {
                    scroll.show_viewport(ui, |ui, viewport| {
                        let style = WrappedSourceStyle {
                            width: ui.available_width(),
                            font: font.clone(),
                            row_spacing: ui.spacing().item_spacing.y,
                            pixels_per_point: ui.pixels_per_point(),
                        };
                        if self
                            .wrapped_source_rows
                            .as_ref()
                            .is_none_or(|rows| rows.style != style)
                        {
                            self.wrapped_source_rows =
                                Some(WrappedSourceRows::measure(ui, text, digits, style));
                        }
                        let rows = self.wrapped_source_rows.as_ref().unwrap();
                        ui.set_height((rows.offsets[count] - rows.style.row_spacing).max(0.0));
                        let content = ui.max_rect();
                        if let Some(index) = seek {
                            let mut target_y = content.top() + rows.offsets[index];
                            if let Some(hit) = active.filter(|hit| hit.line == index + 1) {
                                let line = text.line(index);
                                let start = clamp_char_boundary(line, hit.start);
                                let cursor = egui::text::CCursor {
                                    index: egui::text::CharIndex(
                                        source_gutter(hit.line, digits).chars().count()
                                            + line[..start].chars().count(),
                                    ),
                                    prefer_next_row: true,
                                };
                                target_y += ui.fonts_mut(|fonts| {
                                    fonts
                                        .layout_job(wrapped_source_job(
                                            line,
                                            hit.line,
                                            digits,
                                            &rows.style,
                                        ))
                                        .pos_from_cursor(cursor)
                                        .min
                                        .y
                                });
                            }
                            ui.scroll_to_rect_animation(
                                egui::Rect::from_min_size(
                                    egui::pos2(content.left(), target_y),
                                    egui::vec2(1.0, row_height),
                                ),
                                Some(egui::Align::Center),
                                egui::style::ScrollAnimation::none(),
                            );
                        }
                        for index in rows.visible(viewport) {
                            let top = content.top() + rows.offsets[index];
                            let bottom =
                                content.top() + rows.offsets[index + 1] - rows.style.row_spacing;
                            let row = egui::Rect::from_x_y_ranges(content.x_range(), top..=bottom);
                            ui.scope_builder(
                                egui::UiBuilder::new().id_salt(index).max_rect(row),
                                |ui| {
                                    draw_row(ui, index);
                                },
                            );
                        }
                    });
                } else {
                    scroll.show_rows(ui, row_height, count, |ui, range| {
                        for index in range {
                            draw_row(ui, index);
                        }
                    });
                }
            });
        if let Some(row) = clicked_row {
            self.selected_line = Some(row);
            self.line_input = row.to_string();
            self.location = None;
            self.line_error = None;
        }
    }

    fn show_image(&self, ui: &mut egui::Ui, texture: &egui::TextureHandle) {
        let size = texture.size_vec2();
        let available = ui.available_size().max(egui::Vec2::splat(1.0));
        let native = size / ui.ctx().pixels_per_point();
        let scale = self.zoom.scale().unwrap_or_else(|| {
            (available.x / native.x)
                .min(available.y / native.y)
                .min(1.0)
        });
        let display = native * scale;
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(10, 16, 26))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(38, 54, 78)))
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt(("local_preview_image", self.content_revision))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let avail = ui.available_size();
                        let desired = egui::vec2(display.x.max(avail.x), display.y.max(avail.y));
                        let (outer, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
                        let offset = ((outer.size() - display) * 0.5).max(egui::Vec2::ZERO);
                        let img_rect = egui::Rect::from_min_size(outer.min + offset, display);
                        if self.checkerboard {
                            paint_checkerboard(ui.painter(), img_rect);
                        }
                        ui.put(img_rect, egui::Image::new((texture.id(), display)));
                    });
            });
    }
}

fn draw_meta_chip(ui: &mut egui::Ui, text: &str, accent: bool) {
    let (fill, stroke, fg) = if accent {
        (
            egui::Color32::from_rgb(28, 45, 74),
            egui::Color32::from_rgb(68, 100, 156),
            egui::Color32::from_rgb(162, 198, 255),
        )
    } else {
        (
            egui::Color32::from_rgb(23, 36, 56),
            egui::Color32::from_rgb(45, 62, 89),
            egui::Color32::from_rgb(169, 187, 214),
        )
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(9.5).color(fg));
        });
}

fn copy_action_button(
    ui: &mut egui::Ui,
    enabled: bool,
    copied: bool,
    label: &str,
) -> egui::Response {
    if copied {
        ui.add_enabled(
            enabled,
            egui::Button::new(
                egui::RichText::new("Copied ✓").color(egui::Color32::from_rgb(154, 242, 198)),
            )
            .fill(egui::Color32::from_rgb(24, 58, 46))
            .stroke(egui::Stroke::new(
                1.0,
                egui::Color32::from_rgb(72, 178, 130),
            )),
        )
    } else {
        ui.add_enabled(enabled, egui::Button::new(label))
    }
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn append_highlighted_line(
    job: &mut egui::text::LayoutJob,
    line: &str,
    lang: Language,
    hits: &[crate::preview_navigation::Occurrence],
    active: Option<crate::preview_navigation::Occurrence>,
    base: &egui::TextFormat,
) {
    if line.is_empty() {
        return;
    }
    let tokens = tokenize_single_line(line, lang);
    let mut cursor = 0usize;
    let mut tok_idx = 0usize;
    let mut hit_idx = 0usize;
    let n = line.len();

    while cursor < n {
        while tok_idx < tokens.len() && tokens[tok_idx].range.end <= cursor {
            tok_idx += 1;
        }
        while hit_idx < hits.len() && clamp_char_boundary(line, hits[hit_idx].end) <= cursor {
            hit_idx += 1;
        }
        let active_hit = hits.get(hit_idx).and_then(|hit| {
            let hs = clamp_char_boundary(line, hit.start);
            let he = clamp_char_boundary(line, hit.end);
            (hs < he).then_some((hs, he, *hit))
        });
        let cur_tok = tokens.get(tok_idx);

        // Compute next segment boundary
        let mut next = n;
        if let Some((hs, he, _)) = active_hit {
            if hs > cursor {
                next = next.min(hs);
            } else {
                next = next.min(he);
            }
        }
        if let Some(tok) = cur_tok {
            if tok.range.start > cursor {
                next = next.min(tok.range.start);
            } else {
                next = next.min(tok.range.end);
            }
        }
        next = clamp_char_boundary(line, next);
        if next <= cursor {
            break;
        }

        let in_hit = active_hit.filter(|(hs, he, _)| cursor >= *hs && next <= *he);
        let fmt = if let Some((_, _, hit)) = in_hit {
            let [red, green, blue] = match_background(active == Some(hit));
            egui::TextFormat {
                background: egui::Color32::from_rgb(red, green, blue),
                color: egui::Color32::from_rgb(35, 23, 8),
                ..base.clone()
            }
        } else if let Some(tok) = cur_tok.filter(|t| cursor >= t.range.start && next <= t.range.end)
        {
            let [r, g, b] = tok.kind.rgb();
            egui::TextFormat {
                color: egui::Color32::from_rgb(r, g, b),
                ..base.clone()
            }
        } else {
            base.clone()
        };
        job.append(&line[cursor..next], 0.0, fmt);
        cursor = next;
    }
}

fn paint_checkerboard(painter: &egui::Painter, rect: egui::Rect) {
    let cell = 10.0;
    let light = egui::Color32::from_rgb(42, 54, 72);
    let dark = egui::Color32::from_rgb(26, 35, 48);
    painter.rect_filled(rect, 0.0, dark);
    let cols = ((rect.width() / cell).ceil() as usize).min(200);
    let rows = ((rect.height() / cell).ceil() as usize).min(200);
    for r in 0..rows {
        for c in 0..cols {
            if (r + c) % 2 == 0 {
                let min = rect.min + egui::vec2(c as f32 * cell, r as f32 * cell);
                let max = egui::pos2(
                    (min.x + cell).min(rect.max.x),
                    (min.y + cell).min(rect.max.y),
                );
                if max.x > min.x && max.y > min.y {
                    painter.rect_filled(egui::Rect::from_min_max(min, max), 0.0, light);
                }
            }
        }
    }
}

fn display_path(path: &Path) -> String {
    let value = path
        .to_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{:?}", path.as_os_str()));
    jterm_core::review_input::safe_inline_display(&value, 32 * 1024)
}

fn location_label(location: &SourceLocation) -> String {
    match location.column {
        Some(column) => format!("Line {}, column {column} (reported)", location.line),
        None => format!("Line {}", location.line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(target: &str, cwd: &Path) -> Result<(PathBuf, Option<SourceLocation>), String> {
        ReadTarget::reference(target, cwd, None)?.resolve()
    }
    #[test]
    fn candidate_requires_explicit_local_choice_before_io() {
        let mut panel = LocalPreviewPanel::default();
        panel
            .open(
                "one".into(),
                "missing.tsx".into(),
                PathBuf::from("/does-not-exist"),
            )
            .unwrap();
        assert!(panel.pending.is_none());
        assert!(panel.candidate.is_some());
        assert!(panel.text.is_none());
    }
    #[test]
    fn source_location_keeps_exact_colon_filename_first() {
        let dir =
            std::env::temp_dir().join(format!("ember-preview-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("view.tsx"), "source").unwrap();
        std::fs::write(dir.join("view.tsx:12:3"), "literal").unwrap();
        assert_eq!(
            resolve("view.tsx:12:3", &dir).unwrap().0,
            dir.join("view.tsx:12:3")
        );
        assert!(resolve("view.tsx:12:3", &dir).unwrap().1.is_none());
        std::fs::remove_file(dir.join("view.tsx:12:3")).unwrap();
        let location = resolve("view.tsx:12:3", &dir).unwrap().1.unwrap();
        assert_eq!(location.line, 12);
        assert_eq!(location.column, Some(3));
        assert_eq!(
            resolve("view.tsx:12:3", &dir).unwrap().0,
            dir.join("view.tsx")
        );
        assert!(resolve("https://host/x.tsx", &dir).is_err());
        assert!(resolve("view.tsx", std::path::Path::new("relative")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_source_location_uses_only_the_quoted_filename() {
        let dir =
            std::env::temp_dir().join(format!("ember-preview-explicit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Read Me.md"), "source").unwrap();
        std::fs::write(dir.join("Read Me.md:3:2"), "literal").unwrap();
        let location = SourceLocation {
            line: 3,
            column: Some(2),
        };
        assert_eq!(
            ReadTarget::reference("Read Me.md", &dir, Some(location))
                .unwrap()
                .resolve()
                .unwrap(),
            (dir.join("Read Me.md"), Some(location)),
        );
        assert_eq!(
            resolve("Read Me.md:3:2", &dir).unwrap(),
            (dir.join("Read Me.md:3:2"), None),
        );
        std::fs::remove_file(dir.join("Read Me.md:3:2")).unwrap();
        assert!(
            ReadTarget::reference("Read Me.md:3:2", &dir, Some(location))
                .unwrap()
                .resolve()
                .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn punctuation_candidates_never_fall_back_to_other_real_files() {
        let dir =
            std::env::temp_dir().join(format!("ember-preview-punctuation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let detector = crate::link::LinkDetector::new(Default::default());
        std::fs::write(dir.join("report.md"), "plain").unwrap();
        for suffix in [".", "。", "?", "!", ",", ";", ":", ":4:2."] {
            let name = format!("report.md{suffix}");
            std::fs::write(dir.join(&name), "literal").unwrap();
            let target = format!("./{name}");
            let links = detector.detect_links_in_line(&target, 0);
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].text, target);
            let (path, location) = resolve(&links[0].text, &dir).unwrap();
            assert!(location.is_none());
            assert_eq!(std::fs::read_to_string(path).unwrap(), "literal");
            std::fs::remove_file(dir.join(&name)).unwrap();
            assert!(
                resolve(&links[0].text, &dir).is_err(),
                "must not fall back: {target}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn indexed_lines_preserve_unicode_crlf_and_empty_tail() {
        let text = PreviewText::new("α\r\n界\n".into());
        assert_eq!(text.starts.len(), 3);
        assert_eq!(text.line(0), "α");
        assert_eq!(text.line(1), "界");
        assert_eq!(text.line(2), "");
    }

    fn frame(
        panel: &mut LocalPreviewPanel,
        ctx: &egui::Context,
        session: &str,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |root_ui| {
                panel.poll(root_ui.ctx());
                if panel.is_visible_for(session) {
                    egui::CentralPanel::default().show(root_ui, |ui| panel.show(ui));
                }
            },
        );
        output.textures_delta.clear();
        output
    }
    fn labels(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        fn collect(shape: &egui::epaint::Shape, result: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    result.push((text.galley.job.text.clone(), text.pos))
                }
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, result);
                    }
                }
                _ => {}
            }
        }
        let mut result = Vec::new();
        for shape in &output.shapes {
            collect(&shape.shape, &mut result);
        }
        result
    }
    #[test]
    fn egui_find_reveals_the_second_occurrence_and_copies_the_source_line() {
        let line = format!("界needle {} NEEDLE", "x".repeat(240));
        let mut panel = LocalPreviewPanel {
            session_id: "owner".into(),
            visible: true,
            path: PathBuf::from("/tmp/preview.txt"),
            find_open: true,
            find_query: "needle".into(),
            text: Some(PreviewText::new(format!("{line}\r\nnext row\n"))),
            ..Default::default()
        };
        panel.matches.update(&line, "needle", true);
        let ctx = egui::Context::default();
        let click = |panel: &mut LocalPreviewPanel, label: &str| {
            let output = frame(panel, &ctx, "owner", vec![]);
            let pos = labels(&output)
                .into_iter()
                .find(|(value, _)| value == label)
                .unwrap()
                .1
                + egui::vec2(3.0, 3.0);
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(
                panel,
                &ctx,
                "owner",
                vec![egui::Event::PointerMoved(pos), button(true), button(false)],
            )
        };
        let _ = frame(&mut panel, &ctx, "owner", vec![]);
        click(&mut panel, "Match case");
        assert_eq!(panel.matches.status(), "2 matches");
        click(&mut panel, "Next");
        assert_eq!(panel.matches.active().unwrap().start, "界".len());
        click(&mut panel, "Next");
        assert_eq!(
            panel.matches.active().unwrap().start,
            line.len() - "NEEDLE".len()
        );
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        assert!(labels(&output)
            .iter()
            .any(|(value, pos)| value.ends_with("NEEDLE") && pos.x < -100.0));
        let copied = click(&mut panel, "Copy line");
        assert!(copied.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text == &line)
        }));
    }

    #[test]
    fn wrapped_source_reveals_logical_lines_and_matches_inside_tall_lines() {
        fn marker_visible(output: &egui::FullOutput, marker: &str) -> bool {
            fn visible(shape: &egui::Shape, clip: egui::Rect, marker: &str) -> bool {
                match shape {
                    egui::Shape::Text(text) => {
                        let source = &text.galley.job.text;
                        source.find(marker).is_some_and(|byte| {
                            let cursor = egui::text::CCursor {
                                index: egui::text::CharIndex(source[..byte].chars().count()),
                                prefer_next_row: true,
                            };
                            let position = text.galley.pos_from_cursor(cursor).center();
                            clip.contains(text.pos + position.to_vec2())
                        })
                    }
                    egui::Shape::Vec(shapes) => {
                        shapes.iter().any(|shape| visible(shape, clip, marker))
                    }
                    _ => false,
                }
            }
            output
                .shapes
                .iter()
                .any(|shape| visible(&shape.shape, shape.clip_rect, marker))
        }

        let prose = "alpha beta 漢 gamma ";
        let source = format!(
            "{}go to this source line\n{}{}deep match in a wrapped line\nend\n",
            format!("{}\n", prose.repeat(50)).repeat(30),
            format!("{}\n", prose.repeat(40)).repeat(10),
            prose.repeat(425),
        );
        let mut panel = LocalPreviewPanel {
            session_id: "owner".into(),
            visible: true,
            path: PathBuf::from("/tmp/wrapped-preview.txt"),
            wrap_enabled: true,
            selected_line: Some(31),
            seek_pending: true,
            text: Some(PreviewText::new(source)),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        // Egui samples ScrollArea's queued target on the following frame.
        frame(&mut panel, &ctx, "owner", vec![]);
        frame(&mut panel, &ctx, "owner", vec![]);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        assert!(marker_visible(&output, "go to this source line"));

        let query = "deep match in a wrapped line";
        panel.find_open = true;
        panel.find_query = query.into();
        panel
            .matches
            .update(&panel.text.as_ref().unwrap().source, query, true);
        let hit = panel.matches.step(panel.selected_line, false).unwrap();
        panel.selected_line = Some(hit.line);
        panel.seek_pending = true;
        frame(&mut panel, &ctx, "owner", vec![]);
        frame(&mut panel, &ctx, "owner", vec![]);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        assert!(marker_visible(&output, query));
    }

    #[test]
    fn remote_target_never_uses_local_resolution_or_fallback() {
        let host = crate::config::default_remote_hosts()[0].clone();
        let target = ReadTarget {
            path: PathBuf::from("/remote-only-no-local-copy"),
            location: ReadLocation::None,
            remote: Some(RemoteRead {
                host,
                label: "SSH selected".into(),
                context: crate::sidebar::Sidebar::test_files_intent_context(99),
            }),
        };
        assert_eq!(
            target.resolve().unwrap().0,
            PathBuf::from("/remote-only-no-local-copy")
        );
    }

    #[test]
    fn remote_reload_preserves_authority_and_source_change_retires_it() {
        let host = crate::config::default_remote_hosts()[0].clone();
        let remote = RemoteRead {
            host: host.clone(),
            label: "SSH selected".into(),
            context: crate::sidebar::Sidebar::test_files_intent_context(99),
        };
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), Path::new("/same-name.txt"));
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        tx.send(Ok(LoadedPreview {
            path: PathBuf::from("/same-name.txt"),
            location: None,
            content: crate::local_preview::PreviewContent::Text("remote only".into()),
            remote: Some(remote),
        }))
        .unwrap();
        panel.poll(&egui::Context::default());
        assert_eq!(
            panel
                .last_request
                .as_ref()
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .host,
            host
        );
        panel.validate_files_source(&crate::sidebar::Sidebar::new());
        assert!(!panel.visible && panel.last_request.is_none() && panel.text.is_none());
    }

    #[test]
    fn egui_frames_seek_and_virtualize_without_stealing_other_session() {
        let mut panel = LocalPreviewPanel::default();
        panel
            .open(
                "owner".into(),
                "view.tsx:1500:3".into(),
                PathBuf::from("/tmp"),
            )
            .unwrap();
        panel.candidate = None;
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        tx.send(Ok(LoadedPreview {
            remote: None,
            path: PathBuf::from("/tmp/view.tsx"),
            location: Some(SourceLocation {
                line: 1500,
                column: Some(3),
            }),
            content: crate::local_preview::PreviewContent::Text(
                (1..=2000).map(|line| format!("row_{line}\n")).collect(),
            ),
        }))
        .unwrap();
        let ctx = egui::Context::default();
        assert!(labels(&frame(&mut panel, &ctx, "other", vec![])).is_empty());
        assert!(panel.seek_pending, "hidden tab must not consume the seek");
        let _ = frame(&mut panel, &ctx, "owner", vec![]);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        let labels = labels(&output);
        assert!(
            labels.iter().any(|(text, _)| text.contains("row_1500")),
            "{labels:?}"
        );
        assert!(!labels.iter().any(|(text, _)| text.ends_with("row_1")));
        assert!(labels.len() < 100, "only viewport rows may be laid out");
        assert!(!panel.seek_pending);
    }
    #[test]
    fn egui_close_button_cancels_candidate_without_file_read() {
        let mut panel = LocalPreviewPanel::default();
        panel
            .open(
                "owner".into(),
                "missing.tsx".into(),
                PathBuf::from("/missing"),
            )
            .unwrap();
        let ctx = egui::Context::default();
        let _ = frame(&mut panel, &ctx, "owner", vec![]);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        let pos = labels(&output)
            .into_iter()
            .find(|(text, _)| text == "Close")
            .unwrap()
            .1
            + egui::vec2(3.0, 3.0);
        let events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = frame(&mut panel, &ctx, "owner", events);
        assert!(!panel.visible);
        assert!(panel.pending.is_none());
        assert!(panel.candidate.is_none());
    }
    #[test]
    fn closed_preview_discards_late_result_without_freeing_worker_slot_early() {
        let mut panel = LocalPreviewPanel::default();
        panel
            .open("owner".into(), "view.md".into(), PathBuf::from("/tmp"))
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        panel.text = Some(PreviewText::new("old content".into()));
        panel.error = Some("old error".into());
        panel.close();
        assert!(panel.text.is_none() && panel.error.is_none() && panel.candidate.is_none());
        panel
            .open("owner".into(), "other.md".into(), PathBuf::from("/tmp"))
            .unwrap();
        panel.start_read();
        assert!(
            panel.candidate.is_some(),
            "busy reader must keep the new confirmation"
        );
        tx.send(Ok(LoadedPreview {
            remote: None,
            path: PathBuf::from("/tmp/view.md"),
            location: None,
            content: crate::local_preview::PreviewContent::Image(egui::ColorImage::filled(
                [2, 2],
                egui::Color32::RED,
            )),
        }))
        .unwrap();
        let ctx = egui::Context::default();
        let _ = frame(&mut panel, &ctx, "owner", vec![]);
        assert!(panel.pending.is_none());
        assert!(panel.texture.is_none() && panel.text.is_none());
        assert!(panel.visible && panel.candidate.is_some());
        assert_eq!(panel.path, PathBuf::from("/tmp/other.md"));
    }

    #[test]
    fn closed_preview_worker_failure_stays_dismissed() {
        for disconnect in [false, true] {
            let mut panel = LocalPreviewPanel::default();
            panel
                .open("owner".into(), "view.md".into(), PathBuf::from("/tmp"))
                .unwrap();
            let (tx, rx) = mpsc::sync_channel(1);
            panel.pending = Some((panel.content_revision, rx));
            panel.close();
            if !disconnect {
                tx.send(Err("late failure".into())).unwrap();
            }
            drop(tx);
            let ctx = egui::Context::default();
            assert!(labels(&frame(&mut panel, &ctx, "owner", vec![])).is_empty());
            assert!(panel.pending.is_none() && panel.error.is_none());
            assert!(!panel.visible);
        }
    }

    #[test]
    fn egui_confirmation_click_loads_inert_source_and_locates_line() {
        let dir = std::env::temp_dir().join(format!("ember-preview-egui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("view.tsx"),
            "first\n<script>throw new Error('inert')</script>\nlast",
        )
        .unwrap();
        let mut panel = LocalPreviewPanel::default();
        panel
            .open("owner".into(), "view.tsx:2:4".into(), dir.clone())
            .unwrap();
        let ctx = egui::Context::default();
        let _ = frame(&mut panel, &ctx, "owner", vec![]);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        assert!(panel.pending.is_none());
        assert!(panel.text.is_none());
        let pos = labels(&output)
            .into_iter()
            .find(|(text, _)| text == "Preview local file")
            .unwrap()
            .1
            + egui::vec2(3.0, 3.0);
        let events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = frame(&mut panel, &ctx, "owner", events);
        assert!(panel.candidate.is_none());
        for _ in 0..100 {
            let _ = frame(&mut panel, &ctx, "owner", vec![]);
            if panel.pending.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(panel.path, dir.join("view.tsx"));
        assert_eq!(panel.location.as_ref().unwrap().line, 2);
        assert!(panel.text.as_ref().unwrap().line(1).starts_with("<script>"));
        assert!(panel.error.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn reload_reads_the_resolved_path_even_when_a_literal_name_appears() {
        let dir = std::env::temp_dir().join(format!("ember-preview-reload-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("view.tsx");
        let literal = dir.join("view.tsx:2");
        std::fs::write(&source, "first\nsecond").unwrap();
        let mut panel = LocalPreviewPanel::default();
        panel
            .open("owner".into(), "view.tsx:2".into(), dir.clone())
            .unwrap();
        let ctx = egui::Context::default();
        let read = |panel: &mut LocalPreviewPanel| {
            for _ in 0..100 {
                panel.poll(&ctx);
                if panel.pending.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("preview did not load");
        };
        panel.start_read();
        read(&mut panel);
        assert_eq!(panel.path, source);
        assert_eq!(panel.selected_line, Some(2));
        std::fs::write(&literal, "literal colon filename").unwrap();
        std::fs::remove_file(&source).unwrap();
        panel.start_read();
        assert_eq!(panel.text.as_ref().unwrap().line(1), "second");
        read(&mut panel);
        assert!(panel
            .error
            .as_ref()
            .unwrap()
            .contains("Showing the last preview"));
        assert_eq!(panel.text.as_ref().unwrap().line(1), "second");
        std::fs::write(&source, "first\nupdated").unwrap();
        panel.start_read();
        read(&mut panel);
        assert_eq!(panel.path, source);
        assert_eq!(panel.text.as_ref().unwrap().line(1), "updated");
        panel.open_tree_file("owner".into(), literal.clone());
        read(&mut panel);
        assert_eq!(panel.path, literal);
        assert_eq!(
            panel.text.as_ref().unwrap().line(0),
            "literal colon filename"
        );
        assert!(panel.selected_line.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
