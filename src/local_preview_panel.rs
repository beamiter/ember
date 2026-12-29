//! Read-only source-bound previews, with one worker and one current inspector page.
use crate::codex_document::{self, PageRequest};
use crate::preview_navigation::{match_background_themed, ImageZoom, SourceMatches};
use crate::preview_syntax::{
    extract_outline, format_byte_size, parse_markdown_blocks, parse_markdown_inlines,
    precompute_line_states, tokenize_line_stateful, Language, LineLexState, MdBlock, MdInline,
    OutlineItem,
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

    fn inside_project(&self, root: &Path) -> bool {
        use std::path::Component;
        root.is_absolute()
            && self.path.strip_prefix(root).is_ok_and(|relative| {
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|c| matches!(c, Component::Normal(name) if name != ".git"))
            })
    }

    fn read_local(
        mut self,
        project: Option<&Path>,
        document_page: Option<PageRequest>,
    ) -> PreviewResult {
        let display = self.path.clone();
        #[cfg(target_os = "linux")]
        let directory;
        if let Some(root) = project {
            let invalid = "Preview requires a file inside the selected project";
            if !self.inside_project(root) {
                return Err(invalid.into());
            }
            let parent = self.path.parent().ok_or(invalid)?;
            if let ReadLocation::Fallback(path, _) = &self.location {
                if path.parent() != Some(parent)
                    || path.file_name().is_none_or(|name| name == ".git")
                {
                    return Err(invalid.into());
                }
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::OpenOptionsExt;
                use std::path::Component;
                // Pin each directory without following symlinks. Keep the last
                // descriptor alive for both the exact and line-suffix lookups.
                let mut options = std::fs::OpenOptions::new();
                options.read(true).custom_flags(
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                );
                let mut dir = options.open("/").map_err(|_| invalid)?;
                let held = |file: &std::fs::File| {
                    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
                };
                for component in parent.components().skip(1) {
                    let Component::Normal(name) = component else {
                        return Err(invalid.into());
                    };
                    dir = options.open(held(&dir).join(name)).map_err(|_| invalid)?;
                }
                directory = dir;
                self.path = held(&directory).join(self.path.file_name().ok_or(invalid)?);
                if let ReadLocation::Fallback(path, _) = &mut self.location {
                    *path = held(&directory).join(path.file_name().ok_or(invalid)?);
                }
            }
            #[cfg(not(target_os = "linux"))]
            for ancestor in parent.ancestors() {
                if !std::fs::symlink_metadata(ancestor).is_ok_and(|m| m.is_dir()) {
                    return Err(invalid.into());
                }
            }
        }
        let (path, location) = self.resolve()?;
        let display = if project.is_some() {
            display.with_file_name(path.file_name().ok_or("Missing preview filename")?)
        } else {
            path.clone()
        };
        // A line link refers to unmodified source. For a document link,
        // keep the original bounded text and raster reader as a fallback
        // when optional codecs are unavailable on this machine.
        let content = if let Some(request) = document_page
            .filter(|_| location.is_none() && codex_document::prefers_document(&display))
        {
            match LoadedPreview::document(display.clone(), request) {
                Err(error) if request.allows_source(&display) => {
                    crate::local_preview::load(&path).map_err(|_| error)?
                }
                result => return result,
            }
        } else {
            crate::local_preview::load(&path)?
        };
        Ok(LoadedPreview {
            path: display,
            location,
            content,
            page: None,
            remote: None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Standard,
    CodexReference,
    VerifiedCodexFile,
}

struct DocumentPage {
    rendered: bool,
    index: usize,
    count: usize,
    label: String,
}

struct LoadedPreview {
    page: Option<DocumentPage>,
    path: PathBuf,
    location: Option<SourceLocation>,
    content: crate::local_preview::PreviewContent,
    remote: Option<RemoteRead>,
}

impl LoadedPreview {
    fn document(path: PathBuf, request: PageRequest) -> PreviewResult {
        let (index, document) = codex_document::load_current(&path, request)?;
        let content = match document.content {
            codex_document::Content::Text(text) => crate::local_preview::PreviewContent::Text(text),
            codex_document::Content::Image {
                width,
                height,
                rgba,
            } => crate::local_preview::PreviewContent::Image(
                egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba),
            ),
        };
        Ok(Self {
            path,
            location: None,
            content,
            page: Some(DocumentPage {
                rendered: document.rendered,
                index,
                count: document.pages,
                label: document.label,
            }),
            remote: None,
        })
    }
}

struct PreviewText {
    source: String,
    starts: Vec<usize>,
    line_states: Vec<LineLexState>,
    markdown_blocks: Vec<MdBlock>,
    outline: Vec<OutlineItem>,
}

impl PreviewText {
    fn new(source: String, lang: Language) -> Self {
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        let line_states = if source.len() <= 300_000 {
            let lines = (0..starts.len()).map(|idx| {
                let start = starts[idx];
                let end = starts.get(idx + 1).copied().unwrap_or(source.len());
                source[start..end].trim_end_matches(['\r', '\n'])
            });
            precompute_line_states(lines, lang)
        } else {
            Vec::new()
        };
        let markdown_blocks = if lang.is_markdown() {
            parse_markdown_blocks(&source)
        } else {
            Vec::new()
        };
        let outline = extract_outline(&source, lang);
        Self {
            source,
            starts,
            line_states,
            markdown_blocks,
            outline,
        }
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
    GoToPage,
    Reload,
    OpenDefault,
    Step { previous: bool, offset: isize },
}

pub struct LocalPreviewPanel {
    session_id: String,
    project_root: Option<PathBuf>,
    origin: Origin,
    page: Option<DocumentPage>,
    // The page stays committed until a read succeeds. Fold rapid navigation
    // into one absolute destination, even across events in the same frame.
    page_target: Option<usize>,
    path: PathBuf,
    visible: bool,
    owns_escape: bool,
    #[allow(dead_code, reason = "Native preview Escape routing state")]
    escape_key: CancelKeyLease,
    pending_shortcut: Option<(u64, PreviewShortcut)>,
    pending: Option<(u64, Receiver<PreviewResult>)>,
    pending_open: Option<codex_document::OpenRequest>,
    open_error: Option<String>,
    text: Option<PreviewText>,
    wrapped_source_rows: Option<WrappedSourceRows>,
    texture: Option<egui::TextureHandle>,
    texture_nearest: Option<egui::TextureHandle>,
    pending_nearest_image: Option<egui::ColorImage>,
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
    whole_word: bool,
    matches: SourceMatches,
    zoom: ImageZoom,
    wrap_enabled: bool,
    markdown_rendered: bool,
    outline_open: bool,
    checkerboard: bool,
    copied_feedback: Option<(&'static str, Instant)>,
    // Find keeps its draft across pages, but never across file openings.
    opening_revision: u64,
    content_revision: u64,
}

impl Default for LocalPreviewPanel {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            project_root: None,
            origin: Origin::Standard,
            page: None,
            page_target: None,
            path: PathBuf::new(),
            visible: false,
            owns_escape: false,
            escape_key: CancelKeyLease::default(),
            pending_shortcut: None,
            pending: None,
            pending_open: None,
            open_error: None,
            text: None,
            wrapped_source_rows: None,
            texture: None,
            texture_nearest: None,
            pending_nearest_image: None,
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
            whole_word: false,
            matches: SourceMatches::default(),
            zoom: ImageZoom::Fit,
            wrap_enabled: false,
            markdown_rendered: false,
            outline_open: false,
            checkerboard: true,
            copied_feedback: None,
            opening_revision: 0,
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

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native Codex IDE preview entry point")
    )]
    pub(crate) fn open_project_reference(
        &mut self,
        session_id: String,
        target: &str,
        root: &Path,
    ) -> Result<(), String> {
        self.open_codex_reference(session_id, target, root)?;
        self.project_root = Some(root.to_owned());
        Ok(())
    }

    pub(crate) fn open_codex_reference(
        &mut self,
        session_id: String,
        target: &str,
        cwd: &Path,
    ) -> Result<(), String> {
        self.open_reference(session_id, target, cwd, None)?;
        self.origin = Origin::CodexReference;
        Ok(())
    }

    /// Only after the foreground reader has restored the same file, or a
    /// local sandbox artifact click has passed the session and path checks.
    #[cfg_attr(not(test), allow(dead_code, reason = "Native Codex CLI entry point"))]
    pub(crate) fn open_codex_file(&mut self, session_id: String, path: PathBuf) {
        self.open_local_file(session_id, path, Origin::VerifiedCodexFile);
    }

    pub fn open_tree_file(&mut self, session_id: String, path: PathBuf) {
        self.open_local_file(session_id, path, Origin::Standard);
    }

    fn open_local_file(&mut self, session_id: String, path: PathBuf, origin: Origin) {
        if !path.is_absolute() {
            return;
        }
        self.present(session_id, &path);
        self.origin = origin;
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
        self.read_page(self.page.as_ref().map_or(0, |page| page.index));
    }

    pub(crate) fn cancel_page_navigation(&mut self) {
        self.page_target = None;
    }

    fn read_page(&mut self, index: usize) {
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
        let project_root = self.project_root.clone();
        // Once a source reference has resolved, reload its exact file as
        // source even after clearing the original line selection.
        let origin = self.origin;
        let request = if self.page.as_ref().is_some_and(|page| page.rendered) {
            PageRequest::Rendered(index)
        } else {
            PageRequest::Open
        };
        let document_page = (origin == Origin::CodexReference
            && (self.page.is_some() || self.text.is_none()))
        .then_some(request);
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
                        page: None,
                        path,
                        location: None,
                        content,
                        remote: Some(remote),
                    })
                } else if origin == Origin::VerifiedCodexFile {
                    // No suffix fallback or alternate reader for verified
                    // CLI paths. Pin every path component before reading.
                    LoadedPreview::document(worker_target.path, request)
                } else {
                    worker_target.read_local(project_root.as_deref(), document_page)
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
        self.page_target = self.page.as_ref().map(|_| index);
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
    pub(crate) fn route_shortcut(
        &mut self,
        event: &egui::Event,
        frame: u64,
        control_focused: bool,
    ) -> bool {
        let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            repeat,
            ..
        } = event
        else {
            return false;
        };
        if !self.visible || !(control_focused || self.owns_escape) {
            return false;
        }
        let text = self.text.is_some();
        let command = (modifiers.ctrl || modifiers.command) && !modifiers.alt && !modifiers.shift;
        let shortcut = match key {
            // A clicked page button and an image have no focused text widget.
            // The inspector retains these actions until a terminal click.
            egui::Key::O if command && self.can_open_default() => PreviewShortcut::OpenDefault,
            egui::Key::J if command && self.page.as_ref().is_some_and(|page| page.count > 1) => {
                PreviewShortcut::GoToPage
            }
            egui::Key::R
                if command
                    && (self.can_open_default()
                        || control_focused && (text || self.texture.is_some())) =>
            {
                PreviewShortcut::Reload
            }
            egui::Key::Home | egui::Key::End | egui::Key::PageUp | egui::Key::PageDown
                if *modifiers == egui::Modifiers::ALT =>
            {
                let Some(page) = self.page.as_ref().filter(|page| page.count > 1) else {
                    return false;
                };
                let index = self.page_target.unwrap_or(page.index);
                let target = match key {
                    egui::Key::Home => 0,
                    egui::Key::End => page.count - 1,
                    egui::Key::PageUp => index.saturating_sub(1),
                    _ => (index + 1).min(page.count - 1),
                };
                self.page_target =
                    (target != page.index || self.reading_current_content()).then_some(target);
                return true;
            }
            // A confirmed Codex inspector keeps ownership after a page
            // button or text selection, until focus returns to the terminal.
            _ if !control_focused && !self.can_open_default() => return false,
            egui::Key::F if command && text => PreviewShortcut::Find,
            egui::Key::G if command && text => PreviewShortcut::GoToLine,
            egui::Key::F3
                if self.find_open
                    && !self.markdown_rendered
                    && (modifiers.is_none() || modifiers.shift_only()) =>
            {
                PreviewShortcut::Step {
                    previous: modifiers.shift,
                    offset: 0,
                }
            }
            _ => return false,
        };
        if (self.reading_current_content() && !matches!(shortcut, PreviewShortcut::GoToPage))
            || (*repeat
                && matches!(
                    shortcut,
                    PreviewShortcut::OpenDefault
                        | PreviewShortcut::Reload
                        | PreviewShortcut::GoToPage
                ))
        {
            return true;
        }
        match &mut self.pending_shortcut {
            Some((pending, first)) if *pending == frame => {
                // The first step anchors at the selected line. Subsequent
                // steps navigate the match list, even after a reversal.
                if let (
                    PreviewShortcut::Step { offset, .. },
                    PreviewShortcut::Step { previous, .. },
                ) = (first, shortcut)
                {
                    *offset = offset.saturating_add(if previous { -1 } else { 1 });
                }
            }
            slot => *slot = Some((frame, shortcut)),
        }
        true
    }

    // A project reference may point outside its project or carry an
    // unresolved line suffix until the worker validates it. Never hand
    // that candidate (or any remote preview) to the system opener.
    fn can_open_default(&self) -> bool {
        self.origin != Origin::Standard
            && self.candidate.is_none()
            && self.last_request.as_ref().is_some_and(|request| {
                request.remote.is_none()
                    && matches!(request.location, ReadLocation::None)
                    && self
                        .project_root
                        .as_deref()
                        .is_none_or(|root| request.inside_project(root))
            })
    }

    fn reading_current_content(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(revision, _)| *revision == self.content_revision)
    }

    #[allow(dead_code, reason = "Two-step Escape dismissal for native Ember input")]
    pub(crate) fn dismiss_escape(&mut self) -> bool {
        if self.find_open {
            self.find_open = false;
            return false;
        }
        self.close();
        true
    }

    pub fn close(&mut self) {
        // Keep the receiver until completion so a blocked read still holds the worker slot.
        self.content_revision = self.content_revision.wrapping_add(1);
        self.opening_revision = self.content_revision;
        self.visible = false;
        self.owns_escape = false;
        self.pending_shortcut = None;
        self.pending_open = None;
        self.open_error = None;
        self.path.clear();
        self.project_root = None;
        self.origin = Origin::Standard;
        self.page = None;
        self.cancel_page_navigation();
        self.candidate = None;
        self.last_request = None;
        self.text = None;
        self.wrapped_source_rows = None;
        self.texture = None;
        self.texture_nearest = None;
        self.pending_nearest_image = None;
        self.error = None;
        self.location = None;
        self.seek_pending = false;
        self.line_input.clear();
        self.selected_line = None;
        self.line_error = None;
        self.find_open = false;
        self.find_query.clear();
        self.ignore_case = false;
        self.whole_word = false;
        self.matches = SourceMatches::default();
        self.zoom = ImageZoom::Fit;
        self.markdown_rendered = false;
        self.outline_open = false;
        self.copied_feedback = None;
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        // Some desktop handlers stay alive for the lifetime of their window.
        // Observe only the latest launch for this preview, independently of
        // page reads. Closing or replacing the preview discards the handle.
        if let Some(request) = &self.pending_open {
            if let Some(result) = request.poll() {
                self.pending_open = None;
                self.open_error = result.err();
            } else {
                ctx.request_repaint_after(Duration::from_millis(350));
            }
        }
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
        let target = self.page_target.take();
        match result {
            Ok(loaded) => {
                if let (Some(target), Some(current), Some(result)) =
                    (target, &self.page, &loaded.page)
                {
                    // A new page count invalidates the old navigation range.
                    // Otherwise skip superseded pages, including their textures.
                    if current.count == result.count
                        && target < result.count
                        && target != result.index
                    {
                        if target != current.index {
                            self.read_page(target);
                            ctx.request_repaint();
                        }
                        return;
                    }
                }
                if self.page.as_ref().map(|page| page.index)
                    != loaded.page.as_ref().map(|page| page.index)
                {
                    // Update the visible page and its viewport only on success.
                    self.content_revision = self.content_revision.wrapping_add(1);
                    self.selected_line = None;
                    // Equal offsets on different pages are unrelated hits.
                    self.matches.clear_active();
                    self.line_input.clear();
                    self.line_error = None;
                    self.seek_pending = false;
                }
                self.page = loaded.page;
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
                        if self.origin != Origin::Standard
                            && self.text.is_none()
                            && self.location.is_none()
                        {
                            self.markdown_rendered = Language::detect(&self.path).is_markdown();
                        }
                        if self.text.is_none() {
                            if let Some(line) = self.selected_line {
                                self.line_input = line.to_string();
                                self.seek_pending = true;
                            }
                        }
                        self.texture = None;
                        self.texture_nearest = None;
                        self.pending_nearest_image = None;
                        self.matches.update_with_options(
                            &text,
                            &self.find_query,
                            !self.ignore_case,
                            self.whole_word,
                        );
                        if self
                            .text
                            .as_ref()
                            .is_none_or(|previous| previous.source != text)
                        {
                            let lang = Language::detect(&self.path);
                            self.text = Some(PreviewText::new(text, lang));
                            self.wrapped_source_rows = None;
                        }
                    }
                    crate::local_preview::PreviewContent::Image(image) => {
                        self.text = None;
                        self.wrapped_source_rows = None;
                        self.markdown_rendered = false;
                        self.outline_open = false;
                        // A CBZ listing can turn into an image. Keep the query
                        // for later, but don't let a hidden Find consume Escape.
                        self.find_open = false;
                        self.matches = SourceMatches::default();
                        self.texture_nearest = None;
                        self.pending_nearest_image = Some(image.clone());
                        self.texture = Some(ctx.load_texture(
                            "local-file-preview",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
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
        let pal = PreviewPalette::for_ui(ui);
        let remote = self
            .last_request
            .as_ref()
            .and_then(|target| target.remote.as_ref())
            .cloned();
        let path = display_path(&self.path);
        let filename = self
            .path
            .file_name()
            .map(|name| display_path(Path::new(name)))
            .unwrap_or_else(|| {
                if remote.is_some() {
                    "Remote file preview".into()
                } else {
                    "Local file preview".into()
                }
            });

        // Reserve Close and the source badge first, even for a long filename
        // in a narrow inspector.
        let close = ui
            .allocate_ui_with_layout(
                egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let close = ui.button("Close").on_hover_text("Close preview (Esc)");
                    crate::ui::remember_inspector_control(ui, &close);
                    let source = remote
                        .as_ref()
                        .map(|r| {
                            format!(
                                "Remote · {}",
                                crate::review_text::visible_bounded(&r.label, 18)
                            )
                        })
                        .unwrap_or_else(|| "Local".into());
                    draw_meta_chip(ui, &pal, &source, true);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&filename)
                                    .strong()
                                    .size(12.5)
                                    .color(pal.heading),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&path);
                    });
                    close.clicked()
                },
            )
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
                        .color(pal.muted),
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
                let label = self.page.as_ref().map(|page| page.label.as_str());
                if let Some(text) = &self.text {
                    draw_meta_chip(
                        ui,
                        &pal,
                        label
                            .filter(|name| *name != "Source")
                            .unwrap_or_else(|| lang.label(&self.path)),
                        true,
                    );
                    draw_meta_chip(ui, &pal, &format_byte_size(text.source.len()), false);
                    let lines = match text.starts.len() {
                        1 => "1 line".into(),
                        count => format!("{count} lines"),
                    };
                    draw_meta_chip(ui, &pal, &lines, false);
                } else if let Some(texture) = &self.texture {
                    let ext = self
                        .path
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_uppercase())
                        .unwrap_or_else(|| "IMAGE".into());
                    let size = texture.size();
                    draw_meta_chip(ui, &pal, label.unwrap_or(&ext), true);
                    draw_meta_chip(ui, &pal, &format!("{} × {} px", size[0], size[1]), false);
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
                        .fill(pal.warn_bg)
                        .stroke(egui::Stroke::new(1.0, pal.warn_border))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.label("Confirm that the terminal reference belongs to this computer before reading.");
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new(&path).monospace().color(pal.heading));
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
            PreviewShortcut::Step { previous, offset } => Some((previous, offset)),
            _ => None,
        });
        if focus_find_shortcut || focus_line_shortcut {
            self.markdown_rendered = false;
        }
        if focus_find_shortcut {
            self.find_open = true;
        }

        if let Some(page) = self.page.as_ref().filter(|page| page.count > 1) {
            let (current, count) = (page.index, page.count);
            let index = self.page_target.unwrap_or(current);
            let mut number = index + 1;
            ui.horizontal_wrapped(|ui| {
                let prev = ui
                    .add_enabled(index > 0, egui::Button::new("Previous"))
                    .on_hover_text("Previous page (Alt+PageUp)");
                crate::ui::remember_inspector_control(ui, &prev);
                // A page completing while the user types must not steal the draft.
                ui.push_id(("preview-page", &self.session_id, &self.path, count), |ui| {
                    let page = ui
                        .add(
                            egui::DragValue::new(&mut number)
                                .range(1..=count)
                                .custom_parser(|text| {
                                    let n = text.trim().parse::<usize>().ok()?;
                                    (1..=count).contains(&n).then_some(n as f64)
                                })
                                .prefix("Page ")
                                .suffix(format!(" / {count}"))
                                .update_while_editing(false),
                        )
                        .on_hover_text(
                            "Go to page (Ctrl+J) · Enter to jump · First (Alt+Home) · Last (Alt+End)",
                        );
                    if matches!(shortcut, Some(PreviewShortcut::GoToPage)) {
                        // DragValue keeps the uncommitted text private. TextEdit
                        // clamps the selection to that draft's actual length.
                        focus_preview_input(&page, usize::MAX);
                    }
                    crate::ui::remember_inspector_control(ui, &page);
                });
                let next = ui
                    .add_enabled(index + 1 < count, egui::Button::new("Next"))
                    .on_hover_text("Next page (Alt+PageDown)");
                crate::ui::remember_inspector_control(ui, &next);
                let target = if prev.clicked() {
                    index - 1
                } else if next.clicked() {
                    index + 1
                } else {
                    // DragValue applies batched arrow steps after its range check.
                    number.clamp(1, count) - 1
                };
                if reading && target != index {
                    self.page_target = Some(target);
                } else if !reading {
                    self.page_target = None;
                    if target != current {
                        self.read_page(target);
                        ui.ctx().request_repaint();
                    }
                }
            });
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
                if self.can_open_default() {
                    let open = ui
                        .add_enabled(!reading, egui::Button::new("Open in default app"))
                        .on_hover_text(
                            "Open the original file with the system default application (Ctrl+O)",
                        );
                    crate::ui::remember_inspector_control(ui, &open);
                    if open.clicked() || matches!(shortcut, Some(PreviewShortcut::OpenDefault)) {
                        self.pending_open = None;
                        self.open_error = None;
                        match codex_document::open_default(&self.path) {
                            Ok(request) => {
                                self.pending_open = Some(request);
                                ui.ctx().request_repaint_after(Duration::from_millis(100));
                            }
                            Err(error) => self.open_error = Some(error),
                        }
                    }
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
                            if !text.outline.is_empty() {
                                let out_btn = ui
                                    .toggle_value(&mut self.outline_open, "Outline")
                                    .on_hover_text("Toggle document outline / symbols");
                                crate::ui::remember_inspector_control(ui, &out_btn);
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
                    let copy_path = copy_action_button(ui, &pal, true, copied_path, "Copy path");
                    crate::ui::remember_inspector_control(ui, &copy_path);
                    if copy_path.clicked() {
                        copy_clicked = Some(("path", path.clone()));
                    }
                    if let Some(text) = &self.text {
                        let copy = copy_action_button(ui, &pal, true, copied_text, "Copy text");
                        crate::ui::remember_inspector_control(ui, &copy);
                        if copy.clicked() {
                            copy_clicked = Some(("text", text.source.clone()));
                        }
                        let line = self.selected_line.filter(|&line| {
                            !text.source.is_empty() && (1..=text.starts.len()).contains(&line)
                        });
                        let copy_line =
                            copy_action_button(ui, &pal, line.is_some(), copied_line, "Copy line")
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
                if let Some(target) = self.page_target {
                    ui.label(format!("Loading page {}…", target + 1));
                } else if self.text.is_some() || self.texture.is_some() {
                    ui.label("Reloading file…");
                } else {
                    ui.label("Reading file…");
                }
            });
        }
        for error in self.error.iter().chain(self.open_error.iter()) {
            egui::Frame::new()
                .fill(pal.error_bg)
                .stroke(egui::Stroke::new(1.0, pal.error_border))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.colored_label(pal.error_fg, error);
                });
        }
        if self.outline_open {
            if let Some(jump_line) = self.show_outline(ui, &pal) {
                self.markdown_rendered = false;
                self.selected_line = Some(jump_line);
                self.line_input = jump_line.to_string();
                self.location = None;
                self.seek_pending = true;
                self.line_error = None;
            }
        }
        if self.text.is_some() {
            if self.markdown_rendered && lang.is_markdown() {
                self.show_markdown(ui, &pal);
            } else {
                self.show_source(
                    ui,
                    &pal,
                    lang,
                    focus_find_shortcut,
                    focus_line_shortcut,
                    step_shortcut,
                );
            }
        }
        if let Some(texture) = self.texture.clone() {
            let size = texture.size();
            let frame = egui::Frame::new()
                .fill(pal.code_bg)
                .stroke(egui::Stroke::new(1.0, pal.border))
                .corner_radius(egui::CornerRadius::same(7))
                .inner_margin(egui::Margin::same(4));
            let avail =
                (ui.available_size() - frame.total_margin().sum()).max(egui::Vec2::splat(1.0));
            let native = texture.size_vec2() / ui.ctx().pixels_per_point();
            let fit_pct = ((avail.x / native.x)
                .min((avail.y - 36.0).max(40.0) / native.y)
                .min(1.0)
                * 100.0)
                .round()
                .max(1.0) as u32;
            ui.horizontal_wrapped(|ui| {
                let zoom_out = ui.button("−").on_hover_text("Zoom out");
                crate::ui::remember_inspector_control(ui, &zoom_out);
                if zoom_out.clicked() {
                    self.zoom = self.zoom.zoom_out();
                }
                let zoom_text = if self.zoom == ImageZoom::Fit {
                    format!("Fit ({fit_pct}%)")
                } else {
                    self.zoom.to_string()
                };
                let zoom = egui::ComboBox::from_id_salt("local_preview_zoom")
                    .selected_text(zoom_text)
                    .show_ui(ui, |ui| {
                        for option in ImageZoom::OPTIONS {
                            ui.selectable_value(&mut self.zoom, option, option.to_string());
                        }
                    });
                crate::ui::remember_inspector_control(
                    ui,
                    &zoom
                        .response
                        .on_hover_text("Image zoom (Ctrl+Scroll, double-click Fit/100%)"),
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
                let mp = (size[0] as f64 * size[1] as f64) / 1_000_000.0;
                if mp >= 0.1 {
                    draw_meta_chip(ui, &pal, &format!("{:.1} MP", mp), false);
                }
            });
            if self.zoom.is_pixelated() && self.texture_nearest.is_none() {
                if let Some(image) = self.pending_nearest_image.take() {
                    self.texture_nearest = Some(ui.ctx().load_texture(
                        "local-file-preview-nearest",
                        image,
                        egui::TextureOptions::NEAREST,
                    ));
                }
            }
            let active_tex = if self.zoom.is_pixelated() {
                self.texture_nearest.clone().unwrap_or(texture)
            } else {
                texture
            };
            frame.show(ui, |ui| self.show_image(ui, &pal, &active_tex));
        }
        false
    }

    fn show_outline(&self, ui: &mut egui::Ui, pal: &PreviewPalette) -> Option<usize> {
        let text = self.text.as_ref()?;
        if text.outline.is_empty() {
            return None;
        }
        let mut clicked = None;
        egui::Frame::new()
            .fill(pal.surface)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("local_preview_outline", self.content_revision))
                    .max_height(144.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for item in &text.outline {
                            ui.horizontal(|ui| {
                                if item.level > 1 {
                                    ui.add_space(
                                        f32::from(item.level.saturating_sub(1).min(4)) * 10.0,
                                    );
                                }
                                let resp = ui.add(
                                    egui::Button::new(
                                        egui::RichText::new(&item.label).size(10.5).color(pal.body),
                                    )
                                    .frame(false),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format!(":{}", item.line))
                                                .monospace()
                                                .size(9.5)
                                                .color(pal.muted),
                                        );
                                    },
                                );
                                if resp.clicked() {
                                    clicked = Some(item.line);
                                }
                            });
                        }
                    });
            });
        clicked
    }

    fn show_markdown(&mut self, ui: &mut egui::Ui, pal: &PreviewPalette) {
        let Some(text) = &self.text else {
            return;
        };
        let mut copied_code: Option<String> = None;
        egui::Frame::new()
            .fill(pal.surface)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("local_preview_markdown", self.content_revision))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (block_idx, block) in text.markdown_blocks.iter().enumerate() {
                            match block {
                                MdBlock::Heading { level, text } => {
                                    let size = match level {
                                        1 => 16.0,
                                        2 => 14.0,
                                        _ => 12.5,
                                    };
                                    ui.add_space(4.0);
                                    ui.label(markdown_inline_job(
                                        text,
                                        size,
                                        pal.heading,
                                        true,
                                        pal,
                                    ));
                                    if *level <= 2 {
                                        ui.separator();
                                    }
                                }
                                MdBlock::Paragraph(body) => {
                                    ui.label(markdown_inline_job(body, 11.5, pal.body, false, pal));
                                    ui.add_space(4.0);
                                }
                                MdBlock::Bullet(item) => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(markdown_inline_job(
                                            &format!("•  {item}"),
                                            11.5,
                                            pal.body,
                                            false,
                                            pal,
                                        ));
                                    });
                                }
                                MdBlock::Task { checked, text } => {
                                    let prefix = if *checked { "☑" } else { "☐" };
                                    let color = if *checked { pal.muted } else { pal.body };
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(markdown_inline_job(
                                            &format!("{prefix}  {text}"),
                                            11.5,
                                            color,
                                            false,
                                            pal,
                                        ));
                                    });
                                }
                                MdBlock::Ordered { marker, text } => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(8.0);
                                        ui.label(markdown_inline_job(
                                            &format!("{marker}  {text}"),
                                            11.5,
                                            pal.body,
                                            false,
                                            pal,
                                        ));
                                    });
                                }
                                MdBlock::Quote(quote) => {
                                    egui::Frame::new()
                                        .fill(pal.quote_bg)
                                        .stroke(egui::Stroke::new(1.0, pal.quote_border))
                                        .corner_radius(egui::CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(8, 5))
                                        .show(ui, |ui| {
                                            ui.label(markdown_inline_job(
                                                quote,
                                                11.0,
                                                pal.quote_fg,
                                                false,
                                                pal,
                                            ));
                                        });
                                    ui.add_space(4.0);
                                }
                                MdBlock::Code { lang, code } => {
                                    egui::Frame::new()
                                        .fill(pal.code_bg)
                                        .stroke(egui::Stroke::new(1.0, pal.border))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin::same(8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                let tag = if lang.is_empty() {
                                                    "code"
                                                } else {
                                                    lang.as_str()
                                                };
                                                ui.label(
                                                    egui::RichText::new(tag)
                                                        .size(9.5)
                                                        .color(pal.muted),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ui.small_button("Copy").clicked() {
                                                            copied_code = Some(code.clone());
                                                        }
                                                    },
                                                );
                                            });
                                            egui::ScrollArea::horizontal()
                                                .id_salt((
                                                    "md_code",
                                                    self.content_revision,
                                                    block_idx,
                                                ))
                                                .show(ui, |ui| {
                                                    let job = highlighted_code_job(code, lang, pal);
                                                    ui.add(
                                                        egui::Label::new(job)
                                                            .selectable(true)
                                                            .wrap_mode(egui::TextWrapMode::Extend),
                                                    );
                                                });
                                        });
                                    ui.add_space(4.0);
                                }
                                MdBlock::Table { headers, rows } => {
                                    egui::Frame::new()
                                        .fill(pal.code_bg)
                                        .stroke(egui::Stroke::new(1.0, pal.border))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .inner_margin(egui::Margin::same(6))
                                        .show(ui, |ui| {
                                            egui::ScrollArea::horizontal()
                                                .id_salt((
                                                    "md_tbl",
                                                    self.content_revision,
                                                    block_idx,
                                                ))
                                                .show(ui, |ui| {
                                                    egui::Grid::new((
                                                        "md_grid",
                                                        self.content_revision,
                                                        block_idx,
                                                    ))
                                                    .striped(true)
                                                    .spacing([10.0, 4.0])
                                                    .show(ui, |ui| {
                                                        for head in headers {
                                                            ui.label(markdown_inline_job(
                                                                head,
                                                                10.5,
                                                                pal.heading,
                                                                true,
                                                                pal,
                                                            ));
                                                        }
                                                        ui.end_row();
                                                        for row in rows {
                                                            for cell in row {
                                                                ui.label(markdown_inline_job(
                                                                    cell, 10.5, pal.body, false,
                                                                    pal,
                                                                ));
                                                            }
                                                            ui.end_row();
                                                        }
                                                    });
                                                });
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
        if let Some(code) = copied_code {
            ui.ctx().copy_text(code);
        }
    }

    fn show_source(
        &mut self,
        ui: &mut egui::Ui,
        pal: &PreviewPalette,
        lang: Language,
        focus_find_shortcut: bool,
        focus_line_shortcut: bool,
        step_shortcut: Option<(bool, isize)>,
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
            let (input, composing) = crate::edit_guard::field(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.line_input)
                        .id_salt(("local_preview_line", self.content_revision))
                        .hint_text("Line")
                        .char_limit(10)
                        .desired_width(57.0),
                )
            });
            crate::ui::remember_inspector_control(ui, &input);
            if focus_line_shortcut && !composing {
                focus_preview_input(&input, self.line_input.chars().count());
            }
            let button = ui.button("Go to line").on_hover_text("Go to line (Ctrl+G)");
            crate::ui::remember_inspector_control(ui, &button);
            jump = !composing
                && crate::edit_guard::window_focused(ui.ctx())
                && (button.clicked()
                    || (input.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))));
            let find = ui
                .toggle_value(&mut self.find_open, "Find")
                .on_hover_text("Find on this page (Ctrl+F)");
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
                    let (input, composing) = crate::edit_guard::field(ui, |ui| {
                        ui.add(crate::edit_guard::query_widget(
                            egui::TextEdit::singleline(&mut self.find_query)
                                .id_salt(("local_preview_find", self.opening_revision))
                                .hint_text("Find text")
                                .char_limit(256)
                                .desired_width(96.0),
                        ))
                        .on_hover_text(
                            "Find on this page · Enter for next · Shift+Enter for previous",
                        )
                    });
                    crate::ui::remember_inspector_control(ui, &input);
                    if focus_find && !composing {
                        focus_preview_input(&input, self.find_query.chars().count());
                    }
                    let mut match_case = !self.ignore_case;
                    let case = ui.checkbox(&mut match_case, "Match case");
                    let word = ui
                        .checkbox(&mut self.whole_word, "Word")
                        .on_hover_text("Match whole word");
                    crate::ui::remember_inspector_control(ui, &case);
                    crate::ui::remember_inspector_control(ui, &word);
                    if input.changed() || case.changed() || word.changed() {
                        self.ignore_case = !match_case;
                        self.matches.clear_active();
                        self.matches.update_with_options(
                            &text.source,
                            &self.find_query,
                            match_case,
                            self.whole_word,
                        );
                    }
                    let can_step = !composing && crate::edit_guard::window_focused(ui.ctx());
                    let available = can_step && !self.matches.is_empty();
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
                    if !can_step {
                        None
                    } else if previous.clicked() {
                        Some((true, 0))
                    } else if next.clicked() {
                        Some((false, 0))
                    } else if input.lost_focus() && enter {
                        // Keep focus in Find box so repeated Enter steps smoothly through matches.
                        input.request_focus();
                        Some((shift, 0))
                    } else {
                        step_shortcut
                    }
                })
                .inner;
            if let Some(hit) = step.and_then(|(previous, offset)| {
                self.matches.step_by(self.selected_line, previous, offset)
            }) {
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
            ui.label("Requested line is outside this file");
        } else if let Some(location) = &self.location {
            ui.label(location_label(location));
        } else if let Some(line) = target {
            ui.label(format!("Line {line}"));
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
        let mut draw_row = |ui: &mut egui::Ui, index: usize| {
            let row = index + 1;
            let is_selected = target == Some(row);
            let background = if is_selected {
                pal.selected_row_bg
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
                color: pal.code_fg,
                background,
                ..Default::default()
            };
            let gutter = egui::TextFormat {
                color: if is_selected {
                    pal.gutter_active
                } else {
                    pal.gutter
                },
                ..base.clone()
            };
            let mut job = egui::text::LayoutJob::default();
            job.append(&source_gutter(row, digits), 0.0, gutter);
            let entry_state = text.line_states.get(index).copied().unwrap_or_default();
            append_highlighted_line(
                &mut job,
                text.line(index),
                lang,
                entry_state,
                pal.light,
                hits,
                active,
                &base,
            );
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
            .fill(pal.code_bg)
            .stroke(egui::Stroke::new(1.0, pal.border))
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
            self.matches.clear_active();
            self.line_input = row.to_string();
            self.location = None;
            self.line_error = None;
        }
    }

    fn show_image(
        &mut self,
        ui: &mut egui::Ui,
        pal: &PreviewPalette,
        texture: &egui::TextureHandle,
    ) {
        let size = texture.size_vec2();
        // The image origin snaps to a physical pixel, even when a wrapped
        // toolbar leaves a fractional height above the frame.
        let pixels_per_point = ui.ctx().pixels_per_point();
        let available = (ui.available_size() * pixels_per_point)
            .floor()
            .max(egui::Vec2::splat(1.0))
            / pixels_per_point;
        let native = size / pixels_per_point;
        let scale = self.zoom.scale().unwrap_or_else(|| {
            (available.x / native.x)
                .min(available.y / native.y)
                .min(1.0)
        });
        let display = native * scale;
        let mut next_zoom = self.zoom;
        egui::ScrollArea::both()
            .id_salt(("local_preview_image", self.content_revision))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_size();
                let desired = egui::vec2(display.x.max(avail.x), display.y.max(avail.y));
                let (outer, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
                let offset = ((outer.size() - display) * 0.5).max(egui::Vec2::ZERO);
                let img_rect = egui::Rect::from_min_size(outer.min + offset, display);
                if self.checkerboard {
                    paint_checkerboard(ui.painter(), img_rect, ui.clip_rect(), pal);
                }
                ui.put(img_rect, egui::Image::new((texture.id(), display)));
                if resp.double_clicked() {
                    next_zoom = next_zoom.toggle_fit_actual();
                }
                if resp.hovered() {
                    let wheel = ui.input(|i| {
                        if i.modifiers.ctrl || i.modifiers.command {
                            i.smooth_scroll_delta.y
                        } else {
                            0.0
                        }
                    });
                    if wheel > 0.0 {
                        next_zoom = next_zoom.zoom_in();
                    } else if wheel < 0.0 {
                        next_zoom = next_zoom.zoom_out();
                    }
                }
            });
        self.zoom = next_zoom;
    }
}

struct PreviewPalette {
    light: bool,
    surface: egui::Color32,
    code_bg: egui::Color32,
    code_fg: egui::Color32,
    border: egui::Color32,
    heading: egui::Color32,
    body: egui::Color32,
    muted: egui::Color32,
    gutter: egui::Color32,
    gutter_active: egui::Color32,
    selected_row_bg: egui::Color32,
    chip_bg: egui::Color32,
    chip_border: egui::Color32,
    chip_fg: egui::Color32,
    chip_accent_bg: egui::Color32,
    chip_accent_border: egui::Color32,
    chip_accent_fg: egui::Color32,
    warn_bg: egui::Color32,
    warn_border: egui::Color32,
    error_bg: egui::Color32,
    error_border: egui::Color32,
    error_fg: egui::Color32,
    copied_bg: egui::Color32,
    copied_border: egui::Color32,
    copied_fg: egui::Color32,
    quote_bg: egui::Color32,
    quote_border: egui::Color32,
    quote_fg: egui::Color32,
    inline_code_bg: egui::Color32,
    inline_code_fg: egui::Color32,
    checker_a: egui::Color32,
    checker_b: egui::Color32,
}

impl PreviewPalette {
    fn for_ui(ui: &egui::Ui) -> Self {
        if !ui.visuals().dark_mode {
            Self {
                light: true,
                surface: egui::Color32::from_rgb(248, 250, 252),
                code_bg: egui::Color32::from_rgb(244, 246, 250),
                code_fg: egui::Color32::from_rgb(30, 41, 59),
                border: egui::Color32::from_rgb(203, 213, 225),
                heading: egui::Color32::from_rgb(15, 23, 42),
                body: egui::Color32::from_rgb(51, 65, 85),
                muted: egui::Color32::from_rgb(100, 116, 139),
                gutter: egui::Color32::from_rgb(148, 163, 184),
                gutter_active: egui::Color32::from_rgb(180, 83, 9),
                selected_row_bg: egui::Color32::from_rgba_unmultiplied(59, 130, 246, 36),
                chip_bg: egui::Color32::from_rgb(226, 232, 240),
                chip_border: egui::Color32::from_rgb(203, 213, 225),
                chip_fg: egui::Color32::from_rgb(51, 65, 85),
                chip_accent_bg: egui::Color32::from_rgb(219, 234, 254),
                chip_accent_border: egui::Color32::from_rgb(147, 197, 253),
                chip_accent_fg: egui::Color32::from_rgb(29, 78, 216),
                warn_bg: egui::Color32::from_rgb(254, 243, 199),
                warn_border: egui::Color32::from_rgb(217, 119, 6),
                error_bg: egui::Color32::from_rgb(254, 226, 226),
                error_border: egui::Color32::from_rgb(220, 38, 38),
                error_fg: egui::Color32::from_rgb(153, 27, 27),
                copied_bg: egui::Color32::from_rgb(220, 252, 231),
                copied_border: egui::Color32::from_rgb(22, 163, 74),
                copied_fg: egui::Color32::from_rgb(21, 128, 61),
                quote_bg: egui::Color32::from_rgb(241, 245, 249),
                quote_border: egui::Color32::from_rgb(59, 130, 246),
                quote_fg: egui::Color32::from_rgb(71, 85, 105),
                inline_code_bg: egui::Color32::from_rgb(226, 232, 240),
                inline_code_fg: egui::Color32::from_rgb(15, 118, 110),
                checker_a: egui::Color32::from_rgb(226, 232, 240),
                checker_b: egui::Color32::from_rgb(241, 245, 249),
            }
        } else {
            Self {
                light: false,
                surface: egui::Color32::from_rgb(11, 18, 30),
                code_bg: egui::Color32::from_rgb(10, 17, 29),
                code_fg: egui::Color32::from_rgb(215, 226, 242),
                border: egui::Color32::from_rgb(38, 54, 78),
                heading: egui::Color32::from_rgb(236, 242, 252),
                body: egui::Color32::from_rgb(204, 217, 236),
                muted: egui::Color32::from_rgb(142, 160, 188),
                gutter: egui::Color32::from_rgb(104, 122, 148),
                gutter_active: egui::Color32::from_rgb(255, 209, 122),
                selected_row_bg: egui::Color32::from_rgba_unmultiplied(64, 98, 168, 72),
                chip_bg: egui::Color32::from_rgb(23, 36, 56),
                chip_border: egui::Color32::from_rgb(45, 62, 89),
                chip_fg: egui::Color32::from_rgb(169, 187, 214),
                chip_accent_bg: egui::Color32::from_rgb(28, 45, 74),
                chip_accent_border: egui::Color32::from_rgb(68, 100, 156),
                chip_accent_fg: egui::Color32::from_rgb(162, 198, 255),
                warn_bg: egui::Color32::from_rgb(28, 36, 52),
                warn_border: egui::Color32::from_rgb(98, 82, 48),
                error_bg: egui::Color32::from_rgb(46, 24, 34),
                error_border: egui::Color32::from_rgb(122, 54, 74),
                error_fg: egui::Color32::from_rgb(255, 180, 196),
                copied_bg: egui::Color32::from_rgb(24, 58, 46),
                copied_border: egui::Color32::from_rgb(72, 178, 130),
                copied_fg: egui::Color32::from_rgb(154, 242, 198),
                quote_bg: egui::Color32::from_rgb(18, 30, 48),
                quote_border: egui::Color32::from_rgb(76, 112, 186),
                quote_fg: egui::Color32::from_rgb(168, 188, 214),
                inline_code_bg: egui::Color32::from_rgb(22, 34, 54),
                inline_code_fg: egui::Color32::from_rgb(125, 207, 255),
                checker_a: egui::Color32::from_rgb(42, 54, 72),
                checker_b: egui::Color32::from_rgb(26, 35, 48),
            }
        }
    }
}

fn markdown_inline_job(
    text: &str,
    size: f32,
    base_color: egui::Color32,
    bold_base: bool,
    pal: &PreviewPalette,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let prop = egui::FontId::proportional(size);
    let mono = egui::FontId::monospace((size - 0.5).max(9.5));
    for span in parse_markdown_inlines(text) {
        match span {
            MdInline::Plain(s) => job.append(
                &s,
                0.0,
                egui::TextFormat {
                    font_id: prop.clone(),
                    color: base_color,
                    ..Default::default()
                },
            ),
            MdInline::Bold(s) => job.append(
                &s,
                0.0,
                egui::TextFormat {
                    font_id: prop.clone(),
                    color: pal.heading,
                    ..Default::default()
                },
            ),
            MdInline::Italic(s) => job.append(
                &s,
                0.0,
                egui::TextFormat {
                    font_id: prop.clone(),
                    color: base_color,
                    italics: true,
                    ..Default::default()
                },
            ),
            MdInline::Code(s) => job.append(
                &s,
                0.0,
                egui::TextFormat {
                    font_id: mono.clone(),
                    color: pal.inline_code_fg,
                    background: pal.inline_code_bg,
                    ..Default::default()
                },
            ),
            MdInline::Strike(s) => job.append(
                &s,
                0.0,
                egui::TextFormat {
                    font_id: prop.clone(),
                    color: pal.muted,
                    strikethrough: egui::Stroke::new(1.0, pal.muted),
                    ..Default::default()
                },
            ),
        }
    }
    let _ = bold_base;
    job
}

fn highlighted_code_job(code: &str, lang_tag: &str, pal: &PreviewPalette) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::monospace(11.0);
    let base = egui::TextFormat {
        font_id: font,
        color: pal.code_fg,
        ..Default::default()
    };
    let Some(lang) = Language::from_fence_tag(lang_tag) else {
        job.append(code, 0.0, base);
        return job;
    };
    let mut state = LineLexState::default();
    for (idx, line) in code.split('\n').enumerate() {
        if idx > 0 {
            job.append("\n", 0.0, base.clone());
        }
        state = append_highlighted_line(&mut job, line, lang, state, pal.light, &[], None, &base);
    }
    job
}

fn draw_meta_chip(ui: &mut egui::Ui, pal: &PreviewPalette, text: &str, accent: bool) {
    let (fill, stroke, fg) = if accent {
        (
            pal.chip_accent_bg,
            pal.chip_accent_border,
            pal.chip_accent_fg,
        )
    } else {
        (pal.chip_bg, pal.chip_border, pal.chip_fg)
    };
    // Reserve the complete badge in a wrapped toolbar. A frame created in
    // the remaining space can otherwise split "5 lines" across three rows.
    let label = egui::WidgetText::from(egui::RichText::new(text).size(9.5).color(fg)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1));
    ui.allocate_ui(label.size() + frame.total_margin().sum(), |ui| {
        frame.show(ui, |ui| ui.label(label));
    });
}

fn copy_action_button(
    ui: &mut egui::Ui,
    pal: &PreviewPalette,
    enabled: bool,
    copied: bool,
    label: &str,
) -> egui::Response {
    if copied {
        ui.add_enabled(
            enabled,
            egui::Button::new(egui::RichText::new("Copied ✓").color(pal.copied_fg))
                .fill(pal.copied_bg)
                .stroke(egui::Stroke::new(1.0, pal.copied_border)),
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

#[allow(clippy::too_many_arguments)]
fn append_highlighted_line(
    job: &mut egui::text::LayoutJob,
    line: &str,
    lang: Language,
    mut entry_state: LineLexState,
    light: bool,
    hits: &[crate::preview_navigation::Occurrence],
    active: Option<crate::preview_navigation::Occurrence>,
    base: &egui::TextFormat,
) -> LineLexState {
    if line.is_empty() {
        return entry_state;
    }
    let tokens = tokenize_line_stateful(line, lang, &mut entry_state);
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
            let [red, green, blue] = match_background_themed(active == Some(hit), light);
            egui::TextFormat {
                background: egui::Color32::from_rgb(red, green, blue),
                color: egui::Color32::from_rgb(35, 23, 8),
                ..base.clone()
            }
        } else if let Some(tok) = cur_tok.filter(|t| cursor >= t.range.start && next <= t.range.end)
        {
            let [r, g, b] = tok.kind.rgb_for_theme(light);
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
    entry_state
}

fn paint_checkerboard(
    painter: &egui::Painter,
    rect: egui::Rect,
    clip_rect: egui::Rect,
    pal: &PreviewPalette,
) {
    let visible = rect.intersect(clip_rect);
    if !visible.is_positive() {
        return;
    }
    let cell = 10.0;
    painter.rect_filled(visible, 0.0, pal.checker_b);
    let col_start = ((visible.min.x - rect.min.x) / cell).floor().max(0.0) as usize;
    let col_end = ((visible.max.x - rect.min.x) / cell).ceil().max(0.0) as usize;
    let row_start = ((visible.min.y - rect.min.y) / cell).floor().max(0.0) as usize;
    let row_end = ((visible.max.y - rect.min.y) / cell).ceil().max(0.0) as usize;
    for r in row_start..row_end {
        for c in col_start..col_end {
            if (r + c) % 2 == 0 {
                let min = egui::pos2(
                    (rect.min.x + c as f32 * cell).max(visible.min.x),
                    (rect.min.y + r as f32 * cell).max(visible.min.y),
                );
                let max = egui::pos2(
                    (rect.min.x + (c + 1) as f32 * cell).min(visible.max.x),
                    (rect.min.y + (r + 1) as f32 * cell).min(visible.max.y),
                );
                if max.x > min.x && max.y > min.y {
                    painter.rect_filled(egui::Rect::from_min_max(min, max), 0.0, pal.checker_a);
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

fn focus_preview_input(input: &egui::Response, len: usize) {
    input.request_focus();
    let mut state = egui::TextEdit::load_state(&input.ctx, input.id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::default(),
            egui::text::CCursor::new(len),
        )));
    state.store(&input.ctx, input.id);
    input.ctx.request_repaint();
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
    #[cfg(target_os = "linux")]
    fn codex_project_preview_checks_parent_directories_at_confirmation_and_reload() {
        let base = std::env::temp_dir().join(format!("ember-preview-{}", uuid::Uuid::new_v4()));
        let root = base.join("project");
        let source = root.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("demo.rs"), "test").unwrap();
        let mut panel = LocalPreviewPanel::default();
        panel
            .open_project_reference("demo".into(), "src/demo.rs:10:2", &root)
            .unwrap();
        assert!(panel.pending.is_none());
        assert!(!panel.can_open_default());
        let requested = panel.candidate.as_ref().unwrap().clone();
        let loaded = requested
            .clone()
            .read_local(panel.project_root.as_deref(), Some(PageRequest::Open))
            .unwrap();
        assert_eq!(loaded.location.unwrap().line, 10);
        assert_eq!(loaded.path, source.join("demo.rs"));
        let outside = base.join("outside");
        std::fs::rename(&source, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();
        assert!(requested
            .read_local(panel.project_root.as_deref(), Some(PageRequest::Open))
            .is_err());
        assert!(ReadTarget::exact(loaded.path)
            .read_local(Some(&root), Some(PageRequest::Open))
            .is_err());
        assert!(ReadTarget::exact(outside.join("demo.rs"))
            .read_local(Some(&root), Some(PageRequest::Open))
            .is_err());
        std::fs::remove_file(&source).unwrap();
        std::fs::rename(&outside, &source).unwrap();
        std::fs::rename(&root, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();
        assert!(ReadTarget::exact(source.join("demo.rs"))
            .read_local(Some(&root), Some(PageRequest::Open))
            .is_err());
        panel.close();
        assert!(panel.project_root.is_none());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn codex_default_app_requires_a_confirmed_and_unambiguous_local_target() {
        let mut panel = LocalPreviewPanel::default();
        let root = Path::new("/tmp/ember-project");
        for target in ["../out.txt", ".git/config", "/outside.txt", "file.tsx:4"] {
            panel
                .open_project_reference("owner".into(), target, root)
                .unwrap();
            assert!(!panel.can_open_default());
            panel.last_request = panel.candidate.take();
            assert!(!panel.can_open_default(), "{target}");
        }
        panel
            .open_project_reference("owner".into(), "reports/summary.pdf", root)
            .unwrap();
        assert!(!panel.can_open_default());
        panel.last_request = panel.candidate.take();
        panel.error = Some("Decoder unavailable".into());
        assert!(panel.can_open_default());
        let ctx = egui::Context::default();
        assert!(labels(&frame(&mut panel, &ctx, "owner", vec![]))
            .iter()
            .any(|(label, _)| label == "Open in default app"));
        let repeat = egui::Event::Key {
            key: egui::Key::O,
            physical_key: None,
            modifiers: egui::Modifiers::CTRL,
            pressed: true,
            repeat: true,
        };
        assert!(panel.route_shortcut(&repeat, 1, false));
        assert!(
            panel.pending_shortcut.is_none(),
            "holding Ctrl+O must not relaunch"
        );
        let mut press = repeat;
        if let egui::Event::Key { repeat, .. } = &mut press {
            *repeat = false;
        }
        panel.set_escape_owner(false);
        assert!(!panel.route_shortcut(&press, 2, false));
        panel.set_escape_owner(true);
        assert!(panel.route_shortcut(&press, 3, false));
        assert!(matches!(
            panel.pending_shortcut,
            Some((3, PreviewShortcut::OpenDefault))
        ));
        panel.close();
        assert!(!panel.can_open_default());
        panel.open_codex_file("owner".into(), PathBuf::from("relative.txt"));
        assert!(!panel.visible && panel.pending.is_none());
    }

    #[test]
    fn narrow_toolbar_wraps_the_whole_line_count_badge() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let palette = PreviewPalette::for_ui(ui);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(ui.available_width() - 25.0);
                draw_meta_chip(ui, &palette, "5 lines", false);
            });
        });
        output.textures_delta.clear();
        let label = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "5 lines" => Some(text),
                _ => None,
            })
            .expect("line count is visible");
        assert_eq!(label.galley.rows.len(), 1);
    }

    #[test]
    fn fitted_page_stays_inside_the_image_frame() {
        for size in [[1024, 200], [256, 1024]] {
            let ctx = egui::Context::default();
            let texture = ctx.load_texture(
                "page",
                egui::ColorImage::filled(size, egui::Color32::WHITE),
                egui::TextureOptions::LINEAR,
            );
            let mut panel = LocalPreviewPanel {
                visible: true,
                session_id: "owner".into(),
                path: PathBuf::from("/tmp/report.pdf"),
                texture: Some(texture),
                ..Default::default()
            };
            let output = frame(&mut panel, &ctx, "owner", vec![]);
            let (clip, page) = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect) if rect.brush.is_some() => {
                        Some((shape.clip_rect, rect.rect))
                    }
                    _ => None,
                })
                .expect("image is painted");
            assert!(clip.contains_rect(page), "{page:?} clipped by {clip:?}");
        }
    }

    #[test]
    fn codex_worker_opens_verified_markdown_in_the_originating_inspector() {
        let path = std::env::temp_dir().join(format!("ember-{}.md", uuid::Uuid::new_v4()));
        std::fs::write(&path, "# Native preview\n\nReview me").unwrap();
        let ctx = egui::Context::default();
        let mut panel = LocalPreviewPanel::default();
        panel.open_codex_file("owner".into(), path.clone());
        assert!(panel.pending.is_some() && panel.candidate.is_none());
        for _ in 0..400 {
            panel.poll(&ctx);
            if panel.pending.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::remove_file(&path).unwrap();
        assert!(
            panel.pending.is_none() && panel.error.is_none(),
            "{:?}",
            panel.error
        );
        assert!(panel.markdown_rendered && panel.can_open_default());
        assert!(labels(&frame(&mut panel, &ctx, "other", vec![])).is_empty());
        let labels = labels(&frame(&mut panel, &ctx, "owner", vec![]));
        assert!(labels.iter().any(|(text, _)| text.contains("Review me")));
        assert!(labels.iter().any(|(text, _)| text == "Open in default app"));
    }

    #[test]
    fn document_navigation_requires_focus_and_keeps_shortcuts_out_of_the_terminal() {
        use egui::{Key, Modifiers};
        let mut panel = LocalPreviewPanel::default();
        let file = PathBuf::from("/tmp/preview.pdf");
        panel.present("owner".into(), &file);
        panel.origin = Origin::VerifiedCodexFile;
        panel.last_request = Some(ReadTarget::exact(file));
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            modifiers,
            pressed: true,
            repeat: false,
        };
        let next = key(Key::PageDown, Modifiers::ALT);
        let jump = key(Key::J, Modifiers::CTRL);
        assert!(!panel.route_shortcut(&next, 0, false));
        assert!(!panel.route_shortcut(&jump, 0, true));
        panel.page = Some(DocumentPage {
            rendered: true,
            index: 2,
            count: 5,
            label: "PDF".into(),
        });
        panel.set_escape_owner(false);
        assert!(!panel.route_shortcut(&jump, 0, false));
        assert!(!panel.route_shortcut(&key(Key::J, Modifiers::NONE), 0, true));
        assert!(!panel.route_shortcut(&key(Key::J, Modifiers::CTRL | Modifiers::SHIFT), 0, true));
        panel.set_escape_owner(true);
        assert!(panel.route_shortcut(&jump, 0, false));
        assert!(matches!(
            panel.pending_shortcut.take(),
            Some((0, PreviewShortcut::GoToPage))
        ));
        for (button, target) in [
            (Key::PageUp, 1),
            (Key::PageDown, 3),
            (Key::Home, 0),
            (Key::End, 4),
        ] {
            let event = key(button, Modifiers::ALT);
            panel.set_escape_owner(false);
            assert!(!panel.route_shortcut(&event, 1, false));
            panel.set_escape_owner(true);
            assert!(!panel.route_shortcut(&key(button, Modifiers::NONE), 1, false));
            assert!(!panel.route_shortcut(
                &key(button, Modifiers::ALT | Modifiers::SHIFT),
                1,
                false
            ));
            assert!(panel.route_shortcut(&event, 1, false));
            assert_eq!(panel.page_target.take(), Some(target));
        }
        let reload = key(Key::R, Modifiers::CTRL);
        panel.set_escape_owner(false);
        assert!(!panel.route_shortcut(&reload, 2, false));
        panel.set_escape_owner(true);
        assert!(panel.route_shortcut(&reload, 2, false));
        assert!(matches!(
            panel.pending_shortcut.take(),
            Some((2, PreviewShortcut::Reload))
        ));
        panel.page.as_mut().unwrap().index = 4;
        assert!(panel.route_shortcut(&next, 3, false));
        assert!(panel.page_target.is_none());
        let (_tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        assert!(panel.route_shortcut(&key(Key::Home, Modifiers::ALT), 4, false));
        assert_eq!(panel.page_target, Some(0));
        assert!(panel.route_shortcut(&jump, 4, true));
        assert!(matches!(
            panel.pending_shortcut.take(),
            Some((4, PreviewShortcut::GoToPage))
        ));
        panel.page.as_mut().unwrap().count = 1;
        assert!(!panel.route_shortcut(&jump, 4, true));
        panel.close();
        assert!(panel.page_target.is_none());
        assert!(!panel.route_shortcut(&next, 5, true));
    }

    #[test]
    fn page_bursts_fold_in_order_and_reversing_preserves_the_committed_page() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), Path::new("/tmp/preview.cbz"));
        panel.page = Some(DocumentPage {
            rendered: true,
            index: 0,
            count: 9,
            label: "CBZ".into(),
        });
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            modifiers: Modifiers::ALT,
            pressed: true,
            repeat: false,
        };
        for button in [Key::PageDown, Key::PageDown, Key::PageDown, Key::PageUp] {
            assert!(panel.route_shortcut(&key(button), 0, false));
        }
        assert_eq!(panel.page_target, Some(2));
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        for button in [Key::End, Key::PageDown, Key::PageUp] {
            assert!(panel.route_shortcut(&key(button), 1, false));
        }
        assert_eq!(panel.page_target, Some(7));
        assert!(panel.route_shortcut(&key(Key::Home), 2, false));
        let revision = panel.content_revision;
        tx.send(Ok(LoadedPreview {
            page: Some(DocumentPage {
                rendered: true,
                index: 2,
                count: 9,
                label: "CBZ".into(),
            }),
            path: panel.path.clone(),
            location: None,
            remote: None,
            content: crate::local_preview::PreviewContent::Text("superseded".into()),
        }))
        .unwrap();
        panel.poll(&ctx);
        assert_eq!(panel.content_revision, revision);
        assert_eq!(panel.page.as_ref().unwrap().index, 0);
        assert!(panel.text.is_none() && panel.error.is_none());
        assert!(panel.pending.is_none() && panel.page_target.is_none());
    }

    #[test]
    fn jump_and_buttons_retarget_one_busy_reader() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), Path::new("/tmp/preview.cbz"));
        panel.page = Some(DocumentPage {
            rendered: true,
            index: 0,
            count: 9,
            label: "CBZ".into(),
        });
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        panel.page_target = Some(1);
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        let pos = labels(&output)
            .into_iter()
            .find(|(label, _)| label == "Next")
            .unwrap()
            .1
            + egui::vec2(3.0, 3.0);
        let button = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(
            &mut panel,
            &ctx,
            "owner",
            vec![Event::PointerMoved(pos), button(true), button(false)],
        );
        assert_eq!(panel.page_target, Some(2));
        for (input, target) in [("6", 5), ("99", 5)] {
            panel.pending_shortcut = Some((ctx.cumulative_frame_nr(), PreviewShortcut::GoToPage));
            frame(&mut panel, &ctx, "owner", vec![]);
            frame(
                &mut panel,
                &ctx,
                "owner",
                vec![
                    Event::Text(input.into()),
                    Event::Key {
                        key: Key::Enter,
                        physical_key: None,
                        modifiers: Modifiers::NONE,
                        pressed: true,
                        repeat: false,
                    },
                ],
            );
            assert_eq!(panel.page_target, Some(target));
        }
        panel.page_target = Some(8);
        panel.pending_shortcut = Some((ctx.cumulative_frame_nr(), PreviewShortcut::GoToPage));
        frame(&mut panel, &ctx, "owner", vec![]);
        let up = Event::Key {
            key: Key::ArrowUp,
            physical_key: None,
            modifiers: Modifiers::NONE,
            pressed: true,
            repeat: false,
        };
        frame(&mut panel, &ctx, "owner", vec![up; 4]);
        assert_eq!(panel.page_target, Some(8));
        assert_eq!(panel.page.as_ref().unwrap().index, 0);
        tx.send(Err("Read failed".into())).unwrap();
        panel.poll(&ctx);
        assert!(panel.pending.is_none() && panel.page_target.is_none());
        assert!(panel.error.is_some());
    }

    #[test]
    fn jump_shortcut_selects_the_whole_page_number() {
        let ctx = egui::Context::default();
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), Path::new("/tmp/preview.csv"));
        panel.page = Some(DocumentPage {
            rendered: true,
            index: 11,
            count: 321,
            label: "CSV".into(),
        });
        panel.text = Some(PreviewText::new("sample".into(), Language::Plain));
        frame(&mut panel, &ctx, "owner", vec![]);
        panel.pending_shortcut = Some((ctx.cumulative_frame_nr(), PreviewShortcut::GoToPage));
        frame(&mut panel, &ctx, "owner", vec![]);
        let draft = frame(
            &mut panel,
            &ctx,
            "owner",
            vec![egui::Event::Text("123".into())],
        );
        assert!(labels(&draft).iter().any(|(label, _)| label == "123"));
        assert_eq!(panel.page.as_ref().unwrap().index, 11);

        // The draft now has one more digit than the committed page.
        panel.pending_shortcut = Some((ctx.cumulative_frame_nr(), PreviewShortcut::GoToPage));
        frame(&mut panel, &ctx, "owner", vec![]);
        let edited = frame(
            &mut panel,
            &ctx,
            "owner",
            vec![egui::Event::Text("3".into())],
        );
        assert!(labels(&edited).iter().any(|(label, _)| label == "3"));
        assert_eq!(panel.page.as_ref().unwrap().index, 11);
    }

    #[test]
    fn codex_reference_never_displays_serialized_notebook_outputs_on_decode_failure() {
        let path = std::env::temp_dir().join(format!("{}.IPYNB", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"cells":[{"cell_type":"code","outputs":["hidden"]}]}"#,
        )
        .unwrap();
        let loaded = ReadTarget::exact(path.clone()).read_local(None, Some(PageRequest::Open));
        std::fs::remove_file(path).unwrap();
        assert!(loaded.is_err(), "malformed notebook opened as raw text");
    }

    #[test]
    fn preview_keeps_rendered_csv_when_the_first_page_is_being_written() {
        let ctx = egui::Context::default();
        let wait = |panel: &mut LocalPreviewPanel| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while panel.pending.is_some() {
                panel.poll(&ctx);
                assert!(Instant::now() < deadline, "preview read timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let path = std::env::temp_dir().join(format!("{}.csv", uuid::Uuid::new_v4()));
        let mut panel = LocalPreviewPanel::default();
        let rows = "id,label\n".to_owned() + &"1,saved\n".repeat(201);
        std::fs::write(&path, &rows).unwrap();
        panel.open_codex_file("owner".into(), path.clone());
        wait(&mut panel);
        assert_eq!(panel.page.as_ref().unwrap().count, 2);
        let original = panel.text.as_ref().unwrap().source.clone();
        panel.selected_line = Some(2);
        std::fs::write(&path, "id,label\n1,\"unfinished\n").unwrap();
        panel.start_read();
        wait(&mut panel);
        assert!(
            panel.error.is_some(),
            "incomplete write replaced a valid table"
        );
        assert_eq!(panel.page.as_ref().unwrap().count, 2);
        assert_eq!(panel.text.as_ref().unwrap().source, original);
        assert_eq!(panel.selected_line, Some(2));
        std::fs::write(&path, rows.replace("saved", "ready")).unwrap();
        panel.read_page(1);
        wait(&mut panel);
        std::fs::remove_file(path).unwrap();
        assert!(panel.error.is_none() && panel.selected_line.is_none());
        assert_eq!(panel.page.as_ref().unwrap().index, 1);
        assert!(panel.text.as_ref().unwrap().source.contains("ready"));
    }

    #[test]
    fn first_page_after_shrink_replaces_the_old_page_and_clears_its_selection() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("ember-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, "short").unwrap();
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), &path);
        panel.origin = Origin::VerifiedCodexFile;
        panel.last_request = Some(ReadTarget::exact(path.clone()));
        panel.page = Some(DocumentPage {
            rendered: true,
            index: 3,
            count: 4,
            label: "Source".into(),
        });
        panel.selected_line = Some(8);
        panel.start_read();
        panel.page_target = Some(2);
        for _ in 0..400 {
            panel.poll(&ctx);
            if panel.pending.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::remove_file(&path).unwrap();
        assert!(panel.pending.is_none() && panel.error.is_none());
        assert!(panel.page_target.is_none());
        let page = panel.page.as_ref().unwrap();
        assert_eq!((page.index, page.count), (0, 1));
        assert_eq!(panel.text.as_ref().unwrap().source, "short");
        assert!(panel.selected_line.is_none());
    }

    #[test]
    fn opener_failure_is_scoped_to_the_visible_document_and_preserves_read_errors() {
        let ctx = egui::Context::default();
        let path = std::env::temp_dir().join(format!("missing-{}.pdf", uuid::Uuid::new_v4()));
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), &path);
        panel.origin = Origin::VerifiedCodexFile;
        panel.last_request = Some(ReadTarget::exact(path.clone()));
        panel.error = Some("Decoder unavailable".into());
        // A missing path fails in the worker before launching a desktop app.
        panel.pending_open = Some(codex_document::open_default(&path).unwrap());
        for _ in 0..100 {
            panel.poll(&ctx);
            if panel.pending_open.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(panel.pending_open.is_none());
        let error = panel
            .open_error
            .as_deref()
            .expect("open failure")
            .to_owned();
        let visible = labels(&frame(&mut panel, &ctx, "owner", vec![]));
        assert!(visible.iter().any(|(text, _)| text == &error));
        assert!(visible
            .iter()
            .any(|(text, _)| text == "Decoder unavailable"));
        panel.pending_open = Some(codex_document::open_default(&path).unwrap());
        panel.present("other".into(), Path::new("/tmp/other.pdf"));
        panel.poll(&ctx);
        assert!(panel.pending_open.is_none() && panel.open_error.is_none());
    }

    #[test]
    fn leaving_a_searchable_listing_for_a_picture_does_not_consume_escape() {
        let ctx = egui::Context::default();
        let mut panel = LocalPreviewPanel {
            session_id: "owner".into(),
            visible: true,
            path: PathBuf::from("/tmp/book.cbz"),
            find_open: true,
            find_query: "cover".into(),
            text: Some(PreviewText::new("cover.png".into(), Language::Plain)),
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        tx.send(Ok(LoadedPreview {
            page: Some(DocumentPage {
                rendered: true,
                index: 0,
                count: 2,
                label: "CBZ".into(),
            }),
            path: panel.path.clone(),
            location: None,
            remote: None,
            content: crate::local_preview::PreviewContent::Image(egui::ColorImage::filled(
                [2, 2],
                egui::Color32::RED,
            )),
        }))
        .unwrap();
        panel.poll(&ctx);
        assert!(panel.texture.is_some() && panel.text.is_none());
        assert_eq!(panel.find_query, "cover");
        assert!(
            panel.dismiss_escape(),
            "hidden Find must not consume Escape"
        );
        assert!(!panel.visible);
    }

    #[test]
    fn paged_document_keeps_last_successful_page_when_navigation_fails() {
        let ctx = egui::Context::default();
        let path = PathBuf::from("/tmp/preview.pdf");
        let mut panel = LocalPreviewPanel::default();
        panel.present("owner".into(), &path);
        panel.origin = Origin::VerifiedCodexFile;
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        tx.send(Ok(LoadedPreview {
            page: Some(DocumentPage {
                rendered: true,
                index: 1,
                count: 3,
                label: "PDF".into(),
            }),
            path,
            location: None,
            remote: None,
            content: crate::local_preview::PreviewContent::Image(egui::ColorImage::filled(
                [2, 2],
                egui::Color32::RED,
            )),
        }))
        .unwrap();
        let output = frame(&mut panel, &ctx, "owner", vec![]);
        let visible = labels(&output);
        // The editable page number is drawn separately from its prefix and suffix.
        assert!(visible
            .windows(3)
            .any(|items| items[0].0 == "Page " && items[1].0 == "2" && items[2].0 == " / 3"));
        for expected in ["Previous", "Next", "Open in default app"] {
            assert!(
                visible.iter().any(|(label, _)| label == expected),
                "{visible:?}"
            );
        }
        let (tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        tx.send(Err("Cannot decode next page".into())).unwrap();
        panel.poll(&ctx);
        assert_eq!(panel.page.as_ref().unwrap().index, 1);
        assert!(panel.texture.is_some() && panel.error.is_some());
        panel.close();
        assert!(panel.page.is_none() && !panel.can_open_default());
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
        let text = PreviewText::new("α\r\n界\n".into(), Language::Plain);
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
    fn find_panel() -> LocalPreviewPanel {
        let source = "界abc 界abc\nno hit\n界abc\n界abc";
        let mut panel = LocalPreviewPanel {
            visible: true,
            session_id: "owner".into(),
            path: PathBuf::from("/tmp/preview.txt"),
            text: Some(PreviewText::new(source.into(), Language::Plain)),
            find_open: true,
            find_query: "界abc".into(),
            ..Default::default()
        };
        panel.matches.update(source, &panel.find_query, true);
        panel
    }

    fn preview_key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn preview_find_bursts_match_separate_frames_in_both_directions() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let mut panel = find_panel();
        panel.selected_line = Some(2);
        let next = preview_key(Key::F3, Modifiers::NONE);
        let prev = preview_key(Key::F3, Modifiers::SHIFT);
        assert!(!panel.route_shortcut(&next, 0, false));
        assert!(!panel.route_shortcut(&preview_key(Key::F3, Modifiers::CTRL), 0, true));
        for (keys, line, start) in [
            (vec![&prev, &next], 3, 0),
            (vec![&next, &next, &next], 1, 7),
            (vec![&prev, &prev, &next], 1, 0),
            (vec![&prev, &prev], 3, 0),
        ] {
            for event in keys {
                assert!(panel.route_shortcut(event, ctx.cumulative_frame_nr(), true));
            }
            frame(&mut panel, &ctx, "owner", vec![]);
            let hit = panel.matches.active().unwrap();
            assert_eq!((hit.line, hit.start), (line, start));
            assert_eq!(panel.selected_line, Some(line));
        }
        // A hidden inspector must not replay keys from an earlier frame.
        assert!(panel.route_shortcut(&next, ctx.cumulative_frame_nr(), true));
        frame(&mut panel, &ctx, "other", vec![]);
        frame(&mut panel, &ctx, "owner", vec![]);
        assert_eq!(panel.matches.status(), "Match 3 of 4");
    }

    #[test]
    fn preview_find_and_line_start_clean_after_closing_with_an_ime_draft() {
        use egui::{Event, ImeEvent, Key, Modifiers};

        for (key, value) in [(Key::F, "hit"), (Key::G, "3")] {
            let ctx = egui::Context::default();
            let mut panel = find_panel();
            let focus = |panel: &mut LocalPreviewPanel| {
                assert!(panel.route_shortcut(
                    &preview_key(key, Modifiers::CTRL),
                    ctx.cumulative_frame_nr(),
                    true,
                ));
                frame(panel, &ctx, "owner", vec![]);
                ctx.memory(|memory| memory.focused()).unwrap()
            };
            let first = focus(&mut panel);
            frame(
                &mut panel,
                &ctx,
                "owner",
                vec![Event::Ime(ImeEvent::Preedit {
                    text: "文".into(),
                    active_range_chars: None,
                })],
            );
            assert!(crate::edit_guard::has_preedit(&ctx, first));

            // Reopen the same path before the IME sends a commit or cancel.
            panel.close();
            ctx.memory_mut(|memory| memory.stop_text_input());
            frame(&mut panel, &ctx, "owner", vec![]);
            panel.present("owner".into(), std::path::Path::new("/tmp/preview.txt"));
            panel.text = find_panel().text;
            let reopened = focus(&mut panel);
            assert!(!crate::edit_guard::has_preedit(&ctx, reopened));
            frame(&mut panel, &ctx, "owner", vec![Event::Text(value.into())]);
            assert_eq!(
                if key == Key::F {
                    &panel.find_query
                } else {
                    &panel.line_input
                },
                value,
            );
        }
    }

    #[test]
    fn preview_find_starts_each_page_without_skipping_its_first_match() {
        let ctx = egui::Context::default();
        let mut panel = find_panel();
        let page = |index| DocumentPage {
            rendered: true,
            index,
            count: 2,
            label: "Log".to_owned(),
        };
        panel.page = Some(page(0));
        panel.matches.step(None, false);
        panel.selected_line = Some(1);
        let deliver = |index, panel: &mut LocalPreviewPanel| {
            let (tx, rx) = mpsc::sync_channel(1);
            panel.pending = Some((panel.content_revision, rx));
            tx.send(Ok(LoadedPreview {
                page: Some(page(index)),
                path: panel.path.clone(),
                location: None,
                remote: None,
                content: crate::local_preview::PreviewContent::Text(
                    "界abc here\n界abc there".into(),
                ),
            }))
            .unwrap();
            panel.poll(&ctx);
        };
        deliver(0, &mut panel);
        assert_eq!(panel.matches.status(), "Match 1 of 2");
        deliver(1, &mut panel);
        assert_eq!(panel.matches.status(), "2 matches");
        assert_eq!(panel.matches.step(None, false).unwrap().line, 1);
    }

    #[test]
    fn preview_find_shortcuts_follow_the_active_inspector_and_do_not_replay() {
        let mut panel = find_panel();
        panel.origin = Origin::VerifiedCodexFile;
        panel.last_request = Some(ReadTarget::exact(panel.path.clone()));
        let key = preview_key(egui::Key::F, egui::Modifiers::CTRL);
        let step = preview_key(egui::Key::F3, egui::Modifiers::NONE);
        panel.set_escape_owner(true);
        assert!(panel.route_shortcut(&key, 0, false));
        assert!(matches!(
            panel.pending_shortcut.take(),
            Some((0, PreviewShortcut::Find))
        ));
        let (_tx, rx) = mpsc::sync_channel(1);
        panel.pending = Some((panel.content_revision, rx));
        assert!(panel.route_shortcut(&step, 1, true));
        assert!(panel.pending_shortcut.is_none());
        panel.set_escape_owner(false);
        assert!(!panel.route_shortcut(&key, 2, false));
        assert!(!panel.route_shortcut(&step, 2, false));
    }

    #[test]
    fn preview_find_and_line_shortcuts_replace_the_previous_value() {
        let ctx = egui::Context::default();
        let mut panel = find_panel();
        panel.line_input = "1".to_string();
        for (key, replacement) in [(egui::Key::F, "hit"), (egui::Key::G, "3")] {
            assert!(panel.route_shortcut(
                &preview_key(key, egui::Modifiers::CTRL),
                ctx.cumulative_frame_nr(),
                true
            ));
            frame(&mut panel, &ctx, "owner", vec![]);
            frame(
                &mut panel,
                &ctx,
                "owner",
                vec![egui::Event::Text(replacement.into())],
            );
        }
        assert_eq!(panel.find_query, "hit");
        assert_eq!(panel.matches.status(), "1 match");
        assert_eq!(panel.line_input, "3");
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
            text: Some(PreviewText::new(
                format!("{line}\r\nnext row\n"),
                Language::Plain,
            )),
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
            text: Some(PreviewText::new(source, Language::Plain)),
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
            page: None,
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
        assert!(!panel.can_open_default());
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
            page: None,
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
        panel.text = Some(PreviewText::new("old content".into(), Language::Plain));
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
            page: None,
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
