mod body_accessibility;
mod cell_galleys;
pub(crate) mod chat;
mod kitty_textures;
pub(crate) mod wallpaper;
use crate::color;
use crate::gpu;
use crate::search::SearchMatch;
use crate::terminal::{
    clamp_terminal_dimensions, DisplayPoint, HistoryProjection, ProjectedViewport,
    ProjectionCacheKey, ProjectionLayoutKey, TerminalState,
};
use crate::theme::ThemeExt as _;
use egui::{Color32, FontId, Response, Ui, Vec2};
use jterm_engine::input::{
    encode_kitty_text_press, kitty_extended_function_report, kitty_named_report, KeyboardLocks,
    KittyEventType, KittyKeyReport, Modifiers as WireModifiers, KITTY_DISAMBIGUATE,
    KITTY_REPORT_ALL_KEYS, KITTY_REPORT_ALTERNATE_KEYS, KITTY_REPORT_EVENT_TYPES,
};
#[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
pub(crate) use kitty_textures::vaapi::setup as vaapi_setup;
pub use kitty_textures::VideoTextureFrame;
pub(crate) use kitty_textures::WindowStreamAudio;
use smallvec::SmallVec;
use std::borrow::Cow;

/// Called before starting the built-in player, only for visible streams.
/// A trusted host can claim `take_stream_input` on first use and decode on
/// a worker. Return a valid frame (or poster) on every subsequent call, or
/// return None *without* claiming the stream to use the built-in decoder.
/// PTY bytes cannot register this callback. Never block the UI thread.
pub type VideoTextureProvider = std::sync::Arc<
    dyn Fn(
            &egui_wgpu::RenderState,
            &jterm_core::inline_media::InlineRaster,
            std::time::Instant,
        ) -> Option<VideoTextureFrame>
        + Send
        + Sync,
>;

/// Kitty reserves the lower half of the i32 z-index range for images that
/// must sit beneath non-default cell backgrounds. Other negative values sit
/// above cell backgrounds but below glyphs and decorations.
#[derive(Clone, Copy)]
enum KittyImageLayer {
    BelowCellBackgrounds,
    BelowText,
    AboveText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageAction {
    Open,
    Copy,
}

impl ImageAction {
    fn for_pointer(modifiers: egui::Modifiers, link: bool) -> Option<Self> {
        if modifiers.is_none() {
            Some(Self::Open)
        } else if !link && modifiers.matches_exact(egui::Modifiers::CTRL) && !modifiers.mac_cmd {
            Some(Self::Copy)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct ImagePress {
    revision: u64,
    origin: egui::Pos2,
    action: ImageAction,
}

// Use event-time modifiers on both edges. A fast Ctrl-click may release
// Ctrl before this frame is painted, or drag away and back in one frame.
fn image_gesture(
    pending: &mut Option<ImagePress>,
    events: &[egui::Event],
    revision: u64,
    visible: egui::Rect,
    link_at: impl Fn(egui::Pos2) -> bool,
) -> Option<ImageAction> {
    let mut clicked = None;
    for event in events {
        match *event {
            egui::Event::PointerButton {
                button: egui::PointerButton::Primary,
                pressed,
                pos,
                modifiers,
            } => {
                let action = ImageAction::for_pointer(modifiers, modifiers.ctrl && link_at(pos))
                    .filter(|_| visible.contains(pos));
                if pressed {
                    *pending = action.map(|action| ImagePress {
                        revision,
                        origin: pos,
                        action,
                    });
                } else if let Some(press) = pending.take() {
                    if press.revision == revision
                        && press.origin.distance(pos) <= 4.0
                        && Some(press.action) == action
                    {
                        clicked = action;
                    }
                }
            }
            egui::Event::PointerMoved(pos)
                if pending.is_some_and(|p| p.origin.distance(pos) > 4.0) =>
            {
                *pending = None;
            }
            egui::Event::WindowFocused(false)
            | egui::Event::PointerGone
            | egui::Event::MouseWheel { .. } => {
                *pending = None;
            }
            _ => {}
        }
    }
    clicked
}

impl KittyImageLayer {
    const BACKGROUND_CUTOFF: i32 = i32::MIN / 2;

    fn contains(self, z_index: i32) -> bool {
        match self {
            Self::BelowCellBackgrounds => z_index < Self::BACKGROUND_CUTOFF,
            Self::BelowText => (Self::BACKGROUND_CUTOFF..0).contains(&z_index),
            Self::AboveText => z_index >= 0,
        }
    }
}

/// Per-column ligature override produced by shaping a printable-ASCII run.
#[derive(Clone, Copy)]
enum LigOverride {
    /// This column is the anchor of a shaped (possibly multi-cell) glyph.
    Glyph {
        region: gpu::font_backend::GlyphRegion,
    },
    /// This column is consumed by a ligature anchored at an earlier column;
    /// suppress its foreground glyph (background/underline stay per-cell).
    Covered,
}

fn snapped_span(origin: f32, index: usize, cell_size: f32) -> (f32, f32) {
    let start = (origin + index as f32 * cell_size).round();
    let end = (origin + (index + 1) as f32 * cell_size).round();
    (start, (end - start).max(1.0))
}

fn hovered_link_color() -> Color32 {
    Color32::from_rgb(100, 200, 255)
}

// One physical span per row of the Ctrl-hovered reference, including wraps.
// The full detection list stays available for hit testing and selection only.
fn link_hint_rows(
    links: &[crate::link::Link],
    hovered: Option<&crate::link::Link>,
    rows: usize,
) -> Vec<std::ops::Range<usize>> {
    let Some(target) = hovered else {
        return Vec::new();
    };
    let mut hints = vec![0..0; rows];
    for link in links.iter().filter(|link| target.same_reference(link)) {
        if let Some(span) = hints.get_mut(link.line) {
            *span = link.col_start..link.col_end;
        }
    }
    hints
}

fn mark_link_hint_changes(
    dirty: &mut [bool],
    previous: &[std::ops::Range<usize>],
    current: &[std::ops::Range<usize>],
) {
    // The old reference may no longer occur in the current link list.
    if previous.is_empty() && current.is_empty() {
        return;
    }
    for (row, changed) in dirty.iter_mut().enumerate() {
        *changed |= previous.get(row).filter(|span| !span.is_empty())
            != current.get(row).filter(|span| !span.is_empty());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewportSearchMatch {
    source: crate::search::SearchMatch,
    col_start: usize,
    col_end: usize,
}

/// Both renderers visit columns in increasing order, possibly skipping wide
/// continuations or covered cells. Keep the union of hits and the active hit
/// separately so a preceding, overlapping literal cannot mask the active one.
struct RowHighlights<'a> {
    remaining: &'a [ViewportSearchMatch],
    active: Option<SearchMatch>,
    end: usize,
    active_end: usize,
}

impl<'a> RowHighlights<'a> {
    fn new(row: &'a [ViewportSearchMatch], active: Option<SearchMatch>) -> Self {
        Self {
            remaining: row,
            active,
            end: 0,
            active_end: 0,
        }
    }

    fn at(&mut self, col: usize) -> Option<Color32> {
        while let Some(hit) = self.remaining.first().filter(|hit| hit.col_start <= col) {
            self.end = self.end.max(hit.col_end);
            if self.active == Some(hit.source) {
                self.active_end = hit.col_end;
            }
            self.remaining = &self.remaining[1..];
        }
        (col < self.end).then(|| {
            let [r, g, b] = crate::preview_navigation::match_background(col < self.active_end);
            Color32::from_rgb(r, g, b)
        })
    }
}

const FIND_INK: Color32 = Color32::from_rgb(35, 23, 8);

fn viewport_search_candidates<'a>(
    terminal: &TerminalState,
    viewport: &ProjectedViewport,
    matches: &'a [crate::search::SearchMatch],
    rows: usize,
) -> SmallVec<[&'a [SearchMatch]; 32]> {
    let mut candidates = SmallVec::new();
    if matches.is_empty() || !viewport.is_available() {
        return candidates;
    }
    if viewport.is_transformed() {
        if matches.len() <= rows || !terminal.search_projection_source_is_current(viewport) {
            candidates.push(matches);
            return candidates;
        }
        // A reflowed display row can contain multiple sources and a docked
        // prompt can be far from the visible history. Look up each actual
        // source line without sweeping the gap between them.
        let mut source_lines: SmallVec<[u64; 128]> = viewport.visible_search_line_ids().collect();
        source_lines.sort_unstable();
        source_lines.dedup();
        let mut remaining = matches;
        for line in source_lines {
            let first = remaining.partition_point(|matched| matched.line_id < line);
            let from_line = &remaining[first..];
            let count = from_line.partition_point(|matched| matched.line_id == line);
            if count > 0 {
                candidates.push(&from_line[..count]);
            }
            remaining = &from_line[count..];
            if remaining.is_empty() {
                break;
            }
        }
    } else if terminal.viewport_buffer_mapping_is_exact() {
        let top = terminal.viewport_top_line_id();
        let first = matches.partition_point(|matched| matched.line_id < top);
        let visible = &matches[first..];
        let count = visible.partition_point(|matched| matched.line_id - top < rows as u64);
        if count > 0 {
            candidates.push(&visible[..count]);
        }
    }
    candidates
}

fn viewport_search_map(
    terminal: &TerminalState,
    viewport: &ProjectedViewport,
    candidates: &[&[SearchMatch]],
    rows: usize,
) -> Vec<Vec<ViewportSearchMatch>> {
    let mut map = vec![Vec::new(); rows];
    for &search_match in candidates.iter().flat_map(|range| range.iter()) {
        if let Some((row, col_start, col_end)) = search_match
            .projected_span(terminal, viewport)
            .filter(|(row, _, _)| *row < rows)
        {
            map[row].push(ViewportSearchMatch {
                source: search_match,
                col_start,
                col_end,
            });
        }
    }
    // The identity viewport already follows buffer order. A transformed
    // viewport may project multiple sources onto one display row.
    if viewport.is_transformed() {
        for row in &mut map {
            row.sort_unstable_by_key(|hit| hit.col_start);
        }
    }
    map
}

fn cursor_rect(
    rect: egui::Rect,
    row: usize,
    col: usize,
    char_width: f32,
    line_height: f32,
) -> egui::Rect {
    let (x, width) = snapped_span(rect.left(), col, char_width);
    let (y, height) = snapped_span(rect.top(), row, line_height);
    egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(width, height))
}

struct PreeditPaint {
    galley: std::sync::Arc<egui::Galley>,
    origin: egui::Pos2,
    chip: egui::Rect,
    clip: egui::Rect,
    candidate: egui::Rect,
}

impl PreeditPaint {
    fn paint(self, painter: &egui::Painter) {
        let painter = painter.with_clip_rect(self.clip);
        painter.rect_filled(self.chip, 3, Color32::from_rgb(231, 237, 253));
        painter.galley(self.origin, self.galley, Color32::WHITE);
        painter.rect_filled(self.candidate, 0.0, Color32::from_rgb(40, 52, 76));
    }
}

/// Consume the integration's Unicode-character range before painting the same
/// composition. winit byte offsets have already been converted by egui-winit.
/// A range has no direction, so its trailing edge is the candidate caret.
/// Missing or malformed ranges retain the previous end-of-text fallback.
pub fn apply_terminal_preedit_event(
    terminal: &mut crate::terminal::TerminalState,
    event: &egui::ImeEvent,
) {
    let egui::ImeEvent::Preedit {
        text,
        active_range_chars,
    } = event
    else {
        return;
    };
    if text.is_empty() {
        terminal.ime_enabled = false;
        terminal.clear_preedit();
    } else {
        let count = text.chars().count();
        let cursor = active_range_chars
            .as_ref()
            .filter(|range| range.start <= range.end && range.end <= count)
            .map_or(count, |range| range.end);
        terminal.ime_enabled = true;
        // Keep the draft's allocation as pinyin grows. A repeated draft
        // may still move the candidate caret, so always publish the cursor.
        let mut draft = std::mem::take(&mut terminal.preedit_text);
        if draft != *text {
            draft.clone_from(text);
        }
        terminal.set_preedit(draft, cursor);
    }
}

/// Place the real composition beside its projected caret without acquiring any
/// layout space. A one-line input body must use its caret line, never a nearby
/// command header or the shared toolbar.
fn preedit_paint(
    ui: &Ui,
    caret: egui::Rect,
    clip: egui::Rect,
    text: &str,
    preedit_cursor: usize,
    font_size: f32,
) -> Option<PreeditPaint> {
    if !caret.is_finite() || !clip.is_finite() || !caret.intersects(clip) || !clip.is_positive() {
        return None;
    }
    let galley = ui.painter().layout_no_wrap(
        format!("➜ {text}"),
        FontId::monospace(font_size),
        Color32::from_rgb(40, 52, 76),
    );
    let size = galley.size();
    if size.y > clip.height() || clip.width() <= 4.0 {
        return None;
    }
    let padding_y = ((clip.height() - size.y) * 0.5).min(1.0);
    let height = size.y + 2.0 * padding_y;
    let width = (size.x + 16.0).min(clip.width());
    let x = (caret.left() - 2.0).clamp(clip.left(), (clip.right() - width).max(clip.left()));
    let y = if caret.bottom() + height <= clip.bottom() {
        caret.bottom()
    } else if caret.top() - height >= clip.top() {
        caret.top() - height
    } else {
        caret
            .top()
            .clamp(clip.top(), (clip.bottom() - height).max(clip.top()))
    };
    let chip = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height));
    let composition_cursor = galley.pos_from_cursor(egui::text::CCursor::new(
        2 + preedit_cursor.min(text.chars().count()),
    ));
    // Long compositions scroll their model caret into this same body. The
    // model text and the terminal's native caret are never changed.
    let text_width = (width - 4.0).max(0.0);
    let scroll_x = (composition_cursor.left() - text_width).max(0.0);
    let origin = chip.min + egui::vec2(2.0 - scroll_x, padding_y);
    let candidate_x = (origin.x + composition_cursor.left()).clamp(clip.left(), clip.right() - 1.0);
    let candidate =
        egui::Rect::from_min_size(egui::pos2(candidate_x, origin.y), egui::vec2(1.0, size.y));
    Some(PreeditPaint {
        galley,
        origin,
        chip,
        clip,
        candidate,
    })
}

pub(crate) fn grid_position_from_content(
    pos: egui::Pos2,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    let clamped_x = (pos.x - content_rect.left()).clamp(0.0, content_rect.width().max(0.0));
    let clamped_y = (pos.y - content_rect.top()).clamp(0.0, content_rect.height().max(0.0));

    let col = if char_width > 0.0 {
        ((clamped_x / char_width) as usize).min(cols.saturating_sub(1))
    } else {
        0
    };
    let row = if line_height > 0.0 {
        ((clamped_y / line_height) as usize).min(rows.saturating_sub(1))
    } else {
        0
    };

    (row, col)
}

/// Local text selection owns a rich glyph at its physical head; application
/// mouse reporting retains the untouched physical-column mapper.
fn native_rich_selection_point(
    viewport: &ProjectedViewport,
    rich: bool,
    (row, col): (usize, usize),
) -> (usize, usize) {
    if rich
        && col > 0
        && viewport
            .cells()
            .get(row)
            .and_then(|r| r.get(col))
            .is_some_and(|c| c.flags.wide_continuation())
        && viewport
            .cells()
            .get(row)
            .and_then(|r| r.get(col - 1))
            .is_some_and(|c| c.flags.wide())
    {
        (row, col - 1)
    } else {
        (row, col)
    }
}

/// Normalize a semantic anchor onto the physical row that actually holds it.
///
/// `column == cols` is a PENDING-WRAP sentinel recorded at the width in effect
/// at the time, not a real column, so the row half must be resolved by the one
/// shared rule the raw chrome path uses — [`crate::block_mode::prompt_row_line_id`].
/// Dividing by the CURRENT `cols` instead made the two paths disagree about
/// which row owns a card as soon as the pane was resized, which the projected
/// path now reaches on the first scrolled-back line.
///
/// A residual ambiguity is out of scope here and predates block chrome: after
/// the pane WIDENS, a sentinel recorded at the old width is indistinguishable
/// from a real mid-row column, so both paths place such an anchor one row
/// early. Fixing that needs the recording width on `CommandRecord`.
fn normalized_block_anchor(line_id: u64, column: usize, cols: usize) -> (u64, usize) {
    let row = crate::block_mode::prompt_row_line_id(line_id, column, cols);
    let normalized_column = if row == line_id { column } else { 0 };
    (row, normalized_column)
}

fn block_header_contains(range: Option<((u64, usize), (u64, usize))>, point: (u64, usize)) -> bool {
    range.is_some_and(|(start, end)| start <= point && point < end)
}

fn semantic_block_header_range(
    has_command: bool,
    complete: bool,
    prompt_start: crate::terminal::BufferAnchor,
    command_start: Option<crate::terminal::BufferAnchor>,
    output_start: Option<crate::terminal::BufferAnchor>,
    cols: usize,
) -> Option<((u64, usize), (u64, usize))> {
    if has_command {
        command_start
            .zip(output_start)
            .and_then(|(_command_start, output_start)| {
                let start =
                    normalized_block_anchor(prompt_start.line_id, prompt_start.column, cols);
                let end = normalized_block_anchor(output_start.line_id, output_start.column, cols);
                (start < end).then_some((start, end))
            })
    } else if complete {
        let row =
            crate::block_mode::prompt_row_line_id(prompt_start.line_id, prompt_start.column, cols);
        Some(((row, 0), (row.saturating_add(1), 0)))
    } else {
        None
    }
}

fn block_press_gesture(
    modifiers: egui::Modifiers,
    header: bool,
) -> Option<crate::block_mode::BlockSelectionGesture> {
    if modifiers.shift && modifiers.ctrl {
        Some(crate::block_mode::BlockSelectionGesture::Toggle)
    } else if modifiers.shift {
        Some(crate::block_mode::BlockSelectionGesture::Extend)
    } else if header {
        Some(crate::block_mode::BlockSelectionGesture::Plain)
    } else {
        None
    }
}

fn context_target_after_pointer_frame(
    current: Option<String>,
    secondary_pressed: bool,
    pressed_target: Option<&str>,
) -> Option<String> {
    if secondary_pressed {
        pressed_target.map(str::to_owned)
    } else {
        current
    }
}

fn local_selection_capture_after_press(
    current_terminal: Option<usize>,
    rendered_terminal: usize,
    mouse_reporting: bool,
    interaction_enabled: bool,
    hovered: bool,
    primary_pressed: bool,
    shift: bool,
) -> Option<usize> {
    if !interaction_enabled {
        None
    } else if hovered && primary_pressed {
        (!mouse_reporting || shift).then_some(rendered_terminal)
    } else if current_terminal == Some(rendered_terminal) {
        current_terminal
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum TerminalFrame {
    Live,
    Retained { inline_text: bool },
}

impl TerminalFrame {
    fn permits_selection(self, live_input: bool) -> bool {
        match self {
            Self::Live => live_input,
            Self::Retained { inline_text } => inline_text,
        }
    }
}

fn should_clear_selection_on_click(
    local_selection_enabled: bool,
    ctrl_held: bool,
    clicked: bool,
    double_clicked: bool,
    triple_clicked: bool,
    dragging_scrollbar: bool,
    pointer_in_content: bool,
) -> bool {
    local_selection_enabled
        && !ctrl_held
        && clicked
        && !double_clicked
        && !triple_clicked
        && !dragging_scrollbar
        && pointer_in_content
}

/// Whether a primary press may arm the family click-to-caret tracker.
///
/// Anything else belongs to selection, card chrome, scrollbar, or a
/// mouse-reporting application. The tracker still waits for release, and
/// leaving the pressed cell turns the gesture into a drag.
fn click_cursor_press_is_plain(
    interaction_enabled: bool,
    pointer_in_content: bool,
    dragging_scrollbar: bool,
    modifiers: egui::Modifiers,
    app_owns_mouse: bool,
    block_header_owns_press: bool,
    summary_owns_press: bool,
) -> bool {
    interaction_enabled
        && pointer_in_content
        && !dragging_scrollbar
        && !(modifiers.ctrl
            || modifiers.alt
            || modifiers.shift
            || modifiers.mac_cmd
            || modifiers.command)
        && !app_owns_mouse
        && !block_header_owns_press
        && !summary_owns_press
}

fn display_cell_from_content(
    pos: egui::Pos2,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    cols: usize,
    rows: usize,
) -> jterm_core::click_cursor::Cell {
    let (row, col) =
        grid_position_from_content(pos, content_rect, char_width, line_height, cols, rows);
    jterm_core::click_cursor::Cell::new(row as i64, col as i64)
}

/// Bare modifier presses carry state but no bytes in the supported terminal
/// keyboard protocols. Keep this contract shared with ordered app dispatch.
pub(crate) fn is_modifier_only_key(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::ShiftLeft
            | egui::Key::ShiftRight
            | egui::Key::ControlLeft
            | egui::Key::ControlRight
            | egui::Key::AltLeft
            | egui::Key::AltRight
            | egui::Key::SuperLeft
            | egui::Key::SuperRight
    )
}

// Keep GUI and platform aliases at the edge; the engine sees logical keys.
pub(crate) fn normalized_key(key: egui::Key) -> jterm_engine::input::Key {
    use jterm_engine::input::Key;
    match key {
        egui::Key::ArrowUp => Key::ArrowUp,
        egui::Key::ArrowDown => Key::ArrowDown,
        egui::Key::ArrowRight => Key::ArrowRight,
        egui::Key::ArrowLeft => Key::ArrowLeft,
        egui::Key::Home => Key::Home,
        egui::Key::End => Key::End,
        egui::Key::Insert => Key::Insert,
        egui::Key::Delete => Key::Delete,
        egui::Key::PageUp => Key::PageUp,
        egui::Key::PageDown => Key::PageDown,
        egui::Key::F1 => Key::F1,
        egui::Key::F2 => Key::F2,
        egui::Key::F3 => Key::F3,
        egui::Key::F4 => Key::F4,
        egui::Key::F5 => Key::F5,
        egui::Key::F6 => Key::F6,
        egui::Key::F7 => Key::F7,
        egui::Key::F8 => Key::F8,
        egui::Key::F9 => Key::F9,
        egui::Key::F10 => Key::F10,
        egui::Key::F11 => Key::F11,
        egui::Key::F12 => Key::F12,
        egui::Key::Enter => Key::Enter,
        egui::Key::Escape => Key::Escape,
        egui::Key::Backspace => Key::Backspace,
        egui::Key::Tab => Key::Tab,
        egui::Key::A => Key::Character('a'),
        egui::Key::B => Key::Character('b'),
        egui::Key::C => Key::Character('c'),
        egui::Key::D => Key::Character('d'),
        egui::Key::E => Key::Character('e'),
        egui::Key::F => Key::Character('f'),
        egui::Key::G => Key::Character('g'),
        egui::Key::H => Key::Character('h'),
        egui::Key::I => Key::Character('i'),
        egui::Key::J => Key::Character('j'),
        egui::Key::K => Key::Character('k'),
        egui::Key::L => Key::Character('l'),
        egui::Key::M => Key::Character('m'),
        egui::Key::N => Key::Character('n'),
        egui::Key::O => Key::Character('o'),
        egui::Key::P => Key::Character('p'),
        egui::Key::Q => Key::Character('q'),
        egui::Key::R => Key::Character('r'),
        egui::Key::S => Key::Character('s'),
        egui::Key::T => Key::Character('t'),
        egui::Key::U => Key::Character('u'),
        egui::Key::V => Key::Character('v'),
        egui::Key::W => Key::Character('w'),
        egui::Key::X => Key::Character('x'),
        egui::Key::Y => Key::Character('y'),
        egui::Key::Z => Key::Character('z'),
        egui::Key::Num0 => Key::Character('0'),
        egui::Key::Num1 => Key::Character('1'),
        egui::Key::Num2 => Key::Character('2'),
        egui::Key::Num3 => Key::Character('3'),
        egui::Key::Num4 => Key::Character('4'),
        egui::Key::Num5 => Key::Character('5'),
        egui::Key::Num6 => Key::Character('6'),
        egui::Key::Num7 => Key::Character('7'),
        egui::Key::Num8 => Key::Character('8'),
        egui::Key::Num9 => Key::Character('9'),
        _ => Key::Unidentified,
    }
}

pub(crate) fn normalized_modifiers(modifiers: egui::Modifiers) -> jterm_engine::input::Modifiers {
    jterm_engine::input::Modifiers {
        shift: modifiers.shift,
        alt: modifiers.alt,
        ctrl: modifiers.ctrl,
        super_key: modifiers.command && !modifiers.ctrl,
    }
}

fn key_to_terminal_sequence(
    key: egui::Key,
    modifiers: egui::Modifiers,
    application_cursor_keys: bool,
    backarrow_mode: bool,
) -> Option<Cow<'static, str>> {
    // The functional-key family carries its modifiers as a CSI parameter, so it
    // must be encoded before the guard below: returning None there is what used
    // to make Ctrl+Left send zero bytes.
    if let Some(sequence) = legacy_function_key_sequence(key, modifiers, application_cursor_keys) {
        return Some(sequence);
    }

    // The remaining keys encode to a bare control byte with no room for a
    // modifier parameter. Their modified chords belong to the shortcut table and
    // to the Ctrl+letter mapping in `handle_keyboard_input`, so staying silent
    // here keeps one keypress from being delivered twice.
    if modifiers.ctrl || modifiers.alt || modifiers.mac_cmd || modifiers.command_only() {
        return None;
    }

    match key {
        egui::Key::Enter => Some(Cow::Borrowed("\r")),
        egui::Key::Escape => Some(Cow::Borrowed("\x1b")),
        egui::Key::Backspace => Some(Cow::Borrowed(
            jterm_engine::input::legacy_backspace_sequence(backarrow_mode, false),
        )),
        egui::Key::Tab => {
            if modifiers.shift {
                Some(Cow::Borrowed("\x1b[Z")) // Shift+Tab -> backtab (CSI Z)
            } else {
                Some(Cow::Borrowed("\t"))
            }
        }
        _ => None,
    }
}

/// Occupancy/copy provenance does not change painted rendition. Keep every
/// visual or protected/wide flag conservative when exposing raw ASCII rows.
fn plain_body_cell(cell: &crate::terminal::TerminalCell) -> bool {
    cell.flags.is_plain_text()
        && cell.foreground == crate::terminal::Color::Default
        && cell.background == crate::terminal::Color::Default
        && cell.hyperlink_id == crate::terminal::HyperlinkId::NONE
        && cell.character.is_ascii()
        && !cell.character.is_ascii_control()
}

/// Unmodified wheel arrows use the same native key encoders as a real key.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "Native alternate-screen wheel input")
)]
pub(crate) fn alternate_scroll_arrow_bytes(
    up: bool,
    flags: u16,
    report_all: bool,
    app_cursor: bool,
) -> Option<Vec<u8>> {
    let key = if up {
        egui::Key::ArrowUp
    } else {
        egui::Key::ArrowDown
    };
    let flags = flags | if report_all { KITTY_REPORT_ALL_KEYS } else { 0 };
    if let Some(bytes) = kitty_named_key_press(key, egui::Modifiers::NONE, flags) {
        return Some(bytes);
    }
    key_to_terminal_sequence(key, egui::Modifiers::NONE, app_cursor, false)
        .map(|bytes| bytes.as_bytes().to_vec())
}

/// Encode the legacy xterm/terminfo functional-key family: cursor keys, the
/// editing block, and F1-F12. A held modifier becomes the standard xterm
/// parameter (`1 + shift + 2*alt + 4*ctrl + 8*meta`) instead of being dropped —
/// without it Ctrl+Left/Ctrl+Right, the word-wise motions every shell binds,
/// produced no bytes at all.
///
/// Each arm also spells out its unmodified bytes verbatim. That redundancy is
/// deliberate: applications look these up through terminfo, so an unmodified
/// press (SS3 form under DECCKM included) must stay byte-identical.
/// Main-screen Page keys belong exclusively to the host reading viewport.
/// Alternate-screen applications retain plain Page keys; Shift is the explicit
/// scrollback override. Modified application shortcuts never move both owners.
pub(crate) fn viewport_owns_page_key(
    key: egui::Key,
    modifiers: egui::Modifiers,
    alt_screen: bool,
) -> bool {
    matches!(key, egui::Key::PageUp | egui::Key::PageDown)
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.command
        && !modifiers.mac_cmd
        && (!alt_screen || modifiers.shift)
}

fn legacy_function_key_sequence(
    key: egui::Key,
    modifiers: egui::Modifiers,
    application_cursor_keys: bool,
) -> Option<Cow<'static, str>> {
    // Shift+Page remains a host scrollback gesture, not a wire protocol rule.
    if modifiers.shift
        && !modifiers.ctrl
        && !modifiers.alt
        && matches!(key, egui::Key::PageUp | egui::Key::PageDown)
    {
        return None;
    }
    jterm_engine::input::legacy_function_key_sequence(
        normalized_key(key),
        normalized_modifiers(modifiers),
        application_cursor_keys,
    )
}

pub(crate) fn pty_text_payload(text: &str) -> Option<Cow<'_, str>> {
    fn allowed(character: char) -> bool {
        !character.is_control()
            && !jterm_core::review_input::is_visual_spoofing_character(character)
    }
    if text.is_empty() {
        return None;
    }
    let Some(first_filtered) = text.find(|character| !allowed(character)) else {
        return Some(Cow::Borrowed(text));
    };
    let mut filtered = String::from(&text[..first_filtered]);
    filtered.extend(
        text[first_filtered..]
            .chars()
            .filter(|&character| allowed(character)),
    );
    (!filtered.is_empty()).then_some(Cow::Owned(filtered))
}

/// A native press matched to the terminal's admitted input batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutedKeyPress {
    pub event: usize,
    pub text: Option<usize>,
    pub encoding: NativeKeyEncoding,
    pub before_event: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeKeyEncoding {
    Application([u8; 3]),
    Center,
    Kitty(Vec<u8>),
    Lifecycle(KittyRoutedEvent),
    /// Keep the ordinary text path for press and repeat, but identify key-up.
    TextRelease(winit::keyboard::PhysicalKey, KittyKeyReport),
    SuppressText,
}

/// A report with a physical identity, admitted in raw event order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyRoutedEvent {
    pub physical_key: winit::keyboard::PhysicalKey,
    pub event: KittyEventType,
    pub report: Option<KittyKeyReport>,
    pub modifiers: WireModifiers,
    pub locks: KeyboardLocks,
    pub associates_text: bool,
}

#[derive(Clone, Default)]
pub(crate) struct HeldKittyKeys(
    smallvec::SmallVec<[(winit::keyboard::PhysicalKey, KittyKeyReport); 8]>,
);

impl HeldKittyKeys {
    /// After rejecting a paste only releases of keys from the accepted
    /// prefix may still go to the PTY. Never introduce a new press here.
    #[allow(dead_code, reason = "Used by the native application")]
    pub(crate) fn release_after_paste(
        &mut self,
        keys: &[RoutedKeyPress],
        boundary: usize,
        flags: u16,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        for press in keys {
            if self.is_empty() {
                break;
            }
            if press.event > boundary {
                if let NativeKeyEncoding::Lifecycle(key) = &press.encoding {
                    if key.event == KittyEventType::Release {
                        key.append(&mut bytes, self, flags, None);
                    }
                }
            }
        }
        bytes
    }

    fn admit(&mut self, physical: winit::keyboard::PhysicalKey, report: KittyKeyReport) {
        if let Some((_, held)) = self.0.iter_mut().find(|(key, _)| *key == physical) {
            *held = report;
        } else if eframe::NativeKeyEvent::has_physical_identity(physical) {
            self.0.push((physical, report));
        }
    }

    #[allow(dead_code, reason = "Native keyboard state checks for held keys")]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[allow(dead_code, reason = "Native key release must match an admitted press")]
    pub fn contains(&self, physical: winit::keyboard::PhysicalKey) -> bool {
        self.0.iter().any(|(key, _)| *key == physical)
    }
}

impl KittyRoutedEvent {
    fn append(
        &self,
        input: &mut Vec<u8>,
        held: &mut HeldKittyKeys,
        flags: u16,
        text: Option<&str>,
    ) -> bool {
        let held_index = |held: &HeldKittyKeys| {
            held.0
                .iter()
                .position(|(physical, _)| *physical == self.physical_key)
        };
        let report = match self.event {
            KittyEventType::Press => {
                let Some(report) = self.report else {
                    return false;
                };
                held.admit(self.physical_key, report);
                report
            }
            KittyEventType::Repeat => {
                let Some(repeat) = self.report else {
                    return false;
                };
                let Some(index) = held_index(held) else {
                    // A shortcut, focus change or old mode can own the press.
                    return true;
                };
                held.0[index].1.with_repeat_alternate(repeat)
            }
            KittyEventType::Release => {
                let Some(index) = held_index(held) else {
                    return true;
                };
                held.0.swap_remove(index).1
            }
        };
        if let Some(bytes) = report.encode(self.event, self.modifiers, self.locks, flags, text) {
            input.extend_from_slice(&bytes);
        }
        true
    }
}

impl RoutedKeyPress {
    fn append(
        &self,
        input: &mut Vec<u8>,
        held: &mut HeldKittyKeys,
        flags: u16,
        events: &[egui::Event],
    ) -> bool {
        match &self.encoding {
            NativeKeyEncoding::Application(sequence) => input.extend_from_slice(sequence),
            NativeKeyEncoding::Center => input.extend_from_slice(b"\x1b[E"),
            NativeKeyEncoding::Kitty(report) => input.extend_from_slice(report),
            NativeKeyEncoding::TextRelease(physical, report) => {
                if matches!(events.get(self.text.unwrap_or(self.event)),
                    Some(egui::Event::Text(text)) if pty_text_payload(text).is_some())
                {
                    held.admit(*physical, *report);
                }
                return false;
            }
            NativeKeyEncoding::SuppressText => {}
            NativeKeyEncoding::Lifecycle(key) => {
                let text = if key.associates_text
                    && !self.before_event
                    && flags & jterm_engine::input::KITTY_REPORT_ASSOCIATED_TEXT != 0
                {
                    match events.get(self.text.unwrap_or(self.event)) {
                        Some(egui::Event::Text(text)) => pty_text_payload(text),
                        _ => None,
                    }
                } else {
                    None
                };
                return key.append(input, held, flags, text.as_deref());
            }
        }
        true
    }
}

/// Text belongs to this key only until another text-producing input begins.
/// Use the OS character, rather than guessing a US-layout shifted digit.
fn paired_printable_key_text(events: &[egui::Event], key_index: usize) -> Option<(usize, char)> {
    for (index, event) in events.iter().enumerate().skip(key_index + 1) {
        match event {
            egui::Event::Text(text) => {
                let mut characters = text.chars();
                let character = characters.next()?;
                return (characters.next().is_none()
                    && !character.is_control()
                    && !jterm_core::review_input::is_visual_spoofing_character(character))
                .then_some((index, character));
            }
            egui::Event::Key { pressed: true, .. }
            | egui::Event::Paste(_)
            | egui::Event::Ime(_) => return None,
            _ => {}
        }
    }
    None
}

fn consumed_key_name(key: egui::Key, modifiers: egui::Modifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.mac_cmd || (modifiers.command && !modifiers.ctrl) {
        parts.push("Cmd");
    }
    parts.push(match key {
        egui::Key::Insert => "Insert",
        egui::Key::C => "C",
        egui::Key::V => "V",
        egui::Key::X => "X",
        egui::Key::Plus => "Plus",
        egui::Key::Equals => "Equals",
        egui::Key::Minus => "Minus",
        egui::Key::Num0 => "0",
        _ => return String::new(),
    });
    parts.join("+")
}

// Keep logical and native keys in the same order without relying on either
// toolkit's enum discriminants. These keys have no legacy terminal binding.
pub(crate) const EXTENDED_FUNCTION_KEYS: [(winit::keyboard::NamedKey, egui::Key); 23] = {
    use egui::Key;
    use winit::keyboard::NamedKey as Native;
    [
        (Native::F13, Key::F13),
        (Native::F14, Key::F14),
        (Native::F15, Key::F15),
        (Native::F16, Key::F16),
        (Native::F17, Key::F17),
        (Native::F18, Key::F18),
        (Native::F19, Key::F19),
        (Native::F20, Key::F20),
        (Native::F21, Key::F21),
        (Native::F22, Key::F22),
        (Native::F23, Key::F23),
        (Native::F24, Key::F24),
        (Native::F25, Key::F25),
        (Native::F26, Key::F26),
        (Native::F27, Key::F27),
        (Native::F28, Key::F28),
        (Native::F29, Key::F29),
        (Native::F30, Key::F30),
        (Native::F31, Key::F31),
        (Native::F32, Key::F32),
        (Native::F33, Key::F33),
        (Native::F34, Key::F34),
        (Native::F35, Key::F35),
    ]
};

fn kitty_named_key_press(
    key: egui::Key,
    modifiers: egui::Modifiers,
    flags: u16,
) -> Option<Vec<u8>> {
    let modifiers = normalized_modifiers(modifiers);
    let report = match normalized_key(key) {
        jterm_engine::input::Key::Unidentified => {
            let index = EXTENDED_FUNCTION_KEYS
                .iter()
                .position(|&(_, logical)| logical == key)?;
            kitty_extended_function_report(13 + index as u8, flags)?
        }
        key => kitty_named_report(key, modifiers, flags)?,
    };
    report.encode(
        KittyEventType::Press,
        modifiers,
        KeyboardLocks::default(),
        flags,
        None,
    )
}

fn kitty_encode_key_event(
    key: egui::Key,
    modifiers: egui::Modifiers,
    keyboard_flags: u16,
) -> Option<String> {
    jterm_engine::input::kitty_encode_key_event(
        normalized_key(key),
        normalized_modifiers(modifiers),
        keyboard_flags,
    )
}

fn xterm_encode_modify_other_keys(
    key: egui::Key,
    modifiers: egui::Modifiers,
    modify_other_keys: u16,
    format_other_keys: u16,
    report_all_keys: bool,
    text_character: Option<char>,
) -> Option<String> {
    jterm_engine::input::xterm_encode_modify_other_keys(
        normalized_key(key),
        normalized_modifiers(modifiers),
        modify_other_keys,
        format_other_keys,
        report_all_keys,
        text_character,
    )
}

/// Per-frame owned snapshot of one visible command block, used for both the
/// gutter click hit test and the chrome painting.
struct BlockChromeEntry {
    id: String,
    span: crate::block_mode::VisibleBlockSpan,
    viewport_top_line_id: u64,
    cols: usize,
    /// Prompt/command header range in normalized continuous-grid coordinates.
    /// Output begins at the exclusive end, including a same-row column split.
    header_range: Option<((u64, usize), (u64, usize))>,
    /// Exact inclusive header cells in a transformed viewport. `None` is a
    /// fail-closed answer, not permission to fall back to raw scroll geometry.
    projected_header_range: Option<(DisplayPoint, DisplayPoint)>,
    projected_geometry: bool,
    metadata_row: Option<usize>,
    metadata_projection: Option<ProjectionCacheKey>,
    /// Whether `span.first_row` is a real terminal row rather than a synthetic
    /// projected row (a collapsed summary or padding). The badge fallback onto
    /// a block's first VISIBLE row is only honest on a real row: a synthetic
    /// row's cells are all blank, so the blank-cell guard cannot see the
    /// summary label that `draw_collapsed_summaries` paints there afterwards.
    first_row_is_raw: bool,
    outcome: crate::block_mode::BlockOutcome,
    start_mark_seen: bool,
    completion_provenance: crate::block_mode::CompletionProvenance,
    /// The newest incomplete semantic record owns the live input/running
    /// surface. It receives the accent card independently of block selection.
    live: bool,
    selected: bool,
    active: bool,
    bookmarked: bool,
    hovered: bool,
    duration_ms: Option<u64>,
    /// Finish time, appended to the badge while the block is selected.
    finished_at: Option<std::time::SystemTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnifiedQuickActionKind {
    CopyCommand,
    ActionsMenu,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct UnifiedQuickActionLayout {
    copy_rect: Option<egui::Rect>,
    menu_rect: egui::Rect,
    cluster_left: f32,
}

fn unified_row_chars(grid: &[Vec<crate::terminal::TerminalCell>], row: usize) -> Vec<char> {
    grid.get(row)
        .map(|cells| {
            cells
                .iter()
                .map(|cell| {
                    if cell.flags.wide_continuation() {
                        '\u{fffd}'
                    } else {
                        cell.character
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn previous_buffer_cell(
    boundary: (u64, usize),
    cols: usize,
) -> Option<crate::terminal::BufferAnchor> {
    if boundary.1 > 0 {
        return Some(crate::terminal::BufferAnchor {
            line_id: boundary.0,
            column: boundary.1 - 1,
        });
    }
    (boundary.0 > 0 && cols > 0).then_some(crate::terminal::BufferAnchor {
        line_id: boundary.0 - 1,
        column: cols - 1,
    })
}

fn projected_header_contains(
    range: Option<(DisplayPoint, DisplayPoint)>,
    point: DisplayPoint,
) -> bool {
    range.is_some_and(|(start, end)| start <= point && point <= end)
}

fn unified_bookmark_y(rect: egui::Rect, preferred: f32) -> Option<f32> {
    // A fractional scroll can expose less than one marker diameter.
    let (min, max) = (rect.top() + 3.0, rect.bottom() - 3.0);
    (min <= max).then(|| preferred.clamp(min, max))
}

/// Compute `(center, dot_radius, halo_radius)` for a Unified left-rail
/// bookmark indicator so neither the dot nor its halo ever intrudes into
/// column-0 terminal cells (`content_left`).
fn unified_rail_bookmark_indicator(
    rail_rect: egui::Rect,
    content_left: f32,
    y: f32,
) -> Option<(egui::Pos2, f32, f32)> {
    let max_right = content_left - 0.5;
    let rail_left = rail_rect.left().max(0.0);
    let available = max_right - rail_left;
    if !available.is_finite() || available < 2.0 {
        return None;
    }
    let dot_radius = (available * 0.42).clamp(1.25, 2.25);
    let cx = rail_rect
        .center()
        .x
        .clamp(rail_left + dot_radius, max_right - dot_radius);
    let clearance = (max_right - cx).min(cx).max(dot_radius);
    let halo_radius = (dot_radius + 1.0).min(clearance);
    Some((egui::pos2(cx, y), dot_radius, halo_radius))
}

/// Guard Unified left-rail click-to-select and hover cues strictly to the
/// left-gutter lane (`x < content_rect.left()`), never competing with column-0
/// native text selection, drag selection, alt-screen, or app mouse reporting.
fn unified_rail_hit_allowed(
    interaction_enabled: bool,
    mouse_enabled: bool,
    alt_screen: bool,
    dragging: bool,
    pos: egui::Pos2,
    content_rect: egui::Rect,
) -> bool {
    interaction_enabled
        && !mouse_enabled
        && !alt_screen
        && !dragging
        && pos.x >= (content_rect.left() - 6.0).max(0.0)
        && pos.x < content_rect.left()
        && pos.y >= content_rect.top()
        && pos.y <= content_rect.bottom()
}

/// Keep semantic outcome badges legible on Ember's dark glass context-menu
/// surface even when a light terminal theme uses dark ANSI ink colors.
fn popup_readable_outcome_color(
    color: Color32,
    outcome: crate::block_mode::BlockOutcome,
) -> Color32 {
    let luminance = 0.2126 * f32::from(color.r())
        + 0.7152 * f32::from(color.g())
        + 0.0722 * f32::from(color.b());
    if luminance >= 115.0 {
        color
    } else {
        match outcome {
            crate::block_mode::BlockOutcome::Success => Color32::from_rgb(88, 214, 152),
            crate::block_mode::BlockOutcome::Failed(_) => Color32::from_rgb(245, 118, 128),
            crate::block_mode::BlockOutcome::Unknown => Color32::from_rgb(245, 194, 108),
            crate::block_mode::BlockOutcome::Prompt
            | crate::block_mode::BlockOutcome::Running
            | crate::block_mode::BlockOutcome::Background => {
                crate::glass_shell::rgba(crate::glass_shell::token::ACCENT_TOP)
            }
        }
    }
}

fn projected_span_edge_flags(
    prompt: Option<DisplayPoint>,
    next_prompt: Option<DisplayPoint>,
    first_row: usize,
    last_row: usize,
) -> (bool, bool) {
    let starts = prompt.is_some_and(|point| point.row == first_row);
    // `next.column == 0` is deliberate and pinned by
    // `projected_header_and_edge_geometry_fail_closed_when_clipped`: a next
    // prompt that begins mid-row means the previous block's own output
    // continues into that row, so capping the card above it would draw a
    // boundary through that block's content. The raw path does cap there (its
    // `prompt_row_line_id` normalizes a mid-row prompt to its row), so the two
    // sources can differ on this ONE decorative flag. Ownership — which card
    // a row belongs to, and therefore which card a click selects — stays
    // identical, which is what `block_chrome_snapshot` actually promises.
    let ends = next_prompt
        .is_some_and(|next| next.column == 0 && last_row.checked_add(1) == Some(next.row));
    (starts, ends)
}

fn command_record_index_for_sequence(
    records: &std::collections::VecDeque<crate::terminal::CommandRecord>,
    sequence: u64,
) -> Option<usize> {
    let mut start = 0usize;
    let mut end = records.len();
    while start < end {
        let middle = start + (end - start) / 2;
        let record = records.get(middle)?;
        match record.sequence.cmp(&sequence) {
            std::cmp::Ordering::Less => start = middle + 1,
            std::cmp::Ordering::Greater => end = middle,
            std::cmp::Ordering::Equal => return Some(middle),
        }
    }
    None
}

fn kitty_absolute_row(scrollback_len: usize, placement_y: i64) -> Option<usize> {
    let history_len = i64::try_from(scrollback_len).ok()?;
    usize::try_from(history_len.checked_add(placement_y)?).ok()
}

fn projected_kitty_row_budget(viewport_rows: usize) -> usize {
    viewport_rows.saturating_mul(8).min(4096)
}

fn reserve_projected_kitty_rows(remaining: &mut usize, rows: usize) -> bool {
    if rows == 0 || rows > *remaining {
        return false;
    }
    *remaining -= rows;
    true
}

fn mark_changed_grid_rows(
    terminal: &TerminalState,
    viewport: &ProjectedViewport,
    raw_grid_rows: &[usize],
    dirty_rows: &mut [bool],
) {
    if dirty_rows.is_empty() {
        return;
    }
    for &raw_grid_row in raw_grid_rows {
        if viewport.is_transformed() {
            let Some(absolute) = terminal.scrollback.len().checked_add(raw_grid_row) else {
                dirty_rows.fill(true);
                return;
            };
            let Some(raw_row) = terminal.raw_row_id_at_absolute(absolute) else {
                dirty_rows.fill(true);
                return;
            };
            if let Some((first, last)) = viewport.raw_row_view_bounds(raw_row) {
                let last_exclusive = last.min(dirty_rows.len() - 1) + 1;
                if first < last_exclusive {
                    dirty_rows[first..last_exclusive].fill(true);
                }
            }
        } else if let Some(dirty) = dirty_rows.get_mut(raw_grid_row) {
            *dirty = true;
        }
    }
}

#[derive(Clone, Debug)]
struct BlockPrimaryPress {
    terminal: usize,
    record_id: String,
    gesture: crate::block_mode::BlockSelectionGesture,
}

#[derive(Clone, Debug)]
struct SummaryRowEntry {
    preview: String,
    row: usize,
    key: crate::terminal::SyntheticRowKey,
    hidden_rows: usize,
    record_id: String,
}

#[derive(Clone, Debug)]
struct SummaryPrimaryPress {
    terminal: usize,
    projection_key: ProjectionCacheKey,
    key: crate::terminal::SyntheticRowKey,
    record_id: String,
}

fn stable_summary_activation(
    press: &SummaryPrimaryPress,
    rendered_terminal: usize,
    projection_key: ProjectionCacheKey,
    current: Option<&SummaryRowEntry>,
) -> Option<String> {
    let current = current?;
    (press.terminal == rendered_terminal
        && press.projection_key == projection_key
        && press.key == current.key
        && press.record_id == current.record_id)
        .then(|| press.record_id.clone())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProjectedScrollRequest {
    SetPixelOffset(f64),
    Delta(isize),
}

/// Layout-owned space before terminal column zero while Block Mode is on.
/// Only the stripe/selection band belongs here. Completed cards put their
/// controls in metadata headers; raw/shared-row cards use the selected-block
/// toolbar and context menu instead of reserving an empty action column.
/// Keep this independent of viewport contents so scrolling never resizes a PTY.
const BLOCK_GUTTER_WIDTH: f32 = crate::block_mode::GUTTER_CLICK_BAND_PX;

type ReferenceChromeScopes = std::collections::HashMap<egui::Id, (u64, bool, egui::Rect)>;

pub(crate) fn remember_inspector_control(ui: &egui::Ui, response: &egui::Response) {
    remember_reference_chrome_scope(ui.ctx(), response.id, response.rect, response.clicked());
    if response.has_focus() {
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("block-action-focus"), response.id);
        });
    }
}

/// Each visible native pane keeps its own scope. A later pane must never
/// overwrite an earlier pane's open menu or its closing input batch.
pub(crate) fn remember_reference_chrome_scope(
    ctx: &egui::Context,
    id: egui::Id,
    rect: egui::Rect,
    open: bool,
) {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| {
        let key = egui::Id::new("reference-chrome-keyboard-scopes");
        let mut scopes = data
            .get_temp::<ReferenceChromeScopes>(key)
            .unwrap_or_default();
        scopes.retain(|_, (saved, _, _)| saved.saturating_add(1) >= frame);
        scopes.insert(id, (frame, open, rect));
        data.insert_temp(key, scopes);
    });
}

/// Card controls own keyboard input while focused or while their menu is open.
/// The remembered IDs are checked against current egui state, so switching panes
/// cannot leave an unrelated terminal permanently blocked.
pub fn block_action_has_focus(ctx: &egui::Context) -> bool {
    let frame = ctx.cumulative_frame_nr();
    let controls = ctx
        .data(|data| {
            data.get_temp::<(u64, Vec<(egui::Id, egui::Rect)>)>(egui::Id::new("block-action-rects"))
        })
        .filter(|(saved_frame, _)| saved_frame.saturating_add(1) >= frame)
        .map(|(_, controls)| controls)
        .unwrap_or_default();
    let pending_focus = ctx.input(|input| {
        input.events.iter().any(|event| match event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                ..
            } => controls.iter().any(|(_, rect)| rect.contains(*pos)),
            egui::Event::AccessKitActionRequest(request) => {
                matches!(
                    request.action,
                    egui::accesskit::Action::Focus | egui::accesskit::Action::Click
                ) && controls
                    .iter()
                    .any(|(id, _)| id.accesskit_id() == request.target_node)
            }
            _ => false,
        })
    });
    // The closing Escape/Enter batch still belongs to a previously open
    // composer menu even if egui has already closed its popup this frame.
    let chrome_scopes = ctx
        .data(|data| {
            data.get_temp::<ReferenceChromeScopes>(egui::Id::new(
                "reference-chrome-keyboard-scopes",
            ))
        })
        .unwrap_or_default();
    let composer_popup_owned = chrome_scopes.into_values().any(|(saved, open, rect)| {
        saved.saturating_add(1) >= frame
            && (open
                || ctx.input(|input| {
                    input.pointer.button_pressed(egui::PointerButton::Primary)
                        && input
                            .pointer
                            .interact_pos()
                            .is_some_and(|point| rect.contains(point))
                }))
    });
    pending_focus
        || composer_popup_owned
        || ctx
            .data(|data| data.get_temp::<egui::Id>(egui::Id::new("block-action-focus")))
            .is_some_and(|id| ctx.memory(|memory| memory.has_focus(id)))
        || ctx
            .data(|data| data.get_temp::<egui::Id>(egui::Id::new("block-action-popup")))
            .is_some_and(|id| egui::Popup::is_id_open(ctx, id))
}

fn block_action_button(
    ui: &mut Ui,
    id: egui::Id,
    rect: egui::Rect,
    emphasized: bool,
    label: &str,
) -> Response {
    block_action_button_symbol(ui, id, rect, emphasized, label, None)
}

fn block_action_button_symbol(
    ui: &mut Ui,
    id: egui::Id,
    rect: egui::Rect,
    emphasized: bool,
    label: &str,
    symbol: Option<&str>,
) -> Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    if ui.is_enabled() {
        let frame = ui.ctx().cumulative_frame_nr();
        ui.ctx().data_mut(|data| {
            let key = egui::Id::new("block-action-rects");
            let mut state = data
                .get_temp::<(u64, Vec<(egui::Id, egui::Rect)>)>(key)
                .unwrap_or_default();
            if state.0 != frame {
                state = (frame, Vec::new());
            }
            state.1.push((id, rect));
            data.insert_temp(key, state);
        });
    }
    let visuals = ui.style().interact_selectable(&response, emphasized);
    if emphasized || response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
    }
    // Paint the affordance instead of depending on a font's ellipsis glyph.
    let radius = (rect.height() * 0.07).clamp(0.75, 1.25);
    if let Some(symbol) = symbol {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            symbol,
            FontId::proportional((rect.height() * 0.7).clamp(8.0, 16.0)),
            visuals.text_color(),
        );
    } else {
        for offset in [-4.0, 0.0, 4.0] {
            ui.painter().circle_filled(
                rect.center() + egui::vec2(offset, 0.0),
                radius,
                visuals.text_color(),
            );
        }
    }
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect, 4.0, visuals.fg_stroke, egui::StrokeKind::Inside);
        ui.ctx()
            .data_mut(|data| data.insert_temp(egui::Id::new("block-action-focus"), id));
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    response
}

/// Outcome words remain legible even when the configured UI font omits symbols.
fn block_badge_display_text(text: &str) -> String {
    for (symbol, word) in [("✓", "OK"), ("✗", "Fail"), ("▶", "Run"), ("↻", "BG")] {
        if let Some(rest) = text.strip_prefix(symbol) {
            return if symbol == "↻" && !rest.is_empty() {
                rest.trim_start().to_owned()
            } else {
                format!("{word}{rest}")
            };
        }
    }
    text.to_owned()
}

/// Right-side controls live exclusively inside a synthetic metadata row.
fn block_metadata_cwd(cwd: Option<&str>) -> String {
    format!(
        "cwd · {}",
        crate::review_text::bound_toast_text(cwd.unwrap_or("—"))
    )
}

fn block_header_actions(
    content: egui::Rect,
    row: usize,
    line_height: f32,
) -> Option<(egui::Rect, egui::Rect)> {
    if !content.is_finite()
        || !line_height.is_finite()
        || line_height <= 0.0
        || content.width() < 72.0
    {
        return None;
    }
    let (top, height) = snapped_span(content.top(), row, line_height);
    let width = height.clamp(16.0, 24.0);
    let collapse = egui::Rect::from_min_size(
        egui::pos2(content.right() - width - 4.0, top),
        egui::vec2(width, height),
    );
    Some((collapse.translate(egui::vec2(-width - 2.0, 0.0)), collapse))
}

const BLOCK_CARD_NORMAL_GAP: f32 = 2.0;
const BLOCK_CARD_COMPACT_GAP: f32 = 1.0;
const BLOCK_CARD_NORMAL_RADIUS: u8 = 10;
const BLOCK_CARD_COMPACT_RADIUS: u8 = 6;

/// Pure geometry for one card's visible intersection. Open viewport edges
/// deliberately have square corners and no cap stroke; only semantic starts,
/// semantic ends and bounded live visual ends may close a card.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BlockCardGeometry {
    rect: egui::Rect,
    rounding: egui::CornerRadius,
    top_closed: bool,
    bottom_closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockCardEmphasis {
    ActiveSelection,
    Selected,
    Hovered,
    Live,
    Failed,
    Background,
    Neutral,
}

fn block_card_emphasis(
    active: bool,
    selected: bool,
    hovered: bool,
    live: bool,
    outcome: crate::block_mode::BlockOutcome,
) -> BlockCardEmphasis {
    use crate::block_mode::BlockOutcome;
    if active {
        BlockCardEmphasis::ActiveSelection
    } else if selected {
        BlockCardEmphasis::Selected
    } else if hovered {
        BlockCardEmphasis::Hovered
    } else if live {
        BlockCardEmphasis::Live
    } else {
        match outcome {
            BlockOutcome::Failed(_) => BlockCardEmphasis::Failed,
            BlockOutcome::Background => BlockCardEmphasis::Background,
            _ => BlockCardEmphasis::Neutral,
        }
    }
}

#[derive(Clone, Copy)]
struct CompanionFrameFacts {
    interactive: bool,
    focused: bool,
    body_eligible: bool,
    alternate: bool,
    app_mouse: bool,
    selection: bool,
    preedit: bool,
    images: bool,
    scroll_stable: bool,
    projected_scroll_pending: bool,
}

impl CompanionFrameFacts {
    fn allows(self) -> bool {
        ((self.interactive && self.focused) || self.body_eligible)
            && !self.alternate
            && !self.app_mouse
            && !self.selection
            && !self.preedit
            && !self.images
            && self.scroll_stable
            && !self.projected_scroll_pending
    }
}

fn companion_cell_is_empty(cell: &crate::terminal::TerminalCell) -> bool {
    cell.character == ' '
        && cell.background == crate::terminal::Color::Default
        && cell.flags == crate::terminal::StyleFlags::new()
        && cell.hyperlink_id.is_none()
}

/// Find only existing blank rows in the current active card. This is native
/// geometry evidence, not idle/activity inference. Inspect at most six rows;
/// a missing cursor, clipped card, synthetic row or styled space fails closed.
fn active_companion_region(
    viewport: &ProjectedViewport,
    span: crate::block_mode::VisibleBlockSpan,
    cursor_row: usize,
    content: egui::Rect,
    line_height: f32,
    compact: bool,
) -> Option<egui::Rect> {
    if !span.starts_in_viewport
        || !span.ends_in_viewport
        || !content.is_finite()
        || !line_height.is_finite()
        || line_height <= 0.0
        || cursor_row >= viewport.rows()
        || cursor_row < span.first_row
        || cursor_row > span.last_row
    {
        return None;
    }
    let first = span
        .first_row
        .max(cursor_row.saturating_add(1))
        .max(span.last_row.saturating_sub(5));
    if first > span.last_row {
        return None;
    }
    let mut blank_start = span.last_row.saturating_add(1);
    for row in (first..=span.last_row).rev() {
        if viewport.row_kind(row) != Some(crate::terminal::ProjectedRowKind::Raw)
            || !viewport
                .cells()
                .get(row)?
                .iter()
                .all(companion_cell_is_empty)
        {
            break;
        }
        blank_start = row;
    }
    if blank_start > span.last_row {
        return None;
    }
    let card = block_card_geometry(content, span, line_height, compact, true)?.rect;
    let top = snapped_span(content.top(), blank_start, line_height).0;
    let region = egui::Rect::from_min_max(
        egui::pos2(card.left() + 8.0, top + 4.0),
        egui::pos2(card.right() - 8.0, card.bottom() - 4.0),
    );
    (region.is_positive() && content.contains_rect(region)).then_some(region)
}

/// Foreground content paints above the shared footer. The native allocation
/// is owned by `reference_terminal_rects` and stays stable at the Prompt too.
#[allow(dead_code)] // Public library compatibility helper; the app supplies adaptive chrome height.
pub fn reference_foreground_rects(
    outer: egui::Rect,
    foreground: bool,
) -> (egui::Rect, Option<egui::Rect>) {
    if !foreground {
        return (outer, None);
    }
    reference_foreground_rects_with_height(outer, foreground, crate::glass_shell::COMPOSER_HEIGHT)
}

pub fn reference_foreground_rects_with_height(
    outer: egui::Rect,
    foreground: bool,
    tools_height: f32,
) -> (egui::Rect, Option<egui::Rect>) {
    if !foreground {
        return (outer, None);
    }
    let height = tools_height.min((outer.height() - 24.0).max(0.0));
    let top = outer.bottom() - height;
    (
        egui::Rect::from_min_max(
            outer.min,
            egui::pos2(
                outer.right(),
                (top - crate::glass_shell::token::TERMINAL_FOOTER_GAP).max(outer.top()),
            ),
        ),
        (height > 0.0).then(|| egui::Rect::from_min_max(egui::pos2(outer.left(), top), outer.max)),
    )
}

/// One native budget is shared by Prompt and foreground/TUI. Only the
/// presentation may use additional virtual rows for the docked composer.
#[allow(dead_code)] // Public library compatibility helper; the app supplies adaptive chrome height.
pub fn reference_terminal_rects(
    outer: egui::Rect,
    retained: bool,
    foreground: bool,
) -> (egui::Rect, egui::Rect, Option<egui::Rect>) {
    reference_terminal_rects_with_height(
        outer,
        retained,
        foreground,
        crate::glass_shell::COMPOSER_HEIGHT,
    )
}

pub fn reference_terminal_rects_with_height(
    outer: egui::Rect,
    retained: bool,
    foreground: bool,
    tools_height: f32,
) -> (egui::Rect, egui::Rect, Option<egui::Rect>) {
    let native = reference_foreground_rects_with_height(outer, retained, tools_height).0;
    let (presentation, footer) =
        reference_foreground_rects_with_height(outer, foreground, tools_height);
    (native, presentation, footer)
}

/// Offer only structural canvas padding, never a raw terminal row, to the
/// existing single companion. The fixed composer owns its entire white frame.
fn canvas_padding_companion_region(
    viewport: &ProjectedViewport,
    content: egui::Rect,
    line_height: f32,
    composer_top: f32,
) -> Option<egui::Rect> {
    if !line_height.is_finite() || line_height <= 0.0 || !content.is_finite() {
        return None;
    }
    let end = viewport
        .chat_composer_rows()
        .map_or(viewport.rows(), |rows| rows.start);
    let start = (0..end)
        .rev()
        .take_while(|&row| {
            viewport.row_kind(row) == Some(crate::terminal::ProjectedRowKind::Padding)
                && viewport.view_document_row(row).is_none()
                && viewport
                    .cells()
                    .get(row)
                    .is_some_and(|cells| cells.iter().all(companion_cell_is_empty))
        })
        .last()?;
    let bottom = composer_top.min(content.top() + end as f32 * line_height) - 8.0;
    // The shared atlas is taller than the legacy ornament. Offer the proven
    // existing padding instead of imposing a legacy 88px ceiling; this does
    // not add projection rows or borrow any terminal/composer cells.
    let top = content.top() + start as f32 * line_height + 8.0;
    let rect = egui::Rect::from_min_max(
        egui::pos2((content.right() - 280.0).max(content.left() + 8.0), top),
        egui::pos2(content.right() - 8.0, bottom),
    );
    (rect.width() >= 100.0 && rect.height() >= 28.0 && content.contains_rect(rect)).then_some(rect)
}

fn block_card_geometry(
    content_rect: egui::Rect,
    span: crate::block_mode::VisibleBlockSpan,
    line_height: f32,
    compact: bool,
    visual_bottom: bool,
) -> Option<BlockCardGeometry> {
    if !line_height.is_finite()
        || line_height <= 0.0
        || content_rect.width() <= 1.0
        || content_rect.height() <= 0.0
        || span.last_row < span.first_row
    {
        return None;
    }

    // `content_rect` is already inset by the layout-owned block gutter. Keep
    // the body aligned with column zero so every glyph remains inside it; the
    // status stripe is painted immediately to its left, inside the gutter.
    let left = content_rect.left();
    let right = content_rect.right();
    if right <= left {
        return None;
    }

    let (row_top, _) = snapped_span(content_rect.top(), span.first_row, line_height);
    let (last_top, last_height) = snapped_span(content_rect.top(), span.last_row, line_height);
    let raw_top = row_top.max(content_rect.top());
    let raw_bottom = (last_top + last_height).min(content_rect.bottom());
    if raw_bottom <= raw_top {
        return None;
    }
    let requested_gap = if compact {
        BLOCK_CARD_COMPACT_GAP
    } else {
        BLOCK_CARD_NORMAL_GAP
    };
    // A tiny pane/line must never invert the card. Each closed edge may use at
    // most one quarter of this visible intersection.
    let gap = requested_gap.min((raw_bottom - raw_top) * 0.25);
    let top = raw_top + if span.starts_in_viewport { gap } else { 0.0 };
    let bottom = raw_bottom - if visual_bottom { gap } else { 0.0 };
    if bottom <= top {
        return None;
    }

    let requested_radius = if compact {
        BLOCK_CARD_COMPACT_RADIUS
    } else {
        BLOCK_CARD_NORMAL_RADIUS
    };
    let radius = requested_radius.min(((bottom - top) * 0.5).floor().max(0.0) as u8);
    Some(BlockCardGeometry {
        rect: egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom)),
        rounding: egui::CornerRadius {
            nw: if span.starts_in_viewport { radius } else { 0 },
            ne: if span.starts_in_viewport { radius } else { 0 },
            sw: if visual_bottom { radius } else { 0 },
            se: if visual_bottom { radius } else { 0 },
        },
        top_closed: span.starts_in_viewport,
        bottom_closed: visual_bottom,
    })
}

fn composite_over_opaque(base: Color32, overlay: Color32) -> Color32 {
    let alpha = u16::from(overlay.a());
    let blend = |base: u8, tint: u8| -> u8 {
        ((u16::from(tint) * alpha + u16::from(base) * (255 - alpha) + 127) / 255) as u8
    };
    Color32::from_rgb(
        blend(base.r(), overlay.r()),
        blend(base.g(), overlay.g()),
        blend(base.b(), overlay.b()),
    )
}

fn block_stripe_rect(card_rect: egui::Rect, requested_width: f32) -> egui::Rect {
    let width = requested_width.clamp(0.0, crate::block_mode::GUTTER_CLICK_BAND_PX);
    egui::Rect::from_min_max(
        egui::pos2(card_rect.left() - width, card_rect.top()),
        egui::pos2(card_rect.left(), card_rect.bottom()),
    )
}

/// Clip for one collapsed-summary label centered on `center_y`. The label is
/// indented one cell from the card's left edge, and it stops one cell short of
/// the right edge too: a label cut off in a narrow pane otherwise paints over
/// the card's border stroke and rounded bottom corner, which both sit on
/// `content_rect.right()`. `None` when no cell of text fits between them.
fn collapsed_summary_clip(
    content_rect: egui::Rect,
    center_y: f32,
    row_height: f32,
    char_width: f32,
) -> Option<egui::Rect> {
    let right = content_rect.right() - char_width;
    (right > content_rect.left() + char_width).then(|| {
        egui::Rect::from_min_max(
            egui::pos2(content_rect.left(), center_y - row_height * 0.5),
            egui::pos2(right, center_y + row_height * 0.5),
        )
    })
}

fn block_menu_button(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
    enabled: bool,
    disabled_reason: &'static str,
) -> bool {
    ui.add_enabled(enabled, egui::Button::new(label))
        .on_disabled_hover_text(disabled_reason)
        .clicked()
}

/// Pixels, placements, and transformed anchors from one published surface.
pub(crate) struct PublishedKittyGraphics {
    pixels: std::sync::Arc<crate::kitty_graphics::KittyGraphicsSnapshot>,
    anchors: Vec<Option<DisplayPoint>>,
}

pub struct TerminalRenderer {
    #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
    native_rich_cache: crate::native_grapheme_paint::Cache,
    #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
    native_rich_family: String,
    pub font_size: f32,
    pub char_width: f32,
    pub line_height: f32,
    pub padding: f32,
    pub line_spacing: f32,
    pub dragging_scrollbar: bool,
    scrollbar_grab_offset: f32,
    scrollbar_terminal: Option<usize>,
    scrollbar_input_frame: Option<(usize, f64)>,
    /// Stable terminal identity selected by a local primary-button press.
    /// This locks Shift bypass through release and prevents a renderer reused
    /// by another tab/pane from applying an in-flight drag to the new terminal.
    local_selection_terminal: Option<usize>,
    last_selection_press: Option<(usize, egui::Pos2, f64, u8)>,
    selection_drag_count: u8,
    retained_selection_released: bool,
    pub scrollbar_visibility: crate::config::ScrollbarVisibility,
    pub theme: crate::theme::Theme,
    requested_initial_focus: bool,
    ime_enabled: bool,
    last_ime_rect: Option<egui::Rect>,
    last_ime_scale: f32,
    // Kitty graphics texture cache with count and byte-budget eviction.
    texture_cache: kitty_textures::Cache,
    // Globally unique content revision, not the reusable wire image ID.
    image_press: Option<ImagePress>,
    /// Shared across all three Kitty z-layers in one transformed frame. This
    /// bounds P1's all-or-nothing raw/projected rectangle validation while
    /// retaining the legacy identity rendering path without a new cap.
    projected_kitty_rows_remaining: Option<usize>,
    /// The content rect from the last render, used for mouse-to-grid coordinate conversion
    pub last_content_rect: Option<egui::Rect>,
    /// Geometry belongs to the terminal that painted it, not the renderer slot.
    last_content_terminal: Option<usize>,
    pub workspace_outer_rect: Option<egui::Rect>,
    /// Blank history in this frame only. Never includes the native prompt.
    pub(crate) entry_area: Option<egui::Rect>,
    pub(crate) wallpaper: Option<wallpaper::Wallpaper>,
    wallpaper_state: wallpaper::Animation,
    /// Authenticated buffer text/GUI styles. Terminal cells remain only the
    /// compatibility surface outside this frame's buffer rectangle.
    pub native_vim9_frame: Option<std::sync::Arc<jterm_core::vim9::Vim9RenderFrame>>,
    pub native_vim9_input_snapshot: Option<jterm_core::vim9::Vim9InputSnapshot>,
    pub native_vim9_font_size: Option<f32>,
    pub(crate) native_vim9_identity: Option<uuid::Uuid>,
    pub(crate) native_vim9_smooth_scroll: bool,
    pub native_vim9_input:
        Option<std::sync::Arc<parking_lot::Mutex<crate::vim9_buffer::DirectInput>>>,
    native_vim9_scroll: crate::vim9_buffer::ScrollPresentation,
    /// Same-frame native active-card free space; never terminal or PTY allocation.
    pub companion_surface: Option<(String, ProjectionCacheKey, egui::Rect)>,
    pub companion_enabled: bool,
    /// Body geometry can remain available when an idle Eva side dock owns keys.
    pub companion_body_eligible: bool,
    pub companion_mouse_follow: bool,
    pub opacity: f32,
    /// Whether to enable font ligatures (HarfRust shaping of ASCII runs)
    pub font_ligatures: bool,
    /// Whether a plain click places the shell's edit cursor (`click_moves_cursor`)
    pub click_moves_cursor: bool,
    /// Whether to draw command-block chrome (`block_mode`): gutter stripes,
    /// separators and outcome badges derived from OSC 133 records.
    pub block_mode: bool,
    /// Raw appearance without discarding the retained identity canvas.
    pub continuous_block: bool,
    /// Native column reservation follows requested Chat, including its long-input fallback.
    pub glass_chat_requested: bool,
    requested_mode: crate::config::TerminalMode,
    /// Distinct conversation presentation; never changes terminal input ownership.
    pub chat_mode: bool,
    /// Independent from the native composer dock: Block retains left-aligned cells.
    pub chat_command_bubbles: bool,
    /// App-level optional-control admission; never gates native terminal input.
    pub chat_controls_enabled: bool,
    pub chat_control_rect: Option<egui::Rect>,
    /// Non-editable chrome outside the already reduced foreground PTY viewport.
    pub foreground_footer_rect: Option<egui::Rect>,
    pub reference_tools_height: f32,
    /// Canvas-only rows; never resize the native PTY for a prompt dock.
    pub projection_view_rows: Option<usize>,
    /// Same-frame explicit input action; target identity must be revalidated by the app.
    pub chat_input_action: Option<(usize, crate::terminal::ChatInputAction, i32)>,
    /// Native shell/foreground identity supplied by the owning session.
    pub chat_native_owner: Option<(i32, i32)>,
    pub codex_smooth_scroll: bool,
    codex_motion: crate::codex_scroll::Motion,
    /// Pointer-down lifecycle token; a release can never target a replacement prompt.
    chat_pressed_action: Option<(usize, crate::terminal::ChatInputAction, i32)>,
    /// Projection-only state is renderer-owned and versioned independently
    /// from PTY/grid mutations. P0 exposes only the identity policy.
    history_projection: HistoryProjection,
    /// Session-owned projection materialized by the app before link detection.
    /// The terminal pointer prevents a renderer reused by another tab/pane
    /// from consuming a stale snapshot; the value is drained by render.
    retained_graphics: Option<std::sync::Arc<PublishedKittyGraphics>>,
    frame_projection: Option<(usize, ProjectedViewport, TerminalFrame)>,
    requested_collapsed_zone_ids: std::collections::HashSet<u64>,
    /// Tighten card-only spacing/radius without changing the terminal grid or
    /// PTY geometry.
    pub block_compact: bool,
    /// Record ids in the app-selected Warp-style range for the terminal this
    /// renderer is about to draw. Set by the app each frame; ids that match no
    /// record simply draw nothing (selection must never dangle).
    selected_block_ids: Vec<String>,
    selected_block_id_set: std::collections::HashSet<String>,
    /// Strongly outlined active edge within `selected_block_ids`. The other
    /// selected blocks keep a lighter outline.
    active_block_id: Option<String>,
    /// Runtime, session-scoped bookmarks mirrored by the app. Terminal-owned
    /// monotonic sequences cannot alias when a PTY-provided id is later reused.
    bookmarked_block_sequences: std::collections::HashSet<u64>,
    /// Block-mode hit-test outcome of this frame's click, drained by the app
    /// the way `cursor_move_input` is.
    pub block_click: Option<crate::block_mode::BlockClick>,
    /// Context-menu action staged until the app releases its terminal borrow.
    pub block_menu_action: Option<crate::block_mode::BlockMenuRequest>,
    context_block_id: Option<String>,
    context_block_terminal: Option<usize>,
    context_action_popup: Option<egui::Id>,
    requested_block_context_menu: Option<(u64, usize, String)>,
    keyboard_context_menu: bool,
    focus_keyboard_context_menu: bool,
    last_active_block_anchor_pos: Option<egui::Pos2>,
    /// Press-time whole-card ownership. Gesture, modifiers and stable target
    /// never get recomputed from the release position.
    block_primary_press: Option<BlockPrimaryPress>,
    summary_primary_press: Option<SummaryPrimaryPress>,
    unified_quick_action_press: Option<usize>,
    unified_context_menu_anchor: Option<egui::Pos2>,
    projected_scroll_request: Option<ProjectedScrollRequest>,
    /// Whether to use GPU-accelerated grid rendering
    pub gpu_rendering: bool,
    /// wgpu render state for GPU-accelerated grid rendering
    pub wgpu_render_state: Option<egui_wgpu::RenderState>,
    /// Stable key for this renderer's per-surface GPU buffers. egui-wgpu
    /// prepares all callbacks before painting any of them, so pane renderers
    /// must not share instance or uniform storage.
    gpu_surface_id: gpu::callback::GridSurfaceId,
    codex_gpu_surfaces: [gpu::callback::GridSurfaceId; 8],
    /// Pending cursor movement input (arrow keys) from mouse clicks
    pub cursor_move_input: Vec<u8>,
    /// Stable identity of the terminal that produced `cursor_move_input`.
    /// Renderers are reused when tabs/panes switch, so bytes without this tag
    /// could otherwise be delivered to the replacement PTY next frame.
    pub cursor_move_terminal_ptr: Option<usize>,
    /// Press/drag/release bookkeeping for click-to-place-cursor. Shared with
    /// the other jterm frontends so a selection drag cannot walk the shell
    /// caret just because the toolkit still called the gesture a click.
    click_tracker: jterm_core::click_cursor::ClickTracker,
    /// Terminal identity that armed `click_tracker`. A reused renderer that
    /// starts drawing a different PTY must drop the in-flight gesture.
    click_tracker_terminal: Option<usize>,
    click_tracker_projection: Option<ProjectionCacheKey>,
    /// Sub-line pixel offset for smooth scrolling animation
    pub scroll_pixel_offset: f32,
    pub canvas_geometry: crate::transcript_canvas::CanvasGeometry,

    /// Per-pane 链接检测缓存(多窗格路径用)。单窗格走 App 上的缓存,多窗格每个
    /// pane 一份,仅当完整 projection key 变化时重建,避免每帧重做检测+String 分配。
    /// 用 Arc 以便渲染前 O(1) clone 出来,规避 &mut self 与字段 & 的借用冲突。
    pub cached_links: std::sync::Arc<Vec<crate::link::Link>>,
    pub cached_links_projection_key: Option<ProjectionCacheKey>,
    pub cached_links_terminal_ptr: usize,

    // Dirty-region rendering cache
    instance_rows: gpu::instance::InstanceRows,
    instance_revision: u64,
    last_rendered_grid_version: u64,
    last_rendered_projection_layout_key: Option<ProjectionLayoutKey>,
    last_rendered_selection: Option<crate::terminal::Selection>,
    last_rendered_selection_revision: u64,
    last_rendered_search_hash: Option<u64>,
    last_search_match_lines: Vec<usize>,
    last_link_hints: Vec<std::ops::Range<usize>>,
    last_rendered_cols: usize,
    last_rendered_rows: usize,
    last_rendered_terminal_ptr: usize,
    /// Hash of the visible per-row card backdrops used to weight-correct GPU
    /// glyph antialiasing. Card changes dirty rows without rebuilding history.
    last_rendered_block_backdrop_hash: u64,
    dirty_rows: std::sync::Arc<Vec<bool>>,
    changed_rows_buffer: Vec<usize>,
    cached_atlas_w: f32,
    cached_atlas_h: f32,
    last_rendered_font_generation: (u64, u64),
}

impl TerminalRenderer {
    /// Called once from eframe's native app creator. WGPU reports its
    /// adapter type separately when the wallpaper is first painted.
    #[allow(dead_code, reason = "Called by the native binary")]
    pub(crate) fn configure_glow_wallpaper(&mut self, cc: &eframe::CreationContext<'_>) {
        use eframe::glow::{self, HasContext};

        if let Some(gl) = &cc.gl {
            // SAFETY: eframe has made this context current on the creation
            // thread. GL_RENDERER is a read-only string on all GL versions.
            let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
            self.wallpaper_state.observe_glow_renderer(&renderer);
        }
    }

    #[allow(dead_code, reason = "Called by the native binary")]
    pub(crate) fn software_renderer(&self) -> bool {
        self.wallpaper_state.software_adapter == Some(true)
    }

    #[allow(dead_code, reason = "Installed by the native workspace")]
    pub(crate) fn set_window_stream_audio(&mut self, audio: WindowStreamAudio) {
        self.texture_cache.stream_audio = Some(audio);
    }

    /// Install an optional GPU-resident video source before playback starts.
    /// The callback is local to this renderer and only runs on the WGPU path.
    pub fn set_video_texture_provider(&mut self, provider: Option<VideoTextureProvider>) {
        self.texture_cache.provider = provider;
    }

    const SCROLLBAR_WIDTH: f32 = 6.0;
    const SCROLLBAR_GAP: f32 = 2.0;
    const MIN_THUMB_HEIGHT: f32 = 24.0;
    const MIN_SPLIT_COLS: f32 = 8.0;
    const MIN_SPLIT_ROWS: f32 = 3.0;
    const SCROLLBAR_HIT_EXPAND: f32 = 8.0;
    pub fn set_native_rich_font_family(&mut self, family: &str) {
        #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
        {
            self.native_rich_family = family.to_owned();
        }
        #[cfg(not(all(target_os = "linux", feature = "native-rich-pango")))]
        let _ = family;
    }
    pub fn new(
        font_size: f32,
        padding: f32,
        line_spacing: f32,
        scrollbar_visibility: crate::config::ScrollbarVisibility,
        theme: crate::theme::Theme,
    ) -> Self {
        Self::new_with_video_texture_provider(
            font_size,
            padding,
            line_spacing,
            scrollbar_visibility,
            theme,
            None,
        )
    }

    /// Construct a renderer with a trusted media provider installed before
    /// any paint. The ordinary desktop uses the built-in decoder (None).
    pub fn new_with_video_texture_provider(
        font_size: f32,
        padding: f32,
        line_spacing: f32,
        scrollbar_visibility: crate::config::ScrollbarVisibility,
        theme: crate::theme::Theme,
        provider: Option<VideoTextureProvider>,
    ) -> Self {
        // For monospace fonts, approximate char_width is around 0.5x font_size
        // This is an initial estimate before sync_font_metrics is called
        let char_width = font_size * 0.5;
        let line_height = font_size * line_spacing;

        let mut renderer = TerminalRenderer {
            #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
            native_rich_cache: Default::default(),
            #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
            native_rich_family: "monospace".into(),
            font_size,
            char_width,
            line_height,
            padding,
            line_spacing,
            dragging_scrollbar: false,
            scrollbar_grab_offset: 0.0,
            scrollbar_terminal: None,
            scrollbar_input_frame: None,
            local_selection_terminal: None,
            last_selection_press: None,
            selection_drag_count: 1,
            retained_selection_released: false,
            scrollbar_visibility,
            theme,
            requested_initial_focus: false,
            ime_enabled: false,
            last_content_rect: None,
            last_content_terminal: None,
            workspace_outer_rect: None,
            entry_area: None,
            wallpaper: None,
            wallpaper_state: wallpaper::Animation::default(),
            native_vim9_frame: None,
            native_vim9_input_snapshot: None,
            native_vim9_font_size: None,
            native_vim9_identity: None,
            native_vim9_smooth_scroll: true,
            native_vim9_input: None,
            native_vim9_scroll: Default::default(),
            companion_surface: None,
            companion_enabled: false,
            companion_body_eligible: false,
            companion_mouse_follow: false,
            last_ime_rect: None,
            last_ime_scale: 0.0,
            opacity: 1.0,
            font_ligatures: true,
            click_moves_cursor: jterm_core::click_cursor::ENABLED_BY_DEFAULT,
            block_mode: true,
            continuous_block: false,
            glass_chat_requested: false,
            requested_mode: crate::config::TerminalMode::Block,
            chat_mode: false,
            chat_command_bubbles: true,
            chat_controls_enabled: false,
            chat_control_rect: None,
            foreground_footer_rect: None,
            reference_tools_height: crate::glass_shell::COMPOSER_HEIGHT,
            projection_view_rows: None,
            chat_input_action: None,
            chat_native_owner: None,
            codex_smooth_scroll: true,
            codex_motion: Default::default(),
            chat_pressed_action: None,
            history_projection: HistoryProjection::identity(),
            retained_graphics: None,
            frame_projection: None,
            requested_collapsed_zone_ids: std::collections::HashSet::new(),
            block_compact: false,
            selected_block_ids: Vec::new(),
            selected_block_id_set: std::collections::HashSet::new(),
            active_block_id: None,
            bookmarked_block_sequences: std::collections::HashSet::new(),
            block_click: None,
            block_menu_action: None,
            context_block_id: None,
            context_block_terminal: None,
            context_action_popup: None,
            requested_block_context_menu: None,
            keyboard_context_menu: false,
            focus_keyboard_context_menu: false,
            last_active_block_anchor_pos: None,
            block_primary_press: None,
            summary_primary_press: None,
            unified_quick_action_press: None,
            unified_context_menu_anchor: None,
            projected_scroll_request: None,
            gpu_rendering: true,
            texture_cache: kitty_textures::Cache::default(),
            image_press: None,
            projected_kitty_rows_remaining: None,
            wgpu_render_state: None,
            gpu_surface_id: gpu::callback::GridSurfaceId::allocate(),
            codex_gpu_surfaces: std::array::from_fn(|_| gpu::callback::GridSurfaceId::allocate()),
            cursor_move_input: Vec::new(),
            cursor_move_terminal_ptr: None,
            click_tracker: jterm_core::click_cursor::ClickTracker::default(),
            click_tracker_terminal: None,
            click_tracker_projection: None,
            scroll_pixel_offset: 0.0,
            canvas_geometry: crate::transcript_canvas::CanvasGeometry::default(),
            cached_links: std::sync::Arc::new(Vec::new()),
            cached_links_projection_key: None,
            cached_links_terminal_ptr: usize::MAX,
            // Dirty-region rendering cache (initialized empty)
            instance_rows: gpu::instance::InstanceRows::default(),
            instance_revision: 0,
            last_rendered_grid_version: 0,
            last_rendered_projection_layout_key: None,
            last_rendered_selection: None,
            last_rendered_selection_revision: 0,
            last_rendered_search_hash: None,
            last_search_match_lines: Vec::new(),
            last_link_hints: Vec::new(),
            last_rendered_cols: 0,
            last_rendered_rows: 0,
            last_rendered_terminal_ptr: 0,
            last_rendered_block_backdrop_hash: 0,
            dirty_rows: std::sync::Arc::new(Vec::new()),
            changed_rows_buffer: Vec::new(),
            cached_atlas_w: 1.0,
            cached_atlas_h: 1.0,
            last_rendered_font_generation: (0, 0),
        };
        renderer.set_video_texture_provider(provider);
        renderer
    }

    pub fn select_presentation(&mut self, mode: crate::config::TerminalMode) {
        use crate::config::TerminalMode;
        self.requested_mode = mode;
        self.block_mode = mode != TerminalMode::Shell;
        self.continuous_block = mode == TerminalMode::Unified;
        self.glass_chat_requested = mode == TerminalMode::Chat;
        self.chat_mode = self.glass_chat_requested;
        self.chat_command_bubbles = self.glass_chat_requested;
        if !mode.docked() {
            self.foreground_footer_rect = None;
            self.projection_view_rows = None;
        }
        self.unified_quick_action_press = None;
        self.unified_context_menu_anchor = None;
    }

    /// One projection band includes the toolbar and its actual native-padding gap.
    /// Select only a presentation. Long real input falls back intact to native rows.
    pub fn configure_glass_presentation(
        &mut self,
        chat: bool,
        terminal: &TerminalState,
        outer_height: f32,
    ) {
        if !self.requested_mode.docked() {
            self.select_presentation(self.requested_mode);
            return;
        }
        let limit = crate::glass_shell::editable_input_limit_with_height(
            outer_height,
            self.line_height,
            self.reference_tools_height,
        );
        let fallback = terminal.chat_surface().composer_docked()
            && terminal
                .native_prompt_input_rows()
                .is_none_or(|rows| rows as f32 * self.line_height > limit);
        self.glass_chat_requested = chat;
        // Both presentations dock the real prompt. Only Chat transforms
        // completed commands into compact, left-aligned conversation bubbles.
        self.chat_mode = !fallback;
        self.chat_command_bubbles = chat;
        self.continuous_block = fallback;
        self.block_mode = true;
    }

    /// The real pane font is resolved before deciding this same frame's dock.
    pub fn sync_glass_presentation(
        &mut self,
        ctx: &egui::Context,
        chat: bool,
        terminal: &TerminalState,
        outer_height: f32,
    ) {
        self.glass_chat_requested = chat;
        self.chat_mode = chat; // Metrics follow the requested role, never input length.
        self.sync_font_metrics(ctx);
        self.configure_glass_presentation(chat, terminal, outer_height);
    }

    /// Resolve presentation only after the native grid has accepted this frame's
    /// size. Docking must never feed back into PTY dimensions or clear IME state.
    pub fn resolve_glass_layout(
        &mut self,
        terminal: &TerminalState,
        outer: egui::Rect,
    ) -> egui::Rect {
        self.configure_glass_presentation(self.glass_chat_requested, terminal, outer.height());
        if !self.requested_mode.docked() {
            return outer;
        }
        let foreground = !self.chat_mode || !terminal.chat_surface().composer_docked();
        let (_, presentation, footer) = reference_terminal_rects_with_height(
            outer,
            true,
            foreground,
            self.reference_tools_height,
        );
        self.foreground_footer_rect = footer;
        self.projection_view_rows = self
            .chat_mode
            .then(|| self.grid_dimensions(presentation.size()).1);
        presentation
    }

    pub fn chat_footer_rows(&self) -> usize {
        crate::glass_shell::footer_rows_with_height(
            self.padding,
            self.line_height,
            (self.reference_tools_height - 10.0).max(crate::glass_shell::CONTROL_HEIGHT),
        )
    }

    /// Only Chat keeps display-row separators between its capsules.
    pub fn block_spacer_rows(&self) -> bool {
        self.chat_mode && self.chat_command_bubbles && !self.block_compact
    }

    /// Return the immutable viewport snapshot consumed by this renderer and
    /// its link/mouse frontends. Repeated calls with an unchanged key clone
    /// only small `Arc`s; the cells and origin index stay shared.
    pub fn projected_viewport(&self, terminal: &mut TerminalState) -> ProjectedViewport {
        if self.continuous_block {
            let mut policy = crate::terminal::ProjectionPolicy::new();
            policy.set_retain_identity_canvas(true);
            terminal.projected_viewport_with_rows(
                self.history_projection,
                self.block_mode,
                &policy,
                &mut crate::terminal::ProjectionViewState::new(),
                self.projection_view_rows,
            )
        } else if self.chat_mode {
            let mut policy = crate::terminal::ProjectionPolicy::new();
            policy.set_chat_mode(true);
            policy.set_chat_footer_rows(self.chat_footer_rows());
            policy.set_chat_command_bubbles(self.chat_command_bubbles);
            policy.set_block_spacing(true);
            policy.set_block_chrome(true, 0);
            terminal.projected_viewport_with_rows(
                self.history_projection,
                self.block_mode,
                &policy,
                &mut crate::terminal::ProjectionViewState::new(),
                self.projection_view_rows,
            )
        } else {
            terminal.projected_viewport(self.history_projection, self.block_mode)
        }
    }

    pub fn projected_viewport_with_state(
        &self,
        terminal: &mut TerminalState,
        policy: &crate::terminal::ProjectionPolicy,
        view_state: &mut crate::terminal::ProjectionViewState,
    ) -> ProjectedViewport {
        let (policy, block_mode, rows) = self.projection_request(terminal, policy);
        terminal.projected_viewport_with_rows(
            self.history_projection,
            block_mode,
            &policy,
            view_state,
            rows,
        )
    }

    fn projection_request<'a>(
        &self,
        terminal: &TerminalState,
        policy: &'a crate::terminal::ProjectionPolicy,
    ) -> (
        Cow<'a, crate::terminal::ProjectionPolicy>,
        bool,
        Option<usize>,
    ) {
        // A main-screen CLI may own cursor/redraw/input while its retained
        // output still belongs to one continuous reading document. Use the raw
        // identity plan, with no Chat composer or synthetic command rows.
        // Alternate screens, graphics and native Vim keep their native path.
        let inline_floor = terminal.inline_cli_scope_floor();
        if (inline_floor.is_some()
            || (self.block_mode && policy.chat_mode() && terminal.chat_native_takeover()))
            && !terminal.is_alt_buffer_active()
            && terminal.kitty_graphics.get_placements().is_empty()
            && self.native_vim9_identity.is_none()
        {
            let mut raw = crate::terminal::ProjectionPolicy::new();
            raw.set_retain_identity_canvas(true);
            raw.set_inline_scope_floor(inline_floor);
            (Cow::Owned(raw), true, None)
        } else {
            (
                Cow::Borrowed(policy),
                self.block_mode,
                self.projection_view_rows,
            )
        }
    }

    #[allow(dead_code)] // Called by the binary workspace.
    pub(crate) fn reveal_find_match(
        &self,
        terminal: &mut TerminalState,
        policy: &crate::terminal::ProjectionPolicy,
        view_state: &mut crate::terminal::ProjectionViewState,
        anchor: crate::terminal::BufferAnchor,
    ) -> crate::terminal::ProjectedBufferAnchorLocation {
        use crate::terminal::ProjectedBufferAnchorLocation;

        // Navigate the same document the pane presents. In particular the
        // continuous canvas can be active while the session's Chat policy
        // bypasses projection because a CLI owns the main screen.
        let (policy, block_mode, rows) = self.projection_request(terminal, policy);
        let viewport = terminal.projected_viewport_with_rows(
            self.history_projection,
            block_mode,
            &policy,
            view_state,
            rows,
        );
        if !viewport.is_available() {
            ProjectedBufferAnchorLocation::Unmapped
        } else if viewport.is_transformed() {
            terminal.reveal_buffer_anchor_in_projection(&policy, view_state, anchor)
        } else if terminal.scroll_to_buffer_anchor(anchor) {
            ProjectedBufferAnchorLocation::Identity
        } else {
            ProjectedBufferAnchorLocation::Unmapped
        }
    }

    #[allow(dead_code)] // Split workspace input is compiled into the binary.
    pub(crate) fn live_content_contains(&self, terminal: usize, pos: egui::Pos2) -> bool {
        self.last_content_terminal == Some(terminal)
            && self
                .last_content_rect
                .is_some_and(|rect| rect.contains(pos))
    }

    pub fn canvas_pointer_position(&self, mut point: egui::Pos2) -> egui::Pos2 {
        if let Some(content) = self.last_content_rect {
            point.y = self
                .canvas_geometry
                .inverse_y(point.y, content.top(), self.line_height);
        }
        point
    }

    pub fn canvas_history_contains(&self, point: egui::Pos2) -> bool {
        self.last_content_rect.is_some_and(|content| {
            content.contains(point)
                && self.canvas_geometry.composer_start.is_none_or(|start| {
                    point.y < self.shared_composer_rect(content, start..start + 1).top()
                })
        })
    }

    /// Resolve the press after hit testing and selection have used the held
    /// viewport. A click on padding or text must not leave a live pane paused.
    pub fn finish_canvas_history_press(
        &self,
        response: &egui::Response,
        terminal: &TerminalState,
        state: &mut crate::terminal::ProjectionViewState,
        canvas: &mut crate::transcript_canvas::TranscriptCanvas,
    ) {
        if response.ctx.input(|input| input.pointer.primary_down())
            || !canvas.take_live_history_press()
        {
            return;
        }
        if response.clicked_by(egui::PointerButton::Primary)
            && !response.double_clicked()
            && !response.triple_clicked()
            && !self.dragging_scrollbar
            && self.projected_scroll_request.is_none()
            && matches!(
                self.block_click,
                None | Some(crate::block_mode::BlockClick::Clear)
            )
            && !terminal.has_text_selection()
        {
            state.scroll_to_bottom();
            response.ctx.request_repaint();
        }
    }

    pub fn canvas_mapping_rect(&self, content: egui::Rect) -> egui::Rect {
        egui::Rect::from_min_max(
            content.min,
            content.max
                + egui::vec2(
                    0.0,
                    if self.canvas_geometry.margin {
                        self.line_height
                    } else {
                        0.0
                    },
                ),
        )
    }

    fn canvas_row_span(&self, content: egui::Rect, row: usize, line_height: f32) -> (f32, f32) {
        let (y, height) = snapped_span(content.top(), row, line_height);
        (
            y - self.canvas_geometry.row_offset(row, line_height),
            height,
        )
    }

    /// Top of a displayed row in pane coordinates, including the same padding
    /// and canvas translation as terminal text and selection.
    pub fn projected_row_top(&self, area: egui::Rect, row: usize) -> f32 {
        let (content, _) = self.layout_rects(area);
        self.canvas_row_span(content, row, self.line_height).0
    }

    fn canvas_row_content(&self, content: egui::Rect, row: usize) -> egui::Rect {
        content.translate(egui::vec2(
            0.0,
            -self.canvas_geometry.row_offset(row, self.line_height),
        ))
    }

    fn canvas_header_actions(
        &self,
        content: egui::Rect,
        row: usize,
        line_height: f32,
    ) -> Option<(egui::Rect, egui::Rect)> {
        let offset = egui::vec2(0.0, -self.canvas_geometry.row_offset(row, line_height));
        block_header_actions(content, row, line_height)
            .map(|(menu, collapse)| (menu.translate(offset), collapse.translate(offset)))
    }

    fn canvas_row_painter(
        &self,
        painter: &egui::Painter,
        content: egui::Rect,
        row: usize,
    ) -> egui::Painter {
        let mut clip = painter.clip_rect().intersect(content);
        if let Some(start) = self.canvas_geometry.composer_start {
            let top = self.shared_composer_rect(content, start..start + 1).top();
            if row < start {
                // History ends at its own panel edge, above the dock's gap.
                clip.max.y = clip
                    .max
                    .y
                    .min(top - crate::glass_shell::token::TERMINAL_FOOTER_GAP);
            } else {
                clip.min.y = clip.min.y.max(top);
            }
        }
        painter.with_clip_rect(clip)
    }

    /// Materialize one real margin row while the viewport lies between rows.
    /// Motion belongs to the session, so reusing a renderer cannot move a tab.
    pub fn canvas_viewport(
        &mut self,
        terminal: &mut TerminalState,
        policy: &crate::terminal::ProjectionPolicy,
        state: &mut crate::terminal::ProjectionViewState,
        canvas: &mut crate::transcript_canvas::TranscriptCanvas,
        ctx: &egui::Context,
    ) -> ProjectedViewport {
        let viewport = self.projected_viewport_with_state(terminal, policy, state);
        if !viewport.is_available() {
            canvas.reset();
            state.clear_canvas();
            self.canvas_geometry = Default::default();
            self.scroll_pixel_offset = 0.0;
            return viewport;
        }
        if (!self.block_mode && terminal.inline_cli_scope_floor().is_none())
            || !viewport.is_transformed()
            || self.native_vim9_identity.is_some()
            || !terminal.kitty_graphics.get_placements().is_empty()
        {
            if policy.chat_mode()
                && (terminal.is_alt_buffer_active() || terminal.chat_native_takeover())
            {
                canvas.suspend();
            } else {
                canvas.reset();
            }
            if self.canvas_geometry.translation != 0.0 {
                self.scroll_pixel_offset = 0.0;
            }
            self.canvas_geometry = crate::transcript_canvas::CanvasGeometry::default();
            state.clear_canvas();
            return self.projected_viewport_with_state(terminal, policy, state);
        }
        let reduced = ctx.data(|data| {
            data.get_temp::<bool>(egui::Id::new("organism_system_reduced_motion"))
                .unwrap_or(false)
        });
        let frame = canvas.present(
            viewport.scroll_offset(),
            viewport.document_rows(),
            viewport.plan_revision().unwrap_or(0),
            viewport.visible_rows(),
            viewport.columns(),
            state.follows_bottom(),
            self.line_height,
            ctx.input(|input| input.time),
            reduced,
        );
        // The first projection has already resolved the source anchor, checked
        // materialization limits and stamped native graphemes. A fractional
        // translation alone changes none of those. Only re-project when the
        // row window, overscan or follow ownership actually changed.
        let same_window = frame.offset_rows == viewport.scroll_offset()
            && frame.margin == (viewport.rows() > viewport.visible_rows())
            && frame.follows_live == state.follows_bottom();
        state.set_canvas_offset(frame.offset_rows, frame.follows_live, frame.margin);
        let viewport = if same_window {
            viewport
        } else {
            self.projected_viewport_with_state(terminal, policy, state)
        };
        self.canvas_geometry = crate::transcript_canvas::CanvasGeometry {
            translation: frame.translation,
            margin: frame.margin,
            composer_start: viewport.chat_composer_rows().map(|rows| rows.start),
        };
        self.scroll_pixel_offset = frame.translation;
        // Opt-in read-only native acceptance trace. No terminal content or
        // filesystem labels are recorded and this never changes follow intent.
        static TRACE_CANVAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *TRACE_CANVAS.get_or_init(|| std::env::var_os("JTERM_REFERENCE_CANVAS_TRACE").is_some())
        {
            let observation = format!(
                "owner={} rows={} cols={} document={} offset={} follow={} translation={} anchor={:?}",
                terminal as *const TerminalState as usize,
                viewport.rows(),
                viewport.columns(),
                viewport.document_rows(),
                viewport.scroll_offset(),
                state.follows_bottom(),
                frame.translation,
                viewport.first_raw_anchor_in_row(0)
            );
            let key = egui::Id::new((
                "reference-canvas-observation",
                terminal as *const TerminalState as usize,
            ));
            let changed = ctx.data_mut(|data| {
                if data.get_temp::<String>(key).as_ref() == Some(&observation) {
                    false
                } else {
                    data.insert_temp(key, observation.clone());
                    true
                }
            });
            if changed {
                log::info!(target: "ember::reference_workspace", "REFERENCE_CANVAS_STATE {observation}");
            }
        }
        if frame.animating {
            ctx.request_repaint();
        }
        viewport
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native paint snapshots retained graphics")
    )]
    pub(crate) fn published_kitty_graphics(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
    ) -> std::sync::Arc<PublishedKittyGraphics> {
        std::sync::Arc::new(PublishedKittyGraphics {
            pixels: terminal.kitty_graphics.snapshot(),
            anchors: if viewport.is_transformed() {
                terminal
                    .kitty_graphics
                    .get_placements()
                    .iter()
                    .map(|placement| Self::projected_kitty_anchor(terminal, viewport, placement))
                    .collect()
            } else {
                Vec::new()
            },
        })
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native paint presents retained graphics")
    )]
    pub(crate) fn set_retained_graphics(
        &mut self,
        graphics: std::sync::Arc<PublishedKittyGraphics>,
    ) {
        self.retained_graphics = Some(graphics);
    }

    pub fn set_projection_frame(
        &mut self,
        terminal: &TerminalState,
        viewport: ProjectedViewport,
        policy: &crate::terminal::ProjectionPolicy,
    ) {
        self.retained_graphics = None;
        self.frame_projection = Some((
            terminal as *const TerminalState as usize,
            viewport,
            TerminalFrame::Live,
        ));
        self.requested_collapsed_zone_ids.clear();
        self.requested_collapsed_zone_ids
            .extend(policy.collapsed_zone_ids());
    }

    #[allow(dead_code)] // Called by the binary workspace.
    pub(crate) fn set_retained_projection_frame(
        &mut self,
        terminal: &TerminalState,
        viewport: ProjectedViewport,
        canvas: crate::transcript_canvas::CanvasGeometry,
        inline_text: bool,
    ) {
        self.frame_projection = Some((
            terminal as *const TerminalState as usize,
            viewport,
            TerminalFrame::Retained { inline_text },
        ));
        self.canvas_geometry = canvas;
        self.scroll_pixel_offset = canvas.translation;
        self.requested_collapsed_zone_ids.clear();
    }

    /// Admit an absolute drag before canvas presentation, exactly as wheel and
    /// keyboard input are admitted before drawing their destination. A request
    /// applied after drawing otherwise leaves the held thumb one frame behind
    /// and can stay stale when no subsequent pointer event arrives.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_canvas_scrollbar(
        &mut self,
        terminal: &mut TerminalState,
        policy: &crate::terminal::ProjectionPolicy,
        state: &mut crate::terminal::ProjectionViewState,
        canvas: &mut crate::transcript_canvas::TranscriptCanvas,
        ctx: &egui::Context,
        rect: egui::Rect,
        interaction_enabled: bool,
        focus_enabled: bool,
    ) {
        if !self.dragging_scrollbar
            && !ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Primary))
        {
            return;
        }
        let viewport = self.projected_viewport_with_state(terminal, policy, state);
        if !viewport.is_available() {
            self.dragging_scrollbar = false;
            self.projected_scroll_request = None;
            canvas.reset();
            return;
        }
        // While captured, the pointer owns the presented coordinate even if a
        // queued wheel/page destination was admitted before this frame.
        if self.dragging_scrollbar {
            canvas.stop();
        }
        if let Some(request) = self.scrollbar_input(
            ctx,
            terminal as *const TerminalState as usize,
            &viewport,
            rect,
            interaction_enabled,
            focus_enabled,
        ) {
            match request {
                ProjectedScrollRequest::SetPixelOffset(pixels) => {
                    if !canvas.seek_pixels(pixels) {
                        let row = (pixels / f64::from(self.line_height.max(1.0))).round() as usize;
                        if viewport.is_transformed() {
                            state.set_offset(row, &viewport);
                        } else {
                            terminal.scroll_offset = row.min(viewport.max_scroll_offset());
                        }
                    }
                }
                ProjectedScrollRequest::Delta(rows) => {
                    if !canvas.page(rows, self.line_height) {
                        if viewport.is_transformed() {
                            state.scroll(rows, &viewport);
                        } else {
                            terminal.scroll(rows);
                        }
                    }
                }
            }
            ctx.request_repaint();
        }
    }

    fn scrollbar_track(
        &self,
        viewport: &ProjectedViewport,
        rect: egui::Rect,
    ) -> (egui::Rect, egui::Rect) {
        let (content, mut track) = self.layout_rects(rect);
        if let Some(composer) = viewport.chat_composer_rows() {
            track.max.y = track
                .max
                .y
                .min(self.shared_composer_rect(content, composer).top());
        }
        // Include the empty gap and right padding, never real terminal cells.
        let hit = egui::Rect::from_min_max(
            egui::pos2(content.right(), track.top()),
            egui::pos2(rect.right(), track.bottom()),
        );
        (track, hit)
    }

    fn scrollbar_geometry(
        &self,
        viewport: &ProjectedViewport,
        track: egui::Rect,
    ) -> Option<(egui::Rect, f32, f32, f32)> {
        let range = viewport.max_scroll_offset();
        if range == 0 || viewport.document_rows() <= viewport.visible_rows() {
            return None;
        }
        let height = track.height();
        let thumb_height =
            Self::scrollbar_thumb_height(viewport.visible_rows(), viewport.document_rows(), height);
        let offset = (viewport.scroll_offset() as f32
            - self.canvas_geometry.translation / self.line_height.max(1.0))
        .clamp(0.0, range as f32);
        let y = height - thumb_height - offset / range as f32 * (height - thumb_height);
        Some((
            egui::Rect::from_min_size(
                egui::pos2(track.left(), track.top() + y),
                egui::vec2(track.width(), thumb_height),
            ),
            height,
            thumb_height,
            range as f32,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn scrollbar_input(
        &mut self,
        ctx: &egui::Context,
        terminal: usize,
        viewport: &ProjectedViewport,
        rect: egui::Rect,
        interaction_enabled: bool,
        focus_enabled: bool,
    ) -> Option<ProjectedScrollRequest> {
        let frame = (terminal, ctx.input(|input| input.time));
        if self.scrollbar_input_frame == Some(frame) {
            return None;
        }
        self.scrollbar_input_frame = Some(frame);
        if !interaction_enabled || !focus_enabled {
            self.dragging_scrollbar = false;
            return None;
        }
        if self.scrollbar_terminal != Some(terminal) {
            self.dragging_scrollbar = false;
        }
        let (track, hit) = self.scrollbar_track(viewport, rect);
        let Some((thumb, height, thumb_height, range)) = self.scrollbar_geometry(viewport, track)
        else {
            self.dragging_scrollbar = false;
            return None;
        };
        let pressed = ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Primary));
        let released =
            ctx.input(|input| input.pointer.button_released(egui::PointerButton::Primary));
        let mut grabbed = false;
        if pressed {
            if let Some(pos) = ctx
                .input(|input| input.pointer.press_origin())
                .filter(|pos| hit.contains(*pos))
            {
                if pos.y >= thumb.top() && pos.y <= thumb.bottom() {
                    self.dragging_scrollbar = true;
                    grabbed = true;
                    self.scrollbar_terminal = Some(terminal);
                    self.scrollbar_grab_offset = pos.y - thumb.top();
                } else {
                    let page = viewport.visible_rows().saturating_sub(2).max(1) as isize;
                    return Some(ProjectedScrollRequest::Delta(if pos.y < thumb.top() {
                        page
                    } else {
                        -page
                    }));
                }
            }
        }
        let held = ctx.input(|input| input.pointer.primary_down());
        let request = if self.dragging_scrollbar && (held || released) {
            // The scrollbar owns the entire gesture once pressed. Its pointer
            // remains authoritative outside the six-pixel rail or pane bounds.
            ctx.input(|input| input.pointer.interact_pos())
                .and_then(|pos| {
                    let usable = height - thumb_height;
                    if usable <= 0.0 {
                        return None;
                    }
                    let y = (pos.y - track.top() - self.scrollbar_grab_offset).clamp(0.0, usable);
                    let rows = (usable - y) / usable * range;
                    let presented = viewport.scroll_offset() as f32
                        - self.canvas_geometry.translation / self.line_height.max(1.0);
                    (grabbed || (rows - presented).abs() > 0.0001).then_some(
                        ProjectedScrollRequest::SetPixelOffset(f64::from(
                            rows * self.line_height.max(1.0),
                        )),
                    )
                })
        } else {
            None
        };
        if !held {
            self.dragging_scrollbar = false;
        }
        request
    }

    pub fn take_projected_scroll_request(&mut self) -> Option<ProjectedScrollRequest> {
        self.projected_scroll_request.take()
    }

    /// 重置 renderer 的 IME 状态缓存，使下一帧重新同步 IME 状态
    pub fn reset_ime_state(&mut self) {
        self.ime_enabled = false;
        self.last_ime_rect = None;
    }

    pub fn cancel_local_selection_capture(&mut self) {
        self.local_selection_terminal = None;
    }

    #[allow(dead_code)] // The binary workspace owns the system clipboard.
    pub(crate) fn take_retained_selection_release(&mut self) -> bool {
        std::mem::take(&mut self.retained_selection_released)
    }

    /// Return focus from block chrome to the next active terminal frame.
    pub fn request_keyboard_focus(&mut self) {
        self.requested_initial_focus = false;
    }

    /// Queue a single selected-block keyboard menu for this exact terminal.
    /// Rendering revalidates both the selected record and terminal identity.
    pub fn request_block_context_menu(
        &mut self,
        terminal: &TerminalState,
        record_id: String,
        frame: u64,
    ) {
        self.requested_block_context_menu =
            Some((frame, terminal as *const TerminalState as usize, record_id));
    }

    pub fn block_context_menu_requested(&self, frame: u64) -> bool {
        self.requested_block_context_menu
            .as_ref()
            .is_some_and(|(requested, _, _)| *requested == frame)
    }

    /// Mirror app-level block selection without cloning up to 1024 record ids
    /// on every idle frame. Selection changes are comparatively rare; the
    /// renderer retains and reuses its existing string allocations otherwise.
    pub fn set_block_selection(&mut self, selection: Option<&crate::block_mode::BlockSelection>) {
        match selection {
            Some(selection) => {
                if self.selected_block_ids.as_slice() != selection.selected_ids.as_slice() {
                    self.selected_block_ids.clone_from(&selection.selected_ids);
                    self.selected_block_id_set.clear();
                    self.selected_block_id_set
                        .extend(selection.selected_ids.iter().cloned());
                }
                if self.active_block_id.as_deref() != Some(selection.active_id.as_str()) {
                    self.active_block_id = Some(selection.active_id.clone());
                }
            }
            None => {
                self.selected_block_ids.clear();
                self.selected_block_id_set.clear();
                self.active_block_id = None;
            }
        }
    }

    pub fn set_block_bookmarks(&mut self, bookmarks: Option<&std::collections::HashSet<u64>>) {
        match bookmarks {
            Some(bookmarks) if &self.bookmarked_block_sequences != bookmarks => {
                self.bookmarked_block_sequences.clone_from(bookmarks);
            }
            None => self.bookmarked_block_sequences.clear(),
            Some(_) => {}
        }
    }

    pub fn invalidate_font_cache(&mut self) {
        self.instance_rows = gpu::instance::InstanceRows::default();
        self.last_rendered_grid_version = 0;
    }

    pub fn sync_font_metrics(&mut self, ctx: &egui::Context) {
        // Chat's native Run/Interrupt labels share the terminal font size.
        // Reserve their actual egui line box plus the footer's inset/padding,
        // including when the GPU atlas has tighter ascent/descent metrics.
        let control_line_height = if self.block_mode {
            ctx.fonts_mut(|fonts| {
                // A laid-out galley is pixel-rounded, unlike row_height. Use
                // the same labels/font as draw_chat_controls so its fit check
                // cannot reject a normal footer after rounding (e.g. at 32pt).
                ["Run", "Interrupt"]
                    .into_iter()
                    .map(|label| {
                        fonts
                            .layout_no_wrap(
                                label.into(),
                                FontId::proportional(self.font_size),
                                Color32::WHITE,
                            )
                            .size()
                            .y
                    })
                    .fold(0.0_f32, f32::max)
                    .ceil()
                    + 4.0
            })
        } else {
            0.0
        };
        // When GPU rendering is active, derive cell size from the GPU atlas font
        // metrics (ascent + |descent| and advance width) which give tighter spacing
        // than egui's row_height (which includes extra leading).
        if self.gpu_rendering && self.native_vim9_font_size.is_none() {
            if let Some(render_state) = &self.wgpu_render_state {
                let ppp = ctx.pixels_per_point();
                let renderer = render_state.renderer.read();
                if let Some(gpu_res) = renderer
                    .callback_resources
                    .get::<gpu::callback::GpuResources>()
                {
                    let (ascent, descent, advance) = gpu_res.atlas.font_metrics();
                    // Convert from physical pixels back to logical points
                    let cw = advance / ppp;
                    let ch = ((ascent - descent) / ppp) * self.line_spacing.max(0.5); // descent is negative
                    if cw.is_finite() && cw > 0.0 {
                        self.char_width = cw;
                    }
                    if ch.is_finite() && ch > 0.0 {
                        self.line_height = ch.max(control_line_height);
                    }
                    return;
                }
            }
        }

        // CPU fallback: use egui font metrics
        let font_id = FontId::monospace(self.font_size);
        let (char_width, line_height) = ctx.fonts_mut(|fonts| {
            let glyph_width = fonts.glyph_width(&font_id, '0');
            let row_height = fonts.row_height(&font_id);
            (glyph_width, row_height)
        });

        if char_width.is_finite() && char_width > 0.0 {
            self.char_width = char_width;
        }

        let line_height = (line_height * self.line_spacing.max(0.5)).max(control_line_height);

        if line_height.is_finite() && line_height > 0.0 {
            self.line_height = line_height;
        }
    }

    /// 获取纹理缓存大小（用于性能监控）
    pub fn texture_cache_len(&self) -> usize {
        self.texture_cache.len()
    }

    /// Logical RGBA charges retained by this cache, excluding backend pools
    /// and any resources still held by an already submitted graphics frame.
    #[allow(dead_code, reason = "Native renderer memory telemetry")]
    pub(crate) fn texture_cache_bytes(&self) -> usize {
        self.texture_cache.bytes()
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_kitty_image_layer(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
        layer: KittyImageLayer,
    ) -> Option<(crate::kitty_graphics::KittyImage, egui::Rect)> {
        if !viewport.is_available() && self.retained_graphics.is_none() {
            return None;
        }
        let viewport_rows = i64::try_from(viewport.rows()).unwrap_or(i64::MAX);
        let graphics = self.retained_graphics.clone();
        let placements_source = graphics.as_ref().map_or_else(
            || terminal.kitty_graphics.get_placements(),
            |frame| frame.pixels.get_placements(),
        );
        let mut placements: Vec<_> = placements_source
            .iter()
            .enumerate()
            .filter_map(|(placement_index, placement)| {
                if !layer.contains(placement.z_index) {
                    return None;
                }
                let (viewport_row, viewport_col) = if viewport.is_transformed() {
                    let rows = usize::try_from(placement.height).ok()?;
                    let cols = usize::try_from(placement.width).ok()?;
                    if rows == 0
                        || cols == 0
                        || rows > viewport.rows()
                        || cols > viewport.columns()
                        || !reserve_projected_kitty_rows(
                            self.projected_kitty_rows_remaining.as_mut()?,
                            rows,
                        )
                    {
                        return None;
                    }
                    let point = if let Some(frame) = graphics.as_ref() {
                        frame.anchors.get(placement_index).copied().flatten()?
                    } else {
                        Self::projected_kitty_anchor(terminal, viewport, placement)?
                    };
                    (i64::try_from(point.row).ok()?, point.column)
                } else {
                    (
                        viewport.kitty_viewport_row(placement.y),
                        usize::try_from(placement.x).ok()?,
                    )
                };
                (viewport_row < viewport_rows
                    && viewport_row.saturating_add(i64::from(placement.height)) > 0)
                    .then_some((placement, viewport_row, viewport_col))
            })
            .collect();
        placements.sort_by_key(|(placement, ..)| (placement.z_index, placement.image_id));

        let painter = painter.with_clip_rect(content_rect);
        let pixels_per_point = ctx.pixels_per_point().max(0.1);
        let pointer = (!placements.is_empty() && matches!(layer, KittyImageLayer::AboveText))
            .then(|| ctx.input(|i| i.pointer.interact_pos()))
            .flatten();
        let mut hit = None;
        for (placement, viewport_row, viewport_col) in placements {
            let Some(image) = graphics.as_ref().map_or_else(
                || terminal.kitty_graphics.get_image(placement.image_id),
                |frame| frame.pixels.get_image(placement.image_id),
            ) else {
                continue;
            };
            let natural_width = placement.source_width as f32 / pixels_per_point;
            let natural_height = placement.source_height as f32 / pixels_per_point;
            let (display_width, full_display_height) =
                match (placement.requested_columns, placement.requested_rows) {
                    (None, None) => (natural_width, natural_height),
                    (Some(columns), None) => {
                        let width = columns as f32 * char_width;
                        (width, width * natural_height / natural_width.max(0.1))
                    }
                    (None, Some(rows)) => {
                        let height = rows as f32 * line_height;
                        (height * natural_width / natural_height.max(0.1), height)
                    }
                    (Some(columns), Some(rows)) => {
                        (columns as f32 * char_width, rows as f32 * line_height)
                    }
                };
            let top_clip =
                (placement.clip_top_rows as f32 * line_height).min(full_display_height.max(0.0));
            let bottom_clip = (placement.clip_bottom_rows as f32 * line_height)
                .min((full_display_height - top_clip).max(0.0));
            let display_height = full_display_height - top_clip - bottom_clip;
            if display_width <= 0.0 || display_height <= 0.0 {
                continue;
            }
            let image_rect = egui::Rect::from_min_size(
                egui::pos2(
                    content_rect.left()
                        + viewport_col as f32 * char_width
                        + placement.cell_x_offset as f32 / pixels_per_point,
                    content_rect.top()
                        + viewport_row as f32 * line_height
                        + placement.cell_y_offset as f32 / pixels_per_point,
                ),
                Vec2::new(display_width, display_height),
            );
            // A crop magnifies only part of the source. Base the sampling
            // level on that crop before scrolling/viewport clipping.
            let scale = (display_width / placement.source_width as f32)
                .max(full_display_height / placement.source_height as f32)
                * pixels_per_point;
            let Some(texture) = self.texture_cache.for_paint(
                ctx,
                image,
                image_rect,
                painter.clip_rect(),
                scale,
                self.wgpu_render_state.as_ref(),
            ) else {
                continue;
            };
            let u0 = placement.source_x as f32 / image.width as f32;
            let u1 = (placement.source_x + placement.source_width) as f32 / image.width as f32;
            let source_v0 = placement.source_y as f32 / image.height as f32;
            let source_v1 =
                (placement.source_y + placement.source_height) as f32 / image.height as f32;
            let source_v_span = source_v1 - source_v0;
            let v0 = source_v0 + source_v_span * top_clip / full_display_height.max(0.1);
            let v1 = source_v1 - source_v_span * bottom_clip / full_display_height.max(0.1);
            let mesh = egui::Mesh {
                indices: vec![0, 1, 2, 0, 2, 3],
                vertices: vec![
                    egui::epaint::Vertex {
                        pos: image_rect.left_top(),
                        uv: egui::pos2(u0, v0),
                        color: Color32::WHITE,
                    },
                    egui::epaint::Vertex {
                        pos: image_rect.right_top(),
                        uv: egui::pos2(u1, v0),
                        color: Color32::WHITE,
                    },
                    egui::epaint::Vertex {
                        pos: image_rect.right_bottom(),
                        uv: egui::pos2(u1, v1),
                        color: Color32::WHITE,
                    },
                    egui::epaint::Vertex {
                        pos: image_rect.left_bottom(),
                        uv: egui::pos2(u0, v1),
                        color: Color32::WHITE,
                    },
                ],
                texture_id: texture.id,
            };
            painter.add(egui::Shape::mesh(mesh));
            // Only a successfully painted foreground placement can be clicked.
            // Later placements cover earlier ones. Clone the source Arc, never
            // the scaled texture uploaded to the GPU.
            if let Some(point) = pointer {
                let visible = image_rect.intersect(painter.clip_rect());
                if visible.is_positive() && visible.contains(point) {
                    hit = texture.source(image).map(|source| (source, visible));
                }
            }
        }
        hit
    }

    fn projected_kitty_anchor(
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        placement: &crate::kitty_graphics::KittyPlacement,
    ) -> Option<DisplayPoint> {
        if !viewport.is_transformed() {
            return None;
        }
        let rows = usize::try_from(placement.height).ok()?;
        let cols = usize::try_from(placement.width).ok()?;
        if rows == 0 || cols == 0 || rows > viewport.rows() || cols > viewport.columns() {
            return None;
        }
        let start_absolute = kitty_absolute_row(terminal.scrollback.len(), placement.y)?;
        let mut first = None;
        for delta_row in 0..rows {
            let raw_row =
                terminal.raw_row_id_at_absolute(start_absolute.checked_add(delta_row)?)?;
            let start = viewport.display_point_for(crate::terminal::RawCellAnchor {
                row_id: raw_row,
                column: placement.x as usize,
            })?;
            let end = viewport.display_point_for(crate::terminal::RawCellAnchor {
                row_id: raw_row,
                column: (placement.x as usize).checked_add(cols - 1)?,
            })?;
            if start.row != end.row
                || end.column != start.column.checked_add(cols - 1)?
                || first.is_some_and(|first: DisplayPoint| {
                    start.row != first.row + delta_row || start.column != first.column
                })
            {
                return None;
            }
            first.get_or_insert(start);
        }
        first
    }

    fn block_gutter_width(&self) -> f32 {
        if self.block_mode && (!self.continuous_block || self.glass_chat_requested) {
            BLOCK_GUTTER_WIDTH
        } else {
            0.0
        }
    }

    fn content_size(&self, available: Vec2) -> Vec2 {
        let outer_width = (available.x - self.padding * 2.0).max(self.char_width);
        let outer_height = (available.y - self.padding * 2.0).max(self.line_height);
        let reserved_scrollbar_width = (Self::SCROLLBAR_WIDTH + Self::SCROLLBAR_GAP)
            .min((outer_width - self.char_width).max(0.0));
        // Native grid admission follows the saved mode, not the current
        // prompt's transient dock/fallback presentation. The painter may omit
        // its stripe, but that must not add a PTY column on restore.
        let reserved_block_gutter = if self.block_mode {
            BLOCK_GUTTER_WIDTH
        } else {
            0.0
        }
        .min((outer_width - reserved_scrollbar_width - self.char_width).max(0.0));

        Vec2::new(
            (outer_width - reserved_scrollbar_width - reserved_block_gutter).max(self.char_width),
            outer_height,
        )
    }

    /// Minimum size of each child produced by a split. This is deliberately
    /// based on cells rather than a pane-count cap, so a larger window can
    /// still host more panes while every new terminal remains usable.
    pub fn minimum_split_pane_size(&self) -> Vec2 {
        Vec2::new(
            self.char_width * Self::MIN_SPLIT_COLS
                + self.padding * 2.0
                + Self::SCROLLBAR_WIDTH
                + Self::SCROLLBAR_GAP
                + self.block_gutter_width(),
            self.line_height * Self::MIN_SPLIT_ROWS + self.padding * 2.0,
        )
    }

    fn layout_rects(&self, rect: egui::Rect) -> (egui::Rect, egui::Rect) {
        // Deeply nested layouts can restore panes smaller than one cell. Keep
        // all child geometry inside the pane instead of extending a forced
        // one-cell rectangle into its neighbours.
        let safe_padding = if self.padding.is_finite() {
            self.padding.max(0.0)
        } else {
            0.0
        };
        let inset_x = safe_padding.min(rect.width().max(0.0) * 0.5);
        let inset_y = safe_padding.min(rect.height().max(0.0) * 0.5);
        let outer_rect = egui::Rect::from_min_max(
            egui::pos2(rect.left() + inset_x, rect.top() + inset_y),
            egui::pos2(rect.right() - inset_x, rect.bottom() - inset_y),
        );

        let reserved_scrollbar_width = (Self::SCROLLBAR_WIDTH + Self::SCROLLBAR_GAP)
            .min((outer_rect.width() - self.char_width).max(0.0));
        let reserved_block_gutter = self
            .block_gutter_width()
            .min((outer_rect.width() - reserved_scrollbar_width - self.char_width).max(0.0));
        let content_rect = egui::Rect::from_min_max(
            egui::pos2(outer_rect.left() + reserved_block_gutter, outer_rect.top()),
            egui::pos2(
                (outer_rect.right() - reserved_scrollbar_width).max(outer_rect.left()),
                outer_rect.bottom(),
            ),
        );
        let scrollbar_rect = egui::Rect::from_min_max(
            egui::pos2(
                (outer_rect.right() - Self::SCROLLBAR_WIDTH).max(content_rect.right()),
                outer_rect.top(),
            ),
            outer_rect.max,
        );

        (content_rect, scrollbar_rect)
    }

    /// Snapshot the visible command blocks, or `None` when chrome must not be
    /// drawn: `block_mode` is off, the pane is on the alternate screen, or
    /// visible scrollback was reflowed after a width change (the same gate
    /// search overlays use, via `viewport_buffer_mapping_is_exact`).
    fn compute_block_chrome(
        &self,
        terminal: &TerminalState,
        rows: usize,
    ) -> Option<Vec<BlockChromeEntry>> {
        self.compute_block_chrome_inner(terminal, rows, false)
    }

    fn compute_block_chrome_inner(
        &self,
        terminal: &TerminalState,
        rows: usize,
        allow_continuous: bool,
    ) -> Option<Vec<BlockChromeEntry>> {
        if !self.block_mode
            || (!allow_continuous && self.continuous_block)
            || terminal.is_alt_buffer_active()
            || !terminal.viewport_buffer_mapping_is_exact()
        {
            return None;
        }
        let records = terminal.command_records();
        if records.is_empty() {
            return None;
        }
        let cols = terminal.vt.screen.grid.row_len();
        let viewport_top = terminal.viewport_top_line_id();
        let viewport_bottom = viewport_top.saturating_add(rows.saturating_sub(1) as u64);
        // Record anchors are monotonic. Binary-search to the one block that can
        // cross the viewport top, then stop as soon as prompt starts pass the
        // bottom. This avoids allocating/scanning all retained history on each
        // frame while preserving the pure span contract in `block_mode`.
        let first_after_top = records.partition_point(|record| {
            crate::block_mode::prompt_row_line_id(
                record.prompt_start.line_id,
                record.prompt_start.column,
                cols,
            ) <= viewport_top
        });
        let first_candidate = first_after_top.saturating_sub(1);
        let newest = records.len() - 1;
        let running_duration_ms = terminal.running_duration_ms();
        let cursor_line_id = terminal
            .total_lines_scrolled
            .saturating_add(terminal.get_cursor_pos().0 as u64);
        let mut entries = Vec::new();
        for record_index in first_candidate..records.len() {
            let record = &records[record_index];
            let start = crate::block_mode::prompt_row_line_id(
                record.prompt_start.line_id,
                record.prompt_start.column,
                cols,
            );
            if start > viewport_bottom {
                break;
            }
            let next_start = records.get(record_index + 1).map(|next| {
                crate::block_mode::prompt_row_line_id(
                    next.prompt_start.line_id,
                    next.prompt_start.column,
                    cols,
                )
            });
            let live = record_index == newest && !record.complete;
            let span = if live {
                let output_extent = record
                    .output_start
                    .and_then(|start| terminal.primary_content_extent_from(start));
                crate::block_mode::visible_live_block_span(
                    record_index,
                    start,
                    output_extent.map_or(cursor_line_id, |extent| extent.max(cursor_line_id)),
                    viewport_top,
                    rows,
                )
            } else {
                crate::block_mode::visible_block_span(
                    record_index,
                    start,
                    next_start,
                    viewport_top,
                    rows,
                )
            };
            let Some(span) = span else {
                continue;
            };
            let outcome = crate::block_mode::classify_outcome(
                record.command.as_deref(),
                record.command_truncated,
                record.exit_code,
                record.state,
                record.complete,
                record_index == newest,
            );
            let has_command = record
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty());
            let header_range = semantic_block_header_range(
                has_command,
                record.complete,
                record.prompt_start,
                record.command_start,
                record.output_start,
                cols,
            );
            entries.push(BlockChromeEntry {
                selected: self.selected_block_id_set.contains(record.id.as_str()),
                active: self.active_block_id.as_deref() == Some(record.id.as_str()),
                bookmarked: self.bookmarked_block_sequences.contains(&record.sequence),
                live,
                hovered: false,
                id: record.id.clone(),
                viewport_top_line_id: viewport_top,
                cols,
                header_range,
                projected_header_range: None,
                projected_geometry: false,
                metadata_row: None,
                metadata_projection: None,
                first_row_is_raw: true,
                outcome,
                start_mark_seen: record.start_mark_seen,
                completion_provenance: record.completion_provenance,
                duration_ms: if outcome == crate::block_mode::BlockOutcome::Running {
                    running_duration_ms
                } else {
                    record.duration_ms
                },
                finished_at: record.finished_at,
                span,
            });
        }
        Some(entries)
    }

    fn projected_summary_rows(
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
    ) -> Vec<SummaryRowEntry> {
        viewport
            .row_kinds()
            .iter()
            .enumerate()
            .filter_map(|(row, kind)| {
                let crate::terminal::ProjectedRowKind::CollapsedSummary {
                    key,
                    hidden_display_rows,
                    ..
                } = *kind
                else {
                    return None;
                };
                let record = terminal
                    .command_records()
                    .get(command_record_index_for_sequence(
                        terminal.command_records(),
                        key.zone_id,
                    )?)?;
                if !record.complete {
                    return None;
                }
                Some(SummaryRowEntry {
                    preview: record.output_preview.clone(),
                    row,
                    key,
                    hidden_rows: hidden_display_rows,
                    record_id: record.id.clone(),
                })
            })
            .collect()
    }

    fn projected_buffer_point(
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        point: (u64, usize),
    ) -> Option<DisplayPoint> {
        terminal.buffer_anchor_to_projected(
            viewport,
            crate::terminal::BufferAnchor {
                line_id: point.0,
                column: point.1,
            },
        )
    }

    /// Display row of the newest card's own visual END — the same quantity the
    /// raw path computes, resolved through this viewport.
    ///
    /// Resolving the CONTENT extent instead and applying the six-row input
    /// floor in display rows was the source of three separate defects: the
    /// floor belongs to the block model and is expressed in line ids
    /// (`live_block_end_exclusive`), and measuring it in display rows is
    /// simply wrong once collapsed rows or reflow change the spacing.
    /// Resolving the model's end directly also gives `None` its correct
    /// meaning — "this card's end is off screen" — so the caller can withhold
    /// a bottom edge instead of inventing one.
    ///
    /// `rows_by_record` cannot answer this: every trailing blank live-grid row
    /// carries row provenance, so the newest record would "own" the rest of
    /// the viewport.
    fn projected_live_card_last_row(
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        record: &crate::terminal::CommandRecord,
        cols: usize,
    ) -> Option<usize> {
        let cursor_line_id = terminal
            .total_lines_scrolled
            .saturating_add(terminal.get_cursor_pos().0 as u64);
        let content = record
            .output_start
            .and_then(|start| terminal.primary_content_extent_from(start))
            .map_or(cursor_line_id, |extent| extent.max(cursor_line_id));
        let prompt_line = crate::block_mode::prompt_row_line_id(
            record.prompt_start.line_id,
            record.prompt_start.column,
            cols,
        );
        let end =
            crate::block_mode::live_block_end_exclusive(prompt_line, content).saturating_sub(1);
        // `end` is always a LIVE-GRID line — it is at least `content`, which is
        // at least the cursor line — so it can never sit inside a collapsed
        // zone (zones only cover complete records) and its column-0 cell is
        // always origin-mapped while the row is on screen. `None` therefore
        // means exactly one thing: this card's end is off screen.
        Self::projected_buffer_point(terminal, viewport, (end, 0)).map(|point| point.row)
    }

    fn projected_header_range(
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        range: Option<((u64, usize), (u64, usize))>,
        cols: usize,
    ) -> Option<(DisplayPoint, DisplayPoint)> {
        let (start_boundary, end_boundary) = range?;
        let start = Self::projected_buffer_point(terminal, viewport, start_boundary)?;
        let mut end_anchor = previous_buffer_cell(end_boundary, cols)?;
        // A semantic header extends through the raw row's trailing cells, but
        // transformed projection may omit those blanks. Search at most the
        // boundary's preceding physical row; a fully blank extra row fails
        // closed instead of making every visible block scan the whole viewport.
        let search_budget = cols.max(1);
        for _ in 0..search_budget {
            if (end_anchor.line_id, end_anchor.column) < start_boundary {
                return None;
            }
            if let Some(end) = terminal.buffer_anchor_to_projected(viewport, end_anchor) {
                return (start <= end).then_some((start, end));
            }
            end_anchor = previous_buffer_cell((end_anchor.line_id, end_anchor.column), cols)?;
        }
        None
    }

    /// The one rule for choosing this frame's chrome source, shared by
    /// painting and every hit test so the two cannot disagree about which card
    /// owns a row — and therefore which card a click selects.
    ///
    /// (The two sources can still differ on `ends_in_viewport`, a decorative
    /// bottom-edge cap; see `projected_span_edge_flags`. That shifts a card's
    /// painted bottom by one gap, not its row ownership.)
    ///
    /// `compute_block_chrome` reads raw viewport rows directly and therefore
    /// refuses to answer unless the viewport↔buffer mapping is exact — which
    /// ordinary soft wrapping makes false the moment you scroll back, taking
    /// every card, stripe and badge with it. The projected path carries exact
    /// per-display-row provenance (`view_row_absolute`) and is fail-closed per
    /// row, so it is the correct answer in precisely that case.
    fn block_chrome_snapshot(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        rows: usize,
    ) -> Option<Vec<BlockChromeEntry>> {
        if self.continuous_block || (self.chat_mode && viewport.key().is_bypass()) {
            return None;
        }
        if viewport.is_transformed() || !terminal.viewport_buffer_mapping_is_exact() {
            self.compute_projected_block_chrome(terminal, viewport)
        } else {
            self.compute_block_chrome(terminal, rows)
        }
    }

    /// Lightweight semantic chrome for Unified mode (`continuous_block`):
    /// preserves raw native cell layout and never claims left-click card hits,
    /// while rendering semantic left rails, hairline dividers, rounded outcome
    /// pills, selection visibility, and right-click context targets.
    fn unified_chrome_snapshot(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        rows: usize,
    ) -> Option<Vec<BlockChromeEntry>> {
        if !self.block_mode
            || !self.continuous_block
            || self.chat_mode
            || terminal.is_alt_buffer_active()
        {
            return None;
        }
        if viewport.is_transformed() || !terminal.viewport_buffer_mapping_is_exact() {
            self.compute_projected_block_chrome_inner(terminal, viewport, true)
        } else {
            self.compute_block_chrome_inner(terminal, rows, true)
        }
    }

    fn compute_projected_block_chrome(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
    ) -> Option<Vec<BlockChromeEntry>> {
        self.compute_projected_block_chrome_inner(terminal, viewport, false)
    }

    fn compute_projected_block_chrome_inner(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        allow_continuous: bool,
    ) -> Option<Vec<BlockChromeEntry>> {
        if !self.block_mode
            || (!allow_continuous && self.continuous_block)
            || terminal.is_alt_buffer_active()
        {
            return None;
        }
        let records = terminal.command_records();
        if records.is_empty() {
            return None;
        }
        let cols = terminal.vt.screen.grid.row_len();
        // Only visible blocks need per-frame chrome. A full-record vector made
        // idle rendering grow with retained command history even when only a
        // handful of rows were on screen.
        let mut rows_by_record = std::collections::BTreeMap::<usize, (usize, usize)>::new();
        for row in 0..viewport.rows() {
            let Some(kind) = viewport.row_kind(row) else {
                continue;
            };
            let record_index = match kind {
                crate::terminal::ProjectedRowKind::BlockHeader { sequence, .. } => {
                    command_record_index_for_sequence(records, sequence).filter(|index| {
                        records[*index].complete
                            || records[*index].state == crate::terminal::CommandState::Running
                    })
                }
                crate::terminal::ProjectedRowKind::CollapsedSummary { key, .. } => {
                    command_record_index_for_sequence(records, key.zone_id)
                        .filter(|index| records[*index].complete)
                }
                crate::terminal::ProjectedRowKind::Raw => {
                    let Some(absolute) = viewport.view_row_absolute(row) else {
                        continue;
                    };
                    let Some(raw_row_id) = terminal.raw_row_id_at_absolute(absolute) else {
                        continue;
                    };
                    // A genuine empty raw row has row provenance but no cell
                    // origin span. It still belongs to its command card; only
                    // synthetic padding has neither and was gated above.
                    let raw_anchor = viewport.first_raw_anchor_in_row(row).unwrap_or(
                        crate::terminal::RawCellAnchor {
                            row_id: raw_row_id,
                            column: 0,
                        },
                    );
                    // The projected row already carries the absolute source of
                    // its first tracked origin. Validate the stable identity
                    // in O(1) instead of searching the full scrollback by id
                    // for every visible row on every frame.
                    if raw_row_id != raw_anchor.row_id {
                        continue;
                    }
                    let Some(anchor) =
                        terminal.absolute_to_buffer_anchor((absolute, raw_anchor.column))
                    else {
                        continue;
                    };
                    let after = records.partition_point(|record| {
                        normalized_block_anchor(
                            record.prompt_start.line_id,
                            record.prompt_start.column,
                            cols,
                        ) <= (anchor.line_id, anchor.column)
                    });
                    // One display row can carry the tail of one block AND the
                    // prompt of the next — a command whose output ended
                    // without a newline, or two raw rows rejoined by reflow.
                    // The first origin span names the OLDER block, but the raw
                    // path gives such a row to the NEWER one (its
                    // `prompt_row_line_id` normalizes a mid-row prompt to that
                    // row). Follow the raw path so the two chrome sources can
                    // never disagree about which card owns the row.
                    after.checked_sub(1).map(|mut index| {
                        while let Some(next) = records.get(index + 1) {
                            let starts_here = Self::projected_buffer_point(
                                terminal,
                                viewport,
                                normalized_block_anchor(
                                    next.prompt_start.line_id,
                                    next.prompt_start.column,
                                    cols,
                                ),
                            )
                            .is_some_and(|point| point.row == row);
                            if !starts_here {
                                break;
                            }
                            index += 1;
                        }
                        index
                    })
                }
                crate::terminal::ProjectedRowKind::Padding
                | crate::terminal::ProjectedRowKind::BlockSpacer { .. }
                | crate::terminal::ProjectedRowKind::CompanionStatus { .. } => None,
            };
            if let Some(index) = record_index {
                rows_by_record
                    .entry(index)
                    .and_modify(|bounds| {
                        bounds.0 = bounds.0.min(row);
                        bounds.1 = bounds.1.max(row);
                    })
                    .or_insert((row, row));
            }
        }
        let newest = records.len() - 1;
        let running_duration_ms = terminal.running_duration_ms();
        let mut entries = Vec::new();
        for (record_index, (first_row, last_row)) in rows_by_record {
            let record = &records[record_index];
            let outcome = crate::block_mode::classify_outcome(
                record.command.as_deref(),
                record.command_truncated,
                record.exit_code,
                record.state,
                record.complete,
                record_index == newest,
            );
            let live = record_index == newest && !record.complete;
            let has_command = record
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty());
            let header_range = semantic_block_header_range(
                has_command,
                record.complete,
                record.prompt_start,
                record.command_start,
                record.output_start,
                cols,
            );
            let projected_header_range = viewport
                .chat_command_spans()
                .iter()
                .find(|command| command.sequence == record.sequence)
                .and_then(|command| {
                    let last = command.rows.end.checked_sub(1)?;
                    let (_, right) = viewport.real_column_bounds(last)?;
                    Some((
                        DisplayPoint::new(command.rows.start, command.column),
                        DisplayPoint::new(last, right),
                    ))
                })
                .or_else(|| Self::projected_header_range(terminal, viewport, header_range, cols));
            let prompt = normalized_block_anchor(
                record.prompt_start.line_id,
                record.prompt_start.column,
                cols,
            );
            let prompt = Self::projected_buffer_point(terminal, viewport, prompt);
            // A transformed row can contain cells from more than one raw row.
            // Only seal a completed block when the following prompt is visibly
            // proven to begin at column zero immediately after this span.
            let next_prompt = records
                .get(record_index + 1)
                .map(|next| {
                    normalized_block_anchor(
                        next.prompt_start.line_id,
                        next.prompt_start.column,
                        cols,
                    )
                })
                .and_then(|next| Self::projected_buffer_point(terminal, viewport, next));
            let metadata_row = (first_row..=last_row).find(|row| matches!(viewport.row_kind(*row), Some(crate::terminal::ProjectedRowKind::BlockHeader { sequence, .. }) if sequence == record.sequence));
            let (starts_in_viewport, ends_in_viewport) =
                projected_span_edge_flags(prompt, next_prompt, first_row, last_row);
            let starts_in_viewport = starts_in_viewport || metadata_row == Some(first_row);
            // A display-only separator proves the card ended even when the
            // next prompt itself is just below the viewport.
            let ends_in_viewport = ends_in_viewport
                || matches!(
                    viewport.row_kind(last_row.saturating_add(1)),
                    Some(
                        crate::terminal::ProjectedRowKind::BlockSpacer { .. }
                            | crate::terminal::ProjectedRowKind::CompanionStatus { .. }
                            | crate::terminal::ProjectedRowKind::BlockHeader { .. }
                    )
                );
            // The newest card has no next prompt to cap it, and its idle input
            // surface has a six-row floor. Route it through the same pure rule
            // the raw path uses, on a real content extent rather than on
            // `rows_by_record` — which counts every trailing blank live-grid
            // row and would let the card swallow the viewport.
            // The newest card has no next prompt to cap it. Resolve the block
            // model's own end through this viewport: when it lands on screen
            // that IS the card's end, and when it does not the card is genuinely
            // clipped, so it covers the rows it owns and claims no bottom edge.
            let (last_row, ends_in_viewport) = if live {
                match Self::projected_live_card_last_row(terminal, viewport, record, cols) {
                    Some(end_row) => (end_row.clamp(first_row, last_row.max(end_row)), true),
                    None => (last_row, false),
                }
            } else {
                (last_row, ends_in_viewport)
            };
            entries.push(BlockChromeEntry {
                selected: self.selected_block_id_set.contains(record.id.as_str()),
                active: self.active_block_id.as_deref() == Some(record.id.as_str()),
                bookmarked: self.bookmarked_block_sequences.contains(&record.sequence),
                live,
                hovered: false,
                id: record.id.clone(),
                viewport_top_line_id: 0,
                cols,
                header_range,
                projected_header_range,
                projected_geometry: true,
                metadata_row,
                metadata_projection: Some(viewport.key()),
                first_row_is_raw: matches!(
                    viewport.row_kind(first_row),
                    Some(crate::terminal::ProjectedRowKind::Raw)
                ),
                outcome,
                start_mark_seen: record.start_mark_seen,
                completion_provenance: record.completion_provenance,
                duration_ms: if outcome == crate::block_mode::BlockOutcome::Running {
                    running_duration_ms
                } else {
                    record.duration_ms
                },
                finished_at: record.finished_at,
                span: crate::block_mode::VisibleBlockSpan {
                    record_index,
                    first_row,
                    last_row,
                    starts_in_viewport,
                    ends_in_viewport,
                },
            });
        }
        (!entries.is_empty()).then_some(entries)
    }

    fn summary_at_position(
        summaries: &[SummaryRowEntry],
        pos: egui::Pos2,
        content_rect: egui::Rect,
        line_height: f32,
        rows: usize,
    ) -> Option<&SummaryRowEntry> {
        if !content_rect.contains(pos) || !line_height.is_finite() || line_height <= 0.0 {
            return None;
        }
        let row = (((pos.y - content_rect.top()) / line_height).floor() as usize)
            .min(rows.saturating_sub(1));
        summaries.iter().find(|summary| summary.row == row)
    }

    fn draw_collapsed_summaries(
        &self,
        painter: &egui::Painter,
        summaries: &[SummaryRowEntry],
        hovered_row: Option<usize>,
        content_rect: egui::Rect,
        line_height: f32,
    ) {
        let fg = self.theme.terminal_foreground();
        let accent = self.block_accent_color();
        let font = FontId::monospace(self.font_size);
        for summary in summaries {
            let hovered = hovered_row == Some(summary.row);
            let (_, row_height) = snapped_span(content_rect.top(), summary.row, line_height);
            let row_top = self.canvas_row_content(content_rect, summary.row).top()
                + summary.row as f32 * line_height;
            let y = row_top + row_height * 0.5;
            let Some(clip) = collapsed_summary_clip(content_rect, y, row_height, self.char_width)
            else {
                continue;
            };
            let mut label = crate::block_mode::collapsed_summary_text(summary.hidden_rows);
            if !summary.preview.is_empty() {
                label.push_str("  Preview: ");
                label.push_str(&summary.preview);
            }
            let text_color = if hovered { fg } else { fg.gamma_multiply(0.84) };
            let galley = painter.layout_no_wrap(label, font.clone(), text_color);
            let pad_x = (self.char_width * 0.65).max(6.0);
            let pill_left = content_rect.left() + (self.char_width * 0.35).max(3.0);
            let pill_right = (pill_left + galley.size().x + pad_x * 2.0)
                .min((content_rect.right() - 4.0).max(pill_left + 1.0));
            let pill_rect = egui::Rect::from_min_max(
                egui::pos2(pill_left, row_top + 1.0),
                egui::pos2(pill_right, (row_top + row_height - 1.0).max(row_top + 2.0)),
            );
            let fill = Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                if hovered { 48 } else { 24 },
            );
            let stroke_color = Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                if hovered { 165 } else { 85 },
            );
            let clipped = painter.with_clip_rect(clip);
            clipped.rect(
                pill_rect,
                egui::CornerRadius::same(4),
                fill,
                egui::Stroke::new(1.0, stroke_color),
                egui::StrokeKind::Inside,
            );
            clipped.galley(
                egui::pos2(pill_left + pad_x, y - galley.size().y * 0.5),
                galley,
                text_color,
            );
        }
    }

    fn block_accent_color(&self) -> Color32 {
        crate::theme::Theme::rgb_to_color32(self.theme.tabbar.active_border)
    }

    /// Outcome → semantic theme color. Navigation/live state uses the theme
    /// accent rather than success green; background output shares that accent,
    /// while an unreported status uses warning yellow instead of pretending it
    /// succeeded or failed.
    fn block_outcome_color(&self, outcome: crate::block_mode::BlockOutcome) -> Color32 {
        use crate::block_mode::BlockOutcome;
        match outcome {
            BlockOutcome::Success => {
                crate::theme::Theme::rgb_to_color32(self.theme.terminal.ansi_colors[2])
            }
            BlockOutcome::Failed(_) => {
                crate::theme::Theme::rgb_to_color32(self.theme.terminal.ansi_colors[1])
            }
            BlockOutcome::Unknown => {
                crate::theme::Theme::rgb_to_color32(self.theme.terminal.ansi_colors[3])
            }
            BlockOutcome::Prompt | BlockOutcome::Running | BlockOutcome::Background => {
                self.block_accent_color()
            }
        }
    }

    fn block_card_overlay(&self, entry: &BlockChromeEntry) -> Color32 {
        let accent = self.block_accent_color();
        let foreground = self.theme.terminal_foreground();
        let (color, alpha): (Color32, u8) = match block_card_emphasis(
            entry.active,
            entry.selected,
            entry.hovered,
            entry.live,
            entry.outcome,
        ) {
            BlockCardEmphasis::ActiveSelection => (accent, 42), // active edge
            BlockCardEmphasis::Selected => (accent, 20),        // 0.08
            // 悬停绝不能把失败/未知块的结果色抹掉:保持结果色,并且比未悬停
            // 时更亮,这样"悬停"仍然可读,而"失败"不会消失。
            BlockCardEmphasis::Hovered
                if crate::block_mode::card_tint_prefers_outcome(entry.outcome) =>
            {
                (self.block_outcome_color(entry.outcome), 40) // 0.16
            }
            BlockCardEmphasis::Hovered => (foreground, 13), // 0.05
            BlockCardEmphasis::Live => (accent, 12),        // live input
            BlockCardEmphasis::Failed => (self.block_outcome_color(entry.outcome), 28), // 0.11
            BlockCardEmphasis::Background => (accent, 18),  // 0.07
            BlockCardEmphasis::Neutral
                if entry.outcome == crate::block_mode::BlockOutcome::Success =>
            {
                (foreground, 0) // completed history belongs to the canvas
            }
            BlockCardEmphasis::Neutral => (foreground, 5), // preserve unknown-state treatment
        };
        let alpha = (f32::from(alpha) * self.opacity.clamp(0.0, 1.0)).round() as u8;
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
    }

    fn block_card_border(&self, entry: &BlockChromeEntry) -> (f32, Color32) {
        let accent = self.block_accent_color();
        let foreground = self.theme.terminal_foreground();
        let (width, color, alpha) = match block_card_emphasis(
            entry.active,
            entry.selected,
            entry.hovered,
            entry.live,
            entry.outcome,
        ) {
            BlockCardEmphasis::ActiveSelection => (2.0, accent, 235), // 0.92
            BlockCardEmphasis::Selected => (1.0, accent, 122),        // 0.48
            BlockCardEmphasis::Hovered
                if crate::block_mode::card_tint_prefers_outcome(entry.outcome) =>
            {
                (1.0, self.block_outcome_color(entry.outcome), 61) // 0.24
            }
            BlockCardEmphasis::Hovered => (1.0, foreground, 41), // 0.16
            BlockCardEmphasis::Live => (1.0, accent, 82),        // 0.32
            BlockCardEmphasis::Background => (1.0, accent, 61),  // 0.24
            BlockCardEmphasis::Neutral
                if entry.outcome == crate::block_mode::BlockOutcome::Success =>
            {
                (0.0, foreground, 0)
            }
            BlockCardEmphasis::Failed | BlockCardEmphasis::Neutral => {
                (1.0, foreground, 20) // 0.08
            }
        };
        (
            width,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha),
        )
    }

    fn block_visual_bottom(entry: &BlockChromeEntry, _viewport_rows: usize) -> bool {
        entry.span.ends_in_viewport
    }

    fn card_geometry(
        &self,
        entry: &BlockChromeEntry,
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) -> Option<BlockCardGeometry> {
        let offset = self
            .canvas_geometry
            .row_offset(entry.span.first_row, line_height);
        let extended = egui::Rect::from_min_max(
            content_rect.min,
            content_rect.max
                + egui::vec2(
                    0.0,
                    if self.canvas_geometry.margin {
                        line_height
                    } else {
                        0.0
                    },
                ),
        );
        block_card_geometry(
            extended,
            entry.span,
            line_height,
            self.block_compact,
            Self::block_visual_bottom(entry, viewport_rows),
        )
        .map(|mut geometry| {
            geometry.rect = geometry.rect.translate(egui::vec2(0.0, -offset));
            geometry
        })
    }

    fn finished_block_at_position<'a>(
        &self,
        entries: &'a [BlockChromeEntry],
        pos: egui::Pos2,
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) -> Option<(&'a BlockChromeEntry, bool)> {
        if !line_height.is_finite()
            || line_height <= 0.0
            || pos.y < content_rect.top()
            || pos.y >= content_rect.bottom()
        {
            return None;
        }
        let row = (((self
            .canvas_geometry
            .inverse_y(pos.y, content_rect.top(), line_height)
            - content_rect.top())
            / line_height)
            .floor()
            .max(0.0) as usize)
            .min(viewport_rows.saturating_sub(1));
        let entry = entries.iter().find(|entry| {
            entry.span.first_row <= row
                && row <= entry.span.last_row
                && !entry.live
                && entry.outcome != crate::block_mode::BlockOutcome::Prompt
        })?;
        let geometry = self.card_geometry(entry, content_rect, line_height, viewport_rows)?;
        let hit_rect = egui::Rect::from_min_max(
            egui::pos2(
                geometry.rect.left() - crate::block_mode::GUTTER_CLICK_BAND_PX,
                geometry.rect.top(),
            ),
            geometry.rect.right_bottom(),
        );
        if !hit_rect.contains(pos) {
            return None;
        }
        let col = if self.char_width.is_finite() && self.char_width > 0.0 {
            (((pos.x - content_rect.left()).max(0.0) / self.char_width).floor() as usize)
                .min(entry.cols.saturating_sub(1))
        } else {
            0
        };
        let header = if pos.x < content_rect.left() || entry.metadata_row == Some(row) {
            true
        } else if entry.projected_geometry {
            projected_header_contains(entry.projected_header_range, DisplayPoint::new(row, col))
        } else {
            let point = (entry.viewport_top_line_id.saturating_add(row as u64), col);
            block_header_contains(entry.header_range, point)
        };
        Some((entry, header))
    }

    /// Exact surface ownership used by all three buttons and wheel routing.
    /// In Block Mode, immutable finished/history rows and every non-content
    /// area (gutter, padding, scrollbar) stay local. Only the semantic live
    /// card span belongs to an app on the primary grid; alternate-screen
    /// content is wholly app-owned.
    #[allow(dead_code)] // Public/test compatibility; application uses projected ownership.
    pub fn pointer_app_mouse_eligible(&self, terminal: &TerminalState, pos: egui::Pos2) -> bool {
        if terminal.projection_unavailable().is_some() {
            return false;
        }
        self.pointer_app_mouse_eligible_for_rows(
            terminal,
            None,
            pos,
            terminal.vt.screen.grid.rows(),
        )
    }

    pub fn pointer_app_mouse_eligible_projected(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        pos: egui::Pos2,
    ) -> bool {
        if terminal.projection_unavailable().is_some() || !viewport.is_available() {
            return false;
        }
        if viewport.is_transformed() {
            let Some(content_rect) = self.last_content_rect.filter(|rect| rect.contains(pos))
            else {
                return false;
            };
            let (row, col) = grid_position_from_content(
                self.canvas_pointer_position(pos),
                self.canvas_mapping_rect(content_rect),
                self.char_width,
                self.line_height,
                viewport.columns(),
                viewport.rows(),
            );
            let Some((raw_grid_row, _)) = viewport.application_cell(DisplayPoint::new(row, col))
            else {
                return false;
            };
            if !matches!(
                viewport.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::Raw)
            ) {
                return false;
            }
            let records = terminal.command_records();
            let Some((record_index, record)) = records.iter().enumerate().next_back() else {
                return true;
            };
            if record.complete {
                return false;
            }
            let cols = terminal.vt.screen.grid.row_len();
            let start = crate::block_mode::prompt_row_line_id(
                record.prompt_start.line_id,
                record.prompt_start.column,
                cols,
            );
            let raw_line = terminal
                .total_lines_scrolled
                .saturating_add(raw_grid_row as u64);
            let cursor_line = terminal
                .total_lines_scrolled
                .saturating_add(terminal.get_cursor_pos().0 as u64);
            let extent = record
                .output_start
                .and_then(|start| terminal.primary_content_extent_from(start))
                .unwrap_or(cursor_line)
                .max(cursor_line);
            let Some(span) = crate::block_mode::visible_live_block_span(
                record_index,
                start,
                extent,
                terminal.total_lines_scrolled,
                terminal.vt.screen.grid.rows(),
            ) else {
                return false;
            };
            return span.first_row <= raw_grid_row
                && raw_grid_row <= span.last_row
                && raw_line >= start;
        }
        self.pointer_app_mouse_eligible_for_rows(terminal, Some(viewport), pos, viewport.rows())
    }

    fn pointer_app_mouse_eligible_for_rows(
        &self,
        terminal: &TerminalState,
        viewport: Option<&ProjectedViewport>,
        pos: egui::Pos2,
        rows: usize,
    ) -> bool {
        let Some(content_rect) = self.last_content_rect else {
            return false;
        };
        if !content_rect.contains(pos) {
            return false;
        }
        if terminal.is_alt_buffer_active() {
            return true;
        }
        if !self.block_mode {
            return true;
        }
        if !self.line_height.is_finite() || self.line_height <= 0.0 {
            return false;
        }
        let row = (((pos.y - content_rect.top()) / self.line_height)
            .floor()
            .max(0.0) as usize)
            .min(rows.saturating_sub(1));
        // Same chrome the frame painted, so app-mouse ownership cannot
        // disagree with the visible cards.
        match viewport {
            Some(viewport) => self.block_chrome_snapshot(terminal, viewport, rows),
            None => self.compute_block_chrome(terminal, rows),
        }
        .as_deref()
        .is_none_or(|entries| {
            entries.iter().any(|entry| {
                entry.live && entry.span.first_row <= row && row <= entry.span.last_row
            })
        })
    }

    /// Host-side Ctrl-link ownership is broader than application mouse
    /// reporting: every real grid cell may contain a link, including unzoned
    /// history, but a finished command header is reserved for whole-card
    /// selection. Gutter, padding, and scrollbar remain outside this surface.
    #[allow(dead_code)] // Public/test compatibility; application uses projected ownership.
    pub fn pointer_link_eligible(&self, terminal: &TerminalState, pos: egui::Pos2) -> bool {
        if terminal.projection_unavailable().is_some() {
            return false;
        }
        self.pointer_link_eligible_for_rows(terminal, None, pos, terminal.vt.screen.grid.rows())
    }

    pub fn pointer_link_eligible_projected(
        &self,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        pos: egui::Pos2,
    ) -> bool {
        if terminal.projection_unavailable().is_some() || !viewport.is_available() {
            return false;
        }
        if viewport.is_transformed() {
            let Some(content_rect) = self.last_content_rect.filter(|rect| rect.contains(pos))
            else {
                return false;
            };
            let (row, col) = grid_position_from_content(
                self.canvas_pointer_position(pos),
                self.canvas_mapping_rect(content_rect),
                self.char_width,
                self.line_height,
                viewport.columns(),
                viewport.rows(),
            );
            if !matches!(
                viewport.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::Raw)
            ) || viewport
                .raw_anchor_at(DisplayPoint::new(row, col))
                .is_none()
            {
                return false;
            }
            if terminal.is_alt_buffer_active() || !self.block_mode {
                return true;
            }
            return !self
                .compute_projected_block_chrome(terminal, viewport)
                .as_deref()
                .and_then(|entries| {
                    self.finished_block_at_position(
                        entries,
                        pos,
                        content_rect,
                        self.line_height,
                        viewport.rows(),
                    )
                })
                .is_some_and(|(_, header)| header);
        }
        self.pointer_link_eligible_for_rows(terminal, Some(viewport), pos, viewport.rows())
    }

    fn pointer_link_eligible_for_rows(
        &self,
        terminal: &TerminalState,
        viewport: Option<&ProjectedViewport>,
        pos: egui::Pos2,
        rows: usize,
    ) -> bool {
        let Some(content_rect) = self.last_content_rect else {
            return false;
        };
        if !content_rect.contains(pos) {
            return false;
        }
        if terminal.is_alt_buffer_active() || !self.block_mode {
            return true;
        }
        // Same chrome the frame painted: a header that is visibly a card
        // header must reserve the click for whole-card selection.
        !match viewport {
            Some(viewport) => self.block_chrome_snapshot(terminal, viewport, rows),
            None => self.compute_block_chrome(terminal, rows),
        }
        .as_deref()
        .and_then(|entries| {
            self.finished_block_at_position(entries, pos, content_rect, self.line_height, rows)
        })
        .is_some_and(|(_, header)| header)
    }

    #[cfg(test)]
    fn pointer_is_finished_block_output(&self, terminal: &TerminalState, pos: egui::Pos2) -> bool {
        let Some(content_rect) = self.last_content_rect else {
            return false;
        };
        let rows = terminal.vt.screen.grid.rows();
        self.compute_block_chrome(terminal, rows)
            .as_deref()
            .and_then(|entries| {
                self.finished_block_at_position(entries, pos, content_rect, self.line_height, rows)
            })
            .is_some_and(|(_, header)| !header)
    }

    fn update_block_hover(
        &self,
        entries: &mut [BlockChromeEntry],
        hover_pos: Option<egui::Pos2>,
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) {
        let Some(pos) = hover_pos.filter(|pos| {
            line_height.is_finite()
                && line_height > 0.0
                && pos.y >= content_rect.top()
                && pos.y < content_rect.bottom()
        }) else {
            return;
        };
        let row = (((pos.y - content_rect.top()) / line_height)
            .floor()
            .max(0.0) as usize)
            .min(viewport_rows.saturating_sub(1));
        let Some(entry) = entries.iter_mut().find(|entry| {
            entry.span.first_row <= row
                && row <= entry.span.last_row
                && !entry.live
                && entry.outcome != crate::block_mode::BlockOutcome::Prompt
        }) else {
            return;
        };
        let Some(geometry) = self.card_geometry(entry, content_rect, line_height, viewport_rows)
        else {
            return;
        };
        let hover_rect = egui::Rect::from_min_max(
            egui::pos2(
                geometry.rect.left() - crate::block_mode::GUTTER_CLICK_BAND_PX,
                geometry.rect.top(),
            ),
            geometry.rect.right_bottom(),
        );
        entry.hovered = hover_rect.contains(pos);
    }

    /// A stable action lane outside terminal cells. Menu controls remain visible
    /// when a command fills every column and never steal output selection space.
    #[allow(clippy::too_many_arguments)]
    fn show_block_action_rail(
        &mut self,
        ui: &mut Ui,
        terminal: &TerminalState,
        entries: &[BlockChromeEntry],
        content_rect: egui::Rect,
        _pane_rect: egui::Rect,
        line_height: f32,
        rows: usize,
        interaction_enabled: bool,
    ) {
        let rendered_terminal = terminal as *const TerminalState as usize;
        if self
            .context_block_id
            .as_deref()
            .is_some_and(|id| !entries.iter().any(|entry| entry.id == id))
        {
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(ui.ctx(), id);
                self.context_block_id = None;
            }
        }
        let mut action_target_visible = false;
        for entry in entries
            .iter()
            .filter(|entry| !entry.live && entry.outcome != crate::block_mode::BlockOutcome::Prompt)
        {
            let Some(_) = self.card_geometry(entry, content_rect, line_height, rows) else {
                continue;
            };
            let header_actions = entry
                .metadata_row
                .and_then(|row| self.canvas_header_actions(content_rect, row, line_height));
            if let Some((_, collapse_rect)) = header_actions {
                let record = &terminal.command_records()[entry.span.record_index];
                let collapsed = self.requested_collapsed_zone_ids.contains(&record.sequence);
                let available =
                    collapsed || terminal.finished_output_range(record.sequence).is_some();
                let id = ui.id().with((
                    "block-header-collapse",
                    rendered_terminal,
                    &entry.id,
                    entry.metadata_row,
                    entry.metadata_projection,
                ));
                let response = ui
                    .scope_builder(
                        egui::UiBuilder::new().id_salt(id).max_rect(collapse_rect),
                        |ui| {
                            ui.set_clip_rect(collapse_rect.intersect(ui.clip_rect()));
                            ui.add_enabled_ui(interaction_enabled && available, |ui| {
                                block_action_button_symbol(
                                    ui,
                                    id,
                                    collapse_rect,
                                    entry.active || entry.hovered,
                                    crate::block_mode::output_collapse_menu_label(collapsed),
                                    Some(if self.chat_mode {
                                        if collapsed {
                                            "+"
                                        } else {
                                            "-"
                                        }
                                    } else if collapsed {
                                        "▸"
                                    } else {
                                        "▾"
                                    }),
                                )
                            })
                            .inner
                        },
                    )
                    .inner;
                if response.clicked() {
                    self.block_menu_action = Some(crate::block_mode::BlockMenuRequest {
                        record_id: entry.id.clone(),
                        action: if collapsed {
                            crate::block_mode::BlockMenuAction::ExpandOutput
                        } else {
                            crate::block_mode::BlockMenuAction::CollapseOutput
                        },
                    });
                }
                response.on_hover_text(crate::block_mode::output_collapse_menu_label(collapsed));
            }
            // No metadata row means there is no safe cell-free per-card
            // button target. Selecting the stripe/header exposes Actions in
            // the workspace toolbar; right-click and keyboard selection remain
            // available even for shared rows and clipped history cards.
            let Some((rect, _)) = header_actions else {
                continue;
            };
            let id = ui.id().with((
                "block-actions",
                rendered_terminal,
                &entry.id,
                entry.metadata_row,
                entry.metadata_projection,
            ));
            let command = terminal
                .command_records()
                .iter()
                .find(|record| record.id == entry.id)
                .and_then(|record| record.command.as_deref())
                .unwrap_or("background output");
            let status = crate::block_mode::badge_text_with_lifecycle(
                entry.outcome,
                entry.duration_ms,
                entry.start_mark_seen,
                entry.completion_provenance,
            )
            .unwrap_or_default();
            let label = format!(
                "Block actions for {}; {}",
                command.chars().take(100).collect::<String>(),
                status
            );
            let response = ui
                .scope_builder(egui::UiBuilder::new().id_salt(id).max_rect(rect), |ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    ui.add_enabled_ui(interaction_enabled, |ui| {
                        if entry.metadata_row.is_some() {
                            block_action_button_symbol(
                                ui,
                                id,
                                rect,
                                entry.active || entry.hovered,
                                &label,
                                Some(if self.chat_mode { "..." } else { "⋮" }),
                            )
                        } else {
                            block_action_button(ui, id, rect, entry.active || entry.hovered, &label)
                        }
                    })
                    .inner
                })
                .inner;
            if response.clicked() {
                self.context_block_id = Some(entry.id.clone());
                self.context_block_terminal = Some(rendered_terminal);
                self.block_click = Some(crate::block_mode::BlockClick::Select {
                    record_id: entry.id.clone(),
                    gesture: crate::block_mode::BlockSelectionGesture::Activate,
                });
            }
            if self.context_block_id.as_deref() == Some(entry.id.as_str()) {
                action_target_visible = true;
                self.show_block_context_menu(&response, terminal, rendered_terminal, true, false);
            }
            response.on_hover_text(format!("{label}\nCopy, insert, collapse or bookmark\nSelect a command header, or press Ctrl+↑, for keyboard navigation"));
        }
        if !action_target_visible {
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(ui.ctx(), id);
                self.context_block_id = None;
                self.unified_context_menu_anchor = None;
            }
        }
    }

    fn show_block_context_menu(
        &mut self,
        response: &egui::Response,
        terminal: &TerminalState,
        rendered_terminal: usize,
        from_action_button: bool,
        suppress_primary_close: bool,
    ) {
        if self.context_block_terminal != Some(rendered_terminal) {
            self.context_block_id = None;
            self.unified_context_menu_anchor = None;
            self.context_block_terminal = Some(rendered_terminal);
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(&response.ctx, id);
            }
            egui::Popup::close_id(&response.ctx, egui::Popup::default_response_id(response));
        }
        let Some(target_id) = self.context_block_id.clone() else {
            return;
        };
        let records = terminal.command_records();
        let Some(clicked_index) = records.iter().position(|record| record.id == target_id) else {
            self.context_block_id = None;
            self.unified_context_menu_anchor = None;
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(&response.ctx, id);
            }
            egui::Popup::close_id(&response.ctx, egui::Popup::default_response_id(response));
            return;
        };
        let selected_ids: Vec<&str> = if self.selected_block_id_set.contains(target_id.as_str()) {
            self.selected_block_ids.iter().map(String::as_str).collect()
        } else {
            vec![target_id.as_str()]
        };
        let selected_records: Vec<_> = records
            .iter()
            .filter(|record| record.complete && selected_ids.iter().any(|id| *id == record.id))
            .collect();
        let selected_count = selected_records.len().max(1);
        let plural = selected_count > 1;
        let has_commands = selected_records.iter().any(|record| {
            record.command_truncated
                || record
                    .command
                    .as_deref()
                    .is_some_and(|command| !command.trim().is_empty())
        });
        let has_outputs = selected_records.iter().any(|record| {
            record
                .captured_output
                .as_ref()
                .is_some_and(|output| !output.text.is_empty())
                || record.output_start.is_some()
        });
        let clicked = &records[clicked_index];
        if !clicked.complete {
            self.context_block_id = None;
            self.unified_context_menu_anchor = None;
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(&response.ctx, id);
            }
            egui::Popup::close_id(&response.ctx, egui::Popup::default_response_id(response));
            return;
        }
        // Static fields can be mirrored exactly here. Output availability is
        // deliberately unknown: the app may recover an evicted live capture
        // from its verified journal, which the renderer does not own. The
        // backend applies the authoritative output gate after that merge.
        let ask_agent_disabled_reason = crate::agent::context::block_agent_context_disabled_reason(
            clicked.command.as_deref(),
            clicked.command_exact,
            clicked.command_truncated,
            clicked.cwd.as_deref(),
            None,
        );
        let can_ask_agent = ask_agent_disabled_reason.is_none();
        let clicked_start = crate::block_mode::prompt_row_line_id(
            clicked.prompt_start.line_id,
            clicked.prompt_start.column,
            terminal.vt.screen.grid.row_len(),
        );
        let clicked_end = records
            .get(clicked_index + 1)
            .map(|next| {
                crate::block_mode::prompt_row_line_id(
                    next.prompt_start.line_id,
                    next.prompt_start.column,
                    terminal.vt.screen.grid.row_len(),
                )
                .saturating_sub(1)
            })
            .or_else(|| clicked.end.map(|end| end.line_id))
            .unwrap_or(clicked_start);
        let long_block = clicked_end.saturating_sub(clicked_start)
            >= terminal.vt.screen.grid.rows().saturating_sub(1) as u64;
        let bookmarked = self.bookmarked_block_sequences.contains(&clicked.sequence);
        let collapse_requested = self
            .requested_collapsed_zone_ids
            .contains(&clicked.sequence);
        let collapse_available = terminal.finished_output_range(clicked.sequence).is_some();
        let clicked_outcome = crate::block_mode::classify_outcome(
            clicked.command.as_deref(),
            clicked.command_truncated,
            clicked.exit_code,
            clicked.state,
            clicked.complete,
            clicked_index + 1 == records.len(),
        );
        let lifecycle_warning =
            (!matches!(clicked_outcome, crate::block_mode::BlockOutcome::Background)
                && crate::block_mode::assess_lifecycle(
                    clicked.start_mark_seen,
                    clicked.completion_provenance,
                ) != crate::block_mode::BlockLifecycleHealth::Healthy)
                .then(|| {
                    crate::block_mode::lifecycle_detail(
                        clicked.start_mark_seen,
                        clicked.completion_provenance,
                    )
                });
        let mut chosen = None;

        let popup = if from_action_button {
            egui::Popup::menu(response)
        } else if let Some(anchor) = self.unified_context_menu_anchor {
            egui::Popup::menu(response)
                .open_memory(if suppress_primary_close || response.secondary_clicked() {
                    Some(egui::SetOpenCommand::Bool(true))
                } else if response.clicked() {
                    Some(egui::SetOpenCommand::Bool(false))
                } else {
                    None
                })
                .at_position(anchor)
        } else {
            egui::Popup::context_menu(response)
        };
        let popup = if !from_action_button && self.keyboard_context_menu {
            popup.at_position(self.last_active_block_anchor_pos.unwrap_or_else(|| {
                self.last_content_rect.unwrap_or(response.rect).left_top() + egui::vec2(8.0, 8.0)
            }))
        } else {
            popup
        };
        let popup = popup.style(crate::theme::configure_popup_style);
        let popup_id = popup.get_id();
        let shown = popup.show(|ui| {
            crate::theme::configure_popup_text(ui, self.font_size);
            let viewport = ui.ctx().viewport_rect();
            ui.set_min_width(240.0_f32.min((viewport.width() - 24.0).max(96.0)));
            ui.set_max_width(360.0_f32.min((viewport.width() - 24.0).max(96.0)));
            egui::ScrollArea::vertical()
                .max_height((viewport.height() - 32.0).max(64.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(if plural {
                            format!("{selected_count} blocks selected")
                        } else {
                            format!("Block {}", clicked.sequence)
                        })
                        .strong(),
                    );
                    if let Some(command) = clicked
                        .command
                        .as_deref()
                        .filter(|command| !command.trim().is_empty())
                    {
                        ui.label(
                            egui::RichText::new(command.chars().take(160).collect::<String>())
                                .monospace(),
                        );
                    }
                    if let Some(badge) = crate::block_mode::badge_text_with_lifecycle(
                        clicked_outcome,
                        clicked.duration_ms,
                        clicked.start_mark_seen,
                        clicked.completion_provenance,
                    ) {
                        let badge_color = popup_readable_outcome_color(
                            self.block_outcome_color(clicked_outcome),
                            clicked_outcome,
                        );
                        ui.horizontal_wrapped(|ui| {
                            egui::Frame::new()
                                .fill(badge_color.gamma_multiply(0.16))
                                .stroke(egui::Stroke::new(1.0, badge_color.gamma_multiply(0.45)))
                                .corner_radius(egui::CornerRadius::same(99))
                                .inner_margin(egui::Margin::symmetric(7, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(block_badge_display_text(&badge))
                                            .small()
                                            .strong()
                                            .color(badge_color),
                                    );
                                });
                            if bookmarked {
                                let amber = Color32::from_rgb(245, 194, 108);
                                egui::Frame::new()
                                    .fill(amber.gamma_multiply(0.16))
                                    .stroke(egui::Stroke::new(1.0, amber.gamma_multiply(0.48)))
                                    .corner_radius(egui::CornerRadius::same(99))
                                    .inner_margin(egui::Margin::symmetric(7, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new("★ Bookmarked")
                                                .small()
                                                .strong()
                                                .color(amber),
                                        );
                                    });
                            }
                        });
                    } else if bookmarked {
                        let amber = Color32::from_rgb(245, 194, 108);
                        ui.colored_label(amber, "★ Bookmarked");
                    }
                    if let Some(cwd) = clicked.cwd.as_deref() {
                        ui.label(egui::RichText::new(cwd).small().weak());
                    }
                    ui.separator();
                    let review = ui.button("Review selected blocks");
                    if std::mem::take(&mut self.focus_keyboard_context_menu) {
                        review.request_focus();
                    }
                    if review.clicked() {
                        chosen = Some(crate::block_mode::BlockMenuAction::Review);
                        ui.close();
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("COPY & SHARE").small().weak());
                    if let Some(detail) = lifecycle_warning {
                        let warn_color = popup_readable_outcome_color(
                            self.block_outcome_color(crate::block_mode::BlockOutcome::Unknown),
                            crate::block_mode::BlockOutcome::Unknown,
                        );
                        ui.colored_label(warn_color, detail);
                        ui.separator();
                    }
                    if crate::block_mode::eva_failure_record(clicked)
                        && ui.button("Analyze failure with Eva").clicked()
                    {
                        chosen = Some(crate::block_mode::BlockMenuAction::AnalyzeFailureWithEva);
                        ui.close();
                    }
                    if block_menu_button(
                        ui,
                        if plural {
                            "Copy Commands"
                        } else {
                            "Copy Command"
                        },
                        has_commands,
                        "The selected block has no command",
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::CopyCommands);
                        ui.close();
                    }
                    if block_menu_button(
                        ui,
                        if plural {
                            "Copy Outputs"
                        } else {
                            "Copy Output"
                        },
                        has_outputs,
                        "The selected block has no captured output",
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::CopyOutputs);
                        ui.close();
                    }
                    if block_menu_button(
                        ui,
                        if plural { "Copy Blocks" } else { "Copy Block" },
                        has_commands || has_outputs,
                        "The selected block has no copyable text",
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::CopyBlocks);
                        ui.close();
                    }
                    if block_menu_button(
                        ui,
                        if plural {
                            "Copy Blocks as Markdown"
                        } else {
                            "Copy Block as Markdown"
                        },
                        has_commands || has_outputs,
                        "The selected block has no exportable text",
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::CopyMarkdown);
                        ui.close();
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("REUSE").small().weak());
                    if block_menu_button(
                        ui,
                        if plural {
                            "Insert Commands at Prompt"
                        } else {
                            "Insert Command at Prompt"
                        },
                        has_commands,
                        "The selection has no command to insert",
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::Reinput);
                        ui.close();
                    }
                    // Re-execute. Deliberately single-target and gated on exact shell
                    // metadata; every other refusal (no prompt, no bracketed paste,
                    // pending input, multiline) belongs to the replay guard and is
                    // reported through the status line, exactly as the sidebar's
                    // "Run again" does.
                    let rerun_disabled_reason = crate::block_mode::rerun_disabled_reason(
                        clicked.command_exact,
                        clicked.command_truncated,
                        plural,
                    );
                    if block_menu_button(
                        ui,
                        crate::block_mode::rerun_menu_label(clicked_outcome),
                        has_commands && rerun_disabled_reason.is_none(),
                        rerun_disabled_reason.unwrap_or("The selected block has no command"),
                    ) {
                        chosen = Some(crate::block_mode::BlockMenuAction::Rerun);
                        ui.close();
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("ORGANIZE & NAVIGATE").small().weak());
                    let collapse_label =
                        crate::block_mode::output_collapse_menu_label(collapse_requested);
                    if block_menu_button(
                        ui,
                        collapse_label,
                        collapse_requested || collapse_available,
                        "This block has no exact retained output to collapse",
                    ) {
                        chosen = Some(if collapse_requested {
                            crate::block_mode::BlockMenuAction::ExpandOutput
                        } else {
                            crate::block_mode::BlockMenuAction::CollapseOutput
                        });
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Scroll to Top of Block").clicked() {
                        chosen = Some(crate::block_mode::BlockMenuAction::ScrollTop);
                        ui.close();
                    }
                    if long_block && ui.button("Jump to Bottom of Block").clicked() {
                        chosen = Some(crate::block_mode::BlockMenuAction::ScrollBottom);
                        ui.close();
                    }
                    if ui.button("Search Across Blocks…").clicked() {
                        chosen = Some(crate::block_mode::BlockMenuAction::Search);
                        ui.close();
                    }
                    if ui
                        .button(if bookmarked {
                            "Remove Bookmark"
                        } else {
                            "Bookmark Block"
                        })
                        .clicked()
                    {
                        chosen = Some(crate::block_mode::BlockMenuAction::ToggleBookmark);
                        ui.close();
                    }
                    ui.separator();
                    ui.menu_button("Advanced…", |ui| {
                        if block_menu_button(
                            ui,
                            "Ask Agent About Block",
                            can_ask_agent,
                            ask_agent_disabled_reason.unwrap_or("Agent context is unavailable"),
                        ) {
                            chosen = Some(crate::block_mode::BlockMenuAction::AskAgent);
                            ui.close();
                        }
                        // frost 的 "Ask AI about block"：宽松附加路径，任何已完成块都能
                        // 作为不可信证据附加到 Agent 面板的当前对话，因此始终可用；
                        // AI 未启用等失败在派发时用状态栏说明。
                        if ui.button("Ask AI About Block").clicked() {
                            chosen = Some(crate::block_mode::BlockMenuAction::AskAi);
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Copy This Block as JSON").clicked() {
                            chosen = Some(crate::block_mode::BlockMenuAction::CopyJson);
                            ui.close();
                        }
                    });
                });
        });

        if shown.is_some() {
            response
                .ctx
                .data_mut(|data| data.insert_temp(egui::Id::new("block-action-popup"), popup_id));
            if from_action_button {
                self.context_action_popup = Some(popup_id);
            }
        } else if !suppress_primary_close {
            self.unified_context_menu_anchor = None;
        }
        if let Some(action) = chosen {
            egui::Popup::close_id(&response.ctx, popup_id);
            self.context_action_popup = None;
            self.block_menu_action = Some(crate::block_mode::BlockMenuRequest {
                record_id: target_id,
                action,
            });
            self.context_block_id = None;
            self.unified_context_menu_anchor = None;
        }
    }

    /// The card painter runs once per visible span before terminal cell
    /// backgrounds, glyphs, and Kitty layers. It never lays a translucent veil
    /// over terminal content; default cells remain transparent and reveal this
    /// backdrop, while explicit ANSI cell backgrounds stay authoritative.
    fn draw_block_card_backgrounds(
        &self,
        painter: &egui::Painter,
        entries: &[BlockChromeEntry],
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) {
        for entry in entries {
            let Some(geometry) =
                self.card_geometry(entry, content_rect, line_height, viewport_rows)
            else {
                continue;
            };
            // History is one flat canvas. Hover/live state uses tint and
            // outlines, not elevation that bleeds across adjacent output.
            painter.rect_filled(
                geometry.rect,
                geometry.rounding,
                self.block_card_overlay(entry),
            );
        }
    }

    /// Per-row opaque approximation of the already-painted card composite,
    /// used only as the GPU glyph antialiasing backdrop. Painting remains one
    /// shape per visible block; this linear row pass merely keeps transparent
    /// default-cell glyph edges color-correct when selection/live tint changes.
    fn block_row_backdrops(
        &self,
        entries: &[BlockChromeEntry],
        viewport_rows: usize,
        base_bg: Color32,
    ) -> Vec<Option<Color32>> {
        let mut rows = vec![None; viewport_rows];
        for entry in entries {
            let backdrop = composite_over_opaque(base_bg, self.block_card_overlay(entry));
            let end = entry.span.last_row.min(viewport_rows.saturating_sub(1));
            for row in rows
                .iter_mut()
                .take(end.saturating_add(1))
                .skip(entry.span.first_row)
            {
                *row = Some(backdrop);
            }
        }
        rows
    }

    fn draw_card_outline(
        painter: &egui::Painter,
        geometry: BlockCardGeometry,
        stroke: egui::Stroke,
    ) {
        if geometry.top_closed && geometry.bottom_closed {
            painter.rect_stroke(
                geometry.rect,
                geometry.rounding,
                stroke,
                egui::StrokeKind::Outside,
            );
            return;
        }

        // A clipped block has no semantic cap at that viewport edge. Draw its
        // continuing sides and only the real cap(s), never a false horizontal
        // border at the top/bottom of the window.
        let inset = stroke.width * 0.5;
        let left = geometry.rect.left() - inset;
        let right = geometry.rect.right() + inset;
        let top = geometry.rect.top() - inset;
        let bottom = geometry.rect.bottom() + inset;
        painter.line_segment([egui::pos2(left, top), egui::pos2(left, bottom)], stroke);
        painter.line_segment([egui::pos2(right, top), egui::pos2(right, bottom)], stroke);
        if geometry.top_closed {
            painter.line_segment(
                [
                    egui::pos2(left, top + inset),
                    egui::pos2(right, top + inset),
                ],
                stroke,
            );
        }
        if geometry.bottom_closed {
            painter.line_segment(
                [
                    egui::pos2(left, bottom - inset),
                    egui::pos2(right, bottom - inset),
                ],
                stroke,
            );
        }
    }

    fn draw_block_metadata(
        &self,
        painter: &egui::Painter,
        terminal: &TerminalState,
        entries: &[BlockChromeEntry],
        content: egui::Rect,
        line_height: f32,
    ) {
        for entry in entries {
            let Some(row) = entry.metadata_row else {
                continue;
            };
            let Some(record) = terminal.command_records().get(entry.span.record_index) else {
                continue;
            };
            let (top, height) = self.canvas_row_span(content, row, line_height);
            let rect = egui::Rect::from_min_max(
                egui::pos2(content.left(), top),
                egui::pos2(content.right(), top + height),
            );
            let Some(geometry) =
                self.card_geometry(entry, content, line_height, terminal.vt.screen.grid.rows())
            else {
                continue;
            };
            let rect = rect.intersect(geometry.rect);
            let foreground = self.theme.terminal_foreground();
            if !self.chat_mode {
                painter.rect_filled(
                    rect,
                    egui::CornerRadius {
                        nw: 6,
                        ne: 6,
                        sw: 0,
                        se: 0,
                    },
                    foreground.gamma_multiply(0.035),
                );
            }
            let right = self
                .canvas_header_actions(content, row, line_height)
                .map_or(rect.right() - 4.0, |(overflow, _)| overflow.left() - 6.0);
            let dot = egui::pos2(rect.left() + 9.0, rect.center().y);
            if right > dot.x + 3.0 {
                painter.circle_filled(dot, 2.5, self.block_outcome_color(entry.outcome));
            }
            let mut parts = vec![block_metadata_cwd(record.cwd.as_deref())];
            if let Some(seconds) = record
                .started_at
                .or(record.finished_at)
                .and_then(crate::block_mode::epoch_secs)
            {
                parts.push(crate::block_mode::format_local_time_of_day(
                    seconds,
                    crate::block_mode::local_utc_offset_secs(seconds),
                ));
            }
            if let Some(duration) = entry.duration_ms {
                parts.push(crate::block_mode::format_block_duration(duration));
            }
            let clip = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 19.0, top),
                egui::pos2(right, top + height),
            );
            if clip.is_positive() {
                painter.with_clip_rect(clip).text(
                    clip.left_center(),
                    egui::Align2::LEFT_CENTER,
                    parts.join(" · "),
                    FontId::proportional(self.font_size),
                    foreground.gamma_multiply(0.58),
                );
            }
        }
    }

    /// Paint foreground-only card chrome: thin border, 3px outcome stripe and
    /// a blank-cell-safe badge. The translucent card fill is intentionally a
    /// separate pre-grid pass above.
    fn draw_block_chrome(
        &self,
        painter: &egui::Painter,
        entries: &[BlockChromeEntry],
        grid: &[Vec<crate::terminal::TerminalCell>],
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
    ) {
        use crate::block_mode::{self, BlockOutcome};
        const BADGE_PAD_X: f32 = 4.0;
        // Shared with `block_mode::badge_font_ladder` so the pure fit test and
        // the painter cannot disagree about how tall a badge box really is.
        const BADGE_PAD_Y: f32 = block_mode::BADGE_PAD_Y;
        const BADGE_RIGHT_MARGIN: f32 = 8.0;

        let badge_bg = {
            let [r, g, b] = self.theme.ui.panel_bg;
            Color32::from_rgba_unmultiplied(r, g, b, 235)
        };
        let viewport_rows = grid.len();

        for entry in entries {
            let Some(geometry) =
                self.card_geometry(entry, content_rect, line_height, viewport_rows)
            else {
                continue;
            };
            let (top_y, _) = self.canvas_row_span(content_rect, entry.span.first_row, line_height);
            let status = self.block_outcome_color(entry.outcome);
            let stripe_alpha = if entry.active || entry.live {
                255
            } else if entry.selected {
                225
            } else {
                190
            };
            let stripe_width = if entry.active || entry.selected {
                block_mode::GUTTER_STRIPE_SELECTED_WIDTH
            } else {
                block_mode::GUTTER_STRIPE_WIDTH
            };
            let stripe_radius = geometry.rounding.nw.min(2);
            painter.rect_filled(
                block_stripe_rect(geometry.rect, stripe_width),
                egui::CornerRadius {
                    nw: stripe_radius,
                    ne: 0,
                    sw: geometry.rounding.sw.min(2),
                    se: 0,
                },
                Color32::from_rgba_unmultiplied(status.r(), status.g(), status.b(), stripe_alpha),
            );

            let (border_width, border_color) = self.block_card_border(entry);
            Self::draw_card_outline(
                painter,
                geometry,
                egui::Stroke::new(border_width, border_color),
            );

            if entry.bookmarked && entry.span.starts_in_viewport {
                // Keep the marker wholly inside the layout-owned 8px gutter:
                // a bookmarked card gains a persistent, non-text affordance
                // without shifting or covering terminal column zero.
                let center = egui::pos2(
                    geometry.rect.left() - 6.0,
                    (top_y + line_height * 0.32).min(geometry.rect.bottom() - 2.0),
                );
                painter.circle_filled(center, 2.2, self.block_accent_color());
                painter.circle_stroke(
                    center,
                    2.2,
                    egui::Stroke::new(0.7, self.theme.terminal_foreground()),
                );
            }

            if entry.metadata_row.is_some() {
                continue;
            }

            // Right-aligned outcome badge, drawn only where every cell it
            // would cover is blank — never over prompt or output text.
            // Normally it sits on the block's own prompt row; once that row
            // scrolls above the viewport the badge retries on the block's
            // first VISIBLE row, so a long block keeps its outcome on screen
            // while you read its output. A synthetic collapsed-summary row is
            // excluded: its cells are blank, so the guard below would happily
            // paint under the summary label drawn later in the frame — and
            // that row already states the block's state anyway.
            if !entry.span.starts_in_viewport && !entry.first_row_is_raw {
                continue;
            }
            let color = status;
            // 选中块的徽章附带完成时刻(本地时间)。放不下时逐级退回更短的
            // 拼写(去掉时刻/生命周期后缀/时长,最后只剩字形),再逐级退回
            // 更小的字号,避免"放不下"把结果整个吞掉。
            let clock = entry
                .active
                .then(|| entry.finished_at.and_then(block_mode::epoch_secs))
                .flatten()
                .map(|secs| {
                    block_mode::format_local_time_of_day(
                        secs,
                        block_mode::local_utc_offset_secs(secs),
                    )
                });
            let candidates = block_mode::badge_text_candidates(
                entry.outcome,
                entry.duration_ms,
                entry.start_mark_seen,
                entry.completion_provenance,
                clock.as_deref(),
            );
            if candidates.is_empty() {
                continue;
            }
            // Map wide-char continuation cells to a non-blank marker so the
            // badge never paints over half a glyph.
            let row_chars: Vec<char> = grid
                .get(entry.span.first_row)
                .map(|row| {
                    row.iter()
                        .map(|cell| {
                            if cell.flags.wide_continuation() {
                                '\u{fffd}'
                            } else {
                                cell.character
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            'badge: for font_size in block_mode::badge_font_ladder(line_height, self.block_compact)
            {
                let badge_font = FontId::proportional(font_size);
                for text in &candidates {
                    let galley = painter.layout_no_wrap(
                        block_badge_display_text(text),
                        badge_font.clone(),
                        color,
                    );
                    let text_size = galley.size();
                    let bg_size = egui::vec2(
                        text_size.x + 2.0 * BADGE_PAD_X,
                        text_size.y + 2.0 * BADGE_PAD_Y,
                    );
                    if bg_size.y > line_height {
                        // 这个字号整体溢出到下一行;高度与拼写无关,直接换更小的字号。
                        break;
                    }
                    let bg_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            content_rect.right() - BADGE_RIGHT_MARGIN - bg_size.x,
                            top_y + ((line_height - bg_size.y).max(0.0)) / 2.0,
                        ),
                        bg_size,
                    );
                    let bg_rect = bg_rect.translate(egui::vec2(
                        geometry.rect.right() - content_rect.right(),
                        0.0,
                    ));
                    if bg_rect.left() < geometry.rect.left() || char_width <= 0.0 {
                        continue; // 内容区放不下这个候选,试更短的。
                    }
                    let start_col =
                        ((bg_rect.left() - content_rect.left()) / char_width).floor() as usize;
                    if block_mode::badge_covers_only_blank_cells(&row_chars, start_col) {
                        painter.rect_filled(bg_rect, 3.0, badge_bg);
                        painter.galley(
                            bg_rect.min + egui::vec2(BADGE_PAD_X, BADGE_PAD_Y),
                            galley,
                            color,
                        );
                        // Register a timer only after the running badge actually
                        // paints. Hidden panes are not rendered; alt-screen,
                        // reflow, overlap and an exhausted font ladder all
                        // exit before this point. (An offscreen prompt row no
                        // longer does: the badge falls back to the block's
                        // first visible row, and a live badge there is still a
                        // painted badge.)
                        if entry.outcome == BlockOutcome::Running {
                            if let Some(elapsed_ms) = entry.duration_ms {
                                painter.ctx().request_repaint_after(
                                    block_mode::running_badge_refresh_interval(elapsed_ms),
                                );
                            }
                        }
                        break 'badge;
                    }
                }
            }
        }
    }

    fn unified_entry_rect(
        &self,
        entry: &BlockChromeEntry,
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) -> Option<egui::Rect> {
        if viewport_rows == 0 || entry.span.first_row >= viewport_rows {
            return None;
        }
        let last_row = entry.span.last_row.min(viewport_rows.saturating_sub(1));
        let (top_y, _) = self.canvas_row_span(content_rect, entry.span.first_row, line_height);
        let (bottom_top, bottom_h) = self.canvas_row_span(content_rect, last_row, line_height);
        let bottom_y = (bottom_top + bottom_h).min(content_rect.bottom());
        if bottom_y <= top_y {
            return None;
        }
        Some(egui::Rect::from_min_max(
            egui::pos2(content_rect.left(), top_y.max(content_rect.top())),
            egui::pos2(content_rect.right(), bottom_y),
        ))
    }

    fn unified_block_at_position<'a>(
        &self,
        entries: &'a [BlockChromeEntry],
        pos: egui::Pos2,
        content_rect: egui::Rect,
        line_height: f32,
        rows: usize,
    ) -> Option<&'a BlockChromeEntry> {
        if !line_height.is_finite() || line_height <= 0.0 || rows == 0 {
            return None;
        }
        let hit_left = (content_rect.left() - 6.0).max(0.0);
        if pos.x < hit_left
            || pos.x > content_rect.right()
            || pos.y < content_rect.top()
            || pos.y > content_rect.bottom()
        {
            return None;
        }
        let row = (((self.canvas_pointer_position(pos).y
            - self.canvas_mapping_rect(content_rect).top())
            / line_height)
            .floor() as usize)
            .min(rows.saturating_sub(1));
        entries
            .iter()
            .rev()
            .find(|entry| !entry.live && row >= entry.span.first_row && row <= entry.span.last_row)
    }

    fn unified_record_has_command(terminal: &TerminalState, entry: &BlockChromeEntry) -> bool {
        terminal
            .command_records()
            .get(entry.span.record_index)
            .filter(|record| record.id == entry.id)
            .is_some_and(|record| {
                record.command_truncated
                    || record
                        .command
                        .as_deref()
                        .is_some_and(|cmd| !cmd.trim().is_empty())
            })
    }

    fn unified_quick_actions_for_entry(
        &self,
        entry: &BlockChromeEntry,
        has_command: bool,
        grid: &[Vec<crate::terminal::TerminalCell>],
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
    ) -> Option<UnifiedQuickActionLayout> {
        use crate::block_mode::{self, BlockOutcome};
        const RIGHT_MARGIN: f32 = 8.0;
        const ACTION_GAP: f32 = 4.0;

        if entry.live
            || entry.outcome == BlockOutcome::Prompt
            || (!entry.hovered && self.context_block_id.as_deref() != Some(entry.id.as_str()))
            || (!entry.span.starts_in_viewport && !entry.first_row_is_raw)
            || !char_width.is_finite()
            || char_width <= 0.0
            || !line_height.is_finite()
            || line_height <= 0.0
        {
            return None;
        }
        let row_chars = unified_row_chars(grid, entry.span.first_row);
        if row_chars.is_empty() {
            return None;
        }
        let (top_y, _) = self.canvas_row_span(content_rect, entry.span.first_row, line_height);
        let btn_height = (line_height - 2.0).clamp(10.0_f32.min(line_height), line_height);
        let btn_top = top_y + ((line_height - btn_height) * 0.5).max(0.0);
        if btn_top < content_rect.top() || btn_top + btn_height > content_rect.bottom() {
            return None;
        }
        let font_size = (btn_height * 0.68).clamp(9.0, 12.0);
        let menu_w = (btn_height + 4.0).clamp(18.0, 24.0);
        let copy_w = (font_size * 3.1 + 12.0).ceil().clamp(38.0, 52.0);
        let right_edge = content_rect.right() - RIGHT_MARGIN;
        let menu_rect = egui::Rect::from_min_size(
            egui::pos2(right_edge - menu_w, btn_top),
            egui::vec2(menu_w, btn_height),
        );
        if menu_rect.left() < content_rect.left() {
            return None;
        }
        let menu_start_col =
            ((menu_rect.left() - content_rect.left()) / char_width).floor() as usize;
        if !block_mode::badge_covers_only_blank_cells(&row_chars, menu_start_col) {
            return None;
        }
        let copy_rect = if has_command {
            let candidate = egui::Rect::from_min_size(
                egui::pos2(menu_rect.left() - ACTION_GAP - copy_w, btn_top),
                egui::vec2(copy_w, btn_height),
            );
            if candidate.left() >= content_rect.left() {
                let start_col =
                    ((candidate.left() - content_rect.left()) / char_width).floor() as usize;
                block_mode::badge_covers_only_blank_cells(&row_chars, start_col)
                    .then_some(candidate)
            } else {
                None
            }
        } else {
            None
        };
        let cluster_left = copy_rect.map_or(menu_rect.left(), |rect| rect.left());
        Some(UnifiedQuickActionLayout {
            copy_rect,
            menu_rect,
            cluster_left,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn unified_quick_action_at_position(
        &self,
        entries: &[BlockChromeEntry],
        terminal: &TerminalState,
        grid: &[Vec<crate::terminal::TerminalCell>],
        pos: egui::Pos2,
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
    ) -> Option<(String, UnifiedQuickActionKind, egui::Rect)> {
        if !content_rect.contains(pos) {
            return None;
        }
        for entry in entries.iter().rev() {
            let Some(layout) = self.unified_quick_actions_for_entry(
                entry,
                Self::unified_record_has_command(terminal, entry),
                grid,
                content_rect,
                char_width,
                line_height,
            ) else {
                continue;
            };
            if let Some(copy_rect) = layout.copy_rect.filter(|rect| rect.contains(pos)) {
                return Some((
                    entry.id.clone(),
                    UnifiedQuickActionKind::CopyCommand,
                    copy_rect,
                ));
            }
            if layout.menu_rect.contains(pos) {
                return Some((
                    entry.id.clone(),
                    UnifiedQuickActionKind::ActionsMenu,
                    layout.menu_rect,
                ));
            }
        }
        None
    }

    fn draw_unified_chrome_backgrounds(
        &self,
        painter: &egui::Painter,
        entries: &[BlockChromeEntry],
        content_rect: egui::Rect,
        line_height: f32,
        viewport_rows: usize,
    ) {
        use crate::block_mode::BlockOutcome;
        let accent = self.block_accent_color();
        let fg = self.theme.terminal_foreground();
        for entry in entries {
            let Some(rect) =
                self.unified_entry_rect(entry, content_rect, line_height, viewport_rows)
            else {
                continue;
            };
            let wash = if entry.active {
                Some(Color32::from_rgba_unmultiplied(
                    accent.r(),
                    accent.g(),
                    accent.b(),
                    34,
                ))
            } else if entry.selected {
                Some(Color32::from_rgba_unmultiplied(
                    accent.r(),
                    accent.g(),
                    accent.b(),
                    20,
                ))
            } else if matches!(entry.outcome, BlockOutcome::Failed(_)) {
                let err = self.block_outcome_color(entry.outcome);
                Some(Color32::from_rgba_unmultiplied(
                    err.r(),
                    err.g(),
                    err.b(),
                    16,
                ))
            } else if entry.hovered && !entry.live {
                Some(Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 9))
            } else {
                None
            };
            if let Some(fill) = wash {
                painter.rect_filled(rect, 0.0, fill);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_unified_chrome(
        &self,
        painter: &egui::Painter,
        terminal: &TerminalState,
        entries: &[BlockChromeEntry],
        grid: &[Vec<crate::terminal::TerminalCell>],
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
        interaction_enabled: bool,
        rail_interactive: bool,
        pointer_hover: Option<egui::Pos2>,
    ) {
        use crate::block_mode::{self, BlockOutcome};
        const BADGE_PAD_X: f32 = 6.0;
        const BADGE_PAD_Y: f32 = block_mode::BADGE_PAD_Y;
        const BADGE_RIGHT_MARGIN: f32 = 8.0;
        const ACTION_GAP: f32 = 4.0;

        let viewport_rows = grid.len();
        let fg = self.theme.terminal_foreground();
        let accent = self.block_accent_color();
        let amber = crate::theme::Theme::rgb_to_color32(self.theme.terminal.ansi_colors[3]);
        let panel_bg = self.theme.ui.panel_bg;

        for entry in entries {
            let Some(rect) =
                self.unified_entry_rect(entry, content_rect, line_height, viewport_rows)
            else {
                continue;
            };
            let (top_y, _) = self.canvas_row_span(content_rect, entry.span.first_row, line_height);
            let status = self.block_outcome_color(entry.outcome);
            let rail_hovered = rail_interactive
                && !entry.live
                && pointer_hover.is_some_and(|pos| {
                    pos.x >= (content_rect.left() - 6.0).max(0.0)
                        && pos.x < content_rect.left()
                        && pos.y >= rect.top()
                        && pos.y <= rect.bottom()
                });
            let rail_color = if entry.active || entry.selected || rail_hovered {
                accent
            } else {
                status
            };
            let rail_width = if entry.active || rail_hovered {
                3.5
            } else if entry.selected || entry.live {
                3.0
            } else {
                2.5
            };
            let rail_alpha = if entry.active || entry.live || rail_hovered {
                255
            } else if entry.selected {
                235
            } else if matches!(entry.outcome, BlockOutcome::Failed(_)) {
                230
            } else if entry.hovered {
                205
            } else {
                165
            };
            let rail_left = (content_rect.left() - rail_width - 1.5).max(content_rect.left() - 6.0);
            let rail_right = (rail_left + rail_width).min(content_rect.left() - 0.5);
            let rail_rect = egui::Rect::from_min_max(
                egui::pos2(rail_left, rect.top() + 1.0),
                egui::pos2(
                    rail_right.max(rail_left + 1.0),
                    (rect.bottom() - 1.0).max(rect.top() + 2.0),
                ),
            );
            if rail_hovered {
                let glow_rect = egui::Rect::from_min_max(
                    egui::pos2((rail_rect.left() - 1.0).max(0.0), rail_rect.top()),
                    egui::pos2(
                        (rail_rect.right() + 0.5).min(content_rect.left() - 0.5),
                        rail_rect.bottom(),
                    ),
                );
                if glow_rect.width() > 0.0 {
                    painter.rect_filled(
                        glow_rect,
                        egui::CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 64),
                    );
                }
            }
            painter.rect_filled(
                rail_rect,
                egui::CornerRadius::same(2),
                Color32::from_rgba_unmultiplied(
                    rail_color.r(),
                    rail_color.g(),
                    rail_color.b(),
                    rail_alpha,
                ),
            );

            if entry.active && matches!(entry.outcome, BlockOutcome::Failed(_)) {
                let err_right = (rail_rect.right() + 1.5).min(content_rect.left() - 0.25);
                if err_right > rail_rect.right() {
                    let inner_err = egui::Rect::from_min_max(
                        egui::pos2(rail_rect.right(), rect.top() + 1.0),
                        egui::pos2(err_right, (rect.bottom() - 1.0).max(rect.top() + 2.0)),
                    );
                    painter.rect_filled(
                        inner_err,
                        0.0,
                        Color32::from_rgba_unmultiplied(status.r(), status.g(), status.b(), 230),
                    );
                }
            }

            let show_top_hairline = entry.span.starts_in_viewport
                && (entry.span.first_row > 0
                    || entry.active
                    || entry.selected
                    || (entry.hovered && !entry.live));
            if show_top_hairline {
                let divider_color = if entry.active {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 145)
                } else if entry.selected {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 95)
                } else if matches!(entry.outcome, BlockOutcome::Failed(_)) {
                    Color32::from_rgba_unmultiplied(status.r(), status.g(), status.b(), 90)
                } else if entry.hovered && !entry.live {
                    Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 64)
                } else {
                    Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 34)
                };
                painter.hline(
                    rect.left()..=rect.right(),
                    rect.top(),
                    egui::Stroke::new(1.0, divider_color),
                );
            }

            let show_bottom_hairline = entry.span.ends_in_viewport
                && (entry.active || entry.selected || (entry.hovered && !entry.live));
            if show_bottom_hairline {
                let bottom_color = if entry.active {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 125)
                } else if entry.selected {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 70)
                } else {
                    Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 54)
                };
                painter.hline(
                    rect.left()..=rect.right(),
                    rect.bottom(),
                    egui::Stroke::new(1.0, bottom_color),
                );
            }

            if entry.bookmarked && entry.span.starts_in_viewport {
                if let Some(y) = unified_bookmark_y(rect, top_y + line_height * 0.5) {
                    if let Some((center, dot_radius, halo_radius)) =
                        unified_rail_bookmark_indicator(rail_rect, content_rect.left(), y)
                    {
                        if halo_radius > dot_radius {
                            painter.circle_filled(
                                center,
                                halo_radius,
                                Color32::from_rgba_unmultiplied(
                                    amber.r(),
                                    amber.g(),
                                    amber.b(),
                                    64,
                                ),
                            );
                        }
                        painter.circle_filled(center, dot_radius, amber);
                        painter.circle_stroke(
                            center,
                            dot_radius,
                            egui::Stroke::new(
                                0.75,
                                Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 185),
                            ),
                        );
                    }
                }
            }

            if !entry.span.starts_in_viewport && !entry.first_row_is_raw {
                continue;
            }
            let quick_actions = interaction_enabled
                .then(|| {
                    self.unified_quick_actions_for_entry(
                        entry,
                        Self::unified_record_has_command(terminal, entry),
                        grid,
                        content_rect,
                        char_width,
                        line_height,
                    )
                })
                .flatten();
            if let Some(layout) = quick_actions {
                let paint_chip = |btn_rect: egui::Rect,
                                  label: &str,
                                  font_size: f32,
                                  active: bool| {
                    let fill = if active {
                        Color32::from_rgba_unmultiplied(
                            ((u16::from(panel_bg[0]) * 3 + u16::from(accent.r())) / 4) as u8,
                            ((u16::from(panel_bg[1]) * 3 + u16::from(accent.g())) / 4) as u8,
                            ((u16::from(panel_bg[2]) * 3 + u16::from(accent.b())) / 4) as u8,
                            238,
                        )
                    } else {
                        Color32::from_rgba_unmultiplied(panel_bg[0], panel_bg[1], panel_bg[2], 216)
                    };
                    let stroke = if active {
                        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 195)
                    } else {
                        Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 68)
                    };
                    let text_color = if active {
                        fg
                    } else {
                        Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 218)
                    };
                    painter.rect(
                        btn_rect,
                        egui::CornerRadius::same(4),
                        fill,
                        egui::Stroke::new(1.0, stroke),
                        egui::StrokeKind::Inside,
                    );
                    painter.text(
                        btn_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        label,
                        FontId::proportional(font_size),
                        text_color,
                    );
                };
                let chip_font = (layout.menu_rect.height() * 0.68).clamp(9.0, 12.0);
                if let Some(copy_rect) = layout.copy_rect {
                    let copy_hovered = pointer_hover.is_some_and(|pos| copy_rect.contains(pos));
                    paint_chip(copy_rect, "Copy", chip_font, copy_hovered);
                }
                let menu_active = pointer_hover.is_some_and(|pos| layout.menu_rect.contains(pos))
                    || self.context_block_id.as_deref() == Some(entry.id.as_str());
                paint_chip(
                    layout.menu_rect,
                    "⋮",
                    (chip_font + 1.0).min(13.0),
                    menu_active,
                );
            }

            let clock = entry
                .active
                .then(|| entry.finished_at.and_then(block_mode::epoch_secs))
                .flatten()
                .map(|secs| {
                    block_mode::format_local_time_of_day(
                        secs,
                        block_mode::local_utc_offset_secs(secs),
                    )
                });
            let mut candidates = block_mode::badge_text_candidates(
                entry.outcome,
                entry.duration_ms,
                entry.start_mark_seen,
                entry.completion_provenance,
                clock.as_deref(),
            );
            if entry.bookmarked {
                for candidate in &mut candidates {
                    *candidate = format!("★ {candidate}");
                }
            }
            if candidates.is_empty() {
                continue;
            }
            let row_chars = unified_row_chars(grid, entry.span.first_row);
            let badge_right_edge = quick_actions
                .map_or(content_rect.right() - BADGE_RIGHT_MARGIN, |layout| {
                    layout.cluster_left - ACTION_GAP
                });
            let badge_fill = Color32::from_rgba_unmultiplied(
                ((u16::from(panel_bg[0]) * 4 + u16::from(status.r())) / 5) as u8,
                ((u16::from(panel_bg[1]) * 4 + u16::from(status.g())) / 5) as u8,
                ((u16::from(panel_bg[2]) * 4 + u16::from(status.b())) / 5) as u8,
                232,
            );
            let badge_stroke =
                Color32::from_rgba_unmultiplied(status.r(), status.g(), status.b(), 135);
            'badge: for font_size in block_mode::badge_font_ladder(line_height, false) {
                let badge_font = FontId::proportional(font_size);
                for text in &candidates {
                    let galley = painter.layout_no_wrap(
                        block_badge_display_text(text),
                        badge_font.clone(),
                        status,
                    );
                    let text_size = galley.size();
                    let bg_size = egui::vec2(
                        text_size.x + 2.0 * BADGE_PAD_X,
                        text_size.y + 2.0 * BADGE_PAD_Y,
                    );
                    if bg_size.y > line_height {
                        break;
                    }
                    let bg_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            badge_right_edge - bg_size.x,
                            top_y + ((line_height - bg_size.y).max(0.0)) / 2.0,
                        ),
                        bg_size,
                    );
                    if bg_rect.left() < content_rect.left() || char_width <= 0.0 {
                        continue;
                    }
                    let start_col =
                        ((bg_rect.left() - content_rect.left()) / char_width).floor() as usize;
                    if block_mode::badge_covers_only_blank_cells(&row_chars, start_col) {
                        let radius = (bg_size.y * 0.5).ceil().min(255.0) as u8;
                        painter.rect(
                            bg_rect,
                            egui::CornerRadius::same(radius),
                            badge_fill,
                            egui::Stroke::new(1.0, badge_stroke),
                            egui::StrokeKind::Inside,
                        );
                        painter.galley(
                            bg_rect.min + egui::vec2(BADGE_PAD_X, BADGE_PAD_Y),
                            galley,
                            status,
                        );
                        if entry.outcome == BlockOutcome::Running {
                            if let Some(elapsed_ms) = entry.duration_ms {
                                painter.ctx().request_repaint_after(
                                    block_mode::running_badge_refresh_interval(elapsed_ms),
                                );
                            }
                        }
                        break 'badge;
                    }
                }
            }
        }
    }

    /// Fractions (0 = track top/oldest retained line, 1 = bottom/newest grid
    /// line) of every FAILED block's first row, for the scrollbar markers.
    /// These are positional hints only: placement uses stable line ids over
    /// the retained buffer and is deliberately NOT gated on
    /// `viewport_buffer_mapping_is_exact` — approximate after reflow is fine.
    /// The scan is bounded by MAX_COMMAND_MARKS (1024) records and only runs
    /// while the scrollbar is actually drawn.
    fn failed_block_marker_fractions(terminal: &TerminalState) -> Vec<f32> {
        let records = terminal.command_records();
        let Some(newest) = records.len().checked_sub(1) else {
            return Vec::new();
        };
        let cols = terminal.vt.screen.grid.row_len();
        let oldest_line_id = terminal
            .total_lines_scrolled
            .saturating_sub(terminal.scrollback.len() as u64);
        let newest_line_id = terminal
            .total_lines_scrolled
            .saturating_add(terminal.vt.screen.grid.rows().saturating_sub(1) as u64);
        records
            .iter()
            .enumerate()
            .filter(|(index, record)| {
                matches!(
                    crate::block_mode::classify_outcome(
                        record.command.as_deref(),
                        record.command_truncated,
                        record.exit_code,
                        record.state,
                        record.complete,
                        *index == newest,
                    ),
                    crate::block_mode::BlockOutcome::Failed(_)
                )
            })
            .filter_map(|(_, record)| {
                crate::block_mode::scrollbar_marker_fraction(
                    crate::block_mode::prompt_row_line_id(
                        record.prompt_start.line_id,
                        record.prompt_start.column,
                        cols,
                    ),
                    oldest_line_id,
                    newest_line_id,
                )
            })
            .collect()
    }

    /// Fractions (0 = track top/oldest retained line, 1 = bottom/newest grid
    /// line) of every BOOKMARKED completed block's first row, for the scrollbar
    /// bookmark markers. Mirrors `failed_block_marker_fractions`.
    fn bookmarked_block_marker_fractions(
        terminal: &TerminalState,
        bookmarked_sequences: &std::collections::HashSet<u64>,
    ) -> Vec<f32> {
        if bookmarked_sequences.is_empty() {
            return Vec::new();
        }
        let records = terminal.command_records();
        if records.is_empty() {
            return Vec::new();
        }
        let cols = terminal.vt.screen.grid.row_len();
        let oldest_line_id = terminal
            .total_lines_scrolled
            .saturating_sub(terminal.scrollback.len() as u64);
        let newest_line_id = terminal
            .total_lines_scrolled
            .saturating_add(terminal.vt.screen.grid.rows().saturating_sub(1) as u64);
        records
            .iter()
            .filter(|record| record.complete && bookmarked_sequences.contains(&record.sequence))
            .filter_map(|record| {
                crate::block_mode::scrollbar_marker_fraction(
                    crate::block_mode::prompt_row_line_id(
                        record.prompt_start.line_id,
                        record.prompt_start.column,
                        cols,
                    ),
                    oldest_line_id,
                    newest_line_id,
                )
            })
            .collect()
    }

    fn scrollbar_thumb_height(visible_lines: usize, total_lines: usize, track_height: f32) -> f32 {
        if total_lines == 0 || !track_height.is_finite() || track_height <= 0.0 {
            return 0.0;
        }

        let natural_height = (visible_lines as f32 / total_lines as f32) * track_height;
        natural_height.clamp(Self::MIN_THUMB_HEIGHT.min(track_height), track_height)
    }

    pub fn grid_dimensions(&self, available: Vec2) -> (usize, usize) {
        let content_size = self.content_size(available);
        let usable_width = content_size.x;
        let usable_height = content_size.y;

        let cols = (usable_width / self.char_width).floor().max(1.0) as usize;
        let rows = (usable_height / self.line_height).floor().max(1.0) as usize;

        clamp_terminal_dimensions(cols, rows)
    }

    /// Measure the complete text grid in physical pixels.
    #[allow(dead_code)] // Called by the native application renderer.
    pub(crate) fn grid_pixels(
        &self,
        (cols, rows): (usize, usize),
        pixels_per_point: f32,
    ) -> Option<(u16, u16)> {
        let extent = |cells, cell: f32| {
            let pixels = cells as f64 * f64::from(cell) * f64::from(pixels_per_point);
            if !pixels.is_finite() || pixels <= 0.0 {
                return None;
            }
            Some(pixels.round().clamp(1.0, f64::from(u16::MAX)) as u16)
        };
        Some((
            extent(cols, self.char_width)?,
            extent(rows, self.line_height)?,
        ))
    }

    /// 在指定矩形内渲染（用于多窗格模式）
    // Rendering a pane needs the terminal model plus its transient overlays and geometry.
    #[allow(clippy::too_many_arguments)]
    pub fn render_in_rect(
        &mut self,
        ui: &mut Ui,
        terminal: &mut TerminalState,
        interaction_enabled: bool,
        focus_enabled: bool,
        cursor_visible: bool,
        search_state: &crate::search::SearchState,
        links: &[crate::link::Link],
        hovered_link: &Option<crate::link::Link>,
        target_rect: egui::Rect,
    ) -> Response {
        let rows = terminal.vt.screen.grid.rows();
        let cols = terminal.vt.screen.grid.row_len();

        let line_height = self.line_height;
        let char_width = self.char_width;

        // Allocate in the target rectangle area
        let rect = target_rect;
        let frame = self
            .frame_projection
            .as_ref()
            .filter(|(source, _, _)| *source == terminal as *const TerminalState as usize)
            .map_or(TerminalFrame::Live, |(_, _, frame)| *frame);
        let sense = if frame.permits_selection(interaction_enabled) || interaction_enabled {
            egui::Sense::click_and_drag().union(egui::Sense::focusable_noninteractive())
        } else {
            egui::Sense::hover()
        };
        let response = ui.allocate_rect(rect, sense);

        self.render_terminal_at_rect(
            ui,
            terminal,
            interaction_enabled,
            focus_enabled,
            cursor_visible,
            search_state,
            links,
            hovered_link,
            rect,
            response,
            cols,
            rows,
            line_height,
            char_width,
        )
    }

    #[allow(clippy::too_many_arguments)]
    // Compatibility entry point for native embedders; the workspace passes
    // explicit rectangles so foreground chrome is excluded before PTY sizing.
    #[allow(dead_code)]
    pub fn render(
        &mut self,
        ui: &mut Ui,
        terminal: &mut TerminalState,
        interaction_enabled: bool,
        cursor_visible: bool,
        search_state: &crate::search::SearchState,
        links: &[crate::link::Link],
        hovered_link: &Option<crate::link::Link>,
    ) -> Response {
        let rows = terminal.vt.screen.grid.rows();
        let cols = terminal.vt.screen.grid.row_len();

        // Get available space
        let available = ui.available_size();
        let available_width = available.x;
        let available_height = available.y;

        let line_height = self.line_height;
        let char_width = self.char_width;

        // eprintln!("[UI] Char size: {:.1} x {:.1}", char_width, line_height);

        // Allocate the full available space
        let sense = if interaction_enabled {
            egui::Sense::click_and_drag().union(egui::Sense::focusable_noninteractive())
        } else {
            egui::Sense::hover()
        };
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(available_width, available_height), sense);

        self.render_terminal_at_rect(
            ui,
            terminal,
            interaction_enabled,
            interaction_enabled,
            cursor_visible,
            search_state,
            links,
            hovered_link,
            rect,
            response.clone(),
            cols,
            rows,
            line_height,
            char_width,
        )
    }

    // Keep the hot render path explicit: bundling these borrowed frame inputs would add churn.
    #[allow(clippy::too_many_arguments)]
    fn render_terminal_at_rect(
        &mut self,
        ui: &mut Ui,
        terminal: &mut TerminalState,
        interaction_enabled: bool,
        focus_enabled: bool,
        cursor_visible: bool,
        search_state: &crate::search::SearchState,
        links: &[crate::link::Link],
        hovered_link: &Option<crate::link::Link>,
        rect: egui::Rect,
        response: egui::Response,
        _cols: usize,
        _rows: usize,
        line_height: f32,
        char_width: f32,
    ) -> Response {
        self.retained_selection_released = false;
        self.companion_surface = None;
        self.workspace_outer_rect = Some(rect);
        self.entry_area = None;
        self.chat_input_action = None;
        let initial_scroll_offset = terminal.scroll_offset;
        let pixels_per_point = ui.ctx().pixels_per_point().max(0.1);
        terminal.kitty_graphics.set_cell_size_pixels(
            (char_width * pixels_per_point).round().max(1.0) as u32,
            (line_height * pixels_per_point).round().max(1.0) as u32,
        );
        let terminal_ptr = terminal as *const TerminalState as usize;
        let (viewport, frame) = self
            .frame_projection
            .take()
            .filter(|(source, _, _)| *source == terminal_ptr)
            .map(|(_, viewport, frame)| (viewport, frame))
            .unwrap_or_else(|| (self.projected_viewport(terminal), TerminalFrame::Live));
        let retained = matches!(frame, TerminalFrame::Retained { .. });
        if !retained {
            self.retained_graphics = None;
        }
        self.texture_cache.prune();
        if !retained && (terminal.projection_unavailable().is_some() || !viewport.is_available()) {
            // No raw/native fallback: it could reveal content outside the scope
            // that requested this projection. Drop all previously armed geometry.
            self.last_content_rect = None;
            self.last_content_terminal = None;
            self.chat_control_rect = None;
            self.foreground_footer_rect = None;
            self.dragging_scrollbar = false;
            self.local_selection_terminal = None;
            self.image_press = None;
            self.projected_scroll_request = None;
            self.block_click = None;
            self.block_menu_action = None;
            self.block_primary_press = None;
            self.summary_primary_press = None;
            self.unified_quick_action_press = None;
            self.unified_context_menu_anchor = None;
            self.requested_block_context_menu = None;
            self.context_block_id = None;
            self.cursor_move_input.clear();
            self.cursor_move_terminal_ptr = None;
            self.click_tracker = Default::default();
            self.click_tracker_terminal = None;
            self.click_tracker_projection = None;
            self.cached_links = Default::default();
            self.cached_links_projection_key = None;
            self.canvas_geometry = Default::default();
            self.scroll_pixel_offset = 0.0;
            if let Some(input) = &self.native_vim9_input {
                input.lock().cancel();
            }
            // Preserve native keyboard ownership without inventing a cursor or
            // content coordinate for pointer/IME candidate positioning.
            if focus_enabled && (response.clicked() || !self.requested_initial_focus) {
                response.request_focus();
                self.requested_initial_focus = true;
            }
            if focus_enabled && response.has_focus() {
                ui.ctx().memory_mut(|memory| {
                    memory.set_focus_lock_filter(
                        response.id,
                        egui::EventFilter {
                            tab: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                        },
                    )
                });
            }
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 0.0, self.theme.terminal_background());
            painter.text(
                rect.center(), egui::Align2::CENTER_CENTER,
                "Terminal content is not displayed: projection resource limit.\nProcesses and keyboard input continue. Resize or reduce history to retry.",
                FontId::proportional(self.font_size), Color32::WHITE,
            );
            return response;
        }
        // The visible inline text can be selected while a newer frame settles.
        // Link, card, cursor and application mouse routes need live geometry.
        let selection_enabled = frame.permits_selection(interaction_enabled);
        let interaction_enabled = interaction_enabled && !retained;
        let cursor_visible = cursor_visible && !retained;
        let retained_search = retained.then(crate::search::SearchState::default);
        let search_state = retained_search.as_ref().unwrap_or(search_state);
        let links = if retained { &[] } else { links };
        let hovered_link = if retained { &None } else { hovered_link };
        if retained {
            self.dragging_scrollbar = false;
            self.projected_scroll_request = None;
            self.block_primary_press = None;
            self.summary_primary_press = None;
            self.unified_quick_action_press = None;
            self.click_tracker.cancel();
            self.click_tracker_terminal = None;
            self.cursor_move_input.clear();
            self.cursor_move_terminal_ptr = None;
        }
        self.projected_kitty_rows_remaining = viewport
            .is_transformed()
            .then(|| projected_kitty_row_budget(viewport.rows()));
        let mut grid = viewport.cells_arc();
        let rows = viewport.rows();
        let cols = viewport.columns();
        let native_buffer = self
            .native_vim9_frame
            .as_ref()
            .filter(|frame| {
                !retained
                    && crate::vim9_buffer::usable(frame, rows, cols)
                    && viewport.scroll_offset() == 0
                    && terminal.selection.is_none()
            })
            .cloned();
        if native_buffer.is_none() {
            if let Some(input) = &self.native_vim9_input {
                input.lock().cancel();
            }
        }
        let native_time = ui.ctx().input(|input| input.time);
        let direct_input = ui.ctx().input(|input| {
            input.pointer.any_pressed()
                || input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::Key { pressed: true, .. }
                            | egui::Event::Text(_)
                            | egui::Event::Paste(_)
                            | egui::Event::Ime(_)
                    )
                })
        });
        self.native_vim9_scroll.update(
            self.native_vim9_identity,
            native_buffer.as_ref(),
            line_height,
            native_time,
            self.native_vim9_smooth_scroll && self.native_vim9_input.is_none(),
            direct_input,
        );
        if self.native_vim9_scroll.active(native_time) {
            ui.ctx().request_repaint();
        }

        // eprintln!("[UI] Rect: {:?}", rect);

        let painter = ui.painter_at(rect);
        // OSC 11 dynamic background wins over the theme for the whole widget.
        let bg = terminal
            .colors
            .background_override()
            .map(|(r, g, b)| egui::Color32::from_rgb(r, g, b))
            .unwrap_or_else(|| self.theme.terminal_background());
        let bg_with_opacity = egui::Color32::from_rgba_unmultiplied(
            bg.r(),
            bg.g(),
            bg.b(),
            (self.opacity.clamp(0.0, 1.0) * 255.0) as u8,
        );
        let mut background_rect = rect;
        if let Some(composer) = viewport.chat_composer_rows() {
            let (content, _) = self.layout_rects(rect);
            background_rect.max.y = self.shared_composer_rect(content, composer).top()
                - crate::glass_shell::token::TERMINAL_FOOTER_GAP;
        }
        if self.requested_mode == crate::config::TerminalMode::Block
            && !retained
            && native_buffer.is_none()
            && viewport.scroll_offset() == 0
            && terminal.command_records().len() == 1
            && terminal.preedit_text.is_empty()
            && terminal.prompt_input_is_empty()
            && viewport.chat_composer_rows().is_some_and(|composer| {
                viewport
                    .cells()
                    .iter()
                    .take(composer.start)
                    .all(|row| row.iter().all(|cell| cell.character.is_whitespace()))
            })
        {
            self.entry_area = Some(background_rect);
        }

        if background_rect.is_positive() {
            painter.rect_filled(
                background_rect,
                crate::glass_shell::token::PANEL_RADIUS,
                bg_with_opacity,
            );
            // Both the GPU and software paths paint explicit cell backgrounds,
            // selections, images and text after this layer. Alternate-screen
            // clients retain the wallpaper behind default cells, while native
            // editors and applications that set OSC 11 own their backdrop.
            if let Some(mut wallpaper) = self.wallpaper {
                wallpaper.keep &=
                    native_buffer.is_none() && terminal.colors.background_override().is_none();
                // The adapter is fixed for this renderer's lifetime. Querying
                // its descriptive strings on every repaint would allocate.
                if let Some(render) = &self.wgpu_render_state {
                    self.wallpaper_state
                        .software_adapter
                        .get_or_insert_with(|| {
                            render.adapter.get_info().device_type == wgpu::DeviceType::Cpu
                        });
                }
                wallpaper.paint(
                    &painter,
                    background_rect,
                    self.entry_area.is_some(),
                    bg_with_opacity,
                    &mut self.wallpaper_state,
                    viewport.key().grid_version,
                    self.wgpu_render_state.as_ref(),
                );
            }
            painter.rect_stroke(
                background_rect,
                crate::glass_shell::token::PANEL_RADIUS,
                egui::Stroke::new(
                    1.0,
                    crate::glass_shell::rgba(crate::glass_shell::token::BORDER),
                ),
                egui::StrokeKind::Inside,
            );
        }

        let (content_rect, mut scrollbar_rect) = self.layout_rects(rect);
        if let Some(composer) = viewport.chat_composer_rows() {
            scrollbar_rect.max.y = scrollbar_rect
                .max
                .y
                .min(self.shared_composer_rect(content_rect, composer).top());
        }
        self.last_content_rect = (!retained).then_some(content_rect);
        self.last_content_terminal = (!retained).then_some(terminal_ptr);
        // The extra materialized row is only a paint margin. It must never
        // leak into the tab/pane padding while translating the document.
        let painter = painter.with_clip_rect(egui::Rect::from_min_max(
            egui::pos2(rect.left(), content_rect.top()),
            egui::pos2(rect.right(), rect.bottom()),
        ));
        // Block cards and their chrome belong to the history panel. They never
        // paint into the gap or frame of a docked prompt, even mid-scroll.
        let history_painter = if viewport.chat_composer_rows().is_some() {
            let mut clip = painter.clip_rect();
            clip.max.y = clip.max.y.min(background_rect.bottom());
            painter.with_clip_rect(clip)
        } else {
            painter.clone()
        };
        if let (Some(frame), Some(input), Some(snapshot)) = (
            &native_buffer,
            &self.native_vim9_input,
            &self.native_vim9_input_snapshot,
        ) {
            let geometry = jterm_core::vim9::Vim9RenderMetrics {
                origin_x: content_rect.left(),
                origin_y: content_rect.top(),
                cell_width: char_width,
                line_height,
            };
            let mut input = input.lock();
            input.reconcile(snapshot, geometry);
            input.sample_navigation(
                frame,
                geometry,
                self.native_vim9_smooth_scroll && focus_enabled && terminal.preedit_text.is_empty(),
                ui.ctx(),
            );
        }
        // Owned per-frame snapshot of visible command blocks, shared by the
        // gutter hit test below and the chrome painting after the grid.
        // `None` while chrome is gated off (config, alt screen, reflow).
        let summaries = if retained {
            Vec::new()
        } else {
            Self::projected_summary_rows(terminal, &viewport)
        };
        // Resolve default cells through the same theme and OSC palette
        // as Shell. Do not copy and recolor every history row in card views.
        let mut block_chrome = (!retained)
            .then(|| self.block_chrome_snapshot(terminal, &viewport, rows))
            .flatten();
        let mut unified_chrome = (!retained && block_chrome.is_none())
            .then(|| self.unified_chrome_snapshot(terminal, &viewport, rows))
            .flatten();
        if let Some(entries) = block_chrome.as_deref().filter(|_| !self.chat_mode) {
            let command_ranges: Vec<_> = entries
                .iter()
                .filter(|entry| !entry.live)
                .filter_map(|entry| entry.projected_header_range)
                .collect();
            if !command_ranges.is_empty() {
                let cells = std::sync::Arc::make_mut(&mut grid);
                for (start, end) in command_ranges {
                    for row in start.row..=end.row.min(cells.len().saturating_sub(1)) {
                        let left = if row == start.row { start.column } else { 0 };
                        let right = if row == end.row {
                            end.column.saturating_add(1)
                        } else {
                            cols
                        };
                        for cell in cells[row].iter_mut().take(right).skip(left) {
                            cell.foreground = crate::terminal::Color::Blue;
                        }
                    }
                }
            }
        }
        if (block_chrome.is_none() && unified_chrome.is_none()) || !interaction_enabled {
            if let Some(id) = self.context_action_popup.take() {
                egui::Popup::close_id(ui.ctx(), id);
                self.context_block_id = None;
            }
            self.unified_context_menu_anchor = None;
        }
        let pointer_hover = ui.ctx().input(|input| input.pointer.hover_pos());
        if let Some(entries) = block_chrome.as_deref_mut() {
            self.update_block_hover(entries, pointer_hover, content_rect, line_height, rows);
        }
        if let Some(entries) = unified_chrome.as_deref_mut() {
            let hovered_id = pointer_hover
                .and_then(|pos| {
                    self.unified_block_at_position(entries, pos, content_rect, line_height, rows)
                })
                .map(|entry| entry.id.clone());
            for entry in entries.iter_mut() {
                entry.hovered = hovered_id.as_deref() == Some(entry.id.as_str());
            }
        }
        self.last_active_block_anchor_pos = block_chrome
            .as_deref()
            .or(unified_chrome.as_deref())
            .and_then(|entries| entries.iter().find(|entry| entry.active))
            .and_then(|entry| self.unified_entry_rect(entry, content_rect, line_height, rows))
            .map(|rect| {
                egui::pos2(
                    (rect.left() + 12.0).min(rect.right()),
                    (rect.top() + line_height)
                        .clamp(content_rect.top() + 4.0, content_rect.bottom() - 4.0),
                )
            });
        let block_row_backdrops = if let Some(entries) = block_chrome.as_deref() {
            if self.chat_mode {
                self.draw_chat_backgrounds(&painter, terminal, &viewport, entries, content_rect, bg)
            } else {
                self.draw_block_card_backgrounds(
                    &history_painter,
                    entries,
                    content_rect,
                    line_height,
                    rows,
                );
                self.block_row_backdrops(entries, rows, bg)
            }
        } else {
            if let Some(entries) = unified_chrome.as_deref() {
                self.draw_unified_chrome_backgrounds(
                    &history_painter,
                    entries,
                    content_rect,
                    line_height,
                    rows,
                );
            }
            Vec::new()
        };
        let cursor_point = viewport.cursor();
        let cursor_pos = native_buffer
            .as_ref()
            .filter(|frame| frame.cursor.visible)
            .map(|frame| (frame.cursor.row, frame.cursor.column))
            .unwrap_or((cursor_point.row, cursor_point.column));
        let ime_rect = native_buffer
            .as_ref()
            .map(|frame| {
                if let Some(input) = &self.native_vim9_input {
                    crate::vim9_buffer::direct_cursor_rect(
                        frame,
                        content_rect,
                        char_width,
                        line_height,
                        &input.lock(),
                    )
                } else {
                    crate::vim9_buffer::cursor_rect(
                        frame,
                        content_rect,
                        char_width,
                        line_height,
                        self.native_vim9_scroll.offset(frame.window, native_time),
                    )
                }
            })
            .unwrap_or_else(|| {
                // A projection reports a cursor outside its rows/columns
                // (`usize::MAX` sentinel) when the real cursor is not shown;
                // there is then no caret position to offer the IME.
                (cursor_pos.0 < viewport.rows() && cursor_pos.1 < viewport.columns()).then(|| {
                    cursor_rect(
                        content_rect,
                        cursor_pos.0,
                        cursor_pos.1,
                        char_width,
                        line_height,
                    )
                    .translate(egui::vec2(
                        0.0,
                        -self.canvas_geometry.row_offset(cursor_pos.0, line_height),
                    ))
                })
            });

        let ime_rect = ime_rect.filter(|_| !retained);
        let preedit = if focus_enabled && terminal.ime_enabled && !terminal.preedit_text.is_empty()
        {
            ime_rect.and_then(|caret| {
                let visible = self
                    .canvas_row_painter(&painter, content_rect, cursor_pos.0)
                    .clip_rect();
                let clip = if let Some(frame) = &native_buffer {
                    crate::vim9_buffer::preedit_clip(frame, content_rect, char_width, line_height)
                        .map(|split| visible.intersect(split))
                } else if self.chat_mode {
                    self.chat_preedit_clip(
                        terminal,
                        &viewport,
                        block_chrome.as_deref().unwrap_or_default(),
                        content_rect,
                        visible,
                        caret,
                    )
                } else {
                    Some(visible)
                }?;
                preedit_paint(
                    ui,
                    caret,
                    clip,
                    &terminal.preedit_text,
                    terminal.preedit_cursor,
                    self.font_size,
                )
            })
        } else {
            None
        };
        let ime_rect = preedit.as_ref().map(|paint| paint.candidate).or(ime_rect);

        let ctx = ui.ctx();
        if focus_enabled
            && (response.clicked()
                || (!self.requested_initial_focus && !ctx.memory(|mem| mem.has_focus(response.id))))
        {
            response.request_focus();
            self.requested_initial_focus = true;
        }

        let has_focus = ctx.memory(|mem| mem.has_focus(response.id));
        if focus_enabled && has_focus {
            // Tell egui that the terminal widget needs arrow keys, tab, and escape,
            // so they are NOT consumed by egui's focus navigation system.
            ctx.memory_mut(|mem| {
                mem.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                );
            });
        }
        if focus_enabled && !self.ime_enabled {
            ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::IMEPurpose(
                egui::IMEPurpose::Terminal,
            ));
            self.ime_enabled = true;
        }

        if focus_enabled {
            if let Some(ime_rect) = ime_rect {
                let scale = ctx.pixels_per_point();
                if self.last_ime_rect != Some(ime_rect) || self.last_ime_scale != scale {
                    ctx.send_viewport_cmd(egui::ViewportCommand::IMERect(ime_rect));
                    self.last_ime_rect = Some(ime_rect);
                    self.last_ime_scale = scale;
                }
            } else {
                // A native caret clipped outside its split has no candidate
                // anchor. Never replace it with the stationary PTY cursor.
                self.last_ime_rect = None;
            }
        } else {
            self.dragging_scrollbar = false;
            self.cursor_move_input.clear();
            self.cursor_move_terminal_ptr = None;
            self.ime_enabled = false;
            self.last_ime_rect = None;
        }

        // Pre-compute scrollbar geometry for hit-testing
        let scrollbar_width = scrollbar_rect.width();
        let scrollbar_x = scrollbar_rect.left();
        let scrollbar_hovered = ctx.input(|i| i.pointer.hover_pos()).is_some_and(|pos| {
            scrollbar_rect
                .expand(Self::SCROLLBAR_HIT_EXPAND)
                .contains(pos)
        });
        let projected_scroll_range = viewport.max_scroll_offset();
        let show_scrollbar = projected_scroll_range > 0
            && match self.scrollbar_visibility {
                crate::config::ScrollbarVisibility::Always => true,
                crate::config::ScrollbarVisibility::Auto => {
                    scrollbar_hovered || self.dragging_scrollbar
                }
            };
        let mouse_enabled = terminal.application_owns_pointer();
        let rendered_terminal = terminal as *const TerminalState as usize;
        let primary_press = ui.input(|input| {
            input.events.iter().find_map(|event| match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    pos,
                    ..
                } => Some(*pos),
                _ => None,
            })
        });
        let primary_pressed = primary_press.is_some();
        let pressed_summary = primary_press.and_then(|pos| {
            Self::summary_at_position(
                &summaries,
                self.canvas_pointer_position(pos),
                self.canvas_mapping_rect(content_rect),
                line_height,
                rows,
            )
        });
        let press_app_mouse_eligible = primary_press
            .is_some_and(|pos| self.pointer_app_mouse_eligible_projected(terminal, &viewport, pos));
        // The scrollbar hit area starts at content.right(), including the gap.
        self.local_selection_terminal = local_selection_capture_after_press(
            self.local_selection_terminal,
            rendered_terminal,
            mouse_enabled && press_app_mouse_eligible,
            selection_enabled,
            (response.hovered() || response.is_pointer_button_down_on())
                && primary_press
                    .is_some_and(|pos| content_rect.contains(pos) && pos.x < content_rect.right()),
            primary_pressed,
            ui.input(|input| input.modifiers.shift),
        );
        if primary_pressed && pressed_summary.is_some() {
            self.local_selection_terminal = None;
        }
        let local_selection_enabled = self.local_selection_terminal == Some(rendered_terminal);

        let scrollbar_thumb_rect = self.scrollbar_geometry(&viewport, scrollbar_rect);
        if let Some(request) = self.scrollbar_input(
            ctx,
            rendered_terminal,
            &viewport,
            rect,
            interaction_enabled,
            focus_enabled,
        ) {
            if viewport.is_transformed() {
                self.projected_scroll_request = Some(request);
            } else {
                match request {
                    ProjectedScrollRequest::SetPixelOffset(pixels) => {
                        terminal.scroll_offset =
                            ((pixels / f64::from(line_height.max(1.0))).round() as usize)
                                .min(projected_scroll_range);
                    }
                    ProjectedScrollRequest::Delta(rows) => terminal.scroll(rows),
                }
            }
            ctx.request_repaint();
        }

        // Resolve the finished-card hit before any terminal selection/cursor
        // path. This ordering is also mirrored by main.rs before PTY mouse
        // encoding, so a historical card and a live mouse-reporting app never
        // both consume the same edge.
        let click_pos = primary_press.or_else(|| response.interact_pointer_pos());
        let pointer_in_content = click_pos.is_some_and(|pos| content_rect.contains(pos));
        let block_hit = click_pos.and_then(|pos| {
            self.finished_block_at_position(
                block_chrome.as_deref()?,
                pos,
                content_rect,
                line_height,
                rows,
            )
            .map(|(entry, header)| (entry.id.clone(), header))
        });
        let unified_rail_hit = click_pos
            .filter(|pos| {
                unified_rail_hit_allowed(
                    interaction_enabled,
                    mouse_enabled,
                    terminal.is_alt_buffer_active(),
                    response.dragged(),
                    *pos,
                    content_rect,
                )
            })
            .and_then(|pos| {
                self.unified_block_at_position(
                    unified_chrome.as_deref()?,
                    pos,
                    content_rect,
                    line_height,
                    rows,
                )
                .map(|entry| entry.id.clone())
            });
        let hovered_unified_quick_action = (interaction_enabled && pointer_hover.is_some())
            .then(|| {
                let pos = pointer_hover?;
                self.unified_quick_action_at_position(
                    unified_chrome.as_deref()?,
                    terminal,
                    &grid,
                    pos,
                    content_rect,
                    char_width,
                    line_height,
                )
            })
            .flatten();
        if let Some((_, kind, _)) = hovered_unified_quick_action {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            let tip = match kind {
                UnifiedQuickActionKind::CopyCommand => "Copy command",
                UnifiedQuickActionKind::ActionsMenu => {
                    "Block actions · Copy, rerun, collapse or bookmark"
                }
            };
            response.clone().on_hover_text(tip);
        } else if interaction_enabled
            && ui
                .input(|input| input.pointer.hover_pos())
                .is_some_and(|pos| {
                    pos.x >= content_rect.left() - BLOCK_GUTTER_WIDTH
                        && pos.x < content_rect.left()
                        && block_chrome.as_deref().is_some_and(|entries| {
                            self.finished_block_at_position(
                                entries,
                                pos,
                                content_rect,
                                line_height,
                                rows,
                            )
                            .is_some()
                        })
                })
        {
            response.clone().on_hover_text(
                "Select block to show Actions above · Right-click for menu · Ctrl+↑ selects the previous block · Shift+F10 opens its full menu",
            );
        } else if pointer_hover.is_some_and(|pos| {
            unified_rail_hit_allowed(
                interaction_enabled,
                mouse_enabled,
                terminal.is_alt_buffer_active(),
                response.dragged(),
                pos,
                content_rect,
            ) && unified_chrome.as_deref().is_some_and(|entries| {
                self.unified_block_at_position(entries, pos, content_rect, line_height, rows)
                    .is_some()
            })
        }) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            response.clone().on_hover_text(
                "Click rail to select block (Shift-click extends) · Right-click anywhere in command for actions · Shift+F10 opens menu",
            );
        }
        let summary_hit = click_pos.and_then(|pos| {
            Self::summary_at_position(
                &summaries,
                self.canvas_pointer_position(pos),
                self.canvas_mapping_rect(content_rect),
                line_height,
                rows,
            )
        });
        let unified_quick_action_hit =
            (interaction_enabled && primary_pressed && summary_hit.is_none())
                .then(|| {
                    let pos = click_pos?;
                    self.unified_quick_action_at_position(
                        unified_chrome.as_deref()?,
                        terminal,
                        &grid,
                        pos,
                        content_rect,
                        char_width,
                        line_height,
                    )
                })
                .flatten();
        let mut unified_quick_action_menu_opened = false;
        if let Some((record_id, kind, btn_rect)) = unified_quick_action_hit.as_ref() {
            self.unified_quick_action_press = Some(rendered_terminal);
            self.block_primary_press = None;
            match kind {
                UnifiedQuickActionKind::CopyCommand => {
                    self.block_menu_action = Some(crate::block_mode::BlockMenuRequest {
                        record_id: record_id.clone(),
                        action: crate::block_mode::BlockMenuAction::CopyCommands,
                    });
                }
                UnifiedQuickActionKind::ActionsMenu => {
                    if let Some(previous) = self.context_action_popup.take() {
                        egui::Popup::close_id(ctx, previous);
                    }
                    self.context_block_id = Some(record_id.clone());
                    self.context_block_terminal = Some(rendered_terminal);
                    self.keyboard_context_menu = false;
                    self.focus_keyboard_context_menu = false;
                    self.unified_context_menu_anchor =
                        Some(egui::pos2(btn_rect.left(), btn_rect.bottom() + 2.0));
                    self.block_click = Some(crate::block_mode::BlockClick::Select {
                        record_id: record_id.clone(),
                        gesture: crate::block_mode::BlockSelectionGesture::Activate,
                    });
                    egui::Popup::open_id(ctx, egui::Popup::default_response_id(&response));
                    unified_quick_action_menu_opened = true;
                }
            }
        }
        let modifiers = ui.input(|input| input.modifiers);
        let primary_block_gesture = (interaction_enabled
            && primary_pressed
            && summary_hit.is_none()
            && unified_quick_action_hit.is_none())
        .then_some(())
        .and_then(|()| {
            block_hit
                .as_ref()
                .and_then(|(record_id, header)| {
                    let gesture = block_press_gesture(modifiers, *header)?;
                    Some((record_id.clone(), gesture))
                })
                .or_else(|| {
                    unified_rail_hit.as_ref().and_then(|record_id| {
                        let gesture = block_press_gesture(modifiers, true)?;
                        Some((record_id.clone(), gesture))
                    })
                })
        });
        if let Some((record_id, gesture)) = primary_block_gesture.as_ref() {
            self.block_primary_press = Some(BlockPrimaryPress {
                terminal: rendered_terminal,
                record_id: record_id.clone(),
                gesture: *gesture,
            });
            terminal.clear_text_selection();
            self.block_click = Some(crate::block_mode::BlockClick::Select {
                record_id: record_id.clone(),
                gesture: *gesture,
            });
        } else if interaction_enabled
            && primary_pressed
            && block_hit
                .as_ref()
                .is_some_and(|(_, header)| !*header && !modifiers.shift)
        {
            self.block_primary_press = None;
            // Any unclaimed history-body press belongs to native terminal
            // text interaction, including a drag and the first edge of a
            // double/triple click. Retire whole-card state immediately.
            self.block_click = Some(crate::block_mode::BlockClick::Clear);
        }

        if interaction_enabled && primary_pressed {
            self.summary_primary_press = summary_hit.map(|summary| SummaryPrimaryPress {
                terminal: rendered_terminal,
                projection_key: viewport.key(),
                key: summary.key,
                record_id: summary.record_id.clone(),
            });
            if self.summary_primary_press.is_some() {
                terminal.clear_text_selection();
                self.block_primary_press = None;
            }
        }
        if response.dragged() && self.summary_primary_press.is_some() {
            self.summary_primary_press = None;
        }
        let primary_released =
            ui.input(|input| input.pointer.button_released(egui::PointerButton::Primary));
        let mut summary_release_claimed = false;
        let mut unified_quick_action_release_claimed = false;
        if interaction_enabled && primary_released {
            if let Some(press) = self.summary_primary_press.take() {
                summary_release_claimed = true;
                if let Some(record_id) = stable_summary_activation(
                    &press,
                    rendered_terminal,
                    viewport.key(),
                    summary_hit,
                ) {
                    self.block_menu_action = Some(crate::block_mode::BlockMenuRequest {
                        record_id,
                        action: crate::block_mode::BlockMenuAction::ExpandOutput,
                    });
                }
            }
            if self.unified_quick_action_press.take() == Some(rendered_terminal) {
                unified_quick_action_release_claimed = true;
            }
        } else if !ui.input(|input| input.pointer.button_down(egui::PointerButton::Primary)) {
            self.unified_quick_action_press = None;
        }

        let block_press_claimed = summary_release_claimed
            || unified_quick_action_release_claimed
            || unified_quick_action_hit.is_some()
            || self.unified_quick_action_press == Some(rendered_terminal)
            || self.summary_primary_press.is_some()
            || self.block_primary_press.as_ref().is_some_and(|press| {
                press.terminal == rendered_terminal
                    && terminal
                        .command_record(&press.record_id)
                        .is_some_and(|record| record.complete)
                    && matches!(
                        press.gesture,
                        crate::block_mode::BlockSelectionGesture::Plain
                            | crate::block_mode::BlockSelectionGesture::Extend
                            | crate::block_mode::BlockSelectionGesture::Toggle
                    )
            });

        if let Some((requested_frame, target_terminal, record_id)) =
            self.requested_block_context_menu.take()
        {
            if interaction_enabled
                && focus_enabled
                && self.block_mode
                && requested_frame == ctx.cumulative_frame_nr()
                && target_terminal == rendered_terminal
                && !terminal.is_alt_buffer_active()
                && self.active_block_id.as_deref() == Some(record_id.as_str())
                && terminal
                    .command_record(&record_id)
                    .is_some_and(|record| record.complete)
            {
                if let Some(previous) = self.context_action_popup.take() {
                    egui::Popup::close_id(ctx, previous);
                }
                self.context_block_id = Some(record_id);
                self.context_block_terminal = Some(rendered_terminal);
                self.keyboard_context_menu = true;
                self.focus_keyboard_context_menu = true;
                self.unified_context_menu_anchor = None;
                egui::Popup::open_id(ctx, egui::Popup::default_response_id(&response));
            }
        }
        let secondary_pressed = interaction_enabled
            && ui.input(|input| input.pointer.button_pressed(egui::PointerButton::Secondary));
        if secondary_pressed {
            if let Some(previous) = self.context_action_popup.take() {
                egui::Popup::close_id(ctx, previous);
            }
            self.keyboard_context_menu = false;
            self.focus_keyboard_context_menu = false;
            self.unified_context_menu_anchor = None;
            let unified_context_hit = click_pos.and_then(|pos| {
                self.unified_block_at_position(
                    unified_chrome.as_deref()?,
                    pos,
                    content_rect,
                    line_height,
                    rows,
                )
                .map(|entry| entry.id.as_str())
            });
            self.context_block_id = context_target_after_pointer_frame(
                self.context_block_id.take(),
                true,
                summary_hit
                    .map(|summary| summary.record_id.as_str())
                    .or_else(|| block_hit.as_ref().map(|(record_id, _)| record_id.as_str()))
                    .or(unified_context_hit),
            );
            if let Some(record_id) = self.context_block_id.clone() {
                self.context_block_terminal = Some(rendered_terminal);
                self.block_click = Some(crate::block_mode::BlockClick::Select {
                    record_id,
                    gesture: crate::block_mode::BlockSelectionGesture::Activate,
                });
            } else {
                egui::Popup::close_id(ctx, egui::Popup::default_response_id(&response));
            }
        }
        self.show_block_context_menu(
            &response,
            terminal,
            rendered_terminal,
            false,
            unified_quick_action_menu_opened || unified_quick_action_release_claimed,
        );

        // Click-to-place-cursor is press/drag/release, not toolkit `clicked()`.
        // A press is ambiguous until the pointer either leaves the cell
        // (selection drag) or releases in the same cell (caret move).
        let pointer_latest = ctx.input(|input| input.pointer.latest_pos());
        let pointer_display_cell = pointer_latest.and_then(|pos| {
            (pos.x < scrollbar_x && content_rect.contains(pos)).then(|| {
                display_cell_from_content(
                    self.canvas_pointer_position(pos),
                    self.canvas_mapping_rect(content_rect),
                    char_width,
                    line_height,
                    cols,
                    rows,
                )
            })
        });
        let scrolled = ui.input(|input| {
            input.smooth_scroll_delta != Vec2::ZERO
                || input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
        });
        let pointer_left_window = ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::PointerGone | egui::Event::WindowFocused(false)
                )
            })
        });
        if scrolled || self.dragging_scrollbar || pointer_left_window {
            self.click_tracker.cancel();
            self.click_tracker_terminal = None;
        }
        if primary_pressed {
            let press_cell = click_pos.filter(|pos| pos.x < scrollbar_x).map(|pos| {
                display_cell_from_content(
                    self.canvas_pointer_position(pos),
                    self.canvas_mapping_rect(content_rect),
                    char_width,
                    line_height,
                    cols,
                    rows,
                )
            });
            let plain = press_cell.is_some_and(|cell| {
                viewport
                    .raw_anchor_at(DisplayPoint::new(
                        cell.row.max(0) as usize,
                        cell.col.max(0) as usize,
                    ))
                    .is_some()
            }) && click_cursor_press_is_plain(
                interaction_enabled,
                pointer_in_content,
                self.dragging_scrollbar,
                modifiers,
                mouse_enabled && press_app_mouse_eligible,
                primary_block_gesture.is_some() || unified_quick_action_hit.is_some(),
                self.summary_primary_press.is_some(),
            );
            if let Some(cell) = press_cell {
                self.click_tracker.press(cell, plain);
                self.click_tracker_terminal = Some(rendered_terminal);
                self.click_tracker_projection = Some(viewport.key());
            } else {
                self.click_tracker
                    .press(jterm_core::click_cursor::Cell::new(0, 0), false);
                self.click_tracker_terminal = None;
            }
        } else if self.click_tracker_terminal != Some(rendered_terminal)
            || (self.click_tracker_projection != Some(viewport.key())
                // Output may arrive while holding a canvas cell. The tracker
                // still distinguishes a stationary press from a selection drag,
                // but stale geometry must never be used for caret movement.
                && !self.click_tracker_projection.is_some_and(|press| {
                    viewport.is_transformed()
                        && press.grid_version != viewport.key().grid_version
                        && press.alt_screen == viewport.key().alt_screen
                        && press.columns == viewport.key().columns
                        && press.rows == viewport.key().rows
                }))
        {
            self.click_tracker.cancel();
            self.click_tracker_terminal = None;
        } else if let Some(cell) = pointer_display_cell {
            self.click_tracker.pointer_at(cell);
        } else if pointer_latest.is_some() {
            // The pointer is known to have left the terminal content.
            self.click_tracker.cancel();
            self.click_tracker_terminal = None;
        }
        if response.double_clicked() || response.triple_clicked() {
            self.click_tracker.cancel();
            self.click_tracker_terminal = None;
        }
        let tracker_click = if primary_released {
            let cell = self.click_tracker.release();
            self.click_tracker_terminal = None;
            cell
        } else {
            None
        };

        // A plain local body click dismisses the previous selection. Scrollbar
        // navigation preserves it; header/modifier gestures above own their
        // edge; double/triple clicks replace text selection below.
        // Toolkit clicked() must not bypass the tracker: it may still be true
        // after a projection change has invalidated the press-time target.
        let plain_content_click = !block_press_claimed
            && interaction_enabled
            && should_clear_selection_on_click(
                local_selection_enabled,
                modifiers.ctrl,
                tracker_click.is_some(),
                response.double_clicked(),
                response.triple_clicked(),
                self.dragging_scrollbar,
                pointer_in_content,
            );
        if plain_content_click {
            // Any other plain content click drops the app-level block
            // selection along with the local text selection.
            self.block_click = Some(crate::block_mode::BlockClick::Clear);
            terminal.clear_text_selection();

            if let Some(cell) = tracker_click.filter(|cell| {
                self.click_tracker_projection == Some(viewport.key())
                    && cell.row >= 0
                    && cell.col >= 0
            }) {
                let click_row = cell.row as usize;
                let click_col = cell.col as usize;

                // A newer click supersedes any prior not-yet-routed synthetic
                // movement, including a click the terminal declines to act on.
                self.cursor_move_input.clear();
                self.cursor_move_terminal_ptr = None;

                let bytes = viewport
                    .application_cell(DisplayPoint::new(click_row, click_col))
                    .map(|(row, column)| {
                        terminal.click_cursor_move(row, column, self.click_moves_cursor)
                    })
                    .unwrap_or_default();
                if !bytes.is_empty() {
                    self.cursor_move_terminal_ptr = Some(rendered_terminal);
                    self.cursor_move_input = bytes;
                }
            }
        }

        // Triple-click: select the whole visual line, like VTE terminals.
        if interaction_enabled
            && local_selection_enabled
            && !block_press_claimed
            && response.triple_clicked()
            && !self.dragging_scrollbar
        {
            if let Some(pos) = response.interact_pointer_pos() {
                if pos.x < scrollbar_x {
                    let clamped_y = (self.canvas_pointer_position(pos).y - content_rect.top())
                        .clamp(0.0, rows as f32 * line_height);
                    let row = if line_height > 0.0 {
                        ((clamped_y / line_height) as usize).min(rows - 1)
                    } else {
                        0
                    };
                    terminal.select_line_at_projected(&viewport, row);
                    // Replacing the text selection drops the block selection
                    // too, like any other real content interaction.
                    self.block_click = Some(crate::block_mode::BlockClick::Clear);
                }
            }
        // Double-click: select word at cursor position
        } else if interaction_enabled
            && local_selection_enabled
            && !block_press_claimed
            && response.double_clicked()
            && !self.dragging_scrollbar
        {
            if let Some(pos) = response.interact_pointer_pos() {
                if pos.x < scrollbar_x {
                    let clamped_x =
                        (pos.x - content_rect.left()).clamp(0.0, content_rect.width().max(0.0));
                    let clamped_y = (self.canvas_pointer_position(pos).y - content_rect.top())
                        .clamp(0.0, rows as f32 * line_height);

                    let col = if char_width > 0.0 {
                        ((clamped_x / char_width) as usize).min(cols - 1)
                    } else {
                        0
                    };
                    let row = if line_height > 0.0 {
                        ((clamped_y / line_height) as usize).min(rows - 1)
                    } else {
                        0
                    };
                    if let Some(link) = links.iter().find(|link| {
                        link.line == row && (link.col_start..link.col_end).contains(&col)
                    }) {
                        terminal.select_link_in_projection(&viewport, link, links);
                    } else {
                        terminal.select_word_at_projected(&viewport, row, col);
                    }
                    // 同上:双击换选中也一并清掉 block 选中。
                    self.block_click = Some(crate::block_mode::BlockClick::Clear);
                }
            }
        }

        // Record the anchor on press. Once egui crosses its drag threshold,
        // the pointer (and a streaming transcript) may already have moved.
        let modifier_block_gesture_owns_drag = block_press_claimed;
        let canvas = self.canvas_geometry;
        let mapping_rect = self.canvas_mapping_rect(content_rect);
        let rich_selection = terminal.native_grapheme_model_enabled();
        let selection_point = |mut pos: egui::Pos2| {
            pos.y = canvas.inverse_y(pos.y, content_rect.top(), line_height);
            native_rich_selection_point(
                &viewport,
                rich_selection,
                grid_position_from_content(pos, mapping_rect, char_width, line_height, cols, rows),
            )
        };
        if selection_enabled
            && local_selection_enabled
            && primary_pressed
            && !self.dragging_scrollbar
            && !modifier_block_gesture_owns_drag
        {
            if let Some(pos) = click_pos.filter(|pos| pos.x < scrollbar_x) {
                let point = selection_point(pos);
                let now = ctx.input(|input| input.time);
                let delay = ctx.options(|options| options.input_options.max_double_click_delay);
                let count = self
                    .last_selection_press
                    .filter(|(owner, previous, time, _)| {
                        *owner == rendered_terminal
                            && now >= *time
                            && now - *time <= delay
                            && previous.distance(pos) <= 6.0
                    })
                    .map_or(1, |(_, _, _, count)| if count >= 3 { 1 } else { count + 1 });
                self.last_selection_press = Some((rendered_terminal, pos, now, count));
                self.selection_drag_count = if modifiers.alt { 1 } else { count };
                let mode = if modifiers.alt {
                    crate::terminal::SelectionMode::Block
                } else {
                    crate::terminal::SelectionMode::Normal
                };
                // Press and release can share a frame. Count this click for
                // double/triple-clicks without recreating the cleared anchor.
                let interaction_enabled = interaction_enabled && !plain_content_click;
                let snapshot = !plain_content_click
                    && self.selection_drag_count == 1
                    && !modifiers.ctrl
                    && terminal.start_inline_text_selection(&viewport, point, mode);
                if !snapshot && interaction_enabled {
                    if self.selection_drag_count >= 3 {
                        terminal.select_line_at_projected(&viewport, point.0);
                    } else if self.selection_drag_count == 2 {
                        if let Some(link) = links.iter().find(|link| {
                            link.line == point.0
                                && (link.col_start..link.col_end).contains(&point.1)
                        }) {
                            terminal.select_link_in_projection(&viewport, link, links);
                            terminal.remember_word_selection_origin();
                        } else {
                            terminal.select_word_at_projected(&viewport, point.0, point.1);
                        }
                    } else if modifiers.alt {
                        terminal.start_block_selection_projected(&viewport, point);
                    } else {
                        terminal.start_selection_projected(&viewport, point);
                    }
                }
                if snapshot || interaction_enabled {
                    self.block_click = Some(crate::block_mode::BlockClick::Clear);
                    ctx.request_repaint();
                }
            }
        }

        // A move and release can arrive together before egui publishes a drag.
        let drag_release = primary_released && !response.clicked();
        if selection_enabled
            && local_selection_enabled
            && (response.dragged() || response.drag_stopped() || drag_release)
            && !self.dragging_scrollbar
            && !modifier_block_gesture_owns_drag
        {
            if let Some(pos) = response.interact_pointer_pos().or(pointer_latest) {
                if terminal.inline_text_dragging() {
                    terminal.update_inline_text_selection(selection_point(pos));
                    ctx.request_repaint();
                } else if interaction_enabled {
                    // The press already belongs to this terminal. Clamp the
                    // endpoint even when the drag crosses its scrollbar.
                    let point = selection_point(pos);
                    if self.selection_drag_count == 2 {
                        terminal.extend_word_selection_projected(&viewport, point.0, point.1);
                    } else if self.selection_drag_count >= 3 {
                        terminal.extend_line_selection_projected(&viewport, point.0);
                    } else {
                        terminal.update_selection_projected(&viewport, point);
                    }
                    if primary_released {
                        terminal.normalize_link_selection(&viewport, links);
                    }
                    ctx.request_repaint();
                }
            }
        }
        // A captured text gesture can extend beyond the visible transcript.
        // Keep requesting frames while held so a stationary pointer continues
        // to reveal history, using the same projected scroll route as the rail.
        if local_selection_enabled
            && selection_enabled
            && response.dragged_by(egui::PointerButton::Primary)
            && !pointer_left_window
            && !primary_pressed
            && viewport.is_transformed()
            && !self.dragging_scrollbar
            && !modifier_block_gesture_owns_drag
        {
            if let Some(pos) = pointer_latest {
                let transcript_bottom = viewport
                    .chat_composer_rows()
                    .map_or(content_rect.bottom(), |composer| {
                        self.shared_composer_rect(content_rect, composer).top()
                    });
                let outside = if pos.y < content_rect.top() {
                    content_rect.top() - pos.y
                } else if pos.y > transcript_bottom {
                    pos.y - transcript_bottom
                } else {
                    0.0
                };
                if outside > 0.0 {
                    let direction = if pos.y < content_rect.top() {
                        1.0
                    } else {
                        -1.0
                    };
                    let dt = ctx.input(|input| input.stable_dt).clamp(0.0, 0.05);
                    let speed = (outside / line_height.max(1.0)).clamp(1.0, 12.0) * 12.0;
                    let current = viewport.scroll_offset() as f32 * line_height
                        - self.canvas_geometry.translation;
                    let target = (current + direction * speed * line_height * dt)
                        .clamp(0.0, projected_scroll_range as f32 * line_height);
                    if (target - current).abs() > f32::EPSILON {
                        self.projected_scroll_request =
                            Some(ProjectedScrollRequest::SetPixelOffset(f64::from(target)));
                        ctx.request_repaint();
                    }
                }
            }
        }
        if primary_released && terminal.inline_text_dragging() {
            let selected = terminal.finish_inline_text_selection(
                selection_enabled && local_selection_enabled && !response.clicked(),
            );
            if selected && interaction_enabled && viewport.scroll_offset() > 0 {
                terminal.normalize_link_selection(&viewport, links);
            }
            self.retained_selection_released = retained && selected;
            ctx.request_repaint();
        }

        // Keep the capture through this release frame so click/drag-stopped
        // handlers above still observe the press-time routing decision.
        if !ui.input(|input| input.pointer.any_down()) {
            self.local_selection_terminal = None;
            self.block_primary_press = None;
            self.summary_primary_press = None;
        }

        // Extremely negative z-index images sit below non-default cell
        // backgrounds. The remaining negative layer is inserted between the
        // grid's background and foreground phases below.
        self.paint_kitty_image_layer(
            ui.ctx(),
            &painter,
            terminal,
            &viewport,
            content_rect,
            char_width,
            line_height,
            KittyImageLayer::BelowCellBackgrounds,
        );

        // GPU-accelerated grid rendering via wgpu instanced draw
        // The native buffer uses egui's GPU text pipeline. Only Vim's command
        // line / compatible margins use terminal-cell rendering in this mode.
        let hints = link_hint_rows(links, hovered_link.as_ref(), rows);
        let eligible = self.codex_smooth_scroll
            && interaction_enabled
            && focus_enabled
            && !retained
            && terminal.is_alt_buffer_active()
            && terminal.application_owns_pointer()
            && can_interpolate_grid(terminal, &viewport)
            && terminal.preedit_text.is_empty()
            && !terminal.has_text_selection()
            && terminal.kitty_graphics.get_placements().is_empty()
            && native_buffer.is_none()
            && !search_state.is_open
            && self.canvas_geometry.translation == 0.0
            && (6..=512).contains(&rows)
            && rows.saturating_mul(cols) <= 128 * 1024;
        let gesture = eligible
            .then(|| {
                ui.input(|input| {
                    let mut wheel = 0.0;
                    if !input.focused {
                        return None;
                    }
                    for event in &input.events {
                        match event {
                            egui::Event::MouseWheel {
                                delta, modifiers, ..
                            } if modifiers.is_none()
                                && input
                                    .pointer
                                    .hover_pos()
                                    .is_some_and(|p| content_rect.contains(p)) =>
                            {
                                wheel += delta.y;
                            }
                            egui::Event::Key { pressed: true, .. }
                            | egui::Event::Text(_)
                            | egui::Event::PointerButton { .. }
                            | egui::Event::PointerGone
                            | egui::Event::Paste(_)
                            | egui::Event::Ime(_) => return None,
                            _ => {}
                        }
                    }
                    Some((input.time, wheel))
                })
            })
            .flatten()
            .filter(|&(now, wheel)| {
                if wheel == 0. {
                    return self.codex_motion.active(now);
                }
                self.chat_native_owner.is_some_and(|(child, foreground)| {
                    crate::codex_preview::foreground_codex(child) == Some(foreground)
                })
            })
            .filter(|_| {
                !ui.ctx().data(|data| {
                    data.get_temp::<bool>(egui::Id::new("organism_system_reduced_motion"))
                        .unwrap_or(false)
                })
            });
        let slices = if let Some((now, wheel)) = gesture {
            self.codex_motion.present(
                (
                    terminal_ptr,
                    rows,
                    cols,
                    line_height.to_bits(),
                    content_rect.width().to_bits(),
                    content_rect.height().to_bits(),
                ),
                grid.clone(),
                now,
                wheel,
                line_height,
            )
        } else {
            self.codex_motion.reset();
            None
        };
        if slices.is_some() {
            ui.ctx().request_repaint();
        }
        let gpu_rendered =
            if slices.is_none() && self.gpu_rendering && self.native_vim9_font_size.is_none() {
                self.render_grid_gpu(
                    ui,
                    terminal,
                    &viewport,
                    search_state,
                    &hints,
                    &grid,
                    rows,
                    cols,
                    content_rect,
                    char_width,
                    line_height,
                    &block_row_backdrops,
                    retained,
                )
            } else {
                false
            };

        if let Some(slices) = slices {
            let surface = self.gpu_surface_id;
            let original_clip = ui.clip_rect();
            // The two fixed regions and the moving body share one raw grid.
            // Build its glyph instances once, with independent uniforms and
            // clips for each draw. The old edge uses a separate grid.
            let mut last_grid = None;
            for (index, slice) in slices.into_iter().enumerate() {
                let boundary = |col: usize| {
                    if col >= cols {
                        content_rect.right()
                    } else {
                        content_rect.left() + col as f32 * char_width
                    }
                };
                let clip = egui::Rect::from_min_max(
                    egui::pos2(
                        boundary(slice.columns.start),
                        content_rect.top() + slice.top,
                    ),
                    egui::pos2(
                        boundary(slice.columns.end),
                        content_rect.top() + slice.bottom,
                    ),
                )
                .intersect(content_rect);
                if clip.is_positive() {
                    let shifted = content_rect.translate(egui::vec2(0., slice.offset));
                    ui.set_clip_rect(original_clip.intersect(clip));
                    self.gpu_surface_id = self.codex_gpu_surfaces[index];
                    let identity = std::sync::Arc::as_ptr(&slice.grid);
                    if last_grid != Some(identity) {
                        self.last_rendered_rows = 0;
                    }
                    let gpu = self.gpu_rendering
                        && self.render_grid_gpu(
                            ui,
                            terminal,
                            &viewport,
                            search_state,
                            &hints,
                            &slice.grid,
                            rows,
                            cols,
                            shifted,
                            char_width,
                            line_height,
                            &block_row_backdrops,
                            true,
                        );
                    last_grid = gpu.then_some(identity);
                    if !gpu {
                        self.render_grid_cpu(
                            ui,
                            &painter.with_clip_rect(clip),
                            terminal,
                            &viewport,
                            search_state,
                            &hints,
                            &slice.grid,
                            rows,
                            cols,
                            shifted,
                            char_width,
                            line_height,
                            None,
                        );
                    }
                }
            }
            ui.set_clip_rect(original_clip);
            self.gpu_surface_id = surface;
            self.last_rendered_rows = 0;
        } else if !gpu_rendered {
            // Fallback: CPU rendering via egui painter
            self.render_grid_cpu(
                ui,
                &painter,
                terminal,
                &viewport,
                search_state,
                &hints,
                &grid,
                rows,
                cols,
                content_rect,
                char_width,
                line_height,
                native_buffer.as_deref(),
            );
        }

        // Paint on the live grid after both CPU/GPU paths, outside the
        // translated scroll slices. Never add the hints to a PTY snapshot.
        if interaction_enabled
            && focus_enabled
            && terminal.is_alt_buffer_active()
            && !terminal.is_cursor_visible()
            && !terminal.vt.sync_output.active
            && terminal.preedit_text.is_empty()
            && !terminal.has_text_selection()
            && !search_state.is_open
            && !viewport.is_transformed()
            && viewport.scroll_offset() == 0
            && self.chat_native_owner.is_some()
            && grid
                .first()
                .is_some_and(|row| row.iter().any(|cell| cell.character == '×'))
        {
            let additions = crate::codex_hints::hints(cols, rows, |row| {
                grid[row]
                    .iter()
                    .map(|cell| {
                        if cell.flags.concealed() || cell.flags.wide_continuation() {
                            '�'
                        } else {
                            cell.character
                        }
                    })
                    .collect()
            });
            if !additions.is_empty()
                && self.chat_native_owner.is_some_and(|(pid, job)| {
                    crate::codex_preview::foreground_codex(pid) == Some(job)
                })
            {
                let ink = terminal
                    .colors
                    .foreground_override()
                    .map(|(r, g, b)| Color32::from_rgb(r, g, b))
                    .unwrap_or_else(|| self.theme.terminal_foreground());
                let painter = painter.with_clip_rect(painter.clip_rect().intersect(content_rect));
                for hint in additions {
                    let (y, height) = self.canvas_row_span(content_rect, hint.row, line_height);
                    for (offset, ch) in hint.text.chars().enumerate() {
                        if ch != ' ' {
                            let (x, width) =
                                snapped_span(content_rect.left(), hint.col + offset, char_width);
                            painter.text(
                                egui::pos2(x + width * 0.5, y + height * 0.5),
                                egui::Align2::CENTER_CENTER,
                                ch,
                                FontId::monospace(self.font_size),
                                ink,
                            );
                        }
                    }
                }
            }
        }

        // Foreground card chrome follows terminal text. Badge placement was
        // verified against blank cells; the stripe lives wholly in the
        // layout-owned gutter, so neither path covers a glyph.
        if let Some(entries) = &block_chrome {
            self.draw_block_metadata(
                &history_painter,
                terminal,
                entries,
                content_rect,
                line_height,
            );
            if self.chat_mode {
                self.draw_chat_foreground(&painter, terminal, &viewport, entries, content_rect);
            } else {
                self.draw_block_chrome(
                    &history_painter,
                    entries,
                    &grid,
                    content_rect,
                    char_width,
                    line_height,
                );
            }
        } else if let Some(entries) = &unified_chrome {
            let rail_interactive = interaction_enabled
                && !mouse_enabled
                && !terminal.is_alt_buffer_active()
                && !response.dragged();
            self.draw_unified_chrome(
                &history_painter,
                terminal,
                entries,
                &grid,
                content_rect,
                char_width,
                line_height,
                interaction_enabled,
                rail_interactive,
                pointer_hover,
            );
        }
        let hovered_summary_row = interaction_enabled
            .then(|| {
                pointer_hover.and_then(|pos| {
                    Self::summary_at_position(
                        &summaries,
                        self.canvas_pointer_position(pos),
                        self.canvas_mapping_rect(content_rect),
                        line_height,
                        rows,
                    )
                    .map(|summary| summary.row)
                })
            })
            .flatten();
        if hovered_summary_row.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        self.draw_collapsed_summaries(
            &painter,
            &summaries,
            hovered_summary_row,
            content_rect,
            line_height,
        );
        if let Some(entries) = &block_chrome {
            self.show_block_action_rail(
                ui,
                terminal,
                entries,
                content_rect,
                rect,
                line_height,
                rows,
                interaction_enabled,
            );
        }

        self.draw_reference_foreground_footer(ui, terminal);
        if (self.chat_mode || self.foreground_footer_rect.is_some())
            && self.draw_chat_controls(
                ui,
                terminal,
                &viewport,
                content_rect,
                interaction_enabled && focus_enabled,
            )
        {
            response.request_focus();
        }

        // Zero/positive z-index images are above terminal text and UI chrome;
        // a terminal graphic must not be washed by a later translucent card
        // fill. Keep the cursor as the final UI affordance so it stays visible.
        let image_hit = self.paint_kitty_image_layer(
            ui.ctx(),
            &painter,
            terminal,
            &viewport,
            content_rect,
            char_width,
            line_height,
            KittyImageLayer::AboveText,
        );
        let image_hit = image_hit.filter(|_| {
            interaction_enabled
                && native_buffer.is_none()
                && !scrolled
                && !pointer_left_window
                && !self.dragging_scrollbar
                && !block_press_claimed
                && !response.dragged()
                && (response.hovered() || response.is_pointer_button_down_on())
        });
        if let Some((image, visible)) = image_hit {
            if ImageAction::for_pointer(modifiers, hovered_link.is_some()).is_some() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let action = ui.input(|input| {
                image_gesture(
                    &mut self.image_press,
                    &input.events,
                    image.revision,
                    visible,
                    |pos| {
                        let (row, col) = selection_point(pos);
                        links.iter().any(|link| {
                            link.line == row
                                && (link.col_start..link.col_end).contains(&col)
                                && crate::link::host_activation_allowed(
                                    link.link_type,
                                    mouse_enabled,
                                )
                        })
                    },
                )
            });
            if let Some(action) = action.filter(|_| {
                response.clicked_by(egui::PointerButton::Primary)
                    && !response.double_clicked()
                    && !response.triple_clicked()
            }) {
                let handoff = match action {
                    ImageAction::Copy => jterm_core::image_viewer::copy_rgba,
                    ImageAction::Open => jterm_core::image_viewer::open_rgba,
                };
                // Pin the frame seen on click, even when encoding happens on
                // a worker after another animation deadline.
                if let Err(error) = handoff(
                    image.width,
                    image.height,
                    (image, std::time::Instant::now()),
                    |(image, now)| match &image.playback {
                        Some(playback) => playback.sample(*now).rgba,
                        None => image.data.as_slice(),
                    },
                ) {
                    log::warn!("Could not {action:?} terminal image: {error}");
                }
            }
        } else {
            self.image_press = None;
        }

        if let Some(frame) = &native_buffer {
            crate::vim9_buffer::paint(
                &painter,
                frame,
                content_rect,
                char_width,
                line_height,
                self.font_size,
                focus_enabled,
                cursor_visible,
                &self.native_vim9_scroll,
                native_time,
                self.native_vim9_input
                    .as_ref()
                    .map(|input| input.lock())
                    .as_deref(),
            );
            if let Some(input) = &self.native_vim9_input {
                input.lock().remember_presentation(
                    std::sync::Arc::clone(frame),
                    jterm_core::vim9::Vim9RenderMetrics {
                        origin_x: content_rect.left(),
                        origin_y: content_rect.top(),
                        cell_width: char_width,
                        line_height,
                    },
                    ui.ctx(),
                );
            }
        } else if let Some(input) = &self.native_vim9_input {
            input.lock().forget_presentation();
        }

        // Render cursor - direct O(1) positioning instead of full grid scan
        if cursor_visible
            && native_buffer
                .as_ref()
                .is_none_or(|frame| !crate::vim9_buffer::covers(frame, cursor_pos.0, cursor_pos.1))
            && terminal.is_projected_cursor_visible(&viewport)
            && cursor_pos.0 < rows
            && cursor_pos.1 < cols
        {
            let (crow, ccol) = cursor_pos;
            let cell = &grid[crow][ccol];
            if !cell.flags.wide_continuation() {
                let (x, snapped_width) = snapped_span(content_rect.left(), ccol, char_width);
                let (y, snapped_height) = self.canvas_row_span(content_rect, crow, line_height);

                let cell_width = if cell.flags.wide() {
                    let (_, next_width) = snapped_span(content_rect.left(), ccol + 1, char_width);
                    snapped_width + next_width
                } else {
                    snapped_width
                };
                let cell_rect = egui::Rect::from_min_size(
                    egui::pos2(x, y),
                    Vec2::new(cell_width, snapped_height),
                );
                let block_cursor_rect =
                    cell_rect.shrink2(egui::vec2((cell_width * 0.24).clamp(1.5, 3.0), 0.5));

                let dynamic_cursor = terminal
                    .colors
                    .cursor_override()
                    .map(|(r, g, b)| Color32::from_rgb(r, g, b));
                match &terminal.vt.screen.cursor_shape {
                    crate::terminal::CursorShape::Block => {
                        let cursor_c = dynamic_cursor.unwrap_or_else(|| self.theme.cursor_color());
                        let [r, g, b, _] = cursor_c.to_srgba_unmultiplied();
                        painter.rect_filled(
                            block_cursor_rect,
                            egui::CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(r, g, b, 56),
                        );
                        painter.rect_stroke(
                            block_cursor_rect,
                            egui::CornerRadius::ZERO,
                            egui::Stroke::new(0.8, cursor_c),
                            egui::StrokeKind::Middle,
                        );
                    }
                    crate::terminal::CursorShape::Underline => {
                        let underline_y = y + line_height - 1.25;
                        painter.line_segment(
                            [
                                egui::pos2(x, underline_y),
                                egui::pos2(x + cell_width, underline_y),
                            ],
                            egui::Stroke::new(
                                0.8,
                                dynamic_cursor.unwrap_or_else(|| self.theme.cursor_color()),
                            ),
                        );
                    }
                    crate::terminal::CursorShape::Beam => {
                        painter.line_segment(
                            [
                                egui::pos2(x + 0.25, y),
                                egui::pos2(x + 0.25, y + line_height),
                            ],
                            egui::Stroke::new(
                                0.8,
                                dynamic_cursor.unwrap_or_else(|| self.theme.cursor_color()),
                            ),
                        );
                    }
                }
            }
        }

        if let Some(preedit) = preedit {
            preedit.paint(&painter);
        }

        // Draw scrollbar background and thumb
        if show_scrollbar {
            let sb = &self.theme.scrollbar;
            let track_color = if self.dragging_scrollbar {
                crate::theme::Theme::rgba_to_color32(sb.track_drag)
            } else if scrollbar_hovered {
                crate::theme::Theme::rgba_to_color32(sb.track_hover)
            } else {
                crate::theme::Theme::rgba_to_color32(sb.track_normal)
            };
            painter.rect_filled(scrollbar_rect, 6.0, track_color);

            // Recompute thumb with current scroll_offset (may have changed from interaction)
            if let Some((_, scrollbar_height, _, scrollback_len_f)) = scrollbar_thumb_rect {
                let total_lines = viewport.document_rows();
                let visible_lines = viewport.visible_rows();
                let thumb_height =
                    Self::scrollbar_thumb_height(visible_lines, total_lines, scrollbar_height);
                // 反转逻辑：scroll_offset=0时thumb在底部（最新内容），scroll_offset=max时thumb在顶部（历史）
                let thumb_y = scrollbar_height
                    - thumb_height
                    - ((viewport.scroll_offset() as f32
                        - self.canvas_geometry.translation / line_height)
                        / scrollback_len_f)
                        * (scrollbar_height - thumb_height);
                let thumb_rect = egui::Rect::from_min_size(
                    egui::pos2(scrollbar_x, scrollbar_rect.top() + thumb_y),
                    egui::vec2(scrollbar_width, thumb_height),
                );

                // Visual feedback: thumb changes color when being dragged
                let thumb_color = if self.dragging_scrollbar {
                    crate::theme::Theme::rgba_to_color32(sb.thumb_drag)
                } else if scrollbar_hovered {
                    crate::theme::Theme::rgba_to_color32(sb.thumb_hover)
                } else {
                    crate::theme::Theme::rgba_to_color32(sb.thumb_normal)
                };
                painter.rect_filled(thumb_rect.shrink2(egui::vec2(1.0, 0.0)), 6.0, thumb_color);
            }

            // Failed-block markers, painted AFTER the thumb so a large thumb
            // never hides them (frost draws them over the thumb too). Same
            // red as the Failed gutter stripe.
            if self.block_mode && !terminal.is_alt_buffer_active() {
                let marker_color =
                    self.block_outcome_color(crate::block_mode::BlockOutcome::Failed(1));
                // ~3 physical px tall regardless of DPI scale.
                let marker_height = 3.0 / ui.ctx().pixels_per_point();
                let fractions = if viewport.is_transformed() {
                    terminal
                        .command_records()
                        .iter()
                        .enumerate()
                        .filter(|(index, record)| {
                            matches!(
                                crate::block_mode::classify_outcome(
                                    record.command.as_deref(),
                                    record.command_truncated,
                                    record.exit_code,
                                    record.state,
                                    record.complete,
                                    index + 1 == terminal.command_records().len(),
                                ),
                                crate::block_mode::BlockOutcome::Failed(_)
                            )
                        })
                        .filter_map(|(_, record)| {
                            let (line_id, column) = normalized_block_anchor(
                                record.prompt_start.line_id,
                                record.prompt_start.column,
                                cols,
                            );
                            terminal
                                .projected_document_row(
                                    &viewport,
                                    crate::terminal::BufferAnchor { line_id, column },
                                )
                                .map(|row| {
                                    row as f32
                                        / viewport.document_rows().saturating_sub(1).max(1) as f32
                                })
                        })
                        .collect()
                } else {
                    Self::failed_block_marker_fractions(terminal)
                };
                for fraction in fractions {
                    let marker_y =
                        scrollbar_rect.top() + fraction * (scrollbar_rect.height() - marker_height);
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(scrollbar_x, marker_y),
                            egui::vec2(scrollbar_width, marker_height),
                        ),
                        0.0,
                        marker_color,
                    );
                }
                if !self.bookmarked_block_sequences.is_empty() {
                    let bookmark_color =
                        crate::theme::Theme::rgb_to_color32(self.theme.terminal.ansi_colors[3]);
                    let bookmark_fractions = if viewport.is_transformed() {
                        terminal
                            .command_records()
                            .iter()
                            .filter(|record| {
                                record.complete
                                    && self.bookmarked_block_sequences.contains(&record.sequence)
                            })
                            .filter_map(|record| {
                                let (line_id, column) = normalized_block_anchor(
                                    record.prompt_start.line_id,
                                    record.prompt_start.column,
                                    cols,
                                );
                                terminal
                                    .projected_document_row(
                                        &viewport,
                                        crate::terminal::BufferAnchor { line_id, column },
                                    )
                                    .map(|row| {
                                        row as f32
                                            / viewport.document_rows().saturating_sub(1).max(1)
                                                as f32
                                    })
                            })
                            .collect()
                    } else {
                        Self::bookmarked_block_marker_fractions(
                            terminal,
                            &self.bookmarked_block_sequences,
                        )
                    };
                    let bookmark_x = scrollbar_x + 1.0;
                    let bookmark_w = (scrollbar_width - 2.0).max(2.0);
                    for fraction in bookmark_fractions {
                        let marker_y = scrollbar_rect.top()
                            + fraction * (scrollbar_rect.height() - marker_height);
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(bookmark_x, marker_y),
                                egui::vec2(bookmark_w, marker_height),
                            ),
                            egui::CornerRadius::same(1),
                            bookmark_color,
                        );
                    }
                }
            }
        }

        // Reuse this frame's exact chrome/projection AFTER native input. No
        // stale geometry survives a scrollbar move, composition or selection.
        let companion_facts = CompanionFrameFacts {
            interactive: interaction_enabled,
            focused: focus_enabled,
            body_eligible: self.companion_body_eligible,
            alternate: terminal.is_alt_buffer_active(),
            app_mouse: terminal.application_owns_pointer(),
            selection: terminal.has_text_selection(),
            preedit: !terminal.preedit_text.is_empty(),
            images: self.retained_graphics.as_ref().map_or_else(
                || !terminal.kitty_graphics.get_placements().is_empty(),
                |frame| !frame.pixels.get_placements().is_empty(),
            ),
            scroll_stable: terminal.scroll_offset == initial_scroll_offset,
            projected_scroll_pending: self.projected_scroll_request.is_some(),
        };
        if self.companion_enabled
            && companion_facts.allows()
            && self.canvas_geometry.translation == 0.0
        {
            // Walking is opt-in and paint-only. Use the focused terminal's
            // actual content bounds, including Normal mode, never the composer.
            let walk = self
                .companion_mouse_follow
                .then(|| {
                    let mut area = content_rect.intersect(painter.clip_rect());
                    if let Some(rows) = viewport.chat_composer_rows() {
                        area.max.y = area
                            .max
                            .y
                            .min(self.shared_composer_rect(content_rect, rows).top());
                    }
                    area
                })
                .filter(|area| {
                    ui.input(|i| {
                        i.focused && i.pointer.hover_pos().is_some_and(|p| area.contains(p))
                    })
                });
            self.companion_surface = if let Some(area) = walk {
                Some(("terminal".to_owned(), viewport.key(), area))
            } else {
                block_chrome
                    .as_deref()
                    .and_then(|entries| entries.iter().find(|entry| entry.live))
                    .and_then(|entry| {
                        // Structural canvas padding can fit the full shared
                        // atlas even when the active raw card only fits Compact.
                        canvas_padding_companion_region(
                            &viewport,
                            content_rect,
                            line_height,
                            viewport
                                .chat_composer_rows()
                                .map_or(content_rect.bottom(), |rows| {
                                    self.shared_composer_rect(content_rect, rows).top()
                                }),
                        )
                        .or_else(|| {
                            let cursor = Self::projected_buffer_point(
                                terminal,
                                &viewport,
                                (
                                    terminal
                                        .total_lines_scrolled
                                        .saturating_add(terminal.get_cursor_pos().0 as u64),
                                    terminal.get_cursor_pos().1,
                                ),
                            )?;
                            active_companion_region(
                                &viewport,
                                entry.span,
                                cursor.row,
                                content_rect,
                                line_height,
                                self.block_compact,
                            )
                        })
                        .map(|region| (entry.id.clone(), viewport.key(), region))
                    })
            };
        }

        // Expose only the same final raw cells just submitted to the renderer.
        // Withhold the entire surface under modal/picker input blocking, in alt
        // screen/Chat, with graphics overlays, or with non-opaque presentation.
        // This narrow public accessibility evidence does NOT certify pixels.
        if ui
            .ctx()
            .accesskit_node_builder(response.id, |_| ())
            .is_some()
            && interaction_enabled
            && !egui::Popup::is_any_open(ui.ctx())
            && self.scroll_pixel_offset == 0.0
            && terminal.preedit_text.is_empty()
            && terminal.scroll_offset == initial_scroll_offset
            && self.projected_scroll_request.is_none()
            && !(self.glass_chat_requested || self.chat_mode && self.chat_command_bubbles)
            && !terminal.is_alt_buffer()
            && self.opacity == 1.0
            && self.retained_graphics.as_ref().map_or_else(
                || terminal.kitty_graphics.get_placements().is_empty(),
                |frame| frame.pixels.get_placements().is_empty(),
            )
            && native_buffer.is_none()
            && !search_state.is_open
        {
            let clip = painter.clip_rect().intersect(content_rect);
            for (row_index, cells) in grid.iter().enumerate().take(rows) {
                if cursor_visible
                    && terminal.is_projected_cursor_visible(&viewport)
                    && cursor_pos.0 == row_index
                {
                    continue;
                }
                if viewport.row_kind(row_index) != Some(crate::terminal::ProjectedRowKind::Raw) {
                    continue;
                }
                let Some(raw_row) = viewport
                    .view_row_absolute(row_index)
                    .and_then(|absolute| terminal.raw_row_id_at_absolute(absolute))
                    .and_then(|id| id.get())
                else {
                    continue;
                };
                // No styled, hidden, wide, hyperlink or control-bearing cell is
                // reinterpreted as plain text. The fixture uses plain ASCII.
                // Shared docking applies trusted theme RGB to an owned paint
                // copy. Check program rendition before that retint, but emit
                // the text from the cells actually submitted below.
                let rendition_cells = if self.chat_mode {
                    let Some(source) = viewport.cells().get(row_index) else {
                        continue;
                    };
                    source
                } else {
                    cells
                };
                if rendition_cells
                    .iter()
                    .take(cols)
                    .any(|cell| !plain_body_cell(cell))
                {
                    continue;
                }
                let text: String = cells.iter().take(cols).map(|cell| cell.character).collect();
                let text = text.trim_end_matches(' ');
                if text.is_empty() {
                    continue;
                }
                let (y, height) = snapped_span(content_rect.top(), row_index, line_height);
                let (right, width) = snapped_span(content_rect.left(), text.len() - 1, char_width);
                let row_rect = egui::Rect::from_min_max(
                    egui::pos2(content_rect.left().round(), y),
                    egui::pos2(right + width, y + height),
                );
                body_accessibility::row(
                    ui,
                    response.id,
                    raw_row,
                    viewport.key().grid_version,
                    row_rect,
                    clip,
                    text,
                );
            }
        }

        // Clear dirty region after rendering a live frame. A retained frame
        // has not presented any changes to the live grid.
        if !retained {
            terminal.dirty_region.clear();
        }

        response
    }

    /// GPU path: build instance buffer from grid, rasterize new glyphs, emit PaintCallback.
    /// Returns true if GPU rendering was used, false if fallback is needed.
    // The GPU boundary mirrors the complete frame state consumed by the paint callback.
    #[allow(clippy::too_many_arguments)]
    fn render_grid_gpu(
        &mut self,
        ui: &mut Ui,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        search_state: &crate::search::SearchState,
        hints: &[std::ops::Range<usize>],
        grid: &[Vec<crate::terminal::TerminalCell>],
        rows: usize,
        cols: usize,
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
        block_row_backdrops: &[Option<Color32>],
        retained: bool,
    ) -> bool {
        // Preserve the GPU instance path for ordinary text. Complex clusters
        // and intrinsic-color glyphs need Pango's full-run shaper.
        if terminal.native_grapheme_model_enabled()
            && (!viewport.scalar_only_frame()
                || grid.iter().flatten().any(|cell| {
                    cell.flags.wide()
                        && jterm_engine::native_graphemes::prefers_emoji_font(
                            cell.character,
                            None,
                            true,
                        )
                }))
        {
            return false;
        }
        let render_state = match &self.wgpu_render_state {
            Some(rs) => rs,
            None => return false,
        };

        let ppp = ui.ctx().pixels_per_point();
        // OSC 11 dynamic background wins over the theme for the whole grid.
        let default_bg = terminal
            .colors
            .background_override()
            .map(|(r, g, b)| egui::Color32::from_rgb(r, g, b))
            .unwrap_or_else(|| self.theme.terminal_background());
        // Gate on is_open. `SearchState::close` deliberately keeps `matches`
        // and `query` (so reopening restores the last search), so deriving this
        // from them alone meant that after one search, every later frame for
        // the rest of the session paid the whole overlay cost — an O(all
        // matches) projection walk and a hash of the entire match list — to
        // paint highlights the user had closed. And because closing changed
        // neither field, the dirty hash was unchanged, so the stale highlights
        // never cleared either.
        let search_candidates = if search_state.is_open && !search_state.query.is_empty() {
            viewport_search_candidates(terminal, viewport, &search_state.matches, rows)
        } else {
            SmallVec::new()
        };
        let has_search = !search_candidates.is_empty();
        let target_cell_width = char_width * ppp;
        let target_cell_height = line_height * ppp;
        let font_generation_before = {
            // Resolve a grow/compaction requested by the previous CPU build
            // before reading the generation and constructing instances. Doing
            // this only in the paint callback would let one frame use old UVs
            // with a newly reset atlas.
            let mut renderer = render_state.renderer.write();
            let Some(gpu_res) = renderer
                .callback_resources
                .get_mut::<gpu::callback::GpuResources>()
            else {
                return false;
            };
            gpu_res.prepare_atlas(&render_state.device, &render_state.queue);
            gpu_res.font_content_generation()
        };

        // --- Dirty detection: determine which rows need rebuild ---
        let terminal_ptr = terminal as *const _ as usize;
        let current_projection_key = viewport.key();
        let current_grid_version = if retained {
            current_projection_key.grid_version
        } else {
            terminal.get_grid_version()
        };
        let current_projection_layout_key = current_projection_key.layout_key();
        let current_selection = terminal.selection;
        let current_selection_revision = terminal.selection_revision();
        // Closed Find retains its results. The absent hash clears the previous
        // highlights once without hashing or projecting the retained matches.
        let search_hash = has_search.then(|| {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            search_candidates.hash(&mut h);
            search_state.current_match().hash(&mut h);
            h.finish()
        });
        let block_backdrop_hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            block_row_backdrops.hash(&mut h);
            h.finish()
        };

        // An all-blank grid is a valid, reusable cache with zero instances.
        let need_full_rebuild = self.instance_rows.counts.len() != rows
            || self.last_rendered_font_generation != font_generation_before
            || self.last_rendered_terminal_ptr != terminal_ptr
            || self.last_rendered_rows != rows
            || self.last_rendered_cols != cols
            || (retained && self.last_rendered_grid_version != current_grid_version)
            || self.last_rendered_projection_layout_key != Some(current_projection_layout_key);
        let search_changed = self.last_rendered_search_hash != search_hash;
        let mut search_map = (has_search && (search_changed || need_full_rebuild))
            .then(|| viewport_search_map(terminal, viewport, &search_candidates, rows));

        // 跨帧复用 dirty_rows 缓冲:make_mut 在上一帧 callback 已 drop(refcount==1)时
        // 原地复用底层 buffer,避免每帧重新分配 Vec<bool>。
        let dirty_rows = std::sync::Arc::make_mut(&mut self.dirty_rows);
        dirty_rows.clear();
        dirty_rows.resize(rows, false);

        if need_full_rebuild {
            dirty_rows.fill(true);
        } else {
            // Grid content changes - reuse changed_rows_buffer for collection
            if !retained {
                self.changed_rows_buffer.clear();
                terminal.get_dirty_rows(
                    self.last_rendered_grid_version,
                    &mut self.changed_rows_buffer,
                );
                mark_changed_grid_rows(terminal, viewport, &self.changed_rows_buffer, dirty_rows);
            }

            // Selection overlay changes
            if self.last_rendered_selection != current_selection
                || self.last_rendered_selection_revision != current_selection_revision
            {
                // Selection is a viewport overlay whose absolute rows may span
                // live grid, scrollback and reflowed soft wraps. Rebuild every
                // visible row when it changes so the GPU cache cannot retain
                // stale unselected instances outside the hovered row.
                dirty_rows.fill(true);
            }

            // Search overlay changes - only mark matching lines dirty
            if search_changed {
                // Mark all previously matched lines as dirty (to clear old highlights)
                for &old_line in &self.last_search_match_lines {
                    if old_line < dirty_rows.len() {
                        dirty_rows[old_line] = true;
                    }
                }

                // Mark all currently matched lines as dirty
                if let Some(search_map) = &search_map {
                    for (dirty, matches) in dirty_rows.iter_mut().zip(search_map) {
                        *dirty |= !matches.is_empty();
                    }
                }
            }

            mark_link_hint_changes(dirty_rows, &self.last_link_hints, hints);

            // Default-background cells are transparent over the pre-grid card
            // painter, but their RGB still drives glyph edge correction in the
            // shader. Refresh visible rows when that backdrop changes (block
            // selection/live/outcome), without rebuilding offscreen history.
            if self.last_rendered_block_backdrop_hash != block_backdrop_hash {
                dirty_rows.fill(true);
            }
        }

        let any_dirty = dirty_rows.iter().any(|&d| d);
        let ligatures = self.font_ligatures;
        let mut font_generation_after = font_generation_before;
        if any_dirty {
            let mut renderer = render_state.renderer.write();
            let gpu_res = match renderer
                .callback_resources
                .get_mut::<gpu::callback::GpuResources>()
            {
                Some(r) => r,
                None => return false,
            };
            let (ascent, descent, advance) = gpu_res.atlas.font_metrics();
            let (aw, ah) = gpu_res.atlas.atlas_dimensions();
            self.cached_atlas_w = aw as f32;
            self.cached_atlas_h = ah as f32;
            let font_cell_width = advance;
            let font_cell_height = ascent - descent;
            // Round adjustments to integer pixels to prevent blur from linear filtering
            let glyph_offset_x_adjust = ((target_cell_width - font_cell_width) * 0.5)
                .max(0.0)
                .round();
            let glyph_offset_y_adjust = ((target_cell_height - font_cell_height) * 0.5)
                .max(0.0)
                .round();

            let search_map = if has_search {
                search_map
                    .get_or_insert_with(|| {
                        viewport_search_map(terminal, viewport, &search_candidates, rows)
                    })
                    .as_slice()
            } else {
                &[]
            };

            self.instance_rows.update(dirty_rows, |instances, row_idx| {
                Self::build_row_instances(
                    instances,
                    gpu_res,
                    grid,
                    terminal,
                    viewport,
                    search_state,
                    hints.get(row_idx),
                    search_map,
                    &self.theme,
                    default_bg,
                    block_row_backdrops,
                    glyph_offset_x_adjust,
                    glyph_offset_y_adjust,
                    ligatures,
                    row_idx,
                    cols,
                );
            });
            font_generation_after = gpu_res.font_content_generation();
        }

        // Rasterizing a missing glyph can grow or compact the atlas. Earlier
        // rows in this same batch then contain UVs for the previous layout.
        // Paint the CPU fallback for this frame and rebuild every GPU instance
        // next frame against one stable generation.
        if font_generation_after != font_generation_before {
            self.invalidate_font_cache();
            ui.ctx().request_repaint();
            return false;
        }

        let partial_from_revision =
            (any_dirty && !need_full_rebuild).then_some(self.instance_revision);
        if need_full_rebuild || any_dirty {
            self.instance_revision = self.instance_revision.wrapping_add(1);
        }

        // Update tracking state
        self.last_rendered_terminal_ptr = terminal_ptr;
        self.last_rendered_grid_version = current_grid_version;
        self.last_rendered_projection_layout_key = Some(current_projection_layout_key);
        self.last_rendered_selection = current_selection;
        self.last_rendered_selection_revision = current_selection_revision;
        self.last_rendered_search_hash = search_hash;
        self.last_rendered_block_backdrop_hash = block_backdrop_hash;
        if let Some(search_map) = search_map {
            // Keep projected rows current after scrolling so close and query
            // changes invalidate the highlights on the visible surface.
            self.last_search_match_lines.clear();
            self.last_search_match_lines.extend(
                search_map
                    .iter()
                    .enumerate()
                    .filter_map(|(row, matches)| (!matches.is_empty()).then_some(row)),
            );
        } else if !has_search {
            self.last_search_match_lines.clear();
        }
        if self.last_link_hints != hints {
            hints.clone_into(&mut self.last_link_hints);
        }
        self.last_rendered_cols = cols;
        self.last_rendered_rows = rows;
        self.last_rendered_font_generation = font_generation_after;

        let (atlas_w, atlas_h) = (self.cached_atlas_w, self.cached_atlas_h);

        let instance_count = self.instance_rows.instances.len() as u32;
        let frame_nr = ui.ctx().cumulative_frame_nr();
        // Mirror egui-wgpu's viewport rounding: it rounds each rect edge to the
        // physical-pixel grid before calling set_viewport. Deriving the px→NDC
        // scale from the *unrounded* size would rescale the whole grid by a
        // sub-pixel factor, drifting glyphs off the pixel grid toward the
        // right/bottom edges and defeating the shader's crispness snap.
        let vp_width_px = (content_rect.max.x * ppp).round() - (content_rect.min.x * ppp).round();
        let vp_height_px = (content_rect.max.y * ppp).round() - (content_rect.min.y * ppp).round();
        let background_uniforms = gpu::instance::GridUniforms {
            viewport_width: vp_width_px.max(1.0),
            viewport_height: vp_height_px.max(1.0),
            cell_width: target_cell_width,
            cell_height: target_cell_height,
            atlas_width: atlas_w,
            atlas_height: atlas_h,
            render_phase: 0.0,
            scroll_pixel_offset: self.scroll_pixel_offset * ppp,
            fixed_start_row: self.canvas_geometry.composer_start.map_or(-1.0, |row| {
                let top = self.shared_composer_rect(content_rect, row..row + 1).top();
                (top - content_rect.top()
                    + if self.canvas_geometry.margin {
                        self.line_height
                    } else {
                        0.0
                    })
                    / self.line_height
            }),
            fixed_pixel_offset: if self.canvas_geometry.margin {
                target_cell_height
            } else {
                0.0
            },
            viewport_origin: [
                (content_rect.min.x * ppp).round(),
                (content_rect.min.y * ppp).round(),
            ],
        };

        let foreground_uniforms = gpu::instance::GridUniforms {
            render_phase: 1.0,
            ..background_uniforms
        };

        let background_callback = gpu::callback::GridBackgroundCallback {
            surface_id: self.gpu_surface_id,
            frame_nr,
            instances: self.instance_rows.instances.clone(),
            uniforms: background_uniforms,
            instance_count,
            row_offsets: self.instance_rows.offsets.clone(),
            row_counts: self.instance_rows.counts.clone(),
            dirty_rows: self.dirty_rows.clone(),
            instance_revision: self.instance_revision,
            partial_from_revision,
            expected_font_generation: font_generation_after,
        };

        let foreground_callback = gpu::callback::GridForegroundCallback {
            surface_id: self.gpu_surface_id,
            frame_nr,
            uniforms: foreground_uniforms,
            instance_count,
            expected_font_generation: font_generation_after,
        };

        ui.painter().add(egui_wgpu::Callback::new_paint_callback(
            content_rect,
            background_callback,
        ));
        let painter = ui.painter().clone();
        self.paint_kitty_image_layer(
            ui.ctx(),
            &painter,
            terminal,
            viewport,
            content_rect,
            char_width,
            line_height,
            KittyImageLayer::BelowText,
        );
        ui.painter().add(egui_wgpu::Callback::new_paint_callback(
            content_rect,
            foreground_callback,
        ));
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn build_row_instances(
        instances: &mut Vec<gpu::instance::CellInstance>,
        gpu_res: &mut gpu::callback::GpuResources,
        grid: &[Vec<crate::terminal::TerminalCell>],
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        search_state: &crate::search::SearchState,
        hint: Option<&std::ops::Range<usize>>,
        search_map: &[Vec<ViewportSearchMatch>],
        theme: &crate::theme::Theme,
        default_bg: Color32,
        block_row_backdrops: &[Option<Color32>],
        glyph_offset_x_adjust: f32,
        glyph_offset_y_adjust: f32,
        ligatures: bool,
        row_idx: usize,
        cols: usize,
    ) {
        let sel_cols = terminal.row_selection_cols_projected(viewport, row_idx);
        let row_default_bg = block_row_backdrops
            .get(row_idx)
            .copied()
            .flatten()
            .unwrap_or(default_bg);

        // Ligature pass: shape contiguous printable-ASCII runs of the same weight.
        // Only override glyphs when shaping actually merges cells (a ligature
        // formed); plain text keeps the per-cell path untouched. Background fills,
        // underlines and selection remain strictly per-cell.
        let lig_map: Vec<Option<LigOverride>> = if ligatures && gpu_res.atlas.supports_shaping() {
            let mut map: Vec<Option<LigOverride>> = vec![None; cols];
            let row = &grid[row_idx];
            let is_run_char = |cell: &crate::terminal::TerminalCell| {
                let cp = cell.character as u32;
                (0x21..=0x7e).contains(&cp)
                    && !cell.flags.wide()
                    && !cell.flags.wide_continuation()
                    && !cell.flags.concealed()
            };
            let mut col = 0usize;
            while col < cols {
                if !is_run_char(&row[col]) {
                    col += 1;
                    continue;
                }
                let bold = row[col].flags.bold();
                let run_start = col;
                // Pre-size to the remaining row width: the run is pure ASCII so
                // (cols - col) bytes is a tight upper bound — single allocation.
                let mut run = String::with_capacity(cols - col);
                let mut c = col;
                while c < cols && is_run_char(&row[c]) && row[c].flags.bold() == bold {
                    run.push(row[c].character);
                    c += 1;
                }
                let run_len = c - run_start;
                if run_len >= 2 {
                    // Subpixel horizontal positioning is handled by the fractional cell
                    // origin + linear sampling in the shader, so a single bin suffices.
                    let shaped = gpu_res.atlas.shape_run(&run, bold, 0);
                    // A merge happened only if fewer glyphs than input columns.
                    if shaped.len() < run_len {
                        for slot in map.iter_mut().take(c).skip(run_start) {
                            *slot = Some(LigOverride::Covered);
                        }
                        for g in shaped.iter() {
                            // Run is pure ASCII, so cluster byte offset == column offset.
                            let gcol = run_start + g.cluster as usize;
                            if gcol < cols {
                                map[gcol] = Some(LigOverride::Glyph { region: g.region });
                            }
                        }
                    }
                }
                col = c;
            }
            map
        } else {
            Vec::new()
        };

        let mut highlights = RowHighlights::new(
            search_map
                .get(row_idx)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            search_state.current_match(),
        );

        for (col_idx, cell) in grid[row_idx].iter().enumerate().take(cols) {
            if cell.flags.wide_continuation() {
                continue;
            }

            let is_selected = sel_cols
                .map(|(start, end)| col_idx >= start && col_idx <= end)
                .unwrap_or(false);
            let is_inverse = cell.flags.inverse();

            let bold = cell.flags.bold();
            let dim = cell.flags.dim();

            let mut bg_color = if is_selected {
                theme.selection_color()
            } else if is_inverse {
                color::resolve_fg_with_palette(
                    cell.foreground,
                    theme,
                    Some(terminal.colors.palette_overrides()),
                    terminal.colors.foreground_override(),
                    bold,
                    dim,
                )
            } else {
                color::resolve_bg_with_palette(
                    cell.background,
                    theme,
                    Some(terminal.colors.palette_overrides()),
                    terminal.colors.background_override(),
                )
            };

            let highlight = highlights.at(col_idx).filter(|_| !is_selected);
            if let Some(color) = highlight {
                bg_color = color;
            }

            let is_default_background = !is_selected
                && !is_inverse
                && cell.background == crate::terminal::Color::Default
                && highlight.is_none();
            if is_default_background {
                bg_color = row_default_bg;
            }

            let mut fg_color = if is_selected {
                theme.selection_fg_color()
            } else if is_inverse {
                color::resolve_bg_with_palette(
                    cell.background,
                    theme,
                    Some(terminal.colors.palette_overrides()),
                    terminal.colors.background_override(),
                )
            } else {
                color::resolve_fg_with_palette(
                    cell.foreground,
                    theme,
                    Some(terminal.colors.palette_overrides()),
                    terminal.colors.foreground_override(),
                    bold,
                    dim,
                )
            };

            let hinted = hint.is_some_and(|span| span.contains(&col_idx));
            if hinted {
                fg_color = hovered_link_color();
            }
            if highlight.is_some() {
                fg_color = FIND_INK;
            }
            let concealed = cell.flags.concealed();
            let is_wide = cell.flags.wide();

            let mut flags: u32 = 0;
            let has_glyph = !concealed && cell.character != ' ' && cell.character != '\0';
            if has_glyph {
                flags |= gpu::instance::CellInstance::FLAG_HAS_GLYPH;
            }
            if is_wide {
                flags |= gpu::instance::CellInstance::FLAG_WIDE;
            }
            // Encode underline style in bits 2-4
            let underline_style = if concealed {
                crate::terminal::UnderlineStyle::None
            } else if hinted && cell.flags.underline() == crate::terminal::UnderlineStyle::None {
                crate::terminal::UnderlineStyle::Single
            } else {
                cell.flags.underline()
            };
            match underline_style {
                crate::terminal::UnderlineStyle::None => {}
                crate::terminal::UnderlineStyle::Single => {
                    flags |= gpu::instance::CellInstance::UNDERLINE_SINGLE
                }
                crate::terminal::UnderlineStyle::Double => {
                    flags |= gpu::instance::CellInstance::UNDERLINE_DOUBLE
                }
                crate::terminal::UnderlineStyle::Curly => {
                    flags |= gpu::instance::CellInstance::UNDERLINE_CURLY
                }
                crate::terminal::UnderlineStyle::Dotted => {
                    flags |= gpu::instance::CellInstance::UNDERLINE_DOTTED
                }
                crate::terminal::UnderlineStyle::Dashed => {
                    flags |= gpu::instance::CellInstance::UNDERLINE_DASHED
                }
            }
            if !concealed && cell.flags.strikethrough() {
                flags |= gpu::instance::CellInstance::FLAG_STRIKETHROUGH;
            }
            if !concealed && cell.flags.overline() {
                flags |= gpu::instance::CellInstance::FLAG_OVERLINE;
            }

            let lig = lig_map.get(col_idx).and_then(|o| o.as_ref());
            let (u0, v0, u1, v1, glyph_offset_x, glyph_offset_y) = match lig {
                Some(LigOverride::Covered) => {
                    // Consumed by a ligature anchored earlier: no foreground glyph.
                    flags &= !gpu::instance::CellInstance::FLAG_HAS_GLYPH;
                    (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
                }
                Some(LigOverride::Glyph { region }) => {
                    if region.width_px > 0.0 && region.height_px > 0.0 {
                        (
                            region.u0,
                            region.v0,
                            region.u1,
                            region.v1,
                            (region.bearing_x + glyph_offset_x_adjust).round(),
                            (region.bearing_y + glyph_offset_y_adjust).round(),
                        )
                    } else {
                        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
                    }
                }
                None if has_glyph => {
                    let region = gpu_res.atlas.get_or_rasterize(cell.character, bold, 0);
                    if !cell.character.is_ascii()
                        && gpu_res.atlas.has_intrinsic_color(cell.character, bold, 0)
                    {
                        flags |= gpu::instance::CellInstance::FLAG_COLOR_GLYPH;
                    }
                    if region.width_px > 0.0 && region.height_px > 0.0 {
                        (
                            region.u0,
                            region.v0,
                            region.u1,
                            region.v1,
                            (region.bearing_x + glyph_offset_x_adjust).round(),
                            (region.bearing_y + glyph_offset_y_adjust).round(),
                        )
                    } else {
                        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
                    }
                }
                None => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0),
            };

            if !gpu::instance::CellInstance::paints(flags, is_default_background) {
                continue;
            }

            let [fg_r, fg_g, fg_b, fg_a] = fg_color.to_srgba_unmultiplied();
            let [bg_r, bg_g, bg_b, _bg_a] = bg_color.to_srgba_unmultiplied();
            // The terminal base color was already painted once behind the
            // grid (with configured opacity). Default cells stay transparent
            // so negative-z Kitty images remain visible and opacity is not
            // composited twice. Explicit/inverse/selection/search backgrounds
            // intentionally cover the image layer.
            let bg_a = if is_default_background { 0 } else { 255 };

            instances.push(gpu::instance::CellInstance {
                col: col_idx as u32,
                row: row_idx as u32,
                glyph_u0: u0,
                glyph_v0: v0,
                glyph_u1: u1,
                glyph_v1: v1,
                fg_color: [fg_r, fg_g, fg_b, fg_a],
                bg_color: [bg_r, bg_g, bg_b, bg_a],
                flags,
                glyph_offset_x,
                glyph_offset_y,
                _pad: 0,
            });
        }
    }

    /// CPU fallback: render grid using egui painter API (the original path).
    // The CPU fallback intentionally mirrors the GPU renderer's frame inputs.
    #[allow(clippy::too_many_arguments)]
    fn render_grid_cpu(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        terminal: &TerminalState,
        viewport: &ProjectedViewport,
        search_state: &crate::search::SearchState,
        hints: &[std::ops::Range<usize>],
        grid: &[Vec<crate::terminal::TerminalCell>],
        rows: usize,
        cols: usize,
        content_rect: egui::Rect,
        char_width: f32,
        line_height: f32,
        native_buffer: Option<&jterm_core::vim9::Vim9RenderFrame>,
    ) {
        // Gate on is_open. `SearchState::close` deliberately keeps `matches`
        // and `query` (so reopening restores the last search), so deriving this
        // from them alone meant that after one search, every later frame for
        // the rest of the session paid the whole overlay cost — an O(all
        // matches) projection walk and a hash of the entire match list — to
        // paint highlights the user had closed. And because closing changed
        // neither field, the dirty hash was unchanged, so the stale highlights
        // never cleared either.
        let search_candidates = if search_state.is_open && !search_state.query.is_empty() {
            viewport_search_candidates(terminal, viewport, &search_state.matches, rows)
        } else {
            SmallVec::new()
        };
        let has_search = !search_candidates.is_empty();
        let search_map = if has_search {
            viewport_search_map(terminal, viewport, &search_candidates, rows)
        } else {
            Vec::new()
        };
        let active_match = search_state.current_match();
        let row_highlights = |row: usize| {
            RowHighlights::new(
                search_map.get(row).map(Vec::as_slice).unwrap_or_default(),
                active_match,
            )
        };

        let visible_columns =
            cpu_visible_columns(painter.clip_rect(), content_rect.left(), char_width, cols);
        for (row_idx, row) in grid.iter().enumerate().take(rows) {
            let mut highlights = row_highlights(row_idx);
            let painter = self.canvas_row_painter(painter, content_rect, row_idx);
            let row_offset = self.canvas_geometry.row_offset(row_idx, line_height);
            let (row_y, row_height) = snapped_span(content_rect.top(), row_idx, line_height);
            if !cpu_row_visible(
                painter.clip_rect(),
                row_y - row_offset,
                row_height,
                line_height,
            ) {
                continue;
            }

            let sel_cols = terminal.row_selection_cols_projected(viewport, row_idx);

            for (col_idx, cell) in row
                .iter()
                .enumerate()
                .take(visible_columns.end)
                .skip(visible_columns.start)
            {
                if native_buffer
                    .is_some_and(|frame| crate::vim9_buffer::covers(frame, row_idx, col_idx))
                {
                    continue;
                }
                if cell.flags.wide_continuation() {
                    continue;
                }

                let is_selected = sel_cols
                    .map(|(start, end)| col_idx >= start && col_idx <= end)
                    .unwrap_or(false);
                let is_inverse = cell.flags.inverse();
                let bold = cell.flags.bold();
                let dim = cell.flags.dim();

                if !is_selected
                    && !is_inverse
                    && cell.background == crate::terminal::Color::Default
                    && !has_search
                {
                    continue;
                }

                let mut bg_color = if is_selected {
                    self.theme.selection_color()
                } else if is_inverse {
                    color::resolve_fg_with_palette(
                        cell.foreground,
                        &self.theme,
                        Some(terminal.colors.palette_overrides()),
                        terminal.colors.foreground_override(),
                        bold,
                        dim,
                    )
                } else {
                    color::resolve_bg_with_palette(
                        cell.background,
                        &self.theme,
                        Some(terminal.colors.palette_overrides()),
                        terminal.colors.background_override(),
                    )
                };

                if let Some(color) = highlights.at(col_idx).filter(|_| !is_selected) {
                    bg_color = color;
                } else if !is_selected
                    && !is_inverse
                    && cell.background == crate::terminal::Color::Default
                {
                    continue;
                }

                let (x, snapped_width) = snapped_span(content_rect.left(), col_idx, char_width);
                let y = row_y - row_offset;
                let cell_w = if cell.flags.wide() {
                    let (_, next_width) =
                        snapped_span(content_rect.left(), col_idx + 1, char_width);
                    snapped_width + next_width
                } else {
                    snapped_width
                };
                let cell_rect =
                    egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(cell_w, row_height));
                painter.rect_filled(cell_rect, egui::CornerRadius::ZERO, bg_color);
            }
        }

        self.paint_kitty_image_layer(
            ui.ctx(),
            painter,
            terminal,
            viewport,
            content_rect,
            char_width,
            line_height,
            KittyImageLayer::BelowText,
        );

        // Phase 2: Render characters
        let mut galleys = cell_galleys::CellGalleys::new(ui.painter(), self.font_size);
        let scalar_only = !terminal.native_grapheme_model_enabled() || viewport.scalar_only_frame();
        for (row_idx, row) in grid.iter().enumerate().take(rows) {
            let hint = hints.get(row_idx);
            let mut highlights = row_highlights(row_idx);
            let painter = self.canvas_row_painter(painter, content_rect, row_idx);
            let row_offset = self.canvas_geometry.row_offset(row_idx, line_height);
            let (row_y, row_height) = snapped_span(content_rect.top(), row_idx, line_height);
            if !cpu_row_visible(
                painter.clip_rect(),
                row_y - row_offset,
                row_height,
                line_height,
            ) {
                continue;
            }

            let end = cpu_text_end(row, &visible_columns, scalar_only, hint);
            if end <= visible_columns.start {
                continue;
            }
            let sel_cols = terminal.row_selection_cols_projected(viewport, row_idx);
            let Ok(mut cluster_at) =
                terminal.native_grapheme_paint_row(viewport, row_idx, visible_columns.start)
            else {
                continue;
            };
            let snapped_height = row_height;
            let y = row_y - row_offset;

            let mut col_idx = visible_columns.start;
            while col_idx < end {
                if native_buffer
                    .is_some_and(|frame| crate::vim9_buffer::covers(frame, row_idx, col_idx))
                {
                    col_idx += 1;
                    continue;
                }
                let cell = &row[col_idx];
                if cell.flags.wide_continuation() || cell.flags.concealed() {
                    col_idx += 1;
                    continue;
                }
                let rich_text = cluster_at(col_idx);
                let hinted = hint.is_some_and(|span| span.contains(&col_idx));
                if cell.character == ' '
                    && !hinted
                    && cell.flags.underline() == crate::terminal::UnderlineStyle::None
                    && !cell.flags.overline()
                    && rich_text.is_none()
                {
                    col_idx += 1;
                    continue;
                }

                let is_selected = sel_cols
                    .map(|(start, end)| col_idx >= start && col_idx <= end)
                    .unwrap_or(false);
                let bold = cell.flags.bold();
                let dim = cell.flags.dim();
                let mut fg_color = if is_selected {
                    self.theme.selection_fg_color()
                } else if cell.flags.inverse() {
                    color::resolve_bg_with_palette(
                        cell.background,
                        &self.theme,
                        Some(terminal.colors.palette_overrides()),
                        terminal.colors.background_override(),
                    )
                } else {
                    color::resolve_fg_with_palette(
                        cell.foreground,
                        &self.theme,
                        Some(terminal.colors.palette_overrides()),
                        terminal.colors.foreground_override(),
                        bold,
                        dim,
                    )
                };

                if hinted {
                    fg_color = hovered_link_color();
                }
                if !is_selected && highlights.at(col_idx).is_some() {
                    fg_color = FIND_INK;
                }
                let underline = match cell.flags.underline() {
                    crate::terminal::UnderlineStyle::None if hinted => {
                        crate::terminal::UnderlineStyle::Single
                    }
                    style => style,
                };
                let has_strikethrough = cell.flags.strikethrough();
                let is_wide = cell.flags.wide();

                let (cx, cw) = snapped_span(content_rect.left(), col_idx, char_width);
                let cell_w = if is_wide {
                    cw + snapped_span(content_rect.left(), col_idx + 1, char_width).1
                } else {
                    cw
                };
                if cell.character != ' ' || rich_text.is_some() {
                    #[allow(unused_mut)]
                    let mut complex_painted = false;
                    #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
                    {
                        let emoji = jterm_engine::native_graphemes::prefers_emoji_font(
                            cell.character,
                            rich_text,
                            is_wide,
                        );
                        let mut scalar = [0; 4];
                        let text = match rich_text {
                            None if emoji => Some(&*cell.character.encode_utf8(&mut scalar)),
                            other => other,
                        };
                        if let Some(text) = text {
                            complex_painted = self.native_rich_cache.paint(
                                ui.ctx(),
                                &painter,
                                text,
                                if emoji {
                                    "Noto Color Emoji"
                                } else {
                                    &self.native_rich_family
                                },
                                self.font_size,
                                bold,
                                cell.flags.italic(),
                                fg_color,
                                egui::Rect::from_min_size(
                                    egui::pos2(cx, y),
                                    egui::vec2(cell_w, snapped_height),
                                ),
                            );
                        }
                    }
                    if !complex_painted {
                        let galley = galleys.layout(cell.character, rich_text, bold, fg_color);
                        let text_y = y + (snapped_height - galley.size().y) / 2.0;
                        let glyph_x = cx + (cell_w - galley.size().x) / 2.0;
                        if rich_text.is_some() {
                            painter
                                .with_clip_rect(painter.clip_rect().intersect(
                                    egui::Rect::from_min_size(
                                        egui::pos2(cx, y),
                                        egui::vec2(cell_w, snapped_height),
                                    ),
                                ))
                                .galley(egui::pos2(glyph_x, text_y), galley, fg_color);
                        } else {
                            painter.galley(egui::pos2(glyph_x, text_y), galley, fg_color);
                        }
                    }
                }

                col_idx += if is_wide { 2 } else { 1 };

                let draw_line = |line_y| {
                    painter.line_segment(
                        [egui::pos2(cx, line_y), egui::pos2(cx + cell_w, line_y)],
                        egui::Stroke::new(1.0, fg_color),
                    );
                };
                crate::underline::segments(underline, cell_w, is_wide, |offset, dy, width| {
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(cx + offset, y + snapped_height - 2.0 + dy),
                            egui::vec2(width, 1.0),
                        ),
                        0.0,
                        fg_color,
                    );
                });
                if has_strikethrough {
                    draw_line(y + line_height / 2.0);
                }
                if cell.flags.overline() {
                    draw_line(y + 1.0);
                }
            }
        }
    }

    // Protocol modes are passed explicitly so keyboard encoding remains stateless and testable.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_keyboard_input(
        &self,
        _ctx: &egui::Context,
        input: &mut Vec<u8>,
        consumed_keys: &std::collections::HashSet<&str>,
        suppress_text_events: bool,
        keyboard_enhancement_flags: u16,
        report_all_keys_mode: bool,
        xterm_modify_other_keys: u16,
        xterm_format_other_keys: u16,
        application_cursor_keys: bool,
        backarrow_mode: bool,
        alt_screen: bool,
        meta_sends_escape: bool,
        alt_held: bool,
        events: &[egui::Event],
    ) {
        self.handle_keyboard_input_with_native_keys(
            &[],
            input,
            consumed_keys,
            suppress_text_events,
            keyboard_enhancement_flags,
            report_all_keys_mode,
            xterm_modify_other_keys,
            xterm_format_other_keys,
            application_cursor_keys,
            backarrow_mode,
            alt_screen,
            meta_sends_escape,
            alt_held,
            events,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_keyboard_input_with_native_keys(
        &self,
        native_keys: &[RoutedKeyPress],
        input: &mut Vec<u8>,
        consumed_keys: &std::collections::HashSet<&str>,
        suppress_text_events: bool,
        keyboard_enhancement_flags: u16,
        report_all_keys_mode: bool,
        xterm_modify_other_keys: u16,
        xterm_format_other_keys: u16,
        application_cursor_keys: bool,
        backarrow_mode: bool,
        alt_screen: bool,
        meta_sends_escape: bool,
        alt_held: bool,
        events: &[egui::Event],
    ) {
        let mut held = HeldKittyKeys::default();
        self.encode_native_keyboard_input(
            native_keys,
            &mut held,
            input,
            consumed_keys,
            suppress_text_events,
            keyboard_enhancement_flags,
            report_all_keys_mode,
            xterm_modify_other_keys,
            xterm_format_other_keys,
            application_cursor_keys,
            backarrow_mode,
            alt_screen,
            meta_sends_escape,
            alt_held,
            |_, _, _| false,
            events,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_native_keyboard_input(
        &self,
        native_keys: &[RoutedKeyPress],
        held: &mut HeldKittyKeys,
        input: &mut Vec<u8>,
        consumed_keys: &std::collections::HashSet<&str>,
        suppress_text_events: bool,
        keyboard_enhancement_flags: u16,
        report_all_keys_mode: bool,
        xterm_modify_other_keys: u16,
        xterm_format_other_keys: u16,
        application_cursor_keys: bool,
        backarrow_mode: bool,
        alt_screen: bool,
        meta_sends_escape: bool,
        alt_held: bool,
        mut deferred_paste: impl FnMut(usize, usize, &HeldKittyKeys) -> bool,
        events: &[egui::Event],
    ) {
        let report_all_keys =
            report_all_keys_mode || (keyboard_enhancement_flags & KITTY_REPORT_ALL_KEYS) != 0;
        let effective_keyboard_flags = if report_all_keys_mode {
            keyboard_enhancement_flags | KITTY_REPORT_ALL_KEYS
        } else {
            keyboard_enhancement_flags
        };
        let native_keys = if suppress_text_events {
            &[]
        } else {
            native_keys
        };
        let kitty_active = effective_keyboard_flags
            & (KITTY_REPORT_ALL_KEYS
                | KITTY_REPORT_EVENT_TYPES
                | KITTY_REPORT_ALTERNATE_KEYS
                | u16::from(KITTY_DISAMBIGUATE))
            != 0;

        let mut encoded_text_index = None;
        let mut native_keys = native_keys
            .iter()
            .filter(|press| match press.encoding {
                NativeKeyEncoding::Kitty(_) | NativeKeyEncoding::Lifecycle(_) => kitty_active,
                NativeKeyEncoding::TextRelease(..) => {
                    effective_keyboard_flags & KITTY_REPORT_EVENT_TYPES != 0
                }
                NativeKeyEncoding::SuppressText => report_all_keys,
                _ => effective_keyboard_flags == 0,
            })
            .peekable();
        for (event_index, event) in events.iter().enumerate() {
            while let Some(press) =
                native_keys.next_if(|press| press.before_event && press.event == event_index)
            {
                press.append(input, held, effective_keyboard_flags, events);
            }
            let native_press = if native_keys
                .peek()
                .is_some_and(|press| press.event == event_index)
            {
                native_keys.next()
            } else {
                None
            };
            match event {
                egui::Event::Text(text) => {
                    if suppress_text_events || encoded_text_index == Some(event_index) {
                        continue;
                    }
                    if native_press.is_some_and(|press| {
                        press.append(input, held, effective_keyboard_flags, events)
                    }) {
                        continue;
                    }
                    if let Some(filtered) = pty_text_payload(text) {
                        if report_all_keys {
                            if let Some(report) = encode_kitty_text_press(
                                None,
                                Default::default(),
                                KeyboardLocks::default(),
                                effective_keyboard_flags,
                                Some(&filtered),
                            ) {
                                input.extend_from_slice(&report);
                            }
                        } else {
                            // Alt can be released before this batch is encoded.
                            // Paired text keeps its own key's modifiers.
                            let text_alt_held = event_index
                                .checked_sub(1)
                                .and_then(|key_index| match events.get(key_index)? {
                                    egui::Event::Key {
                                        key,
                                        pressed: true,
                                        modifiers,
                                        ..
                                    } if matches!(
                                        normalized_key(*key),
                                        jterm_engine::input::Key::Character(_)
                                    ) && paired_printable_key_text(events, key_index)
                                        .is_some_and(|(text_index, _)| {
                                            text_index == event_index
                                        }) =>
                                    {
                                        Some(modifiers.alt)
                                    }
                                    _ => None,
                                })
                                .unwrap_or(alt_held);
                            if meta_sends_escape && text_alt_held {
                                input.push(0x1b);
                            }
                            input.extend_from_slice(filtered.as_bytes());
                        }
                    }
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) if !text.is_empty() => {
                    if let Some(filtered) = pty_text_payload(text) {
                        input.extend(filtered.as_bytes());
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if deferred_paste(event_index, input.len(), held) {
                        // Only suppress paired text from this physical press.
                        // A later IME or text event is independent of Ctrl+V.
                        encoded_text_index = native_press.and_then(|press| press.text);
                        continue;
                    }
                    if viewport_owns_page_key(*key, *modifiers, alt_screen)
                        || (native_press.is_none() && is_modifier_only_key(*key))
                    {
                        continue;
                    }
                    let consumed_name = consumed_key_name(*key, *modifiers);
                    if !consumed_name.is_empty() && consumed_keys.contains(consumed_name.as_str()) {
                        if let Some(press) = native_press.filter(|press| {
                            matches!(
                                press.encoding,
                                NativeKeyEncoding::Kitty(_) | NativeKeyEncoding::Lifecycle(_)
                            )
                        }) {
                            encoded_text_index = press.text;
                        }
                        continue;
                    }
                    if let Some(press) = native_press {
                        if press.append(input, held, effective_keyboard_flags, events) {
                            encoded_text_index = press.text;
                            continue;
                        }
                    }
                    if is_modifier_only_key(*key) {
                        continue;
                    }

                    if kitty_active {
                        if let Some(report) =
                            kitty_named_key_press(*key, *modifiers, effective_keyboard_flags)
                        {
                            input.extend_from_slice(&report);
                            continue;
                        }
                    }

                    if suppress_text_events
                        && report_all_keys
                        && !modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.command
                        && matches!(normalized_key(*key), jterm_engine::input::Key::Character(_))
                    {
                        continue;
                    }
                    if let Some(encoded) =
                        kitty_encode_key_event(*key, *modifiers, effective_keyboard_flags)
                    {
                        input.extend(encoded.as_bytes());
                        encoded_text_index = if matches!(
                            normalized_key(*key),
                            jterm_engine::input::Key::Character(_)
                        ) {
                            paired_printable_key_text(events, event_index).map(|(index, _)| index)
                        } else {
                            None
                        };
                        continue;
                    }

                    // Vim enables modifyOtherKeys. A shifted digit/punctuation
                    // can arrive as Key(Num5, Shift) followed by Text("%").
                    // Encode the actual character once, retaining the requested
                    // xterm modifier format. Ctrl/Alt and Kitty handling above
                    // keep their existing protocol paths; a key without Text
                    // still uses its normal keycode fallback.
                    let shifted_text = (!report_all_keys
                        && !suppress_text_events
                        && modifiers.shift
                        && !modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.command
                        && !modifiers.mac_cmd)
                        .then(|| paired_printable_key_text(events, event_index))
                        .flatten();
                    if let Some(encoded) = xterm_encode_modify_other_keys(
                        *key,
                        *modifiers,
                        xterm_modify_other_keys,
                        xterm_format_other_keys,
                        report_all_keys_mode,
                        shifted_text.map(|(_, character)| character),
                    ) {
                        input.extend(encoded.as_bytes());
                        encoded_text_index = shifted_text.map(|(index, _)| index);
                        continue;
                    }

                    // Handle normal key sequences
                    let seq = key_to_terminal_sequence(
                        *key,
                        *modifiers,
                        application_cursor_keys,
                        backarrow_mode,
                    );

                    if let Some(s) = seq {
                        input.extend(s.as_bytes());
                    }

                    // Handle Ctrl combinations (send control characters)
                    if modifiers.ctrl && !modifiers.shift && !modifiers.alt && !report_all_keys {
                        match key {
                            egui::Key::A => input.push(0x01), // Ctrl+A
                            egui::Key::B => input.push(0x02), // Ctrl+B (backward page in vim)
                            egui::Key::C => input.push(0x03), // Ctrl+C (SIGINT)
                            egui::Key::D => input.push(0x04),
                            egui::Key::E => input.push(0x05), // Ctrl+E
                            egui::Key::F => input.push(0x06), // Ctrl+F (forward page in vim)
                            egui::Key::G => input.push(0x07), // Ctrl+G
                            egui::Key::H => input.push(0x08), // Ctrl+H (backspace)
                            egui::Key::I => input.push(0x09), // Ctrl+I (tab)
                            egui::Key::J => input.push(0x0a), // Ctrl+J (linefeed)
                            egui::Key::K => input.push(0x0b), // Ctrl+K
                            egui::Key::L => input.push(0x0c), // Ctrl+L (clear screen)
                            egui::Key::M => input.push(0x0d), // Ctrl+M (return)
                            egui::Key::N => input.push(0x0e), // Ctrl+N
                            egui::Key::O => input.push(0x0f), // Ctrl+O
                            egui::Key::P => input.push(0x10), // Ctrl+P
                            egui::Key::Q => input.push(0x11), // Ctrl+Q
                            egui::Key::R => input.push(0x12), // Ctrl+R
                            egui::Key::S => input.push(0x13), // Ctrl+S
                            egui::Key::T => input.push(0x14), // Ctrl+T
                            egui::Key::U => input.push(0x15), // Ctrl+U (delete line in vim)
                            egui::Key::V => input.push(0x16), // Ctrl+V (visual block in vim)
                            egui::Key::W => input.push(0x17), // Ctrl+W
                            egui::Key::X => input.push(0x18), // Ctrl+X
                            egui::Key::Y => input.push(0x19), // Ctrl+Y
                            egui::Key::Z => input.push(0x1a), // Ctrl+Z (suspend)
                            egui::Key::CloseBracket => input.push(0x1d), // Ctrl+] (detach)
                            _ => {}
                        }
                    }
                }
                egui::Event::Key { pressed: false, .. } => {
                    if let Some(press) = native_press {
                        press.append(input, held, effective_keyboard_flags, events);
                    }
                }
                _ => {}
            }
        }
        for press in native_keys.filter(|press| press.before_event && press.event == events.len()) {
            press.append(input, held, effective_keyboard_flags, events);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_copy_yields_to_links_and_checks_both_edges() {
        use egui::{Event, Modifiers, PointerButton};
        let pos = egui::pos2(14., 18.);
        let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(60., 60.));
        let edge = |pressed, modifiers| Event::PointerButton {
            button: PointerButton::Primary,
            pressed,
            pos,
            modifiers,
        };
        let ctrl = Modifiers::CTRL;
        let none = Modifiers::NONE;
        let click = |events: &[Event], link| image_gesture(&mut None, events, 3, area, |_| link);
        assert_eq!(
            click(&[edge(true, none), edge(false, none)], true),
            Some(ImageAction::Open)
        );
        let copy = [
            edge(true, ctrl),
            edge(false, ctrl),
            Event::ModifiersChanged(none),
        ];
        assert_eq!(click(&copy, false), Some(ImageAction::Copy));
        assert_eq!(click(&copy, true), None);
        assert_eq!(click(&[edge(true, ctrl), edge(false, none)], false), None);
        assert_eq!(
            click(
                &[
                    edge(true, ctrl),
                    Event::PointerMoved(egui::pos2(30., 18.)),
                    edge(false, ctrl)
                ],
                false
            ),
            None
        );
        let mut pending = None;
        assert_eq!(
            image_gesture(&mut pending, &[edge(true, ctrl)], 3, area, |_| false),
            None
        );
        assert_eq!(
            image_gesture(&mut pending, &[edge(false, ctrl)], 4, area, |_| false),
            None
        );
    }

    use super::*;

    #[test]
    fn ctrl_hint_paints_only_one_reference_and_clears_every_old_gpu_row() {
        let part = |line, col_start, col_end, group| crate::link::Link {
            group,
            location: None,
            line,
            col_start,
            col_end,
            link_type: crate::link::LinkType::FilePath,
            text: "/snap/sample/10".into(),
        };
        let links = [
            part(0, 0, 15, None),
            part(1, 11, 20, Some((1, 11))),
            part(2, 0, 6, Some((1, 11))),
        ];
        let plain = link_hint_rows(&links, None, 4);
        assert!(plain.is_empty());
        let wrapped = link_hint_rows(&links, Some(&links[2]), 4);
        assert_eq!(wrapped, [0..0, 11..20, 0..6, 0..0]);
        let single = link_hint_rows(&links, Some(&links[0]), 4);
        let mut dirty = [false; 4];
        mark_link_hint_changes(&mut dirty, &wrapped, &single);
        assert_eq!(dirty, [true, true, true, false]);
        let mut dirty = [false, false, false, true];
        mark_link_hint_changes(&mut dirty, &wrapped, &plain);
        assert_eq!(dirty, [false, true, true, true]);
    }

    #[test]
    fn find_paint_preserves_active_overlaps_gaps_and_skipped_columns() {
        let hit = |col_start, col_end| ViewportSearchMatch {
            source: SearchMatch {
                line_id: 7,
                col_start,
                col_end,
            },
            col_start,
            col_end,
        };
        let hits = [hit(1, 5), hit(2, 4), hit(3, 6), hit(6, 6), hit(8, 10)];
        let mut row = RowHighlights::new(&hits, Some(hits[1].source));
        assert_eq!(row.at(0), None);
        let normal = row.at(1).unwrap();
        let active = row.at(3).unwrap();
        assert_ne!(normal, active);
        assert_ne!(normal, FIND_INK);
        assert_ne!(active, FIND_INK);
        assert_eq!(row.at(4), Some(normal));
        assert_eq!(row.at(5), Some(normal));
        assert_eq!(row.at(6), None);
        assert_eq!(row.at(9), Some(normal));
        assert_eq!(row.at(10), None);
        assert!(row.remaining.is_empty());
    }

    #[test]
    fn find_paint_dense_overlaps_match_the_full_scan() {
        let hits = (0..512)
            .map(|col| ViewportSearchMatch {
                source: SearchMatch {
                    line_id: 1,
                    col_start: col,
                    col_end: col + 12,
                },
                col_start: col,
                col_end: col + 12,
            })
            .collect::<Vec<_>>();
        let active = hits[301].source;
        let mut row = RowHighlights::new(&hits, Some(active));
        for col in 0..530 {
            let covered = |hit: &ViewportSearchMatch| hit.col_start <= col && col < hit.col_end;
            let expected = hits.iter().any(covered).then(|| {
                let [r, g, b] = crate::preview_navigation::match_background(covered(&hits[301]));
                Color32::from_rgb(r, g, b)
            });
            assert_eq!(row.at(col), expected);
            assert_eq!(row.remaining.len(), hits.len().saturating_sub(col + 1));
        }
    }

    #[test]
    fn find_paint_skips_offscreen_matches_without_losing_visible_hits() {
        let mut terminal = TerminalState::new(40, 6);
        terminal.process_input("needle needle\r\n".repeat(512).as_bytes());
        let (matches, error, truncated) =
            crate::search::SearchEngine::search(&terminal, "needle", false, true, &mut None);
        assert_eq!(matches.len(), 1024);
        assert!(!truncated && error.is_none());

        for transformed in [false, true] {
            let mut policy = crate::terminal::ProjectionPolicy::new();
            policy.set_retain_identity_canvas(transformed);
            for offset in [0, 150, terminal.scrollback_len()] {
                terminal.scroll_to_bottom();
                terminal.scroll(offset as isize);
                let viewport = terminal.projected_viewport_with_state(
                    HistoryProjection::identity(),
                    transformed,
                    &policy,
                    &mut crate::terminal::ProjectionViewState::new(),
                );
                assert_eq!(viewport.is_transformed(), transformed);
                let rows = viewport.rows();
                let candidates = viewport_search_candidates(&terminal, &viewport, &matches, rows);
                let candidate_count: usize = candidates.iter().map(|matches| matches.len()).sum();
                assert!((1..=rows * 2).contains(&candidate_count));
                assert_eq!(
                    viewport_search_map(&terminal, &viewport, &candidates, rows),
                    viewport_search_map(&terminal, &viewport, &[&matches], rows),
                );
            }
        }
    }

    #[test]
    fn reference_chrome_popup_scope_survives_later_unfocused_pane() {
        let ctx = egui::Context::default();
        remember_reference_chrome_scope(
            &ctx,
            egui::Id::new("left-terminal"),
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 28.0)),
            true,
        );
        remember_reference_chrome_scope(
            &ctx,
            egui::Id::new("right-terminal"),
            egui::Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(80.0, 28.0)),
            false,
        );
        assert!(
            block_action_has_focus(&ctx),
            "drawing a closed menu in the second pane must not release the first pane's keyboard owner"
        );
        remember_reference_chrome_scope(
            &ctx,
            egui::Id::new("left-terminal"),
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 28.0)),
            false,
        );
        assert!(
            !block_action_has_focus(&ctx),
            "explicitly closing the last active owner releases future native input"
        );
    }

    #[test]
    fn prompt_and_foreground_share_native_budget_but_not_virtual_canvas_rows() {
        let renderer = TerminalRenderer::new(
            12.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        for outer in [
            egui::Rect::from_min_size(egui::pos2(320.0, 103.0), egui::vec2(702.0, 590.0)),
            egui::Rect::from_min_size(egui::pos2(700.0, 130.0), egui::vec2(330.0, 560.0)),
        ] {
            let (native, prompt, footer) = reference_terminal_rects(outer, true, false);
            assert_eq!(prompt, outer);
            assert!(
                footer.is_none(),
                "Prompt owns its single projected composer"
            );
            let size = renderer.grid_dimensions(native.size());
            for foreground in [true, false, true, false] {
                let (next_native, presentation, footer) =
                    reference_terminal_rects(outer, true, foreground);
                assert_eq!(next_native, native);
                assert_eq!(renderer.grid_dimensions(next_native.size()), size);
                assert_eq!(presentation, if foreground { native } else { outer });
                assert_eq!(footer.is_some(), foreground);
            }
            assert!(renderer.grid_dimensions(prompt.size()).1 > size.1);
            assert_eq!(
                reference_terminal_rects(outer, false, false),
                (outer, outer, None)
            );
        }
    }

    #[test]
    fn actual_egui_panel_allocation_keeps_files_and_large_fonts_out_of_native_budget() {
        use crate::glass_shell::{self as shell, BoundedPanel as _};
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1356.0, 850.0));
        for font in [14.0, 32.0, 72.0] {
            for widths in [
                shell::SidebarWidths::default(),
                shell::SidebarWidths {
                    navigation: Some(256.0),
                    inspector: Some(318.0),
                },
            ] {
                let ctx = egui::Context::default();
                ctx.global_style_mut(|style| crate::theme::configure_workspace_text(style, font));
                let layout =
                    shell::Layout::with_sidebar_widths(viewport.width(), viewport.height(), widths)
                        .with_chrome_font_size(font);
                let mut previous_grid = None;
                // The real application changes panel ordering on Context→Files.
                for files in [false, true, false, true] {
                    let mut actual_native = None;
                    let output = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |root| {
                        egui::Panel::top("allocation-top").exact_size(layout.titlebar.height).frame(egui::Frame::NONE)
                            .show_bounded(root, |_| {});
                        egui::Panel::left("allocation-rail").exact_size(shell::token::OUTER_LEFT + layout.rail.width).frame(egui::Frame::NONE)
                            .show_bounded(root, |_| {});
                        let navigation = |root: &mut egui::Ui| {
                            egui::Panel::left("allocation-navigation").exact_size(layout.navigation.unwrap().width).frame(egui::Frame::NONE)
                                .show_bounded(root, |ui| { ui.label("long workspace title ".repeat(40)); });
                        };
                        let inspector = |root: &mut egui::Ui| {
                            egui::Panel::right(if files { "allocation-files" } else { "allocation-context" })
                                .exact_size(layout.inspector.unwrap().width + shell::token::INSPECTOR_GAP + shell::token::OUTER_RIGHT)
                                .frame(egui::Frame::NONE.inner_margin(egui::Margin { left: 16, right: 14, top: 10, bottom: 6 }))
                                .show_bounded(root, |ui| {
                                    // Reproduce the actual failure: intrinsic tab/action
                                    // widths exceed the fixed right panel at UI14/32/72.
                                    ui.horizontal(|ui| {
                                        for _ in 0..if files { 9 } else { 3 } { ui.add_sized([80.0, 32.0], egui::Button::new("Inspect action")); }
                                    });
                                });
                        };
                        if files { navigation(root); inspector(root); } else { inspector(root); navigation(root); }
                        egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(shell::center_panel_margin(&layout)))
                            .show_bounded(root, |ui| {
                                let allocated = ui.available_rect_before_wrap();
                                assert_eq!(allocated.min, egui::pos2(layout.center.x, layout.center.y));
                                assert_eq!(allocated.right(), layout.center.x + layout.center.width);
                                assert_eq!(allocated.bottom(), layout.center.y + layout.center.height);
                                let header = egui::Rect::from_min_size(allocated.min, egui::vec2(allocated.width(), layout.header.height));
                                shell::bounded_ui_at(ui, header, |header_ui| {
                                    header_ui.allocate_exact_size(egui::vec2(header.width() + 400.0, header.height()), egui::Sense::hover());
                                });
                                assert_eq!(ui.available_width(), allocated.width(), "header intrinsic minima cannot widen the following native pane");
                                let terminal_outer = shell::terminal_content_rect(allocated, layout.header.height, layout.inspector.is_some());
                                actual_native = Some(reference_terminal_rects_with_height(terminal_outer, true, true, layout.composer.height).0);
                            });
                    });
                    output.drop_without_applying_deltas();
                    let native = actual_native.unwrap();
                    assert_eq!(
                        native.right(),
                        layout.inspector.unwrap().x
                            - shell::token::INSPECTOR_GAP
                            - shell::token::DOCKED_TERMINAL_INSET_RIGHT
                    );
                    let renderer = TerminalRenderer::new(
                        14.0,
                        8.0,
                        1.0,
                        crate::config::ScrollbarVisibility::Auto,
                        crate::theme::Theme::default(),
                    );
                    let grid = renderer.grid_dimensions(native.size());
                    if let Some(previous) = previous_grid {
                        assert_eq!(
                            grid, previous,
                            "Context→Files must not resize the real native grid"
                        );
                    }
                    previous_grid = Some(grid);
                }
            }
        }
    }

    #[test]
    fn four_presentations_reset_renderer_state_on_each_switch() {
        use crate::config::TerminalMode;
        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        for previous in TerminalMode::PRESENTATIONS {
            for mode in TerminalMode::PRESENTATIONS {
                renderer.select_presentation(previous);
                renderer.select_presentation(mode);
                assert_eq!(renderer.block_mode, mode != TerminalMode::Shell);
                assert_eq!(renderer.continuous_block, mode == TerminalMode::Unified);
                assert_eq!(renderer.chat_command_bubbles, mode == TerminalMode::Chat);
                assert_eq!(renderer.requested_mode.docked(), mode.docked());
            }
        }
    }

    #[test]
    fn compact_workspace_reclaims_native_cells_with_same_panels_and_metrics() {
        use crate::glass_shell as shell;
        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.continuous_block = true;
        for (width, height) in [(1612.0, 976.0), (1280.0, 900.0)] {
            let layout = shell::Layout::for_size(width, height).with_chrome_font_size(14.0);
            assert!(layout.navigation.is_some() && layout.inspector.is_some());
            let outer = egui::Rect::from_min_max(
                egui::pos2(
                    layout.center.x,
                    layout.header.y + layout.header.height + shell::token::TERMINAL_TOP_GAP,
                ),
                egui::pos2(
                    layout.center.x + layout.center.width,
                    layout.center.y + layout.center.height,
                ),
            );
            let native = reference_terminal_rects(outer, true, false).0;
            // The preceding profile's real native rectangle included both
            // duplicated column insets and its 98px footer + 13px footer gap.
            let preceding = egui::Rect::from_min_max(
                egui::pos2(365.0, 171.0),
                egui::pos2(
                    width - 8.0 - 350.0 - 10.0 - 3.0 - 17.0,
                    height - 46.0 - 98.0 - 13.0,
                ),
            );
            for padding in [8.0, 16.0] {
                renderer.padding = padding;
                let before = renderer.grid_dimensions(preceding.size());
                let after = renderer.grid_dimensions(native.size());
                assert!(after.0 >= before.0 + 18, "columns: {before:?} -> {after:?}");
                assert!(after.1 >= before.1 + 10, "rows: {before:?} -> {after:?}");
                assert_eq!(renderer.font_size, 14.0);
                assert_eq!(renderer.padding, padding);
                let content = renderer.layout_rects(native).0;
                assert_eq!(content.left(), native.left() + padding);
                assert_eq!(content.top(), native.top() + padding);
            }
        }
    }

    #[test]
    fn adaptive_chrome_uses_one_native_budget_and_keeps_controls_below_input() {
        use crate::glass_shell as shell;
        for font in [14.0, 18.0, 24.0, 32.0, 40.0, 72.0] {
            let layout = shell::Layout::for_size(1280.0, 700.0).with_chrome_font_size(font);
            let outer = egui::Rect::from_min_max(
                egui::pos2(
                    layout.center.x,
                    layout.header.y + layout.header.height + shell::token::TERMINAL_TOP_GAP,
                ),
                egui::pos2(
                    layout.center.x + layout.center.width,
                    layout.center.y + layout.center.height,
                ),
            );
            let tools = layout.composer.height;
            let native = reference_terminal_rects_with_height(outer, true, false, tools).0;
            let foreground = reference_terminal_rects_with_height(outer, true, true, tools);
            assert_eq!(foreground.0, native);
            assert_eq!(foreground.1, native);
            assert_eq!(foreground.2.unwrap().height(), tools);
            let control = shell::chrome_control_height(font);
            let padding = 8.0;
            let line = 18.0;
            let editor_bottom = outer.bottom()
                - padding
                - shell::footer_rows_with_height(padding, line, control) as f32 * line;
            let dock = shell::editor_dock_with_height(outer, editor_bottom - line, tools);
            assert_eq!(dock.controls.height(), control);
            assert!(editor_bottom + 6.0 <= dock.controls.top());
            assert!(outer.contains_rect(dock.frame));
            assert!(dock.frame.contains_rect(dock.controls));
        }
    }

    #[test]
    fn foreground_footer_uses_one_reduced_native_viewport_without_moving_ime_origin() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        // The current glass profile reserves one toolbar and one gap below the native pane.
        let outer = egui::Rect::from_min_size(egui::pos2(365.0, 171.0), egui::vec2(859.0, 759.0));
        let (native, footer) = reference_foreground_rects(outer, true);
        let footer = footer.unwrap();
        assert_eq!(native.min, outer.min);
        assert_eq!(native.right(), outer.right());
        assert_eq!(footer.height(), crate::glass_shell::COMPOSER_HEIGHT);
        assert_eq!(
            footer.top(),
            outer.bottom() - crate::glass_shell::COMPOSER_HEIGHT
        );
        assert_eq!(
            native.bottom(),
            footer.top() - crate::glass_shell::token::TERMINAL_FOOTER_GAP
        );
        assert_eq!(
            native.bottom() + crate::glass_shell::token::TERMINAL_FOOTER_GAP,
            footer.top()
        );
        assert_eq!((footer.left(), footer.right()), (365.0, 1224.0));
        let full_content = renderer.layout_rects(outer).0;
        let native_content = renderer.layout_rects(native).0;
        assert_eq!(
            full_content.min, native_content.min,
            "IME/mouse/selection origins remain unchanged"
        );
        assert_eq!(full_content.width(), native_content.width());
        let full_grid = renderer.grid_dimensions(outer.size());
        let native_grid = renderer.grid_dimensions(native.size());
        assert_eq!(full_grid.0, native_grid.0);
        assert!(native_grid.1 < full_grid.1);
        assert_eq!(
            native_grid.1,
            (native_content.height() / renderer.line_height)
                .floor()
                .max(1.0) as usize
        );
        assert_eq!(
            reference_foreground_rects(outer, false),
            (outer, None),
            "Prompt does not reserve a second composer"
        );
    }

    #[test]
    fn active_companion_frame_facts_fail_closed_individually() {
        let clear = CompanionFrameFacts {
            interactive: true,
            focused: true,
            body_eligible: false,
            alternate: false,
            app_mouse: false,
            selection: false,
            preedit: false,
            images: false,
            scroll_stable: true,
            projected_scroll_pending: false,
        };
        assert!(!CompanionFrameFacts {
            interactive: false,
            ..clear
        }
        .allows());
        assert!(!CompanionFrameFacts {
            focused: false,
            ..clear
        }
        .allows());
        let idle_side_card = CompanionFrameFacts {
            interactive: false,
            focused: false,
            body_eligible: true,
            ..clear
        };
        for frame in [clear, idle_side_card] {
            assert!(frame.allows());
            for blocked in [
                CompanionFrameFacts {
                    alternate: true,
                    ..frame
                },
                CompanionFrameFacts {
                    app_mouse: true,
                    ..frame
                },
                CompanionFrameFacts {
                    selection: true,
                    ..frame
                },
                CompanionFrameFacts {
                    preedit: true,
                    ..frame
                },
                CompanionFrameFacts {
                    images: true,
                    ..frame
                },
                CompanionFrameFacts {
                    scroll_stable: false,
                    ..frame
                },
                CompanionFrameFacts {
                    projected_scroll_pending: true,
                    ..frame
                },
            ] {
                assert!(!blocked.allows());
            }
        }
    }

    #[test]
    fn active_companion_cell_evidence_rejects_wide_invisible_style_and_link() {
        use crate::terminal::{StyleFlags, TerminalCell};
        let blank = TerminalCell::default();
        assert!(companion_cell_is_empty(&blank));
        for character in ['X', '\u{200b}', '\u{00a0}', '\0', '界'] {
            assert!(!companion_cell_is_empty(&TerminalCell {
                character,
                ..blank
            }));
        }
        let setters: [fn(&mut StyleFlags, bool); 7] = [
            StyleFlags::set_wide,
            StyleFlags::set_wide_continuation,
            StyleFlags::set_protected,
            StyleFlags::set_inverse,
            StyleFlags::set_blink,
            StyleFlags::set_dim,
            StyleFlags::set_strikethrough,
        ];
        for setter in setters {
            let mut cell = blank;
            setter(&mut cell.flags, true);
            assert!(!companion_cell_is_empty(&cell));
        }
        let mut terminal = TerminalState::new(80, 12);
        terminal.process_input(b"\x1b]8;;https://example.com\x07 \x1b]8;;\x07");
        assert!(!terminal.vt.screen.grid.get(0, 0).hyperlink_id.is_none());
        assert!(!companion_cell_is_empty(terminal.vt.screen.grid.get(0, 0)));
    }

    #[test]
    fn active_companion_running_uses_only_unmapped_padding_below_live_card() {
        let mut terminal = TerminalState::new(80, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07sleep 8\r\n\x1b]133;C\x07");
        use crate::terminal::{ProjectionPolicy, ProjectionViewState};
        let mut policy = ProjectionPolicy::new();
        policy.set_chat_mode(true);
        policy.set_block_chrome(true, 0);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut ProjectionViewState::new(),
        );
        assert!(viewport.chat_composer_rows().is_none());
        let content = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let region = canvas_padding_companion_region(&viewport, content, 20.0, content.bottom())
            .expect("running card leaves structural padding");
        for row in
            (region.top() / 20.0).floor() as usize..=(region.bottom() / 20.0).floor() as usize
        {
            assert_eq!(
                viewport.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::Padding)
            );
            assert_eq!(viewport.view_document_row(row), None);
        }
        terminal.process_input(&b"visible output\r\n".repeat(30));
        let full = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut ProjectionViewState::new(),
        );
        assert!(canvas_padding_companion_region(&full, content, 20.0, content.bottom()).is_none());
    }

    #[test]
    fn active_companion_canvas_padding_never_borrows_raw_input_or_footer() {
        let mut terminal = TerminalState::new(80, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        use crate::terminal::{ProjectionPolicy, ProjectionViewState};
        let before = format!("{:?}", terminal.vt.screen.grid.iter().collect::<Vec<_>>());
        let mut policy = ProjectionPolicy::new();
        policy.set_chat_mode(true);
        policy.set_block_chrome(true, 0);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut ProjectionViewState::new(),
        );
        let content = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let composer = viewport.chat_composer_rows().unwrap();
        let composer_top = content.top() + composer.start as f32 * 20.0 - 6.0;
        let region =
            canvas_padding_companion_region(&viewport, content, 20.0, composer_top).unwrap();
        assert!(
            region.width() >= jterm_core::companion_host::atlas::WIDTH as f32 * 6.6
                && region.height() >= jterm_core::companion_host::atlas::HEIGHT as f32 * 11.0,
            "the shared graphical body fits wholly inside proven structural padding"
        );
        assert!(region.bottom() < composer_top);
        for row in
            (region.top() / 20.0).floor() as usize..=(region.bottom() / 20.0).floor() as usize
        {
            assert_eq!(
                viewport.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::Padding)
            );
            assert_eq!(viewport.view_document_row(row), None);
            assert!(viewport.cells()[row].iter().all(companion_cell_is_empty));
        }
        assert_eq!(
            before,
            format!("{:?}", terminal.vt.screen.grid.iter().collect::<Vec<_>>()),
            "decoration must not edit any PTY cell"
        );
        assert!(
            canvas_padding_companion_region(&viewport, content, 20.0, 10.0).is_none(),
            "no room above input means hidden"
        );
        assert!(
            canvas_padding_companion_region(&viewport, content, f32::NAN, composer_top).is_none()
        );
    }

    #[test]
    fn active_companion_uses_only_native_blank_rows_after_cursor() {
        let mut terminal = TerminalState::new(80, 12);
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
        let span = crate::block_mode::visible_live_block_span(0, 0, 0, 0, 12).unwrap();
        let content = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(640.0, 240.0));
        let region = active_companion_region(&viewport, span, 0, content, 20.0, false).unwrap();
        assert!(region.top() > 40.0, "the entire cursor row is excluded");
        assert!(
            region.bottom() < 140.0,
            "the body belongs to the six-row Block, not the viewport bottom"
        );
        assert!(content.contains_rect(region));
        assert!(
            active_companion_region(&viewport, span, 5, content, 20.0, false).is_none(),
            "multiline input using the card's final row leaves no safe body space"
        );
        assert!(
            active_companion_region(&viewport, span, usize::MAX, content, 20.0, false).is_none()
        );
        let mut clipped = span;
        clipped.starts_in_viewport = false;
        assert!(active_companion_region(&viewport, clipped, 0, content, 20.0, false).is_none());
        clipped = span;
        clipped.ends_in_viewport = false;
        assert!(active_companion_region(&viewport, clipped, 0, content, 20.0, false).is_none());
        for line_height in [f32::NAN, 0.0, -1.0] {
            assert!(
                active_companion_region(&viewport, span, 0, content, line_height, false).is_none()
            );
        }
    }

    #[test]
    fn active_companion_never_covers_output_or_styled_empty_cells() {
        let span = crate::block_mode::visible_live_block_span(0, 0, 0, 0, 12).unwrap();
        let content = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 240.0));
        for bytes in [
            b"\x1b[6;1HX".as_slice(),
            b"\x1b[6;1H\x1b[41m ",
            b"\x1b[6;1H\x1b[4m ",
        ] {
            let mut terminal = TerminalState::new(80, 12);
            terminal.process_input(bytes);
            let viewport = terminal.projected_viewport(HistoryProjection::identity(), true);
            assert!(active_companion_region(&viewport, span, 0, content, 20.0, false).is_none());
        }
    }

    #[test]
    fn active_companion_uses_current_projection_and_never_resizes_terminal() {
        let source = include_str!("ui.rs");
        let gate = source
            .split("// Reuse this frame's exact chrome/projection AFTER native input.")
            .nth(1)
            .unwrap()
            .split("// Clear dirty region")
            .next()
            .unwrap();
        for required in [
            "terminal.is_alt_buffer_active()",
            "terminal.application_owns_pointer()",
            "terminal.has_text_selection()",
            "terminal.preedit_text.is_empty()",
            "terminal.kitty_graphics.get_placements().is_empty()",
            "terminal.scroll_offset == initial_scroll_offset",
            "self.projected_scroll_request.is_some()",
            "Self::projected_buffer_point",
            "entry.live",
        ] {
            assert!(
                gate.contains(required),
                "missing native safety evidence: {required}"
            );
        }
        assert!(!gate.contains("resize("));
    }

    #[test]
    fn command_sequence_lookup_is_exact_for_monotonic_retained_history() {
        let mut terminal = TerminalState::new(12, 4);
        for id in ["a", "b", "c"] {
            terminal.process_input(
                format!("\x1b]133;A\x07$ \x1b]133;C;id={id}\x07x\x1b]133;D;0;id={id}\x07")
                    .as_bytes(),
            );
        }
        let records = terminal.command_records();
        let sequences: Vec<_> = records.iter().map(|record| record.sequence).collect();
        assert_eq!(
            command_record_index_for_sequence(records, sequences[0]),
            Some(0)
        );
        assert_eq!(
            command_record_index_for_sequence(records, sequences[2]),
            Some(2)
        );
        assert_eq!(command_record_index_for_sequence(records, u64::MAX), None);
    }

    #[test]
    fn transformed_kitty_row_budget_is_shared_and_fail_closed() {
        let mut remaining = projected_kitty_row_budget(24);
        assert_eq!(remaining, 192);
        for _ in 0..8 {
            assert!(reserve_projected_kitty_rows(&mut remaining, 24));
        }
        assert_eq!(remaining, 0);
        assert!(!reserve_projected_kitty_rows(&mut remaining, 1));

        let mut short = 3;
        assert!(!reserve_projected_kitty_rows(&mut short, 4));
        assert_eq!(
            short, 3,
            "a rejected placement must not starve smaller ones"
        );
        assert!(reserve_projected_kitty_rows(&mut short, 3));
        assert!(!reserve_projected_kitty_rows(&mut short, 0));
        assert_eq!(projected_kitty_row_budget(usize::MAX), 4096);
    }

    #[test]
    fn summary_activation_requires_the_same_terminal_projection_and_key() {
        let mut terminal = TerminalState::new(8, 2);
        let projection = terminal.projected_viewport(HistoryProjection::identity(), true);
        let key = crate::terminal::SyntheticRowKey {
            zone_id: 7,
            policy_revision: 3,
        };
        let current = SummaryRowEntry {
            preview: String::new(),
            row: 0,
            key,
            hidden_rows: 2,
            record_id: "record".to_owned(),
        };
        let press = SummaryPrimaryPress {
            terminal: 11,
            projection_key: projection.key(),
            key,
            record_id: "record".to_owned(),
        };
        assert_eq!(
            stable_summary_activation(&press, 11, projection.key(), Some(&current)).as_deref(),
            Some("record")
        );
        assert_eq!(
            stable_summary_activation(&press, 12, projection.key(), Some(&current)),
            None
        );
        let mut changed =
            terminal.projected_viewport(HistoryProjection::identity_at_revision(9), true);
        assert_eq!(
            stable_summary_activation(&press, 11, changed.key(), Some(&current)),
            None
        );
        changed = terminal.projected_viewport(HistoryProjection::identity(), false);
        assert_eq!(
            stable_summary_activation(&press, 11, changed.key(), Some(&current)),
            None
        );
    }

    #[test]
    fn projected_header_and_edge_geometry_fail_closed_when_clipped() {
        let header = Some((DisplayPoint::new(2, 1), DisplayPoint::new(3, 4)));
        assert!(projected_header_contains(header, DisplayPoint::new(2, 1)));
        assert!(projected_header_contains(header, DisplayPoint::new(3, 4)));
        assert!(!projected_header_contains(header, DisplayPoint::new(3, 5)));
        assert!(!projected_header_contains(None, DisplayPoint::new(2, 1)));

        assert_eq!(
            projected_span_edge_flags(
                Some(DisplayPoint::new(1, 3)),
                Some(DisplayPoint::new(4, 0)),
                1,
                3,
            ),
            (true, true)
        );
        assert_eq!(
            projected_span_edge_flags(None, Some(DisplayPoint::new(4, 2)), 1, 3),
            (false, false),
            "a clipped start or same-row next prompt must not invent a cap"
        );
    }

    #[test]
    fn kitty_history_rows_use_signed_live_grid_coordinates() {
        assert_eq!(kitty_absolute_row(12, -12), Some(0));
        assert_eq!(kitty_absolute_row(12, -3), Some(9));
        assert_eq!(kitty_absolute_row(12, 4), Some(16));
        assert_eq!(kitty_absolute_row(2, -3), None);
        assert_eq!(kitty_absolute_row(usize::MAX, 0), None);
    }

    /// Ordinary soft wrapping makes `viewport_buffer_mapping_is_exact` false
    /// as soon as the user scrolls back, and the raw chrome path refuses to
    /// answer in that state — which used to delete every card, stripe and
    /// badge exactly when the user was reading history. The projected path
    /// carries exact per-row provenance, so the shared snapshot rule must
    /// switch to it there.
    /// The rows a record "owns" in the projected path include every trailing
    /// blank live-grid row, so deriving the newest card's extent from them let
    /// the idle input card swallow the whole viewport (with a fake closed
    /// bottom edge) the moment scrolling back switched chrome sources.
    #[test]
    fn the_idle_input_card_keeps_its_height_when_the_chrome_source_switches() {
        let mut terminal = TerminalState::new(16, 12);
        let wide = "x".repeat(40);
        for index in 0..4 {
            terminal.process_input(
                format!("\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07{wide}\r\n\x1b]133;D;0\x07")
                    .as_bytes(),
            );
        }
        // Home + erase so the idle prompt sits at grid row 0 with blank live
        // rows beneath it — the state that exposed the defect.
        terminal.process_input(b"\x1b[H\x1b[2J\x1b]133;A\x07$ ");

        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        let rows = terminal.vt.screen.grid.rows();
        let live_span = |entries: &[BlockChromeEntry]| {
            entries
                .iter()
                .find(|entry| entry.live)
                .map(|entry| entry.span)
                .expect("the newest record owns the live card")
        };

        let raw = live_span(&renderer.compute_block_chrome(&terminal, rows).unwrap());
        let raw_height = raw.last_row - raw.first_row + 1;
        assert_eq!(
            raw_height,
            crate::block_mode::MIN_INPUT_ROWS,
            "an idle prompt gets exactly the input floor on the raw path"
        );
        assert!(raw.starts_in_viewport && raw.ends_in_viewport);

        for offset in 1..=3usize {
            terminal.scroll_offset = offset;
            assert!(!terminal.viewport_buffer_mapping_is_exact());
            let viewport =
                terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
            let projected = live_span(
                &renderer
                    .block_chrome_snapshot(&terminal, &viewport, rows)
                    .unwrap(),
            );
            assert_eq!(
                projected.last_row - projected.first_row + 1,
                raw_height,
                "scrolled back by {offset}, the live card must keep the same height, \
                 not grow into the trailing blank rows ({projected:?})"
            );
            assert!(
                projected.last_row + 1 < rows,
                "the live card must not reach the viewport bottom at offset {offset}"
            );
        }
    }

    /// `block_chrome_snapshot` promises a click can never disagree with what
    /// was drawn, which requires the two chrome sources to describe the SAME
    /// cards wherever both can answer. The hard case is a command whose output
    /// ended without a newline: the next prompt then shares that physical row,
    /// and the raw path normalizes it to that row while the projected path
    /// reads the row's first origin span — which names the older block.
    /// Broad differential: wherever the raw mapping stays exact BOTH chrome
    /// sources answer, and they must describe the same card ownership. This is
    /// the guard that caught the live card first swallowing the viewport and
    /// then collapsing to its input floor — both were single-fixture-invisible
    /// but show up immediately across a grid of shapes.
    /// The ownership differential only ever builds IDENTITY viewports, which
    /// is exactly why a swallow that needs a collapsed block to trigger stayed
    /// invisible. Collapsing a block whose output ended without a newline
    /// hides the leading columns of the row the next prompt shares, so the
    /// live card's extent anchor became unresolvable and the card grew to the
    /// bottom of the pane. Pin the invariant directly on transformed
    /// viewports: the newest card never extends past its own content, beyond
    /// the six-row input floor.
    /// A running command that repaints the screen (`clear`, `watch`, any
    /// progress UI) scrolls its own prompt row above the window, so the live
    /// card is clipped at the TOP. The card's six-row input surface lives in
    /// the block model's line space; measuring it in display rows collapsed
    /// the card onto whatever row last held text — sometimes a single row —
    /// and stamped a finished-looking bottom edge under it.
    /// `prompt_start.column == cols` is a pending-wrap SENTINEL recorded at the
    /// width in effect at the time, not a real column. The projected path used
    /// to divide it by the CURRENT width while the raw path treated it as "one
    /// row down", so after a resize the two disagreed about which row owns the
    /// live card — and the projected path is what runs on the first
    /// scrolled-back line.
    /// `bool::then_some` evaluates its value eagerly, so `application_cell`'s
    /// scrollback subtraction ran BEFORE the guard meant to protect it. Any
    /// hovered cell whose owning raw row lives in scrollback rather than the
    /// live grid underflowed — an ordinary hover while a block is collapsed
    /// and the view is scrolled. Release builds discarded the wrapped value;
    /// debug builds panicked.
    #[test]
    fn collapsed_preview_follows_the_real_projected_record_and_capture() {
        let mut terminal = TerminalState::new(80, 16);
        for (index, result) in ["first result", "second result"].iter().enumerate() {
            terminal.process_input(format!(
                "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07progress\r\n\x1b[32m{result}\x1b[0m\r\n\x1b]133;D;0\x07"
            ).as_bytes());
        }
        terminal.process_input(b"\x1b]133;A\x07$ ");
        let records: Vec<_> = terminal
            .command_records()
            .iter()
            .filter(|record| record.complete)
            .map(|record| {
                (
                    record.sequence,
                    record.id.clone(),
                    record.output_preview.clone(),
                )
            })
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].2, "first result");
        assert_eq!(records[1].2, "second result");
        let mut policy = crate::terminal::ProjectionPolicy::new();
        for (sequence, _, _) in &records {
            assert!(policy.collapse(*sequence));
        }
        let mut view_state = crate::terminal::ProjectionViewState::new();
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );
        let summaries = TerminalRenderer::projected_summary_rows(&terminal, &viewport);
        assert_eq!(summaries.len(), 2);
        for summary in summaries {
            let record = records
                .iter()
                .find(|record| record.0 == summary.key.zone_id)
                .unwrap();
            assert_eq!(summary.record_id, record.1);
            assert_eq!(summary.preview, record.2);
            assert!(summary.hidden_rows > 0);
        }
    }

    #[test]
    fn hovering_a_scrolled_collapsed_projection_does_not_underflow() {
        let mut terminal = TerminalState::new(16, 8);
        for index in 0..5 {
            terminal.process_input(
                format!(
                    "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07one\r\ntwo\r\n\x1b]133;D;0\x07"
                )
                .as_bytes(),
            );
        }
        terminal.process_input(b"\x1b]133;A\x07$ ");
        let sequence = terminal
            .command_records()
            .iter()
            .find(|record| record.complete)
            .expect("a completed block")
            .sequence;

        let mut policy = crate::terminal::ProjectionPolicy::new();
        assert!(policy.collapse(sequence));
        let mut view_state = crate::terminal::ProjectionViewState::new();
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );
        assert!(viewport.is_transformed());
        view_state.set_offset(1, &viewport);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );

        // Every cell the pointer path can ask about must answer without
        // panicking, and a scrollback-sourced row must answer `None` rather
        // than a wrapped row index.
        for row in 0..viewport.rows() {
            for column in 0..viewport.columns() {
                if let Some((grid_row, _)) =
                    viewport.application_cell(DisplayPoint::new(row, column))
                {
                    assert!(
                        grid_row < terminal.vt.screen.grid.rows(),
                        "row {row} col {column} produced grid row {grid_row}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_resized_pane_keeps_the_live_card_on_its_own_output() {
        // The sentinel resolves to the next row at ANY width, exactly as the
        // raw path's `prompt_row_line_id` does.
        assert_eq!(normalized_block_anchor(35, 80, 80), (36, 0));
        assert_eq!(normalized_block_anchor(35, 80, 40), (36, 0));
        assert_eq!(normalized_block_anchor(35, 80, 20), (36, 0));
        for cols in [1usize, 8, 20, 40, 80] {
            assert_eq!(
                normalized_block_anchor(35, 80, cols).0,
                crate::block_mode::prompt_row_line_id(35, 80, cols),
                "cols={cols}"
            );
        }

        // After a width change the raw path refuses to answer at every
        // scrolled-back offset, so a raw-vs-projected differential cannot
        // reach this case. Use non-circular ground truth instead: wherever the
        // running command's own output is on screen, its live card must exist
        // and must cover that row.
        let renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut checked = 0usize;
        for new_cols in [16usize, 20, 24, 40, 60] {
            let mut terminal = TerminalState::new(80, 24);
            for index in 0..12 {
                // Output that exactly fills whole rows and ends WITHOUT a
                // newline records the prompt as a pending-wrap sentinel.
                terminal.process_input(
                    format!(
                        "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07{}\x1b]133;D;0\x07",
                        "#".repeat(160)
                    )
                    .as_bytes(),
                );
            }
            terminal.process_input(b"\x1b]133;A\x07$ tail\r\n\x1b]133;C\x07zzmarker\r\n");
            terminal.on_resize(new_cols, 24);

            for offset in 0..=terminal.scrollback.len().min(12) {
                terminal.scroll_offset = offset;
                let viewport = terminal
                    .projected_viewport(crate::terminal::HistoryProjection::identity(), true);
                let Some(marker_row) = (0..viewport.rows()).find(|row| {
                    viewport.cells().get(*row).is_some_and(|line| {
                        line.iter()
                            .map(|cell| cell.character)
                            .collect::<String>()
                            .contains("zz")
                    })
                }) else {
                    continue;
                };
                let entries = renderer
                    .compute_projected_block_chrome(&terminal, &viewport)
                    .expect("projected chrome");
                let live = entries.iter().find(|entry| entry.live).unwrap_or_else(|| {
                    panic!(
                        "new_cols={new_cols} offset={offset}: the running command's output is on \
                         display row {marker_row} but no live card was produced"
                    )
                });
                checked += 1;
                assert!(
                    live.span.first_row <= marker_row && marker_row <= live.span.last_row,
                    "new_cols={new_cols} offset={offset}: live card {:?} does not cover its own \
                     output on row {marker_row}",
                    live.span
                );
                assert!(
                    !entries.iter().any(|entry| {
                        !entry.live
                            && entry.span.first_row <= marker_row
                            && marker_row <= entry.span.last_row
                    }),
                    "new_cols={new_cols} offset={offset}: a finished card stole row {marker_row}"
                );
            }
        }
        assert!(
            checked > 8,
            "sweep must exercise real viewports, got {checked}"
        );
    }

    #[test]
    fn a_top_clipped_live_card_keeps_the_extent_the_block_model_gives_it() {
        let mut terminal = TerminalState::new(20, 8);
        for index in 0..7 {
            terminal.process_input(
                format!(
                    "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07{}\r\n\x1b]133;D;0\x07",
                    "y".repeat(25)
                )
                .as_bytes(),
            );
        }
        terminal.process_input(b"\x1b]133;A\x07$ run\r\n\x1b]133;C\x07");
        // ED-2 scrolls the old screen away: the live prompt row is now above
        // the window while the fresh frame is on screen.
        terminal.process_input(b"\x1b[2J\x1b[Hframe 1");

        let renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let live_of = |entries: &[BlockChromeEntry]| {
            entries
                .iter()
                .find(|entry| entry.live)
                .map(|entry| entry.span)
                .expect("a running command owns the live card")
        };
        let raw = live_of(
            &renderer
                .compute_block_chrome(&terminal, terminal.vt.screen.grid.rows())
                .expect("raw chrome"),
        );
        assert!(!raw.starts_in_viewport, "the fixture must clip the top");

        let viewport =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
        let projected = live_of(
            &renderer
                .compute_projected_block_chrome(&terminal, &viewport)
                .expect("projected chrome"),
        );
        assert_eq!(
            (
                projected.first_row,
                projected.last_row,
                projected.ends_in_viewport
            ),
            (raw.first_row, raw.last_row, raw.ends_in_viewport),
            "a top-clipped live card must describe the same extent on both paths"
        );

        // A pane too small to hold the whole input surface must not claim a
        // closed bottom edge on either path.
        let mut small = TerminalState::new(8, 4);
        small.process_input(b"\x1b]133;A\x07$ run\r\n\x1b]133;C\x07r0\r\nr1\r\nr2\r\n");
        let small_raw = live_of(
            &renderer
                .compute_block_chrome(&small, small.vt.screen.grid.rows())
                .expect("raw chrome"),
        );
        let small_viewport =
            small.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
        let small_projected = live_of(
            &renderer
                .compute_projected_block_chrome(&small, &small_viewport)
                .expect("projected chrome"),
        );
        assert!(!small_raw.ends_in_viewport);
        assert_eq!(
            small_projected.ends_in_viewport, small_raw.ends_in_viewport,
            "a card clipped by the pane bottom must not gain a finished edge"
        );
    }

    #[test]
    fn the_live_card_never_swallows_blank_rows_in_a_collapsed_projection() {
        let renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut checked = 0usize;
        for cols in [10usize, 24, 40] {
            for rows in [6usize, 12, 16] {
                for trailing_newline in [true, false] {
                    let mut terminal = TerminalState::new(cols, rows);
                    for index in 0..3 {
                        let tail = if trailing_newline { "\r\n" } else { "" };
                        terminal.process_input(
                            format!(
                                "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07hi{tail}\x1b]133;D;0\x07"
                            )
                            .as_bytes(),
                        );
                    }
                    terminal.process_input(b"\x1b]133;A\x07$ ");
                    let sequences: Vec<u64> = terminal
                        .command_records()
                        .iter()
                        .filter(|record| record.complete)
                        .map(|record| record.sequence)
                        .collect();

                    for sequence in sequences {
                        let mut policy = crate::terminal::ProjectionPolicy::new();
                        if !policy.collapse(sequence) {
                            continue;
                        }
                        let mut view_state = crate::terminal::ProjectionViewState::new();
                        let viewport = terminal.projected_viewport_with_state(
                            HistoryProjection::identity(),
                            true,
                            &policy,
                            &mut view_state,
                        );
                        if !viewport.is_transformed() {
                            continue;
                        }
                        let Some(entries) =
                            renderer.compute_projected_block_chrome(&terminal, &viewport)
                        else {
                            continue;
                        };
                        let Some(live) = entries.iter().find(|entry| entry.live) else {
                            continue;
                        };
                        // Last row inside the card that actually holds text.
                        let last_content_row = (live.span.first_row..=live.span.last_row)
                            .rev()
                            .find(|row| {
                                viewport.cells().get(*row).is_some_and(|line| {
                                    line.iter()
                                        .any(|cell| !matches!(cell.character, ' ' | '\0'))
                                })
                            })
                            .unwrap_or(live.span.first_row);
                        let floor = live
                            .span
                            .first_row
                            .saturating_add(crate::block_mode::MIN_INPUT_ROWS - 1);
                        checked += 1;
                        assert!(
                            live.span.last_row <= floor.max(last_content_row),
                            "cols={cols} rows={rows} trailing_newline={trailing_newline} \
                             sequence={sequence}: live card {:?} extends past its content \
                             (last content row {last_content_row}, floor {floor})",
                            live.span
                        );
                    }
                }
            }
        }
        assert!(
            checked > 20,
            "sweep must exercise real cases, got {checked}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum Tail {
        Idle,
        Running,
        RunningRepaint,
    }

    #[test]
    fn raw_and_projected_chrome_agree_on_ownership_across_many_shapes() {
        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        // Ownership, plus the LIVE card's bottom-edge flag. `ends_in_viewport`
        // is only exempt for finished cards whose successor's prompt begins
        // mid-row (see `projected_span_edge_flags`); the live card has no
        // successor, so it has no excuse to differ.
        let ownership = |entries: &[BlockChromeEntry]| {
            let mut owned: Vec<(String, usize, usize, bool, Option<bool>)> = entries
                .iter()
                .map(|entry| {
                    (
                        entry.id.clone(),
                        entry.span.first_row,
                        entry.span.last_row,
                        entry.span.starts_in_viewport,
                        entry.live.then_some(entry.span.ends_in_viewport),
                    )
                })
                .collect();
            owned.sort_by(|left, right| left.0.cmp(&right.0));
            owned
        };

        let mut compared = 0usize;
        for cols in [8usize, 16, 28] {
            for rows in [4usize, 8, 12] {
                for output_lines in [0usize, 1, 3, 9] {
                    for trailing_newline in [true, false] {
                        for tail in [Tail::Idle, Tail::Running, Tail::RunningRepaint] {
                            let mut terminal = TerminalState::new(cols, rows);
                            for index in 0..3 {
                                let mut input = format!(
                                    "\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07"
                                );
                                for line in 0..output_lines {
                                    input.push_str(&format!("out{line}"));
                                    if line + 1 < output_lines || trailing_newline {
                                        input.push_str("\r\n");
                                    }
                                }
                                input.push_str("\x1b]133;D;0\x07");
                                terminal.process_input(input.as_bytes());
                            }
                            match tail {
                                // A command still between C and D, producing
                                // output: the case where the card's end can
                                // fall outside the visible window.
                                Tail::Running => terminal.process_input(
                                    b"\x1b]133;A\x07$ run\r\n\x1b]133;C\x07a\r\nb\r\nc\r\nd\r\n",
                                ),
                                // A running command that repaints the screen
                                // scrolls its own prompt row above the window,
                                // clipping the live card at the TOP.
                                Tail::RunningRepaint => terminal.process_input(
                                    b"\x1b]133;A\x07$ run\r\n\x1b]133;C\x07\x1b[2J\x1b[Hframe",
                                ),
                                Tail::Idle => terminal.process_input(b"\x1b]133;A\x07$ "),
                            }

                            let limit = terminal.scrollback.len().min(24);
                            for offset in 0..=limit {
                                terminal.scroll_offset = offset;
                                if !terminal.viewport_buffer_mapping_is_exact() {
                                    // Only the projected source answers here;
                                    // there is nothing to compare against.
                                    continue;
                                }
                                let Some(raw) = renderer.compute_block_chrome(&terminal, rows)
                                else {
                                    continue;
                                };
                                let viewport = terminal.projected_viewport(
                                    crate::terminal::HistoryProjection::identity(),
                                    true,
                                );
                                let projected = renderer
                                    .compute_projected_block_chrome(&terminal, &viewport)
                                    .expect("projected chrome answers whenever raw does");
                                compared += 1;
                                assert_eq!(
                                    ownership(&raw),
                                    ownership(&projected),
                                    "cols={cols} rows={rows} output_lines={output_lines} \
                                     trailing_newline={trailing_newline} tail={tail:?} \
                                     offset={offset}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(
            compared > 200,
            "the sweep must actually compare a meaningful number of viewports, got {compared}"
        );
    }

    #[test]
    fn both_chrome_paths_describe_the_same_cards_when_a_row_is_shared() {
        let mut terminal = TerminalState::new(16, 8);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo a\r\n\x1b]133;C\x07one\r\n\x1b]133;D;0\x07",
        );
        // Output with NO trailing newline: the next prompt lands mid-row.
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo b\r\n\x1b]133;C\x07abc\x1b]133;D;0\x07",
        );
        terminal.process_input(b"\x1b]133;A\x07$ c\r\n");
        terminal.process_input(b"\x1b]133;A\x07$ ");

        let shared = terminal
            .command_records()
            .iter()
            .find(|record| record.prompt_start.column > 0)
            .expect("fixture must produce a prompt that shares a row with earlier output");
        assert!(!shared.prompt_start.column.is_multiple_of(16));

        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        let rows = terminal.vt.screen.grid.rows();
        // Ownership only. `ends_in_viewport` is a decorative bottom-edge cap
        // that the projected path deliberately withholds for a mid-row next
        // prompt (see `projected_span_edge_flags`); it never decides which
        // card a click selects.
        let describe = |entries: &[BlockChromeEntry]| {
            let mut described: Vec<(String, usize, usize, bool)> = entries
                .iter()
                .map(|entry| {
                    (
                        entry.id.clone(),
                        entry.span.first_row,
                        entry.span.last_row,
                        entry.span.starts_in_viewport,
                    )
                })
                .collect();
            described.sort_by(|left, right| left.0.cmp(&right.0));
            described
        };

        // No soft wrapping here, so the raw mapping stays exact at every
        // offset and BOTH sources answer — which is what makes them
        // comparable.
        for offset in 0..=2usize {
            terminal.scroll_offset = offset;
            assert!(terminal.viewport_buffer_mapping_is_exact());
            let raw = renderer
                .compute_block_chrome(&terminal, rows)
                .expect("raw chrome");
            let viewport =
                terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
            let projected = renderer
                .compute_projected_block_chrome(&terminal, &viewport)
                .expect("projected chrome");
            assert_eq!(
                describe(&raw),
                describe(&projected),
                "chrome sources disagree at scroll offset {offset}"
            );
        }
    }

    #[test]
    fn block_chrome_survives_scrolling_back_over_soft_wrapped_output() {
        let mut terminal = TerminalState::new(16, 6);
        let wide = "x".repeat(40);
        for index in 0..4 {
            terminal.process_input(
                format!("\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07{wide}\r\n\x1b]133;D;0\x07")
                    .as_bytes(),
            );
        }
        terminal.process_input(b"\x1b]133;A\x07$ ");
        let completed: Vec<String> = terminal
            .command_records()
            .iter()
            .filter(|record| record.complete)
            .map(|record| record.id.clone())
            .collect();
        assert!(
            completed.len() >= 2,
            "fixture must retain several finished blocks"
        );
        assert!(
            terminal.scrollback.iter().any(|line| line.is_wrapped),
            "fixture must actually soft-wrap"
        );

        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        let rows = terminal.vt.screen.grid.rows();

        // Unscrolled, the raw path is exact and still owns the frame.
        assert!(terminal.viewport_buffer_mapping_is_exact());
        assert!(renderer.compute_block_chrome(&terminal, rows).is_some());

        terminal.scroll_offset = 3;
        assert!(
            !terminal.viewport_buffer_mapping_is_exact(),
            "scrolling back over wrapped scrollback must make the raw mapping inexact"
        );
        assert!(
            renderer.compute_block_chrome(&terminal, rows).is_none(),
            "the raw path still fails closed — that is exactly why the snapshot rule exists"
        );

        let viewport =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
        assert!(!viewport.is_transformed(), "no collapse policy is active");
        let entries = renderer
            .block_chrome_snapshot(&terminal, &viewport, rows)
            .expect("chrome must survive an inexact raw mapping");
        assert!(
            !entries.is_empty(),
            "at least one command block is on screen"
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.projected_geometry && entry.span.first_row < rows),
            "scrolled-back chrome must use projected geometry inside the viewport"
        );
        assert!(
            entries.iter().any(|entry| completed.contains(&entry.id)),
            "a finished block must still be identified while scrolled back"
        );
    }

    #[test]
    fn transformed_header_owns_ctrl_link_and_dirty_rows_follow_raw_ids() {
        let mut terminal = TerminalState::new(16, 8);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07one\r\ntwo\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ",
        );
        let completed = terminal
            .command_records()
            .iter()
            .find(|record| record.complete)
            .expect("completed command");
        let sequence = completed.sequence;
        let record_id = completed.id.clone();
        let mut policy = crate::terminal::ProjectionPolicy::new();
        assert!(policy.collapse(sequence));
        let mut view_state = crate::terminal::ProjectionViewState::new();
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );
        assert!(viewport.is_transformed());

        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let entries = renderer
            .compute_projected_block_chrome(&terminal, &viewport)
            .expect("projected chrome");
        let entry = entries
            .iter()
            .find(|entry| entry.id == record_id)
            .expect("completed block chrome");
        let (header_start, _) = entry
            .projected_header_range
            .expect("visible command header provenance");
        assert!(entry.span.starts_in_viewport);
        assert!(entry.span.ends_in_viewport);

        let content_rect = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(
                renderer.char_width * viewport.columns() as f32,
                renderer.line_height * viewport.rows() as f32,
            ),
        );
        renderer.last_content_rect = Some(content_rect);
        let header_pos = egui::pos2(
            content_rect.left() + (header_start.column as f32 + 0.5) * renderer.char_width,
            content_rect.top() + (header_start.row as f32 + 0.5) * renderer.line_height,
        );
        assert!(!renderer.pointer_link_eligible_projected(&terminal, &viewport, header_pos,));

        let raw_grid_row = (0..terminal.vt.screen.grid.rows())
            .find(|row| {
                let absolute = terminal.scrollback.len() + row;
                terminal
                    .raw_row_id_at_absolute(absolute)
                    .and_then(|raw| viewport.raw_row_view_bounds(raw))
                    .is_some()
            })
            .expect("visible raw grid row");
        let raw_id = terminal
            .raw_row_id_at_absolute(terminal.scrollback.len() + raw_grid_row)
            .unwrap();
        let (first, last) = viewport.raw_row_view_bounds(raw_id).unwrap();
        let mut dirty = vec![false; viewport.rows()];
        mark_changed_grid_rows(&terminal, &viewport, &[raw_grid_row], &mut dirty);
        assert!(dirty[first..=last].iter().all(|dirty| *dirty));
    }

    fn render_semantic_paste_pointer_suffix(
        interaction_enabled: bool,
    ) -> (TerminalRenderer, egui::Context, egui::Id) {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut terminal = crate::terminal::TerminalState::new(40, 8);
        terminal.process_input(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\echo hello");
        let click = egui::pos2(BLOCK_GUTTER_WIDTH + 24.0, 10.0);
        let screen_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 160.0));
        // egui 0.36 debug-asserts when a TexturesDelta with unapplied deltas is
        // dropped. These tests own no texture atlas, so clear it explicitly.
        fn run_frame(ctx: &egui::Context, input: egui::RawInput, f: impl FnMut(&mut egui::Ui)) {
            let mut output = ctx.run_ui(input, f);
            output.textures_delta.clear();
        }
        // Register the widget's clickable hit-test geometry. egui resolves a
        // press against the previous pass; focus is explicitly surrendered
        // before the accepted-Paste release below.
        run_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ui| {
                let _ = renderer.render(
                    ui,
                    &mut terminal,
                    true,
                    true,
                    &crate::search::SearchState::default(),
                    &[],
                    &None,
                );
            },
        );
        let mut pressed_response_id = None;
        run_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![
                    egui::Event::PointerMoved(click),
                    egui::Event::PointerButton {
                        pos: click,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let response = renderer.render(
                    ui,
                    &mut terminal,
                    true,
                    true,
                    &crate::search::SearchState::default(),
                    &[],
                    &None,
                );
                pressed_response_id = Some(response.id);
            },
        );
        // The assertion is about the release after an accepted Paste, not a
        // focus retained from the press that established egui's click route.
        ctx.memory_mut(|memory| {
            memory.surrender_focus(pressed_response_id.expect("terminal press was rendered"));
        });
        renderer.block_click = None;
        renderer.cursor_move_input.clear();

        let raw_input = egui::RawInput {
            screen_rect: Some(screen_rect),
            events: vec![
                egui::Event::Paste("accepted".to_owned()),
                egui::Event::PointerButton {
                    pos: click,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut response_id = None;
        run_frame(&ctx, raw_input, |ui| {
            let response = renderer.render(
                ui,
                &mut terminal,
                interaction_enabled,
                true,
                &crate::search::SearchState::default(),
                &[],
                &None,
            );
            response_id = Some(response.id);
        });
        (renderer, ctx, response_id.expect("terminal was rendered"))
    }

    #[test]
    fn grid_position_uses_content_origin() {
        let content_rect =
            egui::Rect::from_min_size(egui::pos2(12.0, 36.0), egui::vec2(800.0, 400.0));

        let (row, col) = grid_position_from_content(
            egui::pos2(12.0 + 4.0 * 8.0, 36.0 + 2.0 * 20.0),
            content_rect,
            8.0,
            20.0,
            100,
            20,
        );

        assert_eq!((row, col), (2, 4));
    }

    #[test]
    fn click_cursor_drag_off_cell_does_not_synthesize_arrows() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut terminal = crate::terminal::TerminalState::new(40, 8);
        terminal.process_input(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\echo hello");
        let press = egui::pos2(BLOCK_GUTTER_WIDTH + 24.0, 10.0);
        let dragged = egui::pos2(BLOCK_GUTTER_WIDTH + 88.0, 10.0);
        let screen_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 160.0));
        fn run_frame(ctx: &egui::Context, input: egui::RawInput, f: impl FnMut(&mut egui::Ui)) {
            let mut output = ctx.run_ui(input, f);
            output.textures_delta.clear();
        }
        let paint = |renderer: &mut TerminalRenderer,
                     terminal: &mut crate::terminal::TerminalState,
                     events: Vec<egui::Event>| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let _ = renderer.render(
                        ui,
                        terminal,
                        true,
                        true,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                    );
                },
            );
        };
        paint(&mut renderer, &mut terminal, Vec::new());
        paint(
            &mut renderer,
            &mut terminal,
            vec![
                egui::Event::PointerMoved(press),
                egui::Event::PointerButton {
                    pos: press,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        renderer.cursor_move_input.clear();
        paint(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerMoved(dragged)],
        );
        paint(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerButton {
                pos: dragged,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            renderer.cursor_move_input.is_empty(),
            "leaving the pressed cell is a selection drag, not caret movement"
        );
    }

    #[test]
    fn click_cursor_pointer_gone_does_not_synthesize_arrows() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut terminal = crate::terminal::TerminalState::new(40, 8);
        terminal.process_input(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\echo hello");
        let press = egui::pos2(BLOCK_GUTTER_WIDTH + 24.0, 10.0);
        let screen_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 160.0));
        fn run_frame(ctx: &egui::Context, input: egui::RawInput, f: impl FnMut(&mut egui::Ui)) {
            let mut output = ctx.run_ui(input, f);
            output.textures_delta.clear();
        }
        let paint = |renderer: &mut TerminalRenderer,
                     terminal: &mut crate::terminal::TerminalState,
                     events: Vec<egui::Event>| {
            run_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let _ = renderer.render(
                        ui,
                        terminal,
                        true,
                        true,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                    );
                },
            );
        };
        paint(&mut renderer, &mut terminal, Vec::new());
        paint(
            &mut renderer,
            &mut terminal,
            vec![
                egui::Event::PointerMoved(press),
                egui::Event::PointerButton {
                    pos: press,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        renderer.cursor_move_input.clear();
        paint(&mut renderer, &mut terminal, vec![egui::Event::PointerGone]);
        paint(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerButton {
                pos: press,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            renderer.cursor_move_input.is_empty(),
            "PointerGone must cancel click-to-caret before a later release"
        );
    }

    #[test]
    fn accepted_semantic_paste_suppresses_renderer_pointer_suffix() {
        // Prove the synthetic click is actionable without the frame gate, so
        // the negative assertions below exercise renderer integration rather
        // than an inert egui event fixture.
        let (active, active_ctx, active_id) = render_semantic_paste_pointer_suffix(true);
        assert_eq!(
            active.block_click,
            Some(crate::block_mode::BlockClick::Clear)
        );
        assert!(!active.cursor_move_input.is_empty());
        assert!(active_ctx.memory(|memory| memory.has_focus(active_id)));

        let (blocked, blocked_ctx, blocked_id) = render_semantic_paste_pointer_suffix(false);
        assert_eq!(blocked.block_click, None);
        assert!(blocked.cursor_move_input.is_empty());
        assert!(!blocked_ctx.memory(|memory| memory.has_focus(blocked_id)));
    }

    #[test]
    fn engine_input_adapter_preserves_platform_command_aliases() {
        // command is Ctrl on Linux/Windows and Super on macOS. mac_cmd by
        // itself did not contribute a wire modifier before this extraction.
        for bits in 0u8..32 {
            let modifiers = egui::Modifiers {
                shift: bits & 1 != 0,
                alt: bits & 2 != 0,
                ctrl: bits & 4 != 0,
                command: bits & 8 != 0,
                mac_cmd: bits & 16 != 0,
            };
            let wire = 1
                + (bits & 7)
                + if modifiers.command && !modifiers.ctrl {
                    8
                } else {
                    0
                };
            assert_eq!(
                kitty_encode_key_event(egui::Key::A, modifiers, 8),
                Some(format!("\x1b[97;{wire}u"))
            );
        }
        assert_eq!(
            normalized_key(egui::Key::Num9),
            jterm_engine::input::Key::Character('9')
        );
        assert_eq!(
            normalized_key(egui::Key::Z),
            jterm_engine::input::Key::Character('z')
        );
        assert_eq!(
            normalized_key(egui::Key::F13),
            jterm_engine::input::Key::Unidentified
        );
    }

    #[test]
    fn cursor_keys_follow_decckm_not_alt_screen() {
        let modifiers = egui::Modifiers::default();

        assert_eq!(
            key_to_terminal_sequence(egui::Key::ArrowUp, modifiers, false, false).as_deref(),
            Some("\x1b[A")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::ArrowDown, modifiers, true, false).as_deref(),
            Some("\x1bOB")
        );
    }

    #[test]
    fn modified_function_keys_keep_their_xterm_modifier_parameters() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..ctrl
        };
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };

        // Word-wise cursor motion: the whole point of the parameter.
        assert_eq!(
            key_to_terminal_sequence(egui::Key::ArrowLeft, ctrl, false, false).as_deref(),
            Some("\x1b[1;5D")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::ArrowRight, ctrl, false, false).as_deref(),
            Some("\x1b[1;5C")
        );
        // DECCKM must not change the modified form.
        assert_eq!(
            key_to_terminal_sequence(egui::Key::ArrowLeft, ctrl, true, false).as_deref(),
            Some("\x1b[1;5D")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::Home, ctrl_shift, false, false).as_deref(),
            Some("\x1b[1;6H")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::End, shift, true, false).as_deref(),
            Some("\x1b[1;2F")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::PageDown, alt, false, false).as_deref(),
            Some("\x1b[6;3~")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::Delete, ctrl, false, false).as_deref(),
            Some("\x1b[3;5~")
        );
        // F1-F4 leave SS3 behind as soon as a modifier is held; F5+ keeps the
        // tilde form with its own numeric code.
        assert_eq!(
            key_to_terminal_sequence(egui::Key::F1, ctrl_shift, false, false).as_deref(),
            Some("\x1b[1;6P")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::F4, alt, false, false).as_deref(),
            Some("\x1b[1;3S")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::F5, shift, false, false).as_deref(),
            Some("\x1b[15;2~")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::F12, ctrl, false, false).as_deref(),
            Some("\x1b[24;5~")
        );
    }

    /// The scrollback owns Shift+Page, so nothing may also reach the child —
    /// otherwise one keystroke moves both the pane and a full-screen app.
    #[test]
    fn shift_page_keys_belong_to_the_scrollback() {
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            key_to_terminal_sequence(egui::Key::PageUp, shift, false, false),
            None
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::PageDown, shift, false, false),
            None
        );

        // Ctrl+Shift+Page is a bound command, and the unshifted keys still
        // reach the child, so neither may be swallowed here.
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            key_to_terminal_sequence(egui::Key::PageUp, ctrl_shift, false, false).as_deref(),
            Some("\x1b[5;6~")
        );
        assert_eq!(
            key_to_terminal_sequence(egui::Key::PageUp, egui::Modifiers::default(), false, false)
                .as_deref(),
            Some("\x1b[5~")
        );
    }

    #[test]
    fn unmodified_function_keys_keep_their_legacy_bytes() {
        let none = egui::Modifiers::default();
        let expected: &[(egui::Key, &str, &str)] = &[
            (egui::Key::ArrowUp, "\x1b[A", "\x1bOA"),
            (egui::Key::ArrowDown, "\x1b[B", "\x1bOB"),
            (egui::Key::ArrowRight, "\x1b[C", "\x1bOC"),
            (egui::Key::ArrowLeft, "\x1b[D", "\x1bOD"),
            (egui::Key::Home, "\x1b[H", "\x1bOH"),
            (egui::Key::End, "\x1b[F", "\x1bOF"),
            (egui::Key::Insert, "\x1b[2~", "\x1b[2~"),
            (egui::Key::Delete, "\x1b[3~", "\x1b[3~"),
            (egui::Key::PageUp, "\x1b[5~", "\x1b[5~"),
            (egui::Key::PageDown, "\x1b[6~", "\x1b[6~"),
            (egui::Key::F1, "\x1bOP", "\x1bOP"),
            (egui::Key::F2, "\x1bOQ", "\x1bOQ"),
            (egui::Key::F3, "\x1bOR", "\x1bOR"),
            (egui::Key::F4, "\x1bOS", "\x1bOS"),
            (egui::Key::F5, "\x1b[15~", "\x1b[15~"),
            (egui::Key::F6, "\x1b[17~", "\x1b[17~"),
            (egui::Key::F7, "\x1b[18~", "\x1b[18~"),
            (egui::Key::F8, "\x1b[19~", "\x1b[19~"),
            (egui::Key::F9, "\x1b[20~", "\x1b[20~"),
            (egui::Key::F10, "\x1b[21~", "\x1b[21~"),
            (egui::Key::F11, "\x1b[23~", "\x1b[23~"),
            (egui::Key::F12, "\x1b[24~", "\x1b[24~"),
        ];

        for (key, normal, application) in expected {
            assert_eq!(
                key_to_terminal_sequence(*key, none, false, false).as_deref(),
                Some(*normal),
                "{key:?} in normal cursor mode"
            );
            assert_eq!(
                key_to_terminal_sequence(*key, none, true, false).as_deref(),
                Some(*application),
                "{key:?} in application cursor mode"
            );
        }

        // Keys without a modifier parameter keep the old "silent while a
        // modifier is held" contract, so Ctrl+letter/shortcut handling stays
        // the single owner of those chords.
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(
            key_to_terminal_sequence(egui::Key::Enter, none, false, false).as_deref(),
            Some("\r")
        );
        assert!(key_to_terminal_sequence(egui::Key::Enter, ctrl, false, false).is_none());
        assert!(key_to_terminal_sequence(egui::Key::Backspace, ctrl, false, false).is_none());
        assert_eq!(
            key_to_terminal_sequence(
                egui::Key::Tab,
                egui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
                false,
                false,
            )
            .as_deref(),
            Some("\x1b[Z")
        );
    }

    #[test]
    fn backarrow_mode_reaches_the_native_keyboard_handler() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let ctx = egui::Context::default();
        let mut terminal = TerminalState::new(12, 3);
        let events = [egui::Event::Key {
            key: egui::Key::Backspace,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        for (packet, expected, report) in [
            (b"\x1b[?67h", 8, b"\x1b[?67;1$y"),
            (b"\x1b[?67l", 127, b"\x1b[?67;2$y"),
        ] {
            terminal.process_input(packet);
            terminal.process_input(b"\x1b[?67$p");
            assert_eq!(terminal.get_output(), report);
            let mut bytes = Vec::new();
            renderer.handle_keyboard_input(
                &ctx,
                &mut bytes,
                &std::collections::HashSet::new(),
                false,
                0,
                false,
                0,
                0,
                false,
                terminal.backarrow_mode(),
                false,
                true,
                false,
                &events,
            );
            assert_eq!(bytes, [expected]);
        }
    }

    #[test]
    fn keypad_encoding_keeps_order_and_consumes_only_its_paired_text() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let press = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let events = [
            egui::Event::Text("before".into()),
            press(egui::Key::Enter),
            press(egui::Key::Enter),
            press(egui::Key::Plus),
            egui::Event::Text("+".into()),
            egui::Event::Text("+".into()),
            egui::Event::Text("*".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
        ];
        let keypad = [
            RoutedKeyPress {
                event: 2,
                text: None,
                encoding: NativeKeyEncoding::Application(*b"\x1bOM"),
                before_event: false,
            },
            RoutedKeyPress {
                event: 3,
                text: Some(4),
                encoding: NativeKeyEncoding::Application(*b"\x1bOk"),
                before_event: false,
            },
            RoutedKeyPress {
                event: 6,
                text: None,
                encoding: NativeKeyEncoding::Application(*b"\x1bOj"),
                before_event: false,
            },
        ];
        let encode = |events: &[egui::Event], keypad: &[RoutedKeyPress], composing, consumed| {
            let mut bytes = Vec::new();
            renderer.handle_keyboard_input_with_native_keys(
                keypad, &mut bytes, consumed, composing, 0, false, 0, 0, false, false, false, true,
                false, events,
            );
            bytes
        };
        let empty = std::collections::HashSet::new();
        assert_eq!(
            encode(&events, &keypad, false, &empty),
            "before\r\x1bOM\x1bOk+\x1bOj你".as_bytes()
        );
        assert_eq!(encode(&events, &keypad, true, &empty), "\r\r你".as_bytes());
        let plus = consumed_key_name(egui::Key::Plus, egui::Modifiers::NONE);
        let consumed = std::collections::HashSet::from([plus.as_str()]);
        assert_eq!(
            encode(&events, &keypad, false, &consumed),
            "before\r\x1bOM++\x1bOj你".as_bytes()
        );
    }

    #[test]
    fn kitty_keypad_reports_at_the_native_position_and_consumes_its_text() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let press = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let events = [
            press(egui::Key::Enter),
            press(egui::Key::Enter),
            egui::Event::Text("7".into()),
        ];
        let reports = [
            RoutedKeyPress {
                event: 1,
                text: None,
                encoding: NativeKeyEncoding::Kitty(b"\x1b[57411;5u".to_vec()),
                before_event: true,
            },
            RoutedKeyPress {
                event: 1,
                text: None,
                encoding: NativeKeyEncoding::Kitty(b"\x1b[57414u".to_vec()),
                before_event: false,
            },
            RoutedKeyPress {
                event: 2,
                text: None,
                encoding: NativeKeyEncoding::Kitty(b"\x1b[57406;129;55u".to_vec()),
                before_event: false,
            },
        ];
        let mut bytes = Vec::new();
        renderer.handle_keyboard_input_with_native_keys(
            &reports,
            &mut bytes,
            &std::collections::HashSet::new(),
            false,
            24,
            true,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &events,
        );
        assert_eq!(bytes, b"\x1b[13u\x1b[57411;5u\x1b[57414u\x1b[57406;129;55u");
    }

    #[test]
    fn kitty_named_keys_keep_their_order_beside_text_in_the_same_batch() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let press = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let events = [
            egui::Event::Text("A".into()),
            press(egui::Key::F3),
            press(egui::Key::ArrowUp),
            press(egui::Key::Enter),
            press(egui::Key::Tab),
            press(egui::Key::Backspace),
            egui::Event::Text("b".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
        ];
        let encode = |events: &[egui::Event], flags, composing| {
            let mut input = Vec::new();
            renderer.handle_keyboard_input_with_native_keys(
                &[],
                &mut input,
                &std::collections::HashSet::new(),
                composing,
                flags,
                true,
                0,
                0,
                true,
                false,
                false,
                true,
                false,
                events,
            );
            input
        };
        assert_eq!(
            encode(&events, 8, false),
            "\x1b[0u\x1b[13~\x1b[A\x1b[13u\x1b[9u\x1b[127u\x1b[0u你".as_bytes()
        );
        assert_eq!(
            encode(&events, 24, false),
            "\x1b[0;;65u\x1b[13~\x1b[A\x1b[13u\x1b[9u\x1b[127u\x1b[0;;98u你".as_bytes()
        );
        let composing_events = [
            press(egui::Key::A),
            egui::Event::Text("a".into()),
            events.last().unwrap().clone(),
        ];
        assert_eq!(encode(&composing_events, 24, true), "你".as_bytes());
    }

    #[test]
    fn kitty_release_uses_only_an_admitted_physical_press() {
        use jterm_engine::input::Key;
        use winit::keyboard::{KeyCode, PhysicalKey};
        let mut held = HeldKittyKeys::default();
        let mut bytes = Vec::new();
        let modifiers = WireModifiers::default();
        let press = KittyRoutedEvent {
            physical_key: PhysicalKey::Code(KeyCode::F3),
            event: KittyEventType::Press,
            report: kitty_named_report(Key::F3, modifiers, 10),
            modifiers,
            locks: KeyboardLocks::default(),
            associates_text: false,
        };
        let release = KittyRoutedEvent {
            event: KittyEventType::Release,
            report: None,
            ..press.clone()
        };
        let repeat = KittyRoutedEvent {
            event: KittyEventType::Repeat,
            report: kitty_named_report(Key::F2, modifiers, 10),
            ..press.clone()
        };
        release.append(&mut bytes, &mut held, 10, None);
        repeat.append(&mut bytes, &mut held, 10, None);
        assert!(bytes.is_empty());
        press.append(&mut bytes, &mut held, 10, None);
        repeat.append(&mut bytes, &mut held, 10, None);
        release.append(&mut bytes, &mut held, 10, None);
        release.append(&mut bytes, &mut held, 10, None);
        assert_eq!(bytes, b"\x1b[13~\x1b[13;1:2~\x1b[13;1:3~");
        assert!(held.is_empty());
    }

    #[test]
    fn refused_paste_only_releases_previously_admitted_keys() {
        use jterm_engine::input::Key;
        use winit::keyboard::{KeyCode, PhysicalKey};
        let mut held = HeldKittyKeys::default();
        let modifiers = WireModifiers::default();
        let prior = PhysicalKey::Code(KeyCode::F3);
        held.admit(prior, kitty_named_report(Key::F3, modifiers, 10).unwrap());
        let routed = |event, code, phase| RoutedKeyPress {
            event,
            text: None,
            before_event: false,
            encoding: NativeKeyEncoding::Lifecycle(KittyRoutedEvent {
                physical_key: PhysicalKey::Code(code),
                event: phase,
                report: kitty_named_report(Key::F2, modifiers, 10),
                modifiers,
                locks: KeyboardLocks::default(),
                associates_text: false,
            }),
        };
        let keys = [
            routed(0, KeyCode::F3, KittyEventType::Release),
            routed(2, KeyCode::F2, KittyEventType::Press),
            routed(3, KeyCode::F2, KittyEventType::Release),
            routed(4, KeyCode::F3, KittyEventType::Release),
            routed(5, KeyCode::F3, KittyEventType::Release),
        ];
        assert!(held.release_after_paste(&keys[..3], 1, 10).is_empty());
        assert!(held.contains(prior));
        assert_eq!(held.release_after_paste(&keys, 1, 10), b"\x1b[13;1:3~");
        assert!(held.is_empty());
    }

    #[test]
    fn host_page_keys_never_reach_cli_keyboard_protocols() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        for key in [egui::Key::PageUp, egui::Key::PageDown] {
            for alt_screen in [false, true] {
                for modifiers in [
                    egui::Modifiers::NONE,
                    egui::Modifiers::SHIFT,
                    egui::Modifiers::CTRL,
                    egui::Modifiers::ALT,
                    egui::Modifiers::COMMAND,
                ] {
                    for flags in [0, 1, 8, 9] {
                        let event = egui::Event::Key {
                            key,
                            physical_key: Some(key),
                            pressed: true,
                            repeat: false,
                            modifiers,
                        };
                        let mut bytes = Vec::new();
                        renderer.handle_keyboard_input(
                            &egui::Context::default(),
                            &mut bytes,
                            &std::collections::HashSet::new(),
                            false,
                            flags,
                            false,
                            0,
                            0,
                            false,
                            false,
                            alt_screen,
                            true,
                            modifiers.alt,
                            std::slice::from_ref(&event),
                        );
                        if viewport_owns_page_key(key, modifiers, alt_screen) {
                            assert!(
                                bytes.is_empty(),
                                "host key leaked: {key:?} {modifiers:?} flags={flags}"
                            );
                        } else if !modifiers.command {
                            assert!(!bytes.is_empty(), "application page key swallowed");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn modifier_only_keys_emit_no_bytes_in_all_keyboard_protocols() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        for key in [
            egui::Key::ShiftLeft,
            egui::Key::ShiftRight,
            egui::Key::ControlLeft,
            egui::Key::ControlRight,
            egui::Key::AltLeft,
            egui::Key::AltRight,
            egui::Key::SuperLeft,
            egui::Key::SuperRight,
        ] {
            assert!(is_modifier_only_key(key));
            for modifiers in [
                egui::Modifiers::NONE,
                egui::Modifiers::CTRL,
                egui::Modifiers::SHIFT,
                egui::Modifiers::ALT,
                egui::Modifiers::COMMAND,
            ] {
                for pressed in [false, true] {
                    let event = egui::Event::Key {
                        key,
                        physical_key: Some(key),
                        pressed,
                        repeat: false,
                        modifiers,
                    };
                    for flags in [0, 1, 8, 9] {
                        for report_all in [false, true] {
                            for modify in [0, 1, 2] {
                                for format in [0, 1] {
                                    let mut bytes = Vec::new();
                                    renderer.handle_keyboard_input(
                                        &egui::Context::default(),
                                        &mut bytes,
                                        &std::collections::HashSet::new(),
                                        false,
                                        flags,
                                        report_all,
                                        modify,
                                        format,
                                        false,
                                        false,
                                        false,
                                        true,
                                        modifiers.alt,
                                        std::slice::from_ref(&event),
                                    );
                                    assert!(
                                        bytes.is_empty(),
                                        "{key:?} flags={flags} modify={modify}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        for key in [egui::Key::Enter, egui::Key::ArrowLeft, egui::Key::A] {
            assert!(!is_modifier_only_key(key));
        }
    }

    #[test]
    fn ctrl_close_bracket_detaches_a_legacy_terminal_session() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut encoded = Vec::new();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &[egui::Event::Key {
                key: egui::Key::CloseBracket,
                physical_key: Some(egui::Key::CloseBracket),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::CTRL,
            }],
        );
        assert_eq!(encoded, [0x1d]);
    }

    #[test]
    fn ctrl_arrows_reach_the_pty_through_the_full_key_encoder() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let ctrl_left = egui::Event::Key {
            key: egui::Key::ArrowLeft,
            physical_key: Some(egui::Key::ArrowLeft),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            },
        };

        let mut encoded = Vec::new();
        // Kitty disambiguation on: arrows are not text keys, so the CSI-u path
        // must not swallow them before the legacy encoder runs.
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0b1,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            std::slice::from_ref(&ctrl_left),
        );
        assert_eq!(encoded, b"\x1b[1;5D");
    }

    #[test]
    fn consumed_shortcuts_are_withheld_from_terminal_keyboard_encoding() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let ctrl_shift_c = egui::Event::Key {
            key: egui::Key::C,
            physical_key: Some(egui::Key::C),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                shift: true,
                ..Default::default()
            },
        };

        let mut encoded = Vec::new();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0b1,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            std::slice::from_ref(&ctrl_shift_c),
        );
        assert_eq!(encoded, b"\x1b[99;6u");

        encoded.clear();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::from(["Ctrl+Shift+C"]),
            false,
            0b1,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &[ctrl_shift_c],
        );
        assert!(encoded.is_empty());

        let ctrl_d = egui::Event::Key {
            key: egui::Key::D,
            physical_key: Some(egui::Key::D),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                ..Default::default()
            },
        };
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &[ctrl_d],
        );
        assert_eq!(encoded, [0x04]);
    }

    #[test]
    fn shifted_printable_keys_emit_one_layout_correct_xterm_message() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let press = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let encode = |events: &[egui::Event], kitty, modify, format| {
            let mut bytes = Vec::new();
            renderer.handle_keyboard_input(
                &egui::Context::default(),
                &mut bytes,
                &std::collections::HashSet::new(),
                false,
                kitty,
                false,
                modify,
                format,
                false,
                false,
                false,
                true,
                false,
                events,
            );
            bytes
        };
        for (key, text) in [
            (egui::Key::Num5, "%"),
            (egui::Key::Num6, "^"),
            (egui::Key::Num9, "("),
            (egui::Key::OpenBracket, "{"),
            (egui::Key::Quote, "\""),
            (egui::Key::A, "A"),
        ] {
            let events = [
                press(key, egui::Modifiers::SHIFT),
                egui::Event::Text(text.into()),
            ];
            for modify in [0, 1] {
                assert_eq!(encode(&events, 0, modify, 0), text.as_bytes());
            }
            let codepoint = u32::from(text.chars().next().unwrap());
            assert_eq!(
                encode(&events, 0, 2, 0),
                format!("\x1b[27;2;{codepoint}~").as_bytes()
            );
            assert_eq!(
                encode(&events, 0, 2, 1),
                format!("\x1b[{codepoint};2u").as_bytes()
            );
        }

        // No Text means no character may be borrowed from a later key. The
        // existing fallback and key order must survive both same-frame inputs.
        assert_eq!(
            encode(
                &[
                    press(egui::Key::Num5, egui::Modifiers::SHIFT),
                    press(egui::Key::A, egui::Modifiers::NONE),
                    egui::Event::Text("a".into()),
                ],
                0,
                2,
                0
            ),
            b"\x1b[27;2;53~a"
        );
        assert_eq!(
            encode(
                &[
                    press(egui::Key::Num5, egui::Modifiers::SHIFT),
                    egui::Event::Text("%".into()),
                    press(egui::Key::Num6, egui::Modifiers::SHIFT),
                    egui::Event::Text("^".into()),
                    press(egui::Key::Enter, egui::Modifiers::NONE),
                ],
                0,
                2,
                0
            ),
            b"\x1b[27;2;37~\x1b[27;2;94~\r"
        );

        for (modifiers, expected) in [
            (egui::Modifiers::CTRL, b"\x1b[27;5;97~".as_slice()),
            (egui::Modifiers::ALT, b"\x1b[27;3;97~".as_slice()),
        ] {
            assert_eq!(encode(&[press(egui::Key::A, modifiers)], 0, 2, 0), expected);
        }
        assert_eq!(
            encode(&[press(egui::Key::A, egui::Modifiers::CTRL)], 1, 2, 0),
            b"\x1b[97;5u"
        );
        assert_eq!(
            encode(&[press(egui::Key::Num5, egui::Modifiers::SHIFT)], 8, 2, 0),
            b"\x1b[53;2u"
        );
        assert_eq!(
            paired_printable_key_text(
                &[
                    press(egui::Key::Num5, egui::Modifiers::SHIFT),
                    egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
                    egui::Event::Text("%".into()),
                ],
                0
            ),
            None
        );
    }

    #[test]
    fn deferred_ime_commit_keeps_its_position_in_terminal_input() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let events = [
            egui::Event::Text("a".to_owned()),
            egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned())),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut encoded = Vec::new();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &events,
        );
        assert_eq!(encoded, "a你\r".as_bytes());
    }

    #[test]
    fn typed_text_and_ime_drop_controls_and_visual_spoofing() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let events = [
            egui::Event::Text("ok\u{202e}hidden".to_owned()),
            egui::Event::Ime(egui::ImeEvent::Commit("你\u{1b}好".to_owned())),
        ];
        let mut encoded = Vec::new();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            false,
            &events,
        );
        assert_eq!(encoded, "okhidden你好".as_bytes());
        assert!(!encoded.contains(&0x1b));
    }

    #[test]
    fn alt_text_sends_escape_when_meta_sends_escape_is_set() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let events = [egui::Event::Text("x".to_owned())];
        let mut encoded = Vec::new();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            true,
            true,
            &events,
        );
        assert_eq!(encoded, b"\x1bx");

        encoded.clear();
        renderer.handle_keyboard_input(
            &egui::Context::default(),
            &mut encoded,
            &std::collections::HashSet::new(),
            false,
            0,
            false,
            0,
            0,
            false,
            false,
            false,
            false,
            true,
            &events,
        );
        assert_eq!(encoded, b"x");
    }

    #[test]
    fn kitty_thumbnail_samples_the_requested_crop_and_preserves_its_uvs() {
        use base64::Engine as _;
        let mut terminal = TerminalState::new(80, 24);
        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        let pixels = base64::engine::general_purpose::STANDARD.encode([255; 8 * 4 * 4]);
        terminal
            .kitty_graphics
            .parse_graphics_payload(&format!(
                "Ga=T,f=32,s=8,v=4,i=17,x=2,y=1,w=4,h=2,c=1,r=1;{pixels}"
            ))
            .unwrap();
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events: vec![egui::Event::PointerMoved(egui::pos2(1., 0.5))],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let (source, rect) = renderer
                .paint_kitty_image_layer(
                    &ctx,
                    ui.painter(),
                    &terminal,
                    &viewport,
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(160., 24.)),
                    2.,
                    1.,
                    KittyImageLayer::AboveText,
                )
                .unwrap();
            assert_eq!(rect.size(), egui::vec2(2., 1.));
            assert_eq!((source.width, source.height), (8, 4));
            assert!(std::sync::Arc::ptr_eq(
                &source.data,
                &terminal.kitty_graphics.get_image(17).unwrap().data
            ));
        });
        // The 4x2 crop fills a 2x1 cell. Sampling the whole 8x4 source as
        // though it filled that cell would lose half the detail on each axis.
        assert_eq!(renderer.texture_cache.bytes(), 4 * 2 * 4);
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Mesh(mesh) if mesh.vertices[0].uv == egui::pos2(0.25, 0.25)
                && mesh.vertices[2].uv == egui::pos2(0.75, 0.75)
                && mesh.vertices[2].pos - mesh.vertices[0].pos == egui::vec2(2., 1.))));
        output.textures_delta.clear();
    }

    #[test]
    fn kitty_held_paint_uses_published_pixels_after_live_replace_and_delete() {
        for operation in ["Ga=T,f=32,s=1,v=1,i=17;BQYH/w==", "Ga=d,d=A"] {
            let ctx = egui::Context::default();
            let mut terminal = TerminalState::new(80, 24);
            let mut renderer = TerminalRenderer::new(
                14.0,
                0.0,
                1.0,
                crate::config::ScrollbarVisibility::Always,
                crate::theme::Theme::default(),
            );
            terminal
                .kitty_graphics
                .parse_graphics_payload("Ga=T,f=32,s=1,v=1,i=17,c=16,r=8;AQID/w==")
                .unwrap();
            let viewport = renderer.projected_viewport(&mut terminal);
            let frame = renderer.published_kitty_graphics(&terminal, &viewport);
            terminal
                .kitty_graphics
                .parse_graphics_payload(operation)
                .unwrap();
            renderer.set_retained_graphics(frame);
            renderer.projected_kitty_rows_remaining = viewport
                .is_transformed()
                .then(|| projected_kitty_row_budget(viewport.rows()));
            let mut output = ctx.run_ui(Default::default(), |ui| {
                renderer.paint_kitty_image_layer(
                    &ctx,
                    ui.painter(),
                    &terminal,
                    &viewport,
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0)),
                    8.0,
                    16.0,
                    KittyImageLayer::AboveText,
                );
            });
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Mesh(mesh) if !mesh.indices.is_empty())));
            assert!(output.textures_delta.set.values().flatten().any(|delta| {
                let egui::ImageData::Color(image) = &delta.image;
                image.size == [1, 1] && image.pixels == [egui::Color32::from_rgb(1, 2, 3)]
            }));
            output.textures_delta.clear();
        }
    }

    #[test]
    fn kitty_z_layers_follow_the_protocol_cutoff() {
        let cutoff = KittyImageLayer::BACKGROUND_CUTOFF;
        assert!(KittyImageLayer::BelowCellBackgrounds.contains(cutoff - 1));
        assert!(KittyImageLayer::BelowText.contains(cutoff));
        assert!(KittyImageLayer::BelowText.contains(-1));
        assert!(KittyImageLayer::AboveText.contains(0));
        assert!(KittyImageLayer::AboveText.contains(i32::MAX));
    }

    #[test]
    fn actual_preedit_paint_and_candidate_stay_with_the_caret_owner() {
        const TOKEN: &str = "NATIVEPREEDITTOKEN";
        for dpi in [1.0, 1.25, 1.5] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(dpi);
            ctx.run_ui(Default::default(), |_| {})
                .drop_without_applying_deltas();
            for font in [10.0, 18.0, 32.0] {
                let line = font * 1.4;
                for placement in ["below", "above", "inline", "outside", "narrow"] {
                    for right_edge in [false, true] {
                        let height = if placement == "inline" || placement == "narrow" {
                            line
                        } else {
                            line * 4.0
                        };
                        let width = if placement == "narrow" { 64.0 } else { 640.0 };
                        let clip = egui::Rect::from_min_size(
                            egui::pos2(100.0, 100.0),
                            egui::vec2(width, height),
                        );
                        let y = match placement {
                            "above" => clip.bottom() - line,
                            "outside" => clip.bottom() + line,
                            _ => clip.top(),
                        };
                        let x = if right_edge {
                            clip.right() - 10.0
                        } else {
                            clip.left()
                        };
                        let caret =
                            egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(10.0, line));
                        let mut measured = None;
                        let mut output = ctx.run_ui(
                            egui::RawInput {
                                screen_rect: Some(egui::Rect::from_min_size(
                                    egui::Pos2::ZERO,
                                    egui::vec2(1000.0, 800.0),
                                )),
                                ..Default::default()
                            },
                            |ui| {
                                if let Some(paint) = preedit_paint(
                                    ui,
                                    caret,
                                    clip,
                                    TOKEN,
                                    TOKEN.chars().count(),
                                    font,
                                ) {
                                    measured = Some((
                                        paint.chip,
                                        paint.candidate,
                                        paint.origin,
                                        paint.galley.size(),
                                    ));
                                    paint.paint(ui.painter());
                                }
                            },
                        );
                        let texts: Vec<_> = output
                            .shapes
                            .iter()
                            .filter_map(|shape| {
                                if let egui::Shape::Text(text) = &shape.shape {
                                    Some((text.galley.text().to_owned(), shape.clip_rect))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        output.textures_delta.clear();
                        if placement == "outside" {
                            assert!(measured.is_none());
                            assert!(
                                texts.is_empty(),
                                "an offscreen owner must not acquire a detached composition"
                            );
                            continue;
                        }
                        let (chip, candidate, origin, size) = measured.unwrap();
                        assert!(
                            clip.contains_rect(chip),
                            "{dpi}/{font}/{placement}: {chip:?} outside {clip:?}"
                        );
                        assert!(
                            chip.contains_rect(candidate),
                            "candidate must belong to the painted composition"
                        );
                        assert_eq!(
                            texts.len(),
                            1,
                            "paint one real composition, not a duplicate token"
                        );
                        assert_eq!(texts[0].0, format!("➜ {TOKEN}"));
                        assert_eq!(texts[0].1, clip);
                        if placement == "below" {
                            assert!(chip.top() >= caret.bottom());
                        }
                        if placement == "above" {
                            assert!(chip.bottom() <= caret.top());
                        }
                        if placement == "inline" || placement == "narrow" {
                            assert!(chip.intersects(caret));
                        }
                        if placement != "narrow" {
                            assert!(clip.contains_rect(egui::Rect::from_min_size(origin, size)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn exact_single_line_preedit_fits_the_observed_chat_owner() {
        let ctx = egui::Context::default();
        let owner = egui::Rect::from_min_max(egui::pos2(330.0, 749.0), egui::pos2(932.0, 772.0));
        let caret = egui::Rect::from_min_max(egui::pos2(330.0, 749.0), egui::pos2(340.0, 772.0));
        let mut rects = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            if let Some(paint) = preedit_paint(
                ui,
                caret,
                owner,
                "NATIVEPREEDITTOKEN",
                "NATIVEPREEDITTOKEN".chars().count(),
                18.0,
            ) {
                rects = Some((paint.chip, paint.candidate));
                paint.paint(ui.painter());
            }
        });
        output.textures_delta.clear();
        let (chip, candidate) = rects.unwrap();
        assert!(owner.contains_rect(chip));
        assert!(owner.contains_rect(candidate));
        assert!(chip.intersects(caret));
    }

    #[test]
    fn preedit_candidate_uses_the_existing_model_character_cursor() {
        let ctx = egui::Context::default();
        let clip = egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(740.0, 123.0));
        let caret = egui::Rect::from_min_size(clip.min, egui::vec2(10.0, 23.0));
        let text = "你好x";
        let mut positions = Vec::new();
        for cursor in [0, 1, 2, 3, usize::MAX] {
            let mut measured = None;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                if let Some(paint) = preedit_paint(ui, caret, clip, text, cursor, 18.0) {
                    let expected = paint.galley.pos_from_cursor(egui::text::CCursor::new(
                        2 + cursor.min(text.chars().count()),
                    ));
                    measured = Some((paint.candidate, paint.origin.x + expected.left()));
                    paint.paint(ui.painter());
                }
            });
            output.textures_delta.clear();
            let (candidate, expected_x) = measured.unwrap();
            assert_eq!(candidate.left(), expected_x);
            assert!(clip.contains_rect(candidate));
            positions.push(candidate.left());
        }
        assert!(
            positions.windows(2).take(3).all(|pair| pair[0] < pair[1]),
            "middle CJK character cursors must not be replaced with the galley end"
        );
        assert_eq!(
            positions[3], positions[4],
            "a stale out-of-range cursor is clamped to the real text"
        );
    }

    #[test]
    fn integration_preedit_range_reaches_model_and_painted_candidate() {
        let ctx = egui::Context::default();
        let clip = egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(740.0, 123.0));
        let caret = egui::Rect::from_min_size(clip.min, egui::vec2(10.0, 23.0));
        let mut terminal = TerminalState::new(80, 24);
        let version = terminal.get_grid_version();
        let mut positions = Vec::new();
        for (range, expected_cursor) in [
            (Some(0..0), 0),
            (Some(1..1), 1),
            (Some(1..2), 2),
            (None, 3),
            (Some(0..4), 3),
            (Some(std::ops::Range { start: 2, end: 1 }), 3),
        ] {
            apply_terminal_preedit_event(
                &mut terminal,
                &egui::ImeEvent::Preedit {
                    text: "你好x".to_owned(),
                    active_range_chars: range,
                },
            );
            assert!(terminal.ime_enabled);
            assert_eq!(terminal.preedit_text, "你好x");
            assert_eq!(terminal.preedit_cursor, expected_cursor);
            let mut observed = None;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let paint = preedit_paint(
                    ui,
                    caret,
                    clip,
                    &terminal.preedit_text,
                    terminal.preedit_cursor,
                    18.0,
                )
                .expect("actual composition fits its owner");
                let cursor = paint
                    .galley
                    .pos_from_cursor(egui::text::CCursor::new(2 + expected_cursor));
                assert_eq!(paint.candidate.left(), paint.origin.x + cursor.left());
                assert!(paint.clip.contains_rect(paint.candidate));
                observed = Some(paint.candidate.left());
                paint.paint(ui.painter());
            });
            assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.text() == "➜ 你好x")));
            output.textures_delta.clear();
            positions.push(observed.unwrap());
        }
        assert!(
            positions[0] < positions[1]
                && positions[1] < positions[2]
                && positions[2] < positions[3]
        );
        assert_eq!(&positions[3..], &[positions[3]; 3]);
        apply_terminal_preedit_event(
            &mut terminal,
            &egui::ImeEvent::Preedit {
                text: String::new(),
                active_range_chars: Some(0..0),
            },
        );
        assert!(!terminal.ime_enabled);
        assert!(terminal.preedit_text.is_empty());
        assert_eq!(terminal.preedit_cursor, 0);
        assert_eq!(terminal.get_grid_version(), version);
    }

    #[test]
    fn renderer_candidate_anchors_the_actual_painted_composition() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            18.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.gpu_rendering = false;
        let mut terminal = TerminalState::new(64, 8);
        let mut baseline_rect = None;
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                baseline_rect = Some(
                    renderer
                        .render(
                            ui,
                            &mut terminal,
                            true,
                            true,
                            &crate::search::SearchState::default(),
                            &[],
                            &None,
                        )
                        .rect,
                );
            },
        )
        .drop_without_applying_deltas();
        let baseline_caret = renderer.last_ime_rect;
        terminal.set_preedit(
            "NATIVEPREEDITTOKEN".to_owned(),
            "NATIVEPREEDITTOKEN".chars().count(),
        );
        terminal.ime_enabled = true;
        let grid_version = terminal.get_grid_version();
        let mut composing_rect = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                composing_rect = Some(
                    renderer
                        .render(
                            ui,
                            &mut terminal,
                            true,
                            true,
                            &crate::search::SearchState::default(),
                            &[],
                            &None,
                        )
                        .rect,
                );
            },
        );
        let mut chips = Vec::new();
        let mut tokens = Vec::new();
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == Color32::from_rgb(231, 237, 253) => {
                    chips.push(rect.rect)
                }
                egui::Shape::Text(text) if text.galley.text() == "➜ NATIVEPREEDITTOKEN" => {
                    tokens.push(shape.clip_rect)
                }
                _ => {}
            }
        }
        let candidates: Vec<_> = output
            .viewport_output
            .values()
            .flat_map(|viewport| &viewport.commands)
            .filter_map(|command| {
                if let egui::ViewportCommand::IMERect(rect) = command {
                    Some(*rect)
                } else {
                    None
                }
            })
            .collect();
        output.textures_delta.clear();
        assert_eq!(chips.len(), 1);
        assert_eq!(tokens.len(), 1);
        assert_eq!(candidates, vec![renderer.last_ime_rect.unwrap()]);
        assert!(chips[0].contains_rect(candidates[0]));
        assert!(tokens[0].contains_rect(chips[0]));
        assert_eq!(terminal.preedit_text, "NATIVEPREEDITTOKEN");
        assert_eq!(
            composing_rect, baseline_rect,
            "preedit must not allocate canvas space"
        );
        assert_eq!(
            terminal.get_grid_version(),
            grid_version,
            "painting cannot mutate PTY cells"
        );
        terminal.preedit_text.clear();
        let mut restored_rect = None;
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                restored_rect = Some(
                    renderer
                        .render(
                            ui,
                            &mut terminal,
                            true,
                            true,
                            &crate::search::SearchState::default(),
                            &[],
                            &None,
                        )
                        .rect,
                );
            },
        )
        .drop_without_applying_deltas();
        assert_eq!(restored_rect, baseline_rect);
        assert_eq!(renderer.last_ime_rect, baseline_caret);
    }

    #[test]
    fn grid_position_clamps_to_grid_bounds() {
        let content_rect =
            egui::Rect::from_min_size(egui::pos2(12.0, 36.0), egui::vec2(800.0, 400.0));

        let (row, col) = grid_position_from_content(
            egui::pos2(2000.0, 2000.0),
            content_rect,
            8.0,
            20.0,
            100,
            20,
        );

        assert_eq!((row, col), (19, 99));
    }

    #[test]
    fn scrollbar_press_and_drag_keep_grab_point_with_mouse_reporting() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            4.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        let mut terminal = TerminalState::new(80, 14);
        for row in 0..120 {
            terminal.process_input(format!("session row {row:03}\r\n").as_bytes());
        }
        terminal.process_input(b"\x1b[?1000h\x1b[?1006h");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 240.0));
        let (_, track) = renderer.layout_rects(screen);
        let grab = TerminalRenderer::MIN_THUMB_HEIGHT - 3.0;
        let press = egui::pos2(track.center().x, track.bottom() - 3.0);
        let oldest = egui::pos2(press.x, track.top() + grab);
        for (phase, position) in [(0, press), (1, press), (2, oldest), (3, press), (4, press)] {
            let mut events = vec![egui::Event::PointerMoved(position)];
            if phase == 1 || phase == 4 {
                events.push(egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: phase == 1,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    renderer.render_in_rect(
                        ui,
                        &mut terminal,
                        true,
                        true,
                        true,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                        screen,
                    );
                },
            );
            output.textures_delta.clear();
            match phase {
                1 => {
                    assert!(renderer.dragging_scrollbar);
                    assert_eq!(terminal.scroll_offset, 0, "press must not center the thumb");
                }
                2 => assert_eq!(terminal.scroll_offset, terminal.scrollback_len()),
                3 => assert_eq!(terminal.scroll_offset, 0),
                4 => assert!(!renderer.dragging_scrollbar),
                _ => {}
            }
            assert!(!terminal.has_text_selection());
            assert!(renderer.cursor_move_input.is_empty());
        }
    }

    #[test]
    fn scrollbar_thumb_fits_tracks_shorter_than_its_normal_minimum() {
        let short_track = 23.15625;
        assert_eq!(
            TerminalRenderer::scrollbar_thumb_height(1, 100, short_track),
            short_track
        );
        assert_eq!(
            TerminalRenderer::scrollbar_thumb_height(1, 100, 100.0),
            TerminalRenderer::MIN_THUMB_HEIGHT
        );
        assert_eq!(TerminalRenderer::scrollbar_thumb_height(1, 100, 0.0), 0.0);
        assert_eq!(
            TerminalRenderer::scrollbar_thumb_height(1, 100, f32::NAN),
            0.0
        );
    }

    #[test]
    fn tiny_pane_layout_rects_do_not_escape_the_pane() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let pane = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(12.0, 10.0));
        let (content, scrollbar) = renderer.layout_rects(pane);

        for rect in [content, scrollbar] {
            assert!(rect.left() >= pane.left());
            assert!(rect.top() >= pane.top());
            assert!(rect.right() <= pane.right());
            assert!(rect.bottom() <= pane.bottom());
        }
    }

    #[test]
    fn visible_body_diagnostic_uses_production_renderer_and_withholds_blocked_frames() {
        const TARGET: &str = "E03CAPTURED ROW000017";
        fn render(
            ctx: &egui::Context,
            renderer: &mut TerminalRenderer,
            terminal: &mut TerminalState,
            enabled: bool,
            search: &crate::search::SearchState,
        ) -> egui::FullOutput {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    renderer.render(ui, terminal, enabled, false, search, &[], &None);
                },
            );
            out.textures_delta.clear();
            out
        }
        fn has_target(out: &egui::FullOutput) -> bool {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, n)| {
                    n.value() == Some(TARGET)
                        && n.description()
                            .is_some_and(|d| d.starts_with("Terminal submitted raw row;"))
                })
        }
        for mode in [
            "blocked-picker-modal",
            "offscreen",
            "alternate",
            "chat",
            "opacity",
            "smooth-scroll",
            "nonfinite-scroll",
            "preedit",
            "popup",
            "find",
            "images",
            "styled-space",
            "protected-space",
            "linked",
            "foreground",
            "background",
            "concealed",
            "overline",
            "wide-space",
            "native-buffer",
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut renderer = TerminalRenderer::new(
                14.0,
                2.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            renderer.gpu_rendering = false;
            let mut terminal = TerminalState::new(64, 8);
            terminal.process_input(format!("{TARGET}\r\n").as_bytes());
            let mut search = crate::search::SearchState::default();
            assert!(
                has_target(&render(&ctx, &mut renderer, &mut terminal, true, &search)),
                "{mode}: positive control"
            );
            match mode {
                "offscreen" => terminal.process_input("later\r\n".repeat(100).as_bytes()),
                "alternate" => terminal.process_input(b"\x1b[?1049hE03CAPTURED ROW000017\r\n"),
                "chat" => renderer.chat_mode = true,
                "opacity" => renderer.opacity = 0.5,
                "smooth-scroll" => renderer.scroll_pixel_offset = 1.0,
                "nonfinite-scroll" => renderer.scroll_pixel_offset = f32::NAN,
                "preedit" => terminal.preedit_text = "composition".to_owned(),
                "popup" => egui::Popup::open_id(&ctx, egui::Id::new("body-test-popup")),
                "find" => search.is_open = true,
                "styled-space" => terminal.process_batch(b"\x1b[1;12H\x1b[1m \x1b[0m"),
                "protected-space" => terminal.process_batch(b"\x1b[1;12H\x1b[1\"q \x1b[0\"q"),
                "foreground" => terminal.process_batch(b"\x1b[1;12H\x1b[31m \x1b[0m"),
                "background" => terminal.process_batch(b"\x1b[1;12H\x1b[44m \x1b[0m"),
                "concealed" => {
                    terminal.vt.screen.grid[0][11].flags.set_concealed(true);
                    terminal.process_batch(b"");
                    terminal.row_versions[0] = terminal.grid_version;
                    terminal.dirty_region.mark_row(0);
                }
                "overline" => {
                    terminal.vt.screen.grid[0][11].flags.set_overline(true);
                    terminal.process_batch(b"");
                    terminal.row_versions[0] = terminal.grid_version;
                    terminal.dirty_region.mark_row(0);
                }
                "wide-space" => {
                    terminal.vt.screen.grid[0][11].flags.set_wide(true);
                    terminal.process_batch(b"");
                    terminal.row_versions[0] = terminal.grid_version;
                    terminal.dirty_region.mark_row(0);
                }
                "linked" => terminal.process_batch(
                    format!("\x1b[H\x1b]8;;https://example.com/plain\x1b\\{TARGET}\x1b]8;;\x1b\\")
                        .as_bytes(),
                ),
                "native-buffer" => {
                    let frame = jterm_core::vim9::Vim9RenderFrame {
                        supported: true,
                        rows: 8,
                        columns: 64,
                        view: jterm_core::vim9::Vim9RenderRect {
                            row: 0,
                            column: 0,
                            rows: 8,
                            columns: 64,
                        },
                        ..Default::default()
                    };
                    assert!(crate::vim9_buffer::usable(&frame, 8, 64));
                    renderer.native_vim9_frame = Some(std::sync::Arc::new(frame));
                }
                "images" => {
                    terminal
                        .kitty_graphics
                        .parse_graphics_payload_at("Ga=T,f=32,s=1,v=1,i=17;AQIDBA==", 0, 0)
                        .unwrap();
                    assert!(!terminal.kitty_graphics.get_placements().is_empty());
                }
                _ => {}
            }
            assert!(
                !has_target(&render(
                    &ctx,
                    &mut renderer,
                    &mut terminal,
                    mode != "blocked-picker-modal",
                    &search
                )),
                "{mode}: stale or hidden body exposed"
            );
        }
    }

    #[test]
    fn visible_body_ordinary_printed_spaces_match_submitted_ascii_cells() {
        for (payload, expected) in [("A B", "A B"), ("A  B", "A  B"), ("  A B   ", "  A B")] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut renderer = TerminalRenderer::new(
                14.0,
                2.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            renderer.gpu_rendering = false;
            let mut terminal = TerminalState::new(64, 8);
            terminal.process_batch(format!("{payload}\r\n").as_bytes());
            assert!(terminal.vt.screen.grid[0]
                .iter()
                .any(|cell| cell.character == ' '
                    && cell.flags != crate::terminal::StyleFlags::new()));
            renderer.configure_glass_presentation(false, &terminal, 200.0);
            assert!(
                renderer.chat_mode
                    && !renderer.glass_chat_requested
                    && !renderer.chat_command_bubbles
            );
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    renderer.render(
                        ui,
                        &mut terminal,
                        true,
                        false,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                    );
                },
            );
            out.textures_delta.clear();
            assert!(
                out.platform_output
                    .accesskit_update
                    .as_ref()
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.value() == Some(expected)
                        && node
                            .description()
                            .is_some_and(|description| description
                                .starts_with("Terminal submitted raw row;"))),
                "{payload:?}"
            );
        }
    }

    #[test]
    fn visible_body_uses_logical_role_not_shared_prompt_docking_flag() {
        const TARGET: &str = "DOCKED BLOCK ORDINARY SPACES";
        for (chat, fallback, explicit_rgb, expose) in [
            (false, false, false, true),
            (false, true, false, true),
            (true, false, false, false),
            (true, true, false, false),
            (false, false, true, false),
            (false, true, true, false),
        ] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut renderer = TerminalRenderer::new(
                14.0,
                2.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            renderer.gpu_rendering = false;
            let mut terminal = TerminalState::new(64, 40);
            terminal.process_batch(format!("{TARGET}\r\n").as_bytes());
            if fallback {
                terminal.process_batch(b"\x1b]133;A\x07$ \x1b]133;B\x07");
                for _ in 0..20 {
                    terminal.process_batch(b"input\r\n");
                }
            }
            if explicit_rgb {
                let [r, g, b] = jterm_core::reference_shell::color::CHROME_TEXT;
                terminal
                    .process_batch(format!("\x1b[1;7H\x1b[38;2;{r};{g};{b}m \x1b[0m").as_bytes());
            }
            renderer.configure_glass_presentation(chat, &terminal, 200.0);
            assert_eq!(renderer.glass_chat_requested, chat);
            assert_eq!(renderer.chat_command_bubbles, chat);
            assert_eq!(renderer.chat_mode, !fallback, "fixturefallback");
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    renderer.render(
                        ui,
                        &mut terminal,
                        true,
                        false,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                    );
                },
            );
            out.textures_delta.clear();
            let found = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| {
                    node.value() == Some(TARGET)
                        && node
                            .description()
                            .is_some_and(|d| d.starts_with("Terminal submitted raw row;"))
                });
            assert_eq!(
                found, expose,
                "chat={chat} fallback={fallback} explicit_rgb={explicit_rgb}"
            );
        }
    }

    #[test]
    fn badge_display_words_do_not_depend_on_symbol_font_coverage() {
        assert_eq!(block_badge_display_text("✓ 743ms"), "OK 743ms");
        assert_eq!(block_badge_display_text("✗ exit:101"), "Fail exit:101");
        assert_eq!(block_badge_display_text("▶ 2.4s"), "Run 2.4s");
        assert_eq!(block_badge_display_text("↻ Background"), "Background");
        assert_eq!(block_badge_display_text("? exit:?"), "? exit:?");
    }

    #[test]
    fn block_action_control_exposes_one_accessible_click_and_owns_focus() {
        use std::cell::Cell;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let id = egui::Id::new("test-block-actions");
        let clicked = Cell::new(false);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 80.0),
            )),
            ..Default::default()
        };
        let render = |ui: &mut Ui| {
            let rect = egui::Rect::from_min_size(egui::pos2(8.0, 8.0), egui::vec2(24.0, 24.0));
            clicked.set(
                block_action_button(ui, id, rect, false, "Block actions for cargo test; failed")
                    .clicked(),
            );
        };
        let mut output = ctx.run_ui(input.clone(), render);
        output.textures_delta.clear();
        let node = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(node_id, node)| (*node_id == id.accesskit_id()).then_some(node))
            .unwrap();
        assert_eq!(node.role(), egui::accesskit::Role::Button);
        assert_eq!(node.label(), Some("Block actions for cargo test; failed"));
        assert!(node.supports_action(egui::accesskit::Action::Focus));
        assert!(node.supports_action(egui::accesskit::Action::Click));
        for action in [
            egui::accesskit::Action::Click,
            egui::accesskit::Action::Focus,
        ] {
            let mut next = input.clone();
            next.events.push(egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: id.accesskit_id(),
                    data: None,
                },
            ));
            let mut output = ctx.run_ui(next, render);
            output.textures_delta.clear();
            assert!(block_action_has_focus(&ctx));
            if action == egui::accesskit::Action::Click {
                assert!(clicked.get());
                assert_eq!(output.platform_output.events.len(), 1);
            }
        }
        ctx.memory_mut(|memory| memory.surrender_focus(id));
        let mut output = ctx.run_ui(input, |_| {});
        output.textures_delta.clear();
        assert!(
            !block_action_has_focus(&ctx),
            "a stale focus marker must not block the shell"
        );
    }
    #[test]
    fn action_lane_claims_same_batch_pointer_and_keyboard_without_stale_targets() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("same-batch-block-actions");
        let rect = egui::Rect::from_min_size(egui::pos2(8.0, 8.0), egui::vec2(24.0, 20.0));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 80.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input.clone(), |ui| {
            block_action_button(ui, id, rect, false, "Block actions");
        });
        output.textures_delta.clear();
        let mut pressed = input.clone();
        pressed.events = vec![
            egui::Event::PointerMoved(rect.center()),
            egui::Event::PointerButton {
                pos: rect.center(),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut output = ctx.run_ui(pressed, |ui| {
            assert!(
                block_action_has_focus(ui.ctx()),
                "the prepass must claim Enter before pointer focus is rendered"
            );
        });
        output.textures_delta.clear();
        let mut output = ctx.run_ui(input.clone(), |_| {});
        output.textures_delta.clear();
        let mut stale = input;
        stale.events.push(egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Focus,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: id.accesskit_id(),
                data: None,
            },
        ));
        let mut output = ctx.run_ui(stale, |ui| {
            assert!(
                !block_action_has_focus(ui.ctx()),
                "offscreen controls expire rather than accumulating focus markers"
            );
        });
        output.textures_delta.clear();
    }

    #[test]
    fn action_menu_closes_when_its_card_leaves_the_viewport() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let terminal = crate::terminal::TerminalState::new(40, 8);
        let popup = egui::Id::new("offscreen-block-popup");
        renderer.context_block_id = Some("offscreen".to_owned());
        renderer.context_action_popup = Some(popup);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 160.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                egui::Popup::open_id(ui.ctx(), popup);
                renderer.show_block_action_rail(ui, &terminal, &[], rect, rect, 20.0, 8, true);
                assert!(!egui::Popup::is_id_open(ui.ctx(), popup));
            },
        );
        output.textures_delta.clear();
        assert!(renderer.context_block_id.is_none());
        assert!(renderer.context_action_popup.is_none());
    }

    #[test]
    fn native_columns_do_not_follow_prompt_presentation_fallback() {
        let mut renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.char_width = 8.0;
        renderer.line_height = 20.0;
        renderer.block_mode = true;
        let available = egui::vec2(102.0, 104.0);
        let native = renderer.grid_dimensions(available);
        let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, available);
        for chat in [false, true] {
            renderer.glass_chat_requested = chat;
            for fallback in [false, true] {
                renderer.continuous_block = fallback;
                assert_eq!(
                    renderer.grid_dimensions(available),
                    native,
                    "same saved mode/font/bounds must keep native columns"
                );
            }
        }
        renderer.glass_chat_requested = false;
        renderer.continuous_block = false;
        let docked = renderer.layout_rects(pane).0;
        renderer.continuous_block = true;
        let fallback = renderer.layout_rects(pane).0;
        assert!(
            fallback.left() < docked.left(),
            "paint-only fallback remains unchanged"
        );
        assert_eq!(
            renderer.grid_dimensions(egui::vec2(118.0, 104.0)).0,
            native.0 + 2,
            "an explicit owner resize still changes native columns"
        );
    }

    #[test]
    fn block_gutter_moves_column_zero_and_grid_size_together() {
        let mut renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.char_width = 8.0;
        renderer.line_height = 20.0;
        let available = egui::vec2(102.0, 104.0);
        let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, available);

        renderer.block_mode = true;
        let (with_content, _) = renderer.layout_rects(pane);
        assert_eq!(renderer.grid_dimensions(available), (10, 5));
        assert_eq!(with_content.left(), 2.0 + BLOCK_GUTTER_WIDTH);
        assert_eq!(with_content.width(), 82.0);

        // Compact is paint density only: toggling it cannot resize the PTY.
        renderer.block_compact = true;
        assert_eq!(renderer.grid_dimensions(available), (10, 5));
        assert_eq!(renderer.layout_rects(pane).0, with_content);

        // Disabling Block Mode removes the layout-owned gutter and recovers
        // the layout-owned stripe band. Mouse/cursor/Kitty all consume this
        // same content rect, so there is no independent coordinate offset.
        renderer.block_mode = false;
        let (without_content, _) = renderer.layout_rects(pane);
        assert_eq!(renderer.grid_dimensions(available), (11, 5));
        assert_eq!(without_content.left(), 2.0);
        assert_eq!(without_content.right(), with_content.right());
    }

    #[test]
    fn compact_gutter_keeps_pty_cursor_and_pointer_aligned_across_pane_widths() {
        let mut renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.line_height = 20.0;
        // Sidebar open/closed and split-pane offsets must only affect the
        // available rectangle, never introduce a second text-origin offset.
        for char_width in [7.0, 8.5, 14.0] {
            renderer.char_width = char_width;
            for width in [80.0, 180.0, 360.0, 1000.0, 1390.0] {
                for left in [0.0, 240.0, 700.0] {
                    for (block, chat) in [(false, false), (true, false), (true, true)] {
                        renderer.block_mode = block;
                        renderer.chat_mode = chat;
                        let pane = egui::Rect::from_min_size(
                            egui::pos2(left, 80.0),
                            egui::vec2(width, 400.0),
                        );
                        let (content, _) = renderer.layout_rects(pane);
                        let (cols, rows) = renderer.grid_dimensions(pane.size());
                        assert_eq!(cols, (content.width() / char_width).floor() as usize);
                        assert_eq!(content.left() - pane.left(), if block { 10.0 } else { 2.0 });
                        assert_eq!(pane.right() - content.right(), 10.0);
                        let mut terminal = TerminalState::new(cols, rows);
                        terminal.on_resize(cols, rows);
                        assert_eq!(terminal.vt.screen.grid.row_len(), cols);
                        for col in [0, cols / 2, cols - 1] {
                            let cell = cursor_rect(content, 0, col, char_width, 20.0);
                            assert_eq!(
                                grid_position_from_content(
                                    cell.center(),
                                    content,
                                    char_width,
                                    20.0,
                                    cols,
                                    rows,
                                ),
                                (0, col)
                            );
                            assert!(cell.left() >= content.left() - 0.5);
                            assert!(cell.right() <= content.right() + 0.5);
                        }
                        let before = renderer.layout_rects(pane);
                        renderer.block_compact = !renderer.block_compact;
                        assert_eq!(renderer.layout_rects(pane), before);
                    }
                }
            }
        }
    }

    #[test]
    fn fallback_cards_keep_stripe_selection_and_context_menu_in_block_and_chat() {
        for chat in [false, true] {
            let ctx = egui::Context::default();
            let mut renderer = TerminalRenderer::new(
                14.0,
                2.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            renderer.chat_mode = chat;
            renderer.gpu_rendering = false;
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 240.0));
            let mut terminal = TerminalState::new(40, 12);
            terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=done\x07echo hi\r\n\x1b]133;C;jsh_id=done;cmdline_url=echo%20hi\x07hi\r\n\x1b]133;D;0;jsh_id=done\x07\r\n\x1b]133;A\x07$ ");
            let record_id = terminal
                .command_records()
                .iter()
                .find(|record| record.complete)
                .unwrap()
                .id
                .clone();
            let mut stripe = None;
            for (button, pressed) in [
                (None, false),
                (Some(egui::PointerButton::Primary), true),
                (Some(egui::PointerButton::Primary), false),
                (Some(egui::PointerButton::Secondary), true),
                (Some(egui::PointerButton::Secondary), false),
            ] {
                let events = button.map_or_else(Vec::new, |button| {
                    vec![
                        egui::Event::PointerMoved(stripe.unwrap()),
                        egui::Event::PointerButton {
                            pos: stripe.unwrap(),
                            button,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]
                });
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let policy = crate::terminal::ProjectionPolicy::default();
                        let viewport = terminal.projected_viewport_with_state(
                            HistoryProjection::identity(),
                            true,
                            &policy,
                            &mut crate::terminal::ProjectionViewState::default(),
                        );
                        let entries = renderer
                            .block_chrome_snapshot(
                                &terminal,
                                &viewport,
                                terminal.vt.screen.grid.rows(),
                            )
                            .unwrap();
                        let entry = entries.iter().find(|entry| entry.id == record_id).unwrap();
                        assert!(
                            entry.metadata_row.is_none(),
                            "fixture must exercise the raw fallback"
                        );
                        renderer.set_projection_frame(&terminal, viewport, &policy);
                        renderer.render(
                            ui,
                            &mut terminal,
                            true,
                            true,
                            &crate::search::SearchState::default(),
                            &[],
                            &None,
                        );
                        let content = renderer.last_content_rect.unwrap();
                        stripe = Some(egui::pos2(
                            content.left() - 4.0,
                            content.top() + renderer.line_height * 1.5,
                        ));
                    },
                );
                output.textures_delta.clear();
                if button.is_some() && pressed {
                    assert!(
                        matches!(&renderer.block_click, Some(crate::block_mode::BlockClick::Select { record_id: id, .. }) if id == &record_id)
                    );
                }
                if button == Some(egui::PointerButton::Secondary) && !pressed {
                    assert!(egui::Popup::is_any_open(&ctx));
                }
            }
        }
    }

    #[test]
    fn selected_fallback_keyboard_menu_uses_full_context_menu_and_revalidates_target() {
        for chat in [false, true] {
            for (selected, enabled, focused, expired) in [
                (false, true, true, false),
                (true, true, true, false),
                (true, false, true, false),
                (true, true, false, false),
                (true, true, true, true),
            ] {
                let opens = selected && enabled && focused && !expired;
                let ctx = egui::Context::default();
                ctx.enable_accesskit();
                let mut renderer = TerminalRenderer::new(
                    14.0,
                    2.0,
                    1.0,
                    crate::config::ScrollbarVisibility::Auto,
                    crate::theme::Theme::default(),
                );
                renderer.chat_mode = chat;
                renderer.gpu_rendering = false;
                let mut terminal = TerminalState::new(60, 20);
                terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=done\x07echo hi\r\n\x1b]133;C;jsh_id=done;cmdline_url=echo%20hi\x07hi\r\n\x1b]133;D;0;jsh_id=done\x07\r\n\x1b]133;A\x07$ ");
                let id = terminal
                    .command_records()
                    .iter()
                    .find(|record| record.complete)
                    .unwrap()
                    .id
                    .clone();
                if selected {
                    renderer.set_block_selection(Some(&crate::block_mode::BlockSelection::single(
                        "test".into(),
                        id.clone(),
                    )));
                }
                // A dismissed metadata-header menu must not retire the new
                // raw keyboard menu during the action-rail cleanup pass.
                renderer.context_action_popup = Some(egui::Id::new("dismissed-header-menu"));
                renderer.request_block_context_menu(
                    &terminal,
                    id,
                    if expired {
                        u64::MAX
                    } else {
                        ctx.cumulative_frame_nr()
                    },
                );
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 1200.0));
                for pass in 0..3 {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events: if opens && pass == 2 {
                                vec![egui::Event::Key {
                                    key: egui::Key::Enter,
                                    physical_key: None,
                                    pressed: true,
                                    repeat: false,
                                    modifiers: egui::Modifiers::NONE,
                                }]
                            } else {
                                Vec::new()
                            },
                            ..Default::default()
                        },
                        |ui| {
                            let policy = crate::terminal::ProjectionPolicy::default();
                            let viewport = terminal.projected_viewport_with_state(
                                HistoryProjection::identity(),
                                true,
                                &policy,
                                &mut crate::terminal::ProjectionViewState::default(),
                            );
                            renderer.set_projection_frame(&terminal, viewport, &policy);
                            renderer.render_in_rect(
                                ui,
                                &mut terminal,
                                enabled,
                                focused,
                                true,
                                &crate::search::SearchState::default(),
                                &[],
                                &None,
                                screen,
                            );
                        },
                    );
                    output.textures_delta.clear();
                    assert!(
                        !renderer.block_context_menu_requested(ctx.cumulative_frame_nr()),
                        "request consumed once"
                    );
                    assert_eq!(egui::Popup::is_any_open(&ctx), opens && pass < 2);
                    if opens && pass == 2 {
                        assert!(
                            matches!(
                                &renderer.block_menu_action,
                                Some(crate::block_mode::BlockMenuRequest {
                                    action: crate::block_mode::BlockMenuAction::Review,
                                    ..
                                })
                            ),
                            "Enter activates the focused real menu item"
                        );
                    }
                    if opens && pass < 2 {
                        assert!(
                            block_action_has_focus(&ctx),
                            "open keyboard menu must own keyboard input"
                        );
                        let labels: Vec<_> = output
                            .platform_output
                            .accesskit_update
                            .as_ref()
                            .unwrap()
                            .nodes
                            .iter()
                            .filter_map(|(_, node)| node.label())
                            .collect();
                        assert!(
                            labels.contains(&"Run Again"),
                            "full replay menu available on pass {pass}: {labels:?}"
                        );
                        assert!(
                            labels.iter().any(|label| label.starts_with("Advanced")),
                            "same advanced agent/JSON submenu is retained: {labels:?}"
                        );
                    }
                    output.textures_delta.clear();
                }
            }
        }
    }

    #[test]
    fn command_header_hit_spans_wrapped_rows_and_stops_at_same_row_output() {
        // A pending-wrap prompt/command anchor normalizes onto the next
        // physical row instead of turning the clipped row into a fake header.
        assert_eq!(normalized_block_anchor(10, 8, 8), (11, 0));

        let wrapped_multiline = Some(((100, 2), (103, 4)));
        assert!(!block_header_contains(wrapped_multiline, (100, 1)));
        assert!(block_header_contains(wrapped_multiline, (100, 2)));
        assert!(block_header_contains(wrapped_multiline, (101, 0)));
        assert!(block_header_contains(wrapped_multiline, (102, 7)));
        assert!(block_header_contains(wrapped_multiline, (103, 3)));
        assert!(!block_header_contains(wrapped_multiline, (103, 4)));

        let same_row_output = Some(((40, 0), (40, 12)));
        assert!(block_header_contains(same_row_output, (40, 11)));
        assert!(!block_header_contains(same_row_output, (40, 12)));
        assert!(!block_header_contains(None, (40, 0)));

        let background = semantic_block_header_range(
            false,
            true,
            crate::terminal::BufferAnchor {
                line_id: 50,
                column: 3,
            },
            None,
            Some(crate::terminal::BufferAnchor {
                line_id: 50,
                column: 3,
            }),
            8,
        );
        assert!(block_header_contains(background, (50, 0)));
        assert!(block_header_contains(background, (50, 7)));
        assert!(!block_header_contains(background, (51, 0)));
        assert_eq!(
            block_press_gesture(egui::Modifiers::NONE, true),
            Some(crate::block_mode::BlockSelectionGesture::Plain),
            "plain background first-row clicks select the card"
        );
        assert_eq!(
            block_press_gesture(egui::Modifiers::NONE, false),
            None,
            "later background output rows keep native text interaction"
        );
        assert_eq!(
            semantic_block_header_range(
                false,
                false,
                crate::terminal::BufferAnchor {
                    line_id: 50,
                    column: 3,
                },
                None,
                None,
                8,
            ),
            None,
            "live background output is terminal-owned"
        );
    }

    #[test]
    fn ask_agent_menu_preflight_matches_background_and_command_contract() {
        use crate::agent::context::block_agent_context_disabled_reason as reason;

        assert_eq!(reason(None, false, false, None, None), None);
        assert_eq!(
            reason(None, false, true, None, None),
            Some("The shell omitted or truncated the command metadata")
        );
        assert_eq!(
            reason(Some("echo ok"), false, false, Some("/tmp"), None),
            Some("Exact command metadata is required")
        );
        assert_eq!(
            reason(Some("echo ok"), true, false, Some("/tmp"), None),
            None,
            "unknown output must not false-disable a journal-recoverable block"
        );
    }

    #[test]
    fn whole_block_gesture_and_target_are_owned_at_mouse_down() {
        let shift = egui::Modifiers {
            shift: true,
            ..egui::Modifiers::NONE
        };
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..egui::Modifiers::NONE
        };
        assert_eq!(
            block_press_gesture(shift, false),
            Some(crate::block_mode::BlockSelectionGesture::Extend)
        );
        assert_eq!(
            block_press_gesture(ctrl_shift, false),
            Some(crate::block_mode::BlockSelectionGesture::Toggle)
        );
        assert_eq!(
            block_press_gesture(egui::Modifiers::NONE, true),
            Some(crate::block_mode::BlockSelectionGesture::Plain)
        );
        assert_eq!(block_press_gesture(egui::Modifiers::NONE, false), None);

        let press = BlockPrimaryPress {
            terminal: 7,
            record_id: "block-a".into(),
            gesture: block_press_gesture(shift, false).expect("shift owns press"),
        };
        // Releasing Shift and moving over another card cannot change either
        // field because release routing consumes this owned snapshot.
        assert_eq!(press.record_id, "block-a");
        assert_eq!(
            press.gesture,
            crate::block_mode::BlockSelectionGesture::Extend
        );

        let pressed_a = context_target_after_pointer_frame(None, true, Some("block-a"));
        let released_over_b = context_target_after_pointer_frame(pressed_a, false, Some("block-b"));
        assert_eq!(released_over_b.as_deref(), Some("block-a"));
        assert_eq!(
            context_target_after_pointer_frame(released_over_b, true, None),
            None,
            "a new background press cancels the stale menu target"
        );
    }

    #[test]
    fn app_mouse_surface_excludes_finished_rows_gutter_and_scrollbar() {
        let mut terminal = TerminalState::new(20, 8);
        terminal.process_input(b"pre-zone history\r\n");
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=done\x07echo ok\r\n");
        terminal.process_input(
            b"\x1b]133;C;jsh_id=done;cmdline_url=echo%20ok\x07output\r\n\x1b]133;D;0;jsh_id=done\x07\r\n",
        );
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=live\x07");
        terminal.process_input(b"\x1b[?1000h");

        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        renderer.char_width = 8.0;
        renderer.line_height = 20.0;
        renderer.last_content_rect = Some(egui::Rect::from_min_size(
            egui::pos2(10.0, 10.0),
            egui::vec2(160.0, 160.0),
        ));
        let point_for = |row: usize| egui::pos2(14.0, 20.0 * row as f32 + 20.0);
        let done_row = terminal
            .buffer_anchor_to_viewport(
                terminal
                    .command_record("done")
                    .expect("finished block")
                    .prompt_start,
            )
            .expect("finished row visible")
            .0;
        let output_row = terminal
            .buffer_anchor_to_viewport(
                terminal
                    .command_record("done")
                    .expect("finished block")
                    .output_start
                    .expect("output anchor"),
            )
            .expect("output row visible")
            .0;
        let live_row = terminal
            .buffer_anchor_to_viewport(
                terminal
                    .command_record("live")
                    .expect("live prompt")
                    .prompt_start,
            )
            .expect("live row visible")
            .0;

        // One predicate is shared by primary, secondary, middle and wheel in
        // main.rs, so the finished result cannot diverge by input kind.
        let pre_zone = point_for(0);
        assert!(!renderer.pointer_app_mouse_eligible(&terminal, pre_zone));
        assert_eq!(
            local_selection_capture_after_press(
                None,
                99,
                terminal.is_mouse_enabled()
                    && renderer.pointer_app_mouse_eligible(&terminal, pre_zone),
                true,
                true,
                true,
                false,
            ),
            Some(99),
            "mouse mode must not leave pre-zone history owned by neither app nor local selection"
        );
        assert!(!renderer.pointer_app_mouse_eligible(&terminal, point_for(done_row)));
        assert!(renderer.pointer_app_mouse_eligible(&terminal, point_for(live_row)));
        assert_eq!(
            local_selection_capture_after_press(
                None,
                99,
                terminal.is_mouse_enabled()
                    && renderer.pointer_app_mouse_eligible(&terminal, point_for(live_row)),
                true,
                true,
                true,
                false,
            ),
            None,
            "the live card remains application-owned in mouse mode"
        );
        assert!(!renderer.pointer_link_eligible(&terminal, point_for(done_row)));
        assert!(renderer.pointer_link_eligible(&terminal, point_for(output_row)));
        assert!(renderer.pointer_link_eligible(&terminal, point_for(live_row)));
        assert!(!renderer.pointer_is_finished_block_output(&terminal, point_for(done_row)));
        assert!(renderer.pointer_is_finished_block_output(&terminal, point_for(output_row)));
        assert!(!renderer.pointer_is_finished_block_output(&terminal, point_for(live_row)));
        assert!(!renderer
            .pointer_app_mouse_eligible(&terminal, egui::pos2(5.0, point_for(live_row).y),));
        assert!(!renderer
            .pointer_app_mouse_eligible(&terminal, egui::pos2(175.0, point_for(live_row).y),));

        let unzoned_primary = TerminalState::new(20, 8);
        assert!(
            renderer.pointer_app_mouse_eligible(&unzoned_primary, point_for(0)),
            "a primary grid without a usable OSC 133 partition falls back to terminal ownership"
        );
        assert!(renderer.pointer_link_eligible(&unzoned_primary, point_for(0)));

        renderer.block_mode = false;
        assert!(renderer.pointer_app_mouse_eligible(&terminal, point_for(done_row)));
        assert!(renderer.pointer_link_eligible(&terminal, point_for(done_row)));
        renderer.block_mode = true;

        terminal.process_input(b"\x1b[?1049h");
        assert!(renderer.pointer_app_mouse_eligible(&terminal, point_for(0)));
        assert!(renderer.pointer_link_eligible(&terminal, point_for(0)));
        assert!(!renderer.pointer_link_eligible(&terminal, egui::pos2(5.0, 20.0)));
    }

    #[test]
    fn live_app_mouse_surface_keeps_visible_output_below_a_cursor_up() {
        let mut terminal = TerminalState::new(20, 14);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B;jsh_id=live\x07run\r\n\x1b]133;C;jsh_id=live;cmdline_url=run\x07",
        );
        terminal.process_input(b"0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\x1b[7A");
        let output_start = terminal
            .command_record("live")
            .and_then(|record| record.output_start)
            .expect("running output anchor");
        let extent = terminal
            .primary_content_extent_from(output_start)
            .expect("visible running output extent");
        let cursor_line = terminal
            .total_lines_scrolled
            .saturating_add(terminal.get_cursor_pos().0 as u64);
        assert!(extent > cursor_line.saturating_add(3));

        let mut renderer = TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        renderer.char_width = 8.0;
        renderer.line_height = 20.0;
        renderer.last_content_rect = Some(egui::Rect::from_min_size(
            egui::pos2(10.0, 10.0),
            egui::vec2(160.0, 280.0),
        ));
        let extent_row = terminal
            .buffer_anchor_to_viewport(crate::terminal::BufferAnchor {
                line_id: extent,
                column: 0,
            })
            .expect("extent remains visible")
            .0;
        assert!(renderer.pointer_app_mouse_eligible(
            &terminal,
            egui::pos2(14.0, 20.0 * extent_row as f32 + 20.0),
        ));
    }

    #[test]
    fn adjacent_block_cards_share_four_and_two_pixel_seams_at_every_font_scale() {
        for line_height in [8.0, 14.0, 20.0, 32.0, 48.0] {
            for (compact, expected) in [(false, 4.0), (true, 2.0)] {
                let content = egui::Rect::from_min_size(
                    egui::pos2(10.0, 0.0),
                    egui::vec2(640.0, line_height * 8.0),
                );
                let span = crate::block_mode::VisibleBlockSpan {
                    record_index: 0,
                    first_row: 0,
                    last_row: 2,
                    starts_in_viewport: true,
                    ends_in_viewport: true,
                };
                let first = block_card_geometry(content, span, line_height, compact, true).unwrap();
                let second = block_card_geometry(
                    content,
                    crate::block_mode::VisibleBlockSpan {
                        record_index: 1,
                        first_row: 3,
                        last_row: 5,
                        ..span
                    },
                    line_height,
                    compact,
                    true,
                )
                .unwrap();
                assert_eq!(second.rect.top() - first.rect.bottom(), expected);
                assert_eq!(first.rect.left(), content.left());
                assert_eq!(first.rect.right(), content.right());
            }
        }
    }

    #[test]
    fn card_geometry_preserves_real_edges_and_seals_only_visible_live_targets() {
        let content = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(200.0, 200.0));
        let open_tail = crate::block_mode::VisibleBlockSpan {
            record_index: 4,
            first_row: 0,
            last_row: 2,
            starts_in_viewport: true,
            ends_in_viewport: false,
        };
        let geometry =
            block_card_geometry(content, open_tail, 20.0, false, false).expect("card geometry");
        assert_eq!(geometry.rect.left(), content.left());
        assert_eq!(geometry.rect.right(), content.right());
        assert_eq!(geometry.rect.top(), 22.0);
        assert_eq!(geometry.rect.bottom(), 80.0);
        assert_eq!(geometry.rounding.nw, BLOCK_CARD_NORMAL_RADIUS);
        assert_eq!(geometry.rounding.se, 0, "clipping is not a real bottom");
        assert!(!geometry.bottom_closed);

        let idle_span = crate::block_mode::visible_live_block_span(4, 100, 100, 100, 10)
            .expect("idle live span");
        let live = block_card_geometry(content, idle_span, 20.0, false, idle_span.ends_in_viewport)
            .expect("live card geometry");
        assert_eq!(live.rect.bottom(), 138.0);
        assert_eq!(live.rounding.se, BLOCK_CARD_NORMAL_RADIUS);
        assert!(live.bottom_closed);

        let clipped_live_span = crate::block_mode::visible_live_block_span(4, 100, 108, 104, 4)
            .expect("clipped live span");
        let clipped_live = block_card_geometry(
            content,
            clipped_live_span,
            20.0,
            false,
            clipped_live_span.ends_in_viewport,
        )
        .expect("clipped live geometry");
        assert_eq!(clipped_live.rect.bottom(), 100.0);
        assert_eq!(clipped_live.rounding.se, 0);
        assert!(!clipped_live.bottom_closed);

        let clipped_top = crate::block_mode::VisibleBlockSpan {
            record_index: 3,
            first_row: 0,
            last_row: 1,
            starts_in_viewport: false,
            ends_in_viewport: true,
        };
        let compact = block_card_geometry(content, clipped_top, 20.0, true, true)
            .expect("compact clipped card");
        assert_eq!(compact.rect.top(), content.top());
        assert_eq!(compact.rect.bottom(), 59.0);
        assert_eq!(compact.rounding.nw, 0);
        assert_eq!(compact.rounding.se, BLOCK_CARD_COMPACT_RADIUS);
    }

    #[test]
    fn collapsed_summary_label_stops_short_of_the_card_border() {
        let content = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(400.0, 200.0));
        // A collapsed block whose summary is the card's last, rounded row.
        let span = crate::block_mode::VisibleBlockSpan {
            record_index: 1,
            first_row: 0,
            last_row: 3,
            starts_in_viewport: true,
            ends_in_viewport: true,
        };
        let card = block_card_geometry(content, span, 20.0, false, true).expect("card geometry");
        let (row_top, row_height) = snapped_span(content.top(), 3, 20.0);
        let center_y = row_top + row_height * 0.5;
        let clip = collapsed_summary_clip(content, center_y, row_height, 12.0).expect("room");
        // Thickest border (active selection) is 2px, centered on the edge.
        assert!(clip.right() <= card.rect.right() - 2.0);
        assert_eq!(clip.right(), content.right() - 12.0);
        assert_eq!(clip.left(), content.left());
        assert_eq!((clip.top(), clip.bottom()), (row_top, row_top + row_height));

        let narrow = egui::Rect::from_min_size(content.min, egui::vec2(24.0, 200.0));
        assert!(collapsed_summary_clip(narrow, center_y, row_height, 12.0).is_none());
    }

    #[test]
    fn selected_stripe_stays_inside_the_layout_owned_gutter() {
        let card = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 40.0));
        let normal = block_stripe_rect(card, crate::block_mode::GUTTER_STRIPE_WIDTH);
        let selected = block_stripe_rect(card, crate::block_mode::GUTTER_STRIPE_SELECTED_WIDTH);
        assert_eq!(normal.width(), 3.0);
        assert_eq!(selected.width(), 4.0);
        for stripe in [normal, selected] {
            assert_eq!(stripe.right(), card.left());
            assert!(stripe.left() >= card.left() - BLOCK_GUTTER_WIDTH);
            assert!(stripe.right() <= card.left());
        }
        // With the default 2px pane padding, the strong stripe starts beyond
        // a conventional 5px window-resize grip and remains fully clickable.
        assert_eq!(selected.left(), 6.0);
        assert!(selected.left() > 5.0);
    }

    fn chrome_entry(outcome: crate::block_mode::BlockOutcome, hovered: bool) -> BlockChromeEntry {
        BlockChromeEntry {
            id: "record".to_string(),
            span: crate::block_mode::VisibleBlockSpan {
                record_index: 0,
                first_row: 0,
                last_row: 1,
                starts_in_viewport: true,
                ends_in_viewport: true,
            },
            viewport_top_line_id: 0,
            cols: 80,
            header_range: None,
            projected_header_range: None,
            projected_geometry: false,
            metadata_row: None,
            metadata_projection: None,
            first_row_is_raw: true,
            outcome,
            start_mark_seen: true,
            completion_provenance: crate::block_mode::CompletionProvenance::ShellReported,
            live: false,
            selected: false,
            active: false,
            bookmarked: false,
            hovered,
            duration_ms: None,
            finished_at: None,
        }
    }

    #[test]
    fn compact_stripe_selects_clipped_and_shared_row_fallback_without_claiming_text() {
        let renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let content = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(350.0, 200.0));
        for projected in [false, true] {
            for clipped in [false, true] {
                let mut entry = chrome_entry(crate::block_mode::BlockOutcome::Success, false);
                entry.projected_geometry = projected;
                entry.span.starts_in_viewport = !clipped;
                entry.span.last_row = 5;
                // No visible command-header cells: shared-row output and
                // scrolled-off headers still have a local stripe target.
                let entries = [entry];
                let (_, stripe) = renderer
                    .finished_block_at_position(&entries, egui::pos2(6.0, 50.0), content, 20.0, 10)
                    .unwrap();
                assert!(stripe);
                assert!(block_press_gesture(egui::Modifiers::NONE, stripe).is_some());
                let (_, body) = renderer
                    .finished_block_at_position(&entries, egui::pos2(30.0, 50.0), content, 20.0, 10)
                    .unwrap();
                assert!(!body);
                assert!(block_press_gesture(egui::Modifiers::NONE, body).is_none());
                assert!(renderer
                    .finished_block_at_position(&entries, egui::pos2(1.0, 50.0), content, 20.0, 10,)
                    .is_none());
            }
        }
    }

    #[test]
    fn completed_history_is_flat_but_hover_and_selection_remain_visible() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut entry = chrome_entry(crate::block_mode::BlockOutcome::Success, false);
        assert_eq!(renderer.block_card_overlay(&entry).a(), 0);
        assert_eq!(renderer.block_card_border(&entry).0, 0.0);
        entry.hovered = true;
        assert!(renderer.block_card_overlay(&entry).a() > 0);
        assert!(renderer.block_card_border(&entry).0 > 0.0);
        entry.hovered = false;
        entry.selected = true;
        assert!(renderer.block_card_overlay(&entry).a() > 0);
        assert!(renderer.block_card_border(&entry).1.a() > 0);
    }

    #[test]
    fn hovering_never_dims_a_failed_or_unknown_cards_outcome_color() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        // Check the exact premultiplied bytes. Dividing by low alpha to
        // reconstruct the hue loses several levels even on a perfect match.
        let tinted = |color: Color32, alpha| {
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
        };
        for outcome in [
            crate::block_mode::BlockOutcome::Failed(1),
            crate::block_mode::BlockOutcome::Unknown,
        ] {
            let expected = renderer.block_outcome_color(outcome);
            let resting = renderer.block_card_overlay(&chrome_entry(outcome, false));
            let hovered = renderer.block_card_overlay(&chrome_entry(outcome, true));
            // Same hue as the resting outcome wash...
            assert_eq!(hovered, tinted(expected, 40));
            // ...and hover only ever adds emphasis, never removes it.
            assert!(hovered.a() >= resting.a());

            let (_, resting_border) = renderer.block_card_border(&chrome_entry(outcome, false));
            let (_, hovered_border) = renderer.block_card_border(&chrome_entry(outcome, true));
            assert_eq!(hovered_border, tinted(expected, 61));
            assert!(hovered_border.a() > resting_border.a());
        }

        // Outcomes that carry no warning keep the untouched neutral hover
        // wash — the gate, not just the color, is what this pins.
        let foreground = crate::theme::Theme::default().terminal_foreground();
        let neutral = renderer.block_card_overlay(&chrome_entry(
            crate::block_mode::BlockOutcome::Success,
            true,
        ));
        assert_eq!(
            neutral,
            Color32::from_rgba_unmultiplied(foreground.r(), foreground.g(), foreground.b(), 13)
        );
    }

    #[test]
    fn card_state_priority_matches_the_family_contract() {
        use crate::block_mode::BlockOutcome;
        assert_eq!(
            block_card_emphasis(true, true, true, true, BlockOutcome::Failed(1)),
            BlockCardEmphasis::ActiveSelection
        );
        assert_eq!(
            block_card_emphasis(false, true, true, false, BlockOutcome::Failed(1)),
            BlockCardEmphasis::Selected
        );
        assert_eq!(
            block_card_emphasis(false, false, true, false, BlockOutcome::Failed(1)),
            BlockCardEmphasis::Hovered
        );
        assert_eq!(
            block_card_emphasis(false, false, false, true, BlockOutcome::Running),
            BlockCardEmphasis::Live
        );
        assert_eq!(
            block_card_emphasis(false, false, false, false, BlockOutcome::Failed(1)),
            BlockCardEmphasis::Failed
        );
    }

    #[test]
    fn deeply_nested_twenty_four_pane_layout_keeps_scrollbars_bounded() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut layout = crate::layout::LayoutManager::new(0);
        for session_idx in 1..24 {
            layout.split(session_idx, session_idx % 2 == 0).unwrap();
        }
        layout.compute_pane_rects(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 800.0),
        ));

        assert_eq!(layout.panes().len(), 24);
        assert!(layout
            .panes()
            .iter()
            .any(|pane| pane.rect.height() < TerminalRenderer::MIN_THUMB_HEIGHT));
        for pane in layout.panes() {
            let (_, scrollbar) = renderer.layout_rects(pane.rect);
            let track_height = scrollbar.height();
            let thumb_height = TerminalRenderer::scrollbar_thumb_height(1, 100, track_height);
            assert!(thumb_height.is_finite());
            assert!(thumb_height >= 0.0);
            assert!(thumb_height <= track_height);
        }
    }

    #[test]
    fn shift_local_selection_is_locked_at_primary_press() {
        let terminal_a = 11;
        let captured =
            local_selection_capture_after_press(None, terminal_a, true, true, true, true, true);
        assert_eq!(captured, Some(terminal_a));
        assert_eq!(
            local_selection_capture_after_press(
                captured, terminal_a, true, true, true, false, false,
            ),
            Some(terminal_a)
        );
        assert_eq!(
            local_selection_capture_after_press(None, terminal_a, true, true, true, true, false,),
            None
        );
    }

    #[test]
    fn local_selection_capture_cannot_cross_terminal_routes() {
        let terminal_a = 11;
        let terminal_b = 22;
        assert_eq!(
            local_selection_capture_after_press(
                Some(terminal_a),
                terminal_b,
                false,
                true,
                true,
                false,
                false,
            ),
            None
        );
        assert_eq!(
            local_selection_capture_after_press(None, terminal_b, false, true, true, true, false,),
            Some(terminal_b)
        );
    }

    #[test]
    fn click_cursor_press_is_plain_only_for_unmodified_local_body() {
        let none = egui::Modifiers::NONE;
        assert!(click_cursor_press_is_plain(
            true, true, false, none, false, false, false
        ));
        for rejected in [
            click_cursor_press_is_plain(false, true, false, none, false, false, false),
            click_cursor_press_is_plain(true, false, false, none, false, false, false),
            click_cursor_press_is_plain(true, true, true, none, false, false, false),
            click_cursor_press_is_plain(true, true, false, none, true, false, false),
            click_cursor_press_is_plain(true, true, false, none, false, true, false),
            click_cursor_press_is_plain(true, true, false, none, false, false, true),
            click_cursor_press_is_plain(
                true,
                true,
                false,
                egui::Modifiers::SHIFT,
                false,
                false,
                false,
            ),
            click_cursor_press_is_plain(
                true,
                true,
                false,
                egui::Modifiers::CTRL,
                false,
                false,
                false,
            ),
        ] {
            assert!(!rejected);
        }
    }

    #[test]
    fn only_plain_local_content_click_clears_selection() {
        assert!(should_clear_selection_on_click(
            true, false, true, false, false, false, true,
        ));

        for rejected in [
            // Application-reported click: not a local selection action.
            (false, false, true, false, false, false, true),
            // Ctrl+click is reserved for link opening.
            (true, true, true, false, false, false, true),
            // Multi-click handlers replace the selection themselves.
            (true, false, true, true, false, false, true),
            (true, false, true, false, true, false, true),
            // Scrollbar interaction only moves the viewport.
            (true, false, true, false, false, true, false),
            (true, false, true, false, false, false, false),
        ] {
            assert!(!should_clear_selection_on_click(
                rejected.0, rejected.1, rejected.2, rejected.3, rejected.4, rejected.5, rejected.6,
            ));
        }
    }

    #[test]
    fn optional_video_provider_is_renderer_local_and_installed_before_paint() {
        let provider: super::VideoTextureProvider =
            std::sync::Arc::new(|_, _, _| -> Option<super::VideoTextureFrame> {
                panic!("construction must not invoke the media callback")
            });
        let mut renderer = TerminalRenderer::new_with_video_texture_provider(
            14.0,
            4.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
            Some(std::sync::Arc::clone(&provider)),
        );
        assert!(std::sync::Arc::ptr_eq(
            renderer.texture_cache.provider.as_ref().unwrap(),
            &provider
        ));
        let other = TerminalRenderer::new(
            14.0,
            4.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        assert!(other.texture_cache.provider.is_none());
        renderer.set_video_texture_provider(None);
        assert!(renderer.texture_cache.provider.is_none());
        assert_eq!(std::sync::Arc::strong_count(&provider), 1);
    }

    #[test]
    fn terminal_renderers_have_distinct_stable_gpu_surfaces() {
        let renderer_a = TerminalRenderer::new(
            14.0,
            4.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let mut renderer_b = TerminalRenderer::new(
            14.0,
            4.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );

        let original_b = renderer_b.gpu_surface_id;
        assert_ne!(renderer_a.gpu_surface_id, original_b);

        // Cache invalidation and runtime font changes must preserve the key so
        // the surface's clean rows remain associated with the same GPU buffer.
        renderer_b.invalidate_font_cache();
        assert_eq!(renderer_b.gpu_surface_id, original_b);
    }
}

#[cfg(test)]
mod block_spacing_tests {
    use super::*;

    #[test]
    fn native_card_density_never_reserves_a_full_spacer_row() {
        let mut renderer = TerminalRenderer::new(
            14.0,
            2.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        for compact in [false, true] {
            renderer.block_compact = compact;
            renderer.chat_mode = false;
            assert!(!renderer.block_spacer_rows());
            renderer.chat_mode = true;
            assert_eq!(renderer.block_spacer_rows(), !compact);
        }
    }

    #[test]
    fn native_headers_keep_small_card_gaps_without_reserving_blank_rows() {
        for line_height in [12.0, 16.8, 24.0, 32.0] {
            let mut terminal = TerminalState::new(40, 24);
            for _ in 0..2 {
                terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07lines\r\n\x1b]133;C\x07first\r\n\r\nlast\r\n\x1b]133;D;0\x07");
            }
            terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            let renderer = TerminalRenderer::new(
                14.0,
                2.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            let mut policy = crate::terminal::ProjectionPolicy::new();
            policy.set_block_chrome(true, 0);
            let viewport = renderer.projected_viewport_with_state(
                &mut terminal,
                &policy,
                &mut crate::terminal::ProjectionViewState::new(),
            );
            let entries = renderer
                .compute_projected_block_chrome(&terminal, &viewport)
                .unwrap();
            assert_eq!(entries.len(), 3);
            let content = egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(640.0, 24.0 * line_height),
            );
            for pair in entries.windows(2) {
                assert_eq!(pair[0].span.last_row + 1, pair[1].span.first_row);
                let before = renderer
                    .card_geometry(&pair[0], content, line_height, 24)
                    .unwrap();
                let after = renderer
                    .card_geometry(&pair[1], content, line_height, 24)
                    .unwrap();
                assert!(before.bottom_closed && after.top_closed);
                assert!((after.rect.top() - before.rect.bottom() - 4.0).abs() <= 1.0);
            }
            assert!((0..viewport.rows()).all(|row| !matches!(
                viewport.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::BlockSpacer { .. })
            )));
            // Each empty output line is a real source row, not presentation
            // whitespace, and must survive the spacing change untouched.
            for entry in entries.iter().filter(|entry| !entry.live) {
                assert!((entry.span.first_row..=entry.span.last_row).any(|row| {
                    matches!(
                        viewport.row_kind(row),
                        Some(crate::terminal::ProjectedRowKind::Raw)
                    ) && viewport.cells()[row]
                        .iter()
                        .all(|cell| cell.character == ' ')
                }));
            }
            assert_eq!(
                (
                    terminal.vt.screen.grid.row_len(),
                    terminal.vt.screen.grid.rows()
                ),
                (40, 24)
            );
        }
    }

    #[test]
    fn spaced_card_layout_has_a_real_row_gap_without_changing_grid_or_organism() {
        for line_height in [12.0, 16.8, 20.0, 32.0] {
            for width in [32.0, 640.0] {
                let mut terminal = TerminalState::new(24, 16);
                for index in 0..2 {
                    terminal.process_input(format!("\x1b]133;A\x07$ \x1b]133;B\x07c{index}\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07").as_bytes());
                }
                terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
                let renderer = TerminalRenderer::new(
                    14.0,
                    2.0,
                    1.0,
                    crate::config::ScrollbarVisibility::Auto,
                    crate::theme::Theme::default(),
                );
                let mut policy = crate::terminal::ProjectionPolicy::new();
                policy.set_block_spacing(true);
                let mut state = crate::terminal::ProjectionViewState::new();
                let bottom =
                    renderer.projected_viewport_with_state(&mut terminal, &policy, &mut state);
                state.set_offset(bottom.max_scroll_offset(), &bottom);
                let viewport =
                    renderer.projected_viewport_with_state(&mut terminal, &policy, &mut state);
                let entries = renderer
                    .compute_projected_block_chrome(&terminal, &viewport)
                    .unwrap();
                assert_eq!(entries.len(), 3);
                let content = egui::Rect::from_min_size(
                    egui::pos2(40.0, 20.0),
                    egui::vec2(width, 16.0 * line_height),
                );
                for pair in entries.windows(2) {
                    let before = renderer
                        .card_geometry(&pair[0], content, line_height, 16)
                        .unwrap();
                    let after = renderer
                        .card_geometry(&pair[1], content, line_height, 16)
                        .unwrap();
                    assert!(before.bottom_closed && after.top_closed);
                    let gap = after.rect.top() - before.rect.bottom();
                    assert!(
                        (gap - (line_height + 4.0)).abs() <= 1.0,
                        "height {line_height}, gap {gap}"
                    );
                    let spacer_row = pair[0].span.last_row + 1;
                    let point = egui::pos2(
                        content.left() + 1.0,
                        content.top() + (spacer_row as f32 + 0.5) * line_height,
                    );
                    assert!(renderer
                        .finished_block_at_position(&entries, point, content, line_height, 16)
                        .is_none());
                    assert_eq!(
                        viewport.application_cell(DisplayPoint::new(spacer_row, 0)),
                        None
                    );
                }
                let live = entries.last().unwrap();
                assert!(live.live);
                assert_eq!(
                    live.span.last_row - live.span.first_row + 1,
                    crate::block_mode::MIN_INPUT_ROWS
                );
                let region = active_companion_region(
                    &viewport,
                    live.span,
                    viewport.cursor().row,
                    content,
                    line_height,
                    false,
                )
                .unwrap();
                assert!(
                    region.top()
                        >= content.top() + (viewport.cursor().row + 1) as f32 * line_height
                );
                assert!(content.contains_rect(region));
                assert_eq!(terminal.vt.screen.grid.row_len(), 24);
                assert_eq!(terminal.vt.screen.grid.rows(), 16);
            }
        }
    }
    #[test]
    fn native_block_headers_remain_scaled_without_companion_document_rows() {
        for font_size in [9.0, 14.0, 24.0, 36.0] {
            for pixels_per_point in [1.0, 1.5, 2.0] {
                let mut renderer = TerminalRenderer::new(
                    font_size,
                    8.0,
                    1.0,
                    crate::config::ScrollbarVisibility::Auto,
                    crate::theme::Theme::default(),
                );
                renderer.block_mode = true;
                renderer.line_height =
                    (font_size * 1.4 * pixels_per_point).round() / pixels_per_point;
                let mut terminal = TerminalState::new(40, 24);
                terminal.process_input(b"\x1b]133;A\x07$ ");
                let mut policy = crate::terminal::ProjectionPolicy::new();
                policy.set_block_chrome(true, 0);
                let viewport = terminal.projected_viewport_with_state(
                    HistoryProjection::identity(),
                    true,
                    &policy,
                    &mut crate::terminal::ProjectionViewState::new(),
                );
                assert!(!viewport.row_kinds().iter().any(|kind| matches!(
                    kind,
                    crate::terminal::ProjectedRowKind::CompanionStatus { .. }
                )));
                for width in [20.0, 70.0, 320.0, 1200.0] {
                    let content = egui::Rect::from_min_size(
                        egui::pos2(8.0, 8.0),
                        egui::vec2(width, 24.0 * renderer.line_height),
                    );
                    if let Some((overflow, collapse)) =
                        block_header_actions(content, 0, renderer.line_height)
                    {
                        assert!(content.contains_rect(overflow));
                        assert!(content.contains_rect(collapse));
                        assert!(overflow.right() < collapse.left());
                    }
                }
                assert_eq!(terminal.vt.screen.grid.row_len(), 40);
                assert_eq!(terminal.vt.screen.grid.rows(), 24);
            }
        }
    }

    #[test]
    fn native_metadata_row_owns_header_hit_without_owning_terminal_mouse_or_copy() {
        let mut terminal = TerminalState::new(40, 24);
        terminal
            .process_input(b"\x1b]133;A\x07one\x1b]133;C\x07\x1b]133;D;0\x07\r\n\x1b]133;A\x07two");
        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_block_spacing(true);
        policy.set_block_chrome(true, 4);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        let entries = renderer
            .compute_projected_block_chrome(&terminal, &viewport)
            .unwrap();
        let entry = entries.iter().find(|entry| !entry.live).unwrap();
        assert_eq!(entry.metadata_row, Some(0));
        assert!(entry.span.starts_in_viewport);
        assert!(entry.span.ends_in_viewport);
        let content = egui::Rect::from_min_size(
            egui::pos2(40.0, 10.0),
            egui::vec2(320.0, 24.0 * renderer.line_height),
        );
        renderer.last_content_rect = Some(content);
        let point = content.min + egui::vec2(30.0, renderer.line_height * 0.5);
        assert!(
            renderer
                .finished_block_at_position(
                    &entries,
                    point,
                    content,
                    renderer.line_height,
                    viewport.rows()
                )
                .unwrap()
                .1
        );
        assert!(!renderer.pointer_app_mouse_eligible_projected(&terminal, &viewport, point));
        assert!(!renderer.pointer_link_eligible_projected(&terminal, &viewport, point));
    }
    #[test]
    fn native_status_projection_change_between_press_and_release_never_moves_cursor() {
        for starts_with_status in [false, true] {
            let ctx = egui::Context::default();
            let mut renderer = TerminalRenderer::new(
                14.0,
                0.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            renderer.block_mode = true;
            renderer.click_moves_cursor = true;
            let mut terminal = TerminalState::new(40, 24);
            terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07hello");
            let mut policy = crate::terminal::ProjectionPolicy::new();
            policy.set_block_chrome(true, if starts_with_status { 4 } else { 0 });
            let mut state = crate::terminal::ProjectionViewState::new();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(440.0, 400.0));
            let pointer = egui::pos2(
                BLOCK_GUTTER_WIDTH + renderer.char_width * 3.0,
                renderer.line_height * 0.5,
            );
            for phase in 0..3 {
                if phase == 2 {
                    policy.set_block_chrome(true, if starts_with_status { 0 } else { 4 });
                    renderer.block_click = None;
                }
                let viewport = terminal.projected_viewport_with_state(
                    HistoryProjection::identity(),
                    true,
                    &policy,
                    &mut state,
                );
                renderer.set_projection_frame(&terminal, viewport, &policy);
                let mut input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                if phase > 0 {
                    input.events = vec![
                        egui::Event::PointerMoved(pointer),
                        egui::Event::PointerButton {
                            pos: pointer,
                            button: egui::PointerButton::Primary,
                            pressed: phase == 1,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ];
                }
                let mut output = ctx.run_ui(input, |ui| {
                    renderer.render_in_rect(
                        ui,
                        &mut terminal,
                        true,
                        true,
                        true,
                        &crate::search::SearchState::default(),
                        &[],
                        &None,
                        screen,
                    );
                });
                output.textures_delta.clear();
            }
            assert!(renderer.cursor_move_input.is_empty());
            assert!(renderer.block_click.is_none());
            assert!(!terminal.has_text_selection());
        }
    }
    #[test]
    fn native_metadata_cwd_is_single_line_spoof_safe_and_bounded() {
        let label = block_metadata_cwd(Some("/tmp/safe\nforged\u{202e}hidden\u{1b}"));
        assert!(!label.chars().any(char::is_control));
        assert!(!label.contains('\u{202e}'));
        let long = block_metadata_cwd(Some(&"路".repeat(4096)));
        assert!(long.len() <= "cwd · ".len() + crate::review_text::MAX_TOAST_BYTES);
        assert_eq!(block_metadata_cwd(Some("/tmp/雪")), "cwd · /tmp/雪");
    }
}

#[cfg(test)]
mod transcript_canvas_tests {
    use super::*;

    fn assert_native_cells_equal(
        actual: &[Vec<crate::terminal::TerminalCell>],
        expected: &[Vec<crate::terminal::TerminalCell>],
    ) {
        assert_eq!(actual.len(), expected.len(), "native row count");
        for (row, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert_eq!(
                actual.len(),
                expected.len(),
                "native column count at row {row}"
            );
            for (column, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(
                    (
                        actual.character,
                        actual.foreground,
                        actual.background,
                        actual.flags,
                        actual.hyperlink_id
                    ),
                    (
                        expected.character,
                        expected.foreground,
                        expected.background,
                        expected.flags,
                        expected.hyperlink_id
                    ),
                    "complete native cell at ({row},{column})"
                );
            }
        }
    }
    use crate::terminal::{ProjectionPolicy, ProjectionViewState};
    use crate::transcript_canvas::TranscriptCanvas;

    fn text_row(viewport: &ProjectedViewport, text: &str) -> usize {
        viewport
            .cells()
            .iter()
            .position(|row| {
                row.iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
                    .trim()
                    == text
            })
            .expect("visible fixture text")
    }

    #[test]
    fn agy_inline_scope_yields_to_fullscreen_and_retires_before_print_mode() {
        let mut terminal = TerminalState::new(40, 12);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07agy -c\r\n\x1b]133;C;id=1;cmdline_url=agy%20-c\x07",
        );
        let floor = terminal.inline_cli_scope_floor().unwrap();
        terminal.process_input(b"\x1b[?1049h");
        assert!(terminal.inline_cli_scope_floor().is_none());
        terminal.process_input(b"\x1b[?1049l");
        assert_eq!(terminal.inline_cli_scope_floor(), Some(floor));
        terminal.process_input(b"\x1b]133;D;0;id=1\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        assert!(terminal.inline_cli_scope_floor().is_none());
        terminal.process_input(b"agy -p task\r\n\x1b]133;C;id=2;cmdline_url=agy%20-p%20task\x07");
        assert!(terminal.inline_cli_scope_floor().is_none());
    }

    #[test]
    fn inline_cli_canvas_is_only_the_running_session_and_redraws_are_not_history() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 12);
        terminal.set_max_scrollback(200);
        for _ in 0..20 {
            terminal.process_input(b"OUTSIDE_SHELL_SENTINEL\r\n");
        }
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07codex resume\r\n\x1b]133;C;id=active;cmdline_url=codex%20resume\x07");
        assert!(terminal.inline_cli_scope_floor().is_some());
        // Codex may move the native grid origin when taking over the screen.
        terminal.process_input(b"\x1b[2J\x1b[H");
        for index in 0..60 {
            terminal.process_input(format!("SESSION_{index:03}\r\n").as_bytes());
        }
        let genuine_rows = terminal.scrollback_len();
        terminal.process_input(
            b"\x1b[12;1HOLD_COMPOSER\x1b[?2026h\x1b[2J\x1b[HNEW_LIVE_VIEW\x1b[?2026l",
        );
        assert_eq!(
            terminal.scrollback_len(),
            genuine_rows,
            "redraws are replacements, not transcript rows"
        );
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let live = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        state.set_offset(live.max_scroll_offset(), &live);
        let first = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(first
            .cells()
            .iter()
            .flatten()
            .any(|cell| cell.character == 'S'));
        let lines = first
            .cells()
            .iter()
            .map(|row| row.iter().map(|cell| cell.character).collect::<String>())
            .collect::<Vec<_>>();
        assert!(lines[0].starts_with("SESSION_000"), "{lines:?}");
        assert!(!lines
            .iter()
            .any(|line| line.contains("OUTSIDE_SHELL") || line.contains("OLD_COMPOSER")));
        assert!(first.first_raw_anchor_in_row(0).is_some());
        // The exact same source coordinates remain valid after width reflow.
        terminal.on_resize(24, 12);
        let resized =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(!resized
            .cells()
            .iter()
            .map(|row| row.iter().map(|cell| cell.character).collect::<String>())
            .any(|line| line.contains("OUTSIDE_SHELL")));
        terminal.process_input(b"\x1b[?1049h");
        assert!(terminal.inline_cli_scope_floor().is_none());
        terminal.scroll_offset = terminal.scrollback_len();
        let alt = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(
            alt.max_scroll_offset(),
            0,
            "alternate apps have no host history rail"
        );
        assert!(!alt
            .cells()
            .iter()
            .map(|row| row.iter().map(|cell| cell.character).collect::<String>())
            .any(|line| line.contains("OUTSIDE_SHELL")));
        terminal
            .process_input(b"\x1b[?1049l\x1b]133;D;0;id=active\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        assert!(terminal.inline_cli_scope_floor().is_none());
        assert!(
            terminal.scrollback.iter().any(|row| row
                .decompress()
                .iter()
                .map(|cell| cell.character)
                .collect::<String>()
                .contains("OUTSIDE_SHELL")),
            "old shell history remains globally retained"
        );
    }

    #[test]
    fn inline_cli_page_up_uses_history_arriving_before_the_next_paint() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 12);
        terminal.set_inline_cli_launch(true);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(before.max_scroll_offset(), 0);

        // Codex's standard inline history inserts CR/LF at the end of its
        // top-anchored region, leaving the composer outside the region.
        terminal.process_input(b"\x1b[?2026h\x1b[1;8r\x1b[8;1H");
        for index in 0..36 {
            terminal.process_input(format!("\r\nSESSION_{index:03}").as_bytes());
        }
        terminal.process_input(b"\x1b[r\x1b[12;1HLIVE_COMPOSER\x1b[?2026l");
        assert!(terminal.scrollback_len() >= 20);
        let fresh = renderer.projected_viewport_with_state(&mut terminal, &policy, &mut state);
        let page = fresh.visible_rows() - 2;
        assert!(fresh.max_scroll_offset() >= page);

        canvas.page_on_present(page as isize);
        let older = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(older.scroll_offset(), page);
        assert!(!state.follows_bottom());
        assert!(older.cells().iter().any(|row| {
            row.iter()
                .map(|cell| cell.character)
                .collect::<String>()
                .starts_with("SESSION_")
        }));
        canvas.page_on_present(-(page as isize));
        let live = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(live.scroll_offset(), 0);
        assert!(state.follows_bottom());
    }

    #[test]
    fn inline_cli_alternate_transcript_never_appends_frames_or_scrolled_rows() {
        for direct in [false, true] {
            let mut terminal = TerminalState::new(40, 8);
            terminal.set_max_scrollback(100);
            if direct {
                terminal.set_inline_cli_launch(true);
            } else {
                terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07codex resume\r\n\x1b]133;C;id=active;cmdline_url=codex%20resume\x07");
            }
            for index in 0..20 {
                terminal.process_input(format!("CURRENT_{index:03}\r\n").as_bytes());
            }
            let history = |terminal: &TerminalState| {
                terminal
                    .scrollback
                    .iter()
                    .map(|line| {
                        line.decompress()
                            .iter()
                            .map(|cell| cell.character)
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
            };
            let before = history(&terminal);
            let floor = terminal.inline_cli_scope_floor();
            assert!(floor.is_some());
            terminal
                .process_input(b"\x1b[?1049h\x1b[?2026hALT_COMPOSER_SENTINEL\x1b[3J\x1b[?2026l");
            assert!(terminal.inline_cli_scope_floor().is_none());
            assert_eq!(
                history(&terminal),
                before,
                "temporary synchronized frames stay in their own screen"
            );
            let alt =
                terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), true);
            assert_eq!(alt.max_scroll_offset(), 0);
            terminal.process_input(b"\x1b[?2026h");
            for _ in 0..20 {
                terminal.process_input(b"ALT_SCROLL_SENTINEL\r\n");
            }
            terminal.process_input(b"\x1b[3J\x1b[2JALT_REDRAW_SENTINEL\x1b[?2026l\x1b[?1049l");
            assert_eq!(terminal.inline_cli_scope_floor(), floor);
            assert_eq!(
                history(&terminal),
                before,
                "alternate redraws, row transfers and saved-line clears must leave primary CLI history unchanged"
            );
            terminal.process_input(b"\x1b[3J");
            assert_eq!(
                terminal.scrollback_len(),
                0,
                "primary-screen ED3 retains its normal meaning"
            );
        }
        // Existing terminal compatibility for unrelated full-screen programs
        // is independent from the positively identified CLI execution owner.
        let mut ordinary = TerminalState::new(40, 8);
        ordinary.process_input(b"\x1b[?1049h\x1b[?2026hGENERIC_ALT_SNAPSHOT\x1b[?2026l\x1b[?1049l");
        assert!(ordinary.scrollback.iter().any(|line| {
            line.decompress()
                .iter()
                .map(|cell| cell.character)
                .collect::<String>()
                .contains("GENERIC_ALT_SNAPSHOT")
        }));
        ordinary.process_input(b"\x1b[?1049h\x1b[3J\x1b[?1049l");
        assert_eq!(
            ordinary.scrollback_len(),
            0,
            "unrelated alternate applications retain ED3 behavior"
        );
    }

    #[test]
    fn inline_cli_scope_survives_history_eviction_and_direct_launch_resets() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 8);
        terminal.set_max_scrollback(12);
        terminal.process_input(b"OUTSIDE_SHELL\r\n");
        terminal.set_inline_cli_launch(true);
        terminal.process_input(b"\x1b[H\x1b[J");
        for index in 0..70 {
            terminal.process_input(format!("CURRENT_{index:03}\r\n").as_bytes());
        }
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let live = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        state.set_offset(live.max_scroll_offset(), &live);
        let first = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(first.cells()[0]
            .iter()
            .map(|cell| cell.character)
            .collect::<String>()
            .starts_with("CURRENT_"));
        terminal.process_input(b"\x1bc");
        assert_eq!(terminal.inline_cli_scope_floor(), Some(0));
    }

    #[test]
    fn transcript_canvas_scrollbar_drag_is_presented_in_the_same_frame_and_keeps_capture() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 16);
        for index in 0..180 {
            terminal.process_input(format!("resumed CLI row {index:03}\r\n").as_bytes());
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 360.0));
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let initial =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let (track, hit) = renderer.scrollbar_track(&initial, screen);
        let (thumb, height, thumb_height, range) =
            renderer.scrollbar_geometry(&initial, track).unwrap();
        let grab = thumb_height * 0.75;
        // The real rail is six pixels wide; its empty right padding belongs to
        // the same affordance, while real terminal cells remain untouched.
        let press = egui::pos2(hit.right() - 1.0, thumb.top() + grab);
        let moved = egui::pos2(screen.right() + 25.0, track.top() + 90.0 + grab);
        let released = egui::pos2(screen.right() + 25.0, track.top() + 60.0 + grab);
        let expected_rows = |point: egui::Pos2| {
            let usable = height - thumb_height;
            (usable - (point.y - track.top() - grab).clamp(0.0, usable)) / usable * range
        };
        let mut held_anchor = None;
        for (step, point) in [
            (0, press),
            (1, press),
            (2, moved),
            (3, moved),
            (4, released),
            (5, released),
        ] {
            let mut events = if step == 3 || step == 5 {
                Vec::new()
            } else {
                vec![egui::Event::PointerMoved(point)]
            };
            if step == 1 || step == 4 {
                events.push(egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: step == 1,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(screen), time: Some(1.0 + step as f64 / 60.0), events,
                ..Default::default()
            }, |ui| {
                if step == 1 || step == 3 {
                    assert!(canvas.page(30, renderer.line_height));
                }
                renderer.prepare_canvas_scrollbar(
                    &mut terminal, &policy, &mut state, &mut canvas, &ctx, screen, true, true,
                );
                if step == 1 || step == 3 {
                    // A stationary grab/hold must retire an older wheel/page
                    // destination without waiting for a pixel of drag.
                    let held = canvas.present(state.offset_from_bottom(), initial.document_rows(),
                        initial.plan_revision().unwrap_or(0), initial.visible_rows(), initial.columns(),
                        state.follows_bottom(), renderer.line_height, 1.0 + step as f64 / 60.0, false);
                    assert!(!held.animating);
                }
                let viewport = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
                if step >= 2 {
                    let presented = viewport.scroll_offset() as f32
                        - renderer.canvas_geometry.translation / renderer.line_height;
                    let expected = expected_rows(if step < 4 { moved } else { released });
                    assert!((presented - expected).abs() < 0.001,
                        "drag must appear before this frame is painted: step={step}, {presented} != {expected}");
                    assert!(!state.follows_bottom());
                    if step == 2 { held_anchor = viewport.first_raw_anchor_in_row(0); }
                    if step == 3 { assert_eq!(viewport.first_raw_anchor_in_row(0), held_anchor); }
                }
                renderer.set_projection_frame(&terminal, viewport, &policy);
                renderer.render_in_rect(ui, &mut terminal, true, true, true,
                    &crate::search::SearchState::default(), &[], &None, screen);
                assert!(renderer.take_projected_scroll_request().is_none(),
                    "prepaint drag must not leave another mutation after painting");
            });
            output.textures_delta.clear();
            if step == 1 || step == 2 || step == 3 {
                assert!(renderer.dragging_scrollbar);
            }
            if step >= 4 {
                assert!(!renderer.dragging_scrollbar);
            }
            assert!(!terminal.has_text_selection());
            assert!(renderer.cursor_move_input.is_empty());
        }
    }

    #[test]
    fn transcript_canvas_main_screen_cli_retains_native_cells_and_reading_anchor() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 16);
        for n in 0..100 {
            terminal.process_input(format!("CLI output {n:03}\r\n").as_bytes());
        }
        assert!(terminal.chat_native_takeover());
        let raw = terminal.projected_viewport(renderer.history_projection, false);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let live = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(live.is_transformed());
        assert!(live.chat_composer_rows().is_none());
        assert_native_cells_equal(live.cells(), raw.cells());
        assert_eq!(live.cursor(), raw.cursor());
        canvas.scroll(87.25, true);
        let held = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let anchor = held.first_raw_anchor_in_row(0);
        let translation = renderer.canvas_geometry.translation;
        assert!(translation > 0.0);
        terminal.process_input(b"new streaming output\r\nmore output\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(after.first_raw_anchor_in_row(0), anchor);
        assert_eq!(renderer.canvas_geometry.translation, translation);
        assert!(!state.follows_bottom());
        assert_eq!(
            (
                terminal.vt.screen.grid.row_len(),
                terminal.vt.screen.grid.rows()
            ),
            (40, 16)
        );
        terminal.process_input(b"\x1b[?1049h");
        let alt = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(!alt.is_transformed());
        assert_eq!(renderer.canvas_geometry.translation, 0.0);
    }

    #[test]
    fn transcript_canvas_short_chat_streams_down_from_a_stable_origin() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 24);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo first\r\n\x1b]133;C\x07firstline\r\n",
        );
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(before.view_document_row(0), Some(0));
        assert_eq!(before.top_padding(), 0);
        assert_eq!(before.max_scroll_offset(), 0);
        let first = text_row(&before, "firstline");
        terminal.process_input(b"secondline\r\nthirdline\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(text_row(&after, "firstline"), first);
        assert_eq!(text_row(&after, "secondline"), first + 1);
        assert_eq!(text_row(&after, "thirdline"), first + 2);
        assert_eq!(renderer.canvas_geometry.translation, 0.0);
        terminal.process_input(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let finished =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(text_row(&finished, "firstline"), first);
        assert_eq!(text_row(&finished, "thirdline"), first + 2);
        assert_eq!(renderer.canvas_geometry.translation, 0.0);
    }

    #[test]
    fn docked_prompt_keeps_one_spacer_between_full_history_and_its_frame() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07seq 1 80\r\n\x1b]133;C\x07");
        for line in 1..=80 {
            terminal.process_input(format!("{line}\r\n").as_bytes());
        }
        terminal.process_input(b"done-marker\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let viewport =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let dock = viewport.chat_composer_rows().expect("docked prompt");
        let last = text_row(&viewport, "done-marker");
        assert_eq!(last + 2, dock.start, "history ends one row above the dock");
        assert!(matches!(
            viewport.row_kind(dock.start - 1),
            Some(crate::terminal::ProjectedRowKind::BlockSpacer { .. })
        ));
        assert!(viewport.cells()[dock.start - 1]
            .iter()
            .all(|cell| cell.character == ' ' || cell.character == '\0'));
        // The frame and panel gap fit inside that spacer for every line height.
        for line_height in [10.0, 14.0, 18.0, 32.0] {
            renderer.line_height = line_height;
            let content = egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(400.0, 24.0 * line_height),
            );
            let panel_bottom = renderer.shared_composer_rect(content, dock.clone()).top()
                - crate::glass_shell::token::TERMINAL_FOOTER_GAP;
            let history_bottom = content.top() + (dock.start - 1) as f32 * line_height;
            assert!(
                history_bottom <= panel_bottom + 0.01,
                "{line_height}: {history_bottom} > {panel_bottom}"
            );
        }
    }

    #[test]
    fn transcript_canvas_short_chat_keeps_history_above_spare_space_and_one_composer() {
        let (mut renderer, _, policy) = fixture(true);
        let mut terminal = TerminalState::new(40, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07echo first\r\n\x1b]133;C\x07firstline\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let first = text_row(&before, "firstline");
        let dock = before.chat_composer_rows().unwrap();
        assert!(first + 2 < dock.start);
        assert!(before.row_kinds()[first + 1..dock.start]
            .contains(&crate::terminal::ProjectedRowKind::Padding));
        assert_eq!(dock.end, 24);
        terminal.process_input(b"echo second\r\n\x1b]133;C\x07secondline\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(text_row(&after, "firstline"), first);
        assert!(text_row(&after, "secondline") > first);
        assert_eq!(after.chat_composer_rows().unwrap(), dock);
        let mut sources = std::collections::HashSet::new();
        for row in 0..after.rows() {
            if let Some(source) = after.view_row_absolute(row) {
                assert!(
                    sources.insert(source),
                    "source row is shown only once, including the dock"
                );
            }
        }
        assert_eq!(after.max_scroll_offset(), 0);
        assert_eq!(
            (
                terminal.vt.screen.grid.row_len(),
                terminal.vt.screen.grid.rows()
            ),
            (40, 24)
        );
    }

    #[test]
    fn transcript_canvas_collapsed_short_block_keeps_its_top_origin() {
        let (mut renderer, _, mut policy) = fixture(false);
        let mut terminal = TerminalState::new(40, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07echo first\r\n\x1b]133;C\x07one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let sequence = terminal.command_records().front().unwrap().sequence;
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let command_row = text_row(&before, "$ echo first");
        assert!(policy.collapse(sequence));
        let collapsed =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(collapsed.document_rows() < collapsed.visible_rows());
        assert_eq!(collapsed.top_padding(), 0);
        assert_eq!(text_row(&collapsed, "$ echo first"), command_row);
        assert_eq!(collapsed.view_document_row(23), None);
        terminal.process_input(b"echo second\r\n\x1b]133;C\x07nextline\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(text_row(&after, "$ echo first"), command_row);
        assert_eq!(after.max_scroll_offset(), 0);
    }

    #[test]
    fn transcript_canvas_split_completion_and_prompt_keep_fractional_reader() {
        let (mut renderer, mut terminal, policy) = fixture(true);
        terminal.process_input(b"printf lines\r\n\x1b]133;C\x07live\r\n");
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        canvas.scroll(87.5, true);
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let translation = renderer.canvas_geometry.translation;
        let source = (0..before.rows())
            .find_map(|row| {
                before
                    .raw_anchor_at(DisplayPoint::new(row, 0))
                    .map(|anchor| (row, anchor))
            })
            .unwrap();
        for bytes in [
            b"\x1b]133;D;0\x07".as_slice(),
            b"\x1b]133;A\x07$ \x1b]133;B\x07".as_slice(),
        ] {
            terminal.process_input(bytes);
            let after =
                renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
            assert!(
                after.is_transformed(),
                "shell marker read boundaries never expose the raw grid"
            );
            assert_eq!(
                after.raw_anchor_at(DisplayPoint::new(source.0, 0)),
                Some(source.1)
            );
            assert_eq!(renderer.canvas_geometry.translation, translation);
            assert!(!state.follows_bottom());
        }
    }

    #[test]
    fn transcript_canvas_gpu_shaders_validate_with_fixed_composer_clipping() {
        let main = include_str!("gpu/shader.wgsl");
        let dual = format!(
            "enable dual_source_blending;\n{main}\n{}",
            include_str!("gpu/shader_fg_dual.wgsl")
        );
        for source in [main, dual.as_str()] {
            let module =
                wgpu::naga::front::wgsl::parse_str(source).expect("valid canvas shader syntax");
            wgpu::naga::valid::Validator::new(
                wgpu::naga::valid::ValidationFlags::all(),
                wgpu::naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .expect("valid single/dual-source canvas shader");
        }
        assert_eq!(std::mem::size_of::<gpu::instance::GridUniforms>(), 48);
    }

    fn fixture(chat: bool) -> (TerminalRenderer, TerminalState, ProjectionPolicy) {
        let mut renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        renderer.chat_mode = chat;
        renderer.gpu_rendering = false;
        renderer.line_height = 20.0;
        renderer.char_width = 9.0;
        let mut terminal = TerminalState::new(40, 16);
        for index in 0..24 {
            terminal.process_input(format!("\x1b]133;A\x07$ \x1b]133;B\x07echo {index}\r\n\x1b]133;C\x07canary_{index:02}\r\n\x1b]133;D;0\x07").as_bytes());
        }
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let mut policy = ProjectionPolicy::new();
        policy.set_block_chrome(true, 0);
        policy.set_chat_mode(chat);
        policy.set_block_spacing(chat);
        (renderer, terminal, policy)
    }

    #[test]
    fn unavailable_projection_disarms_pointer_geometry_and_retained_frames() {
        let (mut renderer, mut terminal, policy) = fixture(false);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let retained =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(retained.is_available());
        terminal.set_projection_test_row_budget(0);
        let unavailable =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(!unavailable.is_available());
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 320.0));
        renderer.last_content_rect = Some(rect);
        renderer.dragging_scrollbar = true;
        renderer.scroll_pixel_offset = 3.0;
        renderer.set_projection_frame(&terminal, unavailable, &policy);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                renderer.render(
                    ui,
                    &mut terminal,
                    true,
                    false,
                    &crate::search::SearchState::default(),
                    &[],
                    &None,
                );
            },
        );
        output.textures_delta.clear();
        assert!(renderer.last_content_rect.is_none());
        let terminal_ptr = &terminal as *const TerminalState as usize;
        assert!(!renderer.live_content_contains(terminal_ptr, rect.center()));
        assert!(!renderer.dragging_scrollbar);
        assert_eq!(renderer.scroll_pixel_offset, 0.0);
        assert!(!renderer.pointer_link_eligible_projected(&terminal, &retained, rect.center()));
        assert!(!renderer.pointer_app_mouse_eligible_projected(
            &terminal,
            &retained,
            rect.center()
        ));
        terminal.set_projection_test_row_budget(131_072);
        let recovered =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(recovered.is_available());
        assert!(
            !retained.is_available(),
            "recovery cannot resurrect old coordinates"
        );
        renderer.last_content_rect = Some(rect);
        assert!(!renderer.pointer_link_eligible_projected(&terminal, &retained, rect.center()));
        assert!(!renderer.pointer_app_mouse_eligible_projected(
            &terminal,
            &retained,
            rect.center()
        ));
    }

    #[test]
    fn transcript_canvas_overscan_preserves_cells_and_pty_dimensions() {
        for chat in [false, true] {
            let (mut renderer, mut terminal, policy) = fixture(chat);
            let ctx = egui::Context::default();
            let mut state = ProjectionViewState::new();
            let mut canvas = TranscriptCanvas::default();
            let before =
                renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
            canvas.scroll(3.25, true);
            let after =
                renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
            assert_eq!(after.rows(), before.rows() + 1);
            assert_eq!(after.visible_rows(), before.visible_rows());
            assert_eq!(after.max_scroll_offset(), before.max_scroll_offset());
            assert_eq!(after.view_document_row(1), before.view_document_row(0));
            assert_eq!(
                after.cells()[1]
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>(),
                before.cells()[0]
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
            );
            assert_eq!(renderer.canvas_geometry.translation, 16.75);
            assert_eq!(
                (
                    terminal.vt.screen.grid.row_len(),
                    terminal.vt.screen.grid.rows()
                ),
                (40, 16)
            );
            let content =
                egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
            let before_y = content.top();
            let after_y = renderer.canvas_row_span(content, 1, renderer.line_height).0;
            assert_eq!(after_y - before_y, 3.25);
            canvas.scroll(0.5, true);
            let subpixel =
                renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
            assert!(
                std::sync::Arc::ptr_eq(&after.cells_arc(), &subpixel.cells_arc()),
                "fractional frames reuse the materialized cells instead of rebuilding the transcript"
            );
            assert_eq!(renderer.canvas_geometry.translation, 16.25);
        }
    }

    #[test]
    fn long_glass_prompt_uses_actual_pane_font_and_stable_native_grid_budget() {
        let ctx = egui::Context::default();
        let mut renderer = TerminalRenderer::new(
            14.0,
            20.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        renderer.gpu_rendering = false;
        let mut output = ctx.run_ui(Default::default(), |_| {
            for outer in [
                egui::Rect::from_min_size(egui::pos2(365.0, 171.0), egui::vec2(859.0, 759.0)),
                egui::Rect::from_min_size(egui::pos2(310.0, 151.0), egui::vec2(350.0, 477.0)),
            ] {
                for font in [14.0, 36.0] {
                    renderer.font_size = font;
                    renderer.chat_mode = true;
                    renderer.sync_font_metrics(&ctx);
                    let native = reference_terminal_rects(outer, true, false).0;
                    let size = renderer.grid_dimensions(native.size());
                    let mut terminal = TerminalState::new(size.0, size.1);
                    terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07");
                    renderer.sync_glass_presentation(&ctx, true, &terminal, outer.height());
                    assert!(renderer.chat_mode);
                    let short_size = renderer.grid_dimensions(native.size());
                    let limit = crate::glass_shell::editable_input_limit(
                        outer.height(),
                        renderer.line_height,
                    );
                    let lines = (limit / renderer.line_height).floor() as usize + 1;
                    assert!(
                        lines < size.1,
                        "fixture must remain in the actual native grid"
                    );
                    for _ in 0..lines {
                        terminal.process_input(b"x\r\n");
                    }
                    let cells = terminal
                        .projected_viewport(renderer.history_projection, true)
                        .cells()
                        .to_vec();
                    renderer.sync_glass_presentation(&ctx, true, &terminal, outer.height());
                    assert!(!renderer.chat_mode);
                    assert!(renderer.continuous_block);
                    let (fallback_native, _, footer) = reference_terminal_rects(outer, true, true);
                    assert_eq!(
                        renderer.grid_dimensions(fallback_native.size()),
                        short_size,
                        "input length must not resize actualPTY rows OR columns"
                    );
                    assert_native_cells_equal(
                        terminal
                            .projected_viewport(renderer.history_projection, true)
                            .cells(),
                        cells.as_slice(),
                    );
                    assert_eq!(footer.unwrap().height(), crate::glass_shell::COMPOSER_HEIGHT);
                    // Readline redraws the same prompt with CUP + erase-to-end.
                    // ED2 is different: it archives visible native content.
                    terminal.process_input(b"\x1b[H\x1b[J$ ");
                    assert_eq!(terminal.native_prompt_input_rows(), Some(1));
                    renderer.sync_glass_presentation(&ctx, true, &terminal, outer.height());
                    assert!(
                        renderer.chat_mode,
                        "shortening the same real prompt restores docking: pane={:?}, font={font}, line={}, native_rows={:?}, limit={limit}, cursor=({},{}), wrapped={:?}",
                        outer.size(), renderer.line_height, terminal.native_prompt_input_rows(), terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col, terminal.vt.screen.grid.row_wrapped
                    );
                    assert_eq!(renderer.grid_dimensions(native.size()), short_size);
                    assert_eq!((terminal.vt.screen.grid.row_len(), terminal.vt.screen.grid.rows()), size);
                    for _ in 0..lines {
                        terminal.process_input(b"x\r\n");
                    }
                    let archived_cells = terminal.vt.screen.grid.to_vec()[..lines].to_vec();
                    terminal.process_input(b"\x1b[2J\x1b[H");
                    let actual_archive = terminal.scrollback.iter().map(|row| row.decompress()).collect::<Vec<_>>();
                    assert_native_cells_equal(&actual_archive, &archived_cells);
                    renderer.sync_glass_presentation(&ctx, true, &terminal, outer.height());
                    assert!(!renderer.chat_mode, "ED2 may not delete archived real input to force a short dock");
                    assert_eq!(renderer.grid_dimensions(native.size()), short_size);
                }
            }
            // Zoom in the same pane: the very first decision must use new metrics.
            let mut terminal = TerminalState::new(50, 30);
            terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\ntwo\r\nthree\r\n");
            renderer.font_size = 8.0;
            renderer.sync_glass_presentation(&ctx, true, &terminal, 477.0);
            assert!(renderer.chat_mode);
            renderer.font_size = 48.0;
            renderer.sync_glass_presentation(&ctx, true, &terminal, 477.0);
            assert!(
                !renderer.chat_mode,
                "same-frame new font cannot reuse the previous small-font cap"
            );
        });
        output.textures_delta.clear();
        drop(output);
    }

    #[test]
    fn glass_layout_redocks_after_resize_and_preserves_input_ownership() {
        let ctx = egui::Context::default();
        let (mut renderer, mut terminal, _) = fixture(true);
        terminal.process_input("中abc".repeat(50).as_bytes());
        terminal.ime_enabled = true;
        terminal.preedit_text = "中文组合".into();
        terminal.preedit_cursor = 2;
        renderer.ime_enabled = true;
        renderer.requested_initial_focus = true;
        let mut saw_dock = false;
        let mut saw_fallback = false;
        let mut output = ctx.run_ui(Default::default(), |_| {
            for tools_height in [
                crate::glass_shell::COMPOSER_HEIGHT,
                crate::glass_shell::chrome_control_height(32.0) + 12.0,
                crate::glass_shell::chrome_control_height(72.0) + 12.0,
            ] {
                renderer.reference_tools_height = tools_height;
                for (chat, width, height) in [
                    (true, 900.0, 759.0),
                    (true, 240.0, 350.0),
                    (true, 900.0, 759.0),
                    (false, 900.0, 759.0),
                    (true, 900.0, 759.0),
                    (true, 500.0, 477.0),
                    (true, 900.0, 759.0),
                ] {
                    let outer = egui::Rect::from_min_size(
                        egui::pos2(80.0, 150.0),
                        egui::vec2(width, height),
                    );
                    renderer.sync_glass_presentation(&ctx, chat, &terminal, height);
                    let native =
                        reference_terminal_rects_with_height(outer, true, true, tools_height).0;
                    let size = renderer.grid_dimensions(native.size());
                    terminal.on_resize(size.0, size.1);
                    let cursor = (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col);
                    let cells = terminal.vt.screen.grid.to_vec();
                    let presentation = renderer.resolve_glass_layout(&terminal, outer);
                    let expected = terminal.native_prompt_input_rows().is_some_and(|rows| {
                        rows as f32 * renderer.line_height
                            <= crate::glass_shell::editable_input_limit_with_height(
                                height,
                                renderer.line_height,
                                tools_height,
                            )
                    });
                    assert_eq!(renderer.chat_mode, expected);
                    saw_dock |= chat && expected;
                    saw_fallback |= chat && !expected;
                    assert_eq!(
                        presentation,
                        reference_terminal_rects_with_height(outer, true, !expected, tools_height)
                            .1
                    );
                    assert_eq!(renderer.projection_view_rows.is_some(), expected);
                    assert_eq!(renderer.foreground_footer_rect.is_none(), expected);
                    assert_eq!(renderer.grid_dimensions(native.size()), size);
                    assert_eq!(
                        (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
                        cursor
                    );
                    assert_native_cells_equal(&terminal.vt.screen.grid.to_vec(), &cells);
                    assert_eq!(terminal.preedit_text, "中文组合");
                    assert_eq!(terminal.preedit_cursor, 2);
                    assert!(terminal.ime_enabled && renderer.ime_enabled);
                    assert!(renderer.requested_initial_focus);
                    let metrics = (renderer.char_width, renderer.line_height);
                    renderer.sync_font_metrics(&ctx);
                    assert_eq!(
                        (renderer.char_width, renderer.line_height),
                        metrics,
                        "a fallback render cannot change next frame's PTY budget"
                    );
                }
            }
        });
        output.textures_delta.clear();
        assert!(saw_dock && saw_fallback);
    }

    #[test]
    fn block_presentation_docks_the_real_prompt_without_command_bubbles() {
        let ctx = egui::Context::default();
        let (mut renderer, terminal, _) = fixture(true);
        let outer = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(700.0, 600.0));
        let cells = terminal.vt.screen.grid.to_vec();
        let cursor = (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col);
        ctx.run_ui(Default::default(), |_| {
            for chat in [false, true, false] {
                renderer.sync_glass_presentation(&ctx, chat, &terminal, outer.height());
                renderer.resolve_glass_layout(&terminal, outer);
                assert!(renderer.chat_mode);
                assert!(!renderer.continuous_block);
                assert_eq!(renderer.chat_command_bubbles, chat);
                assert!(renderer.foreground_footer_rect.is_none());
                assert_native_cells_equal(&terminal.vt.screen.grid.to_vec(), &cells);
                assert_eq!(
                    (terminal.vt.screen.cursor_row, terminal.vt.screen.cursor_col),
                    cursor
                );
            }
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn glass_fallback_metrics_and_short_prompt_recovery_are_stable() {
        let ctx = egui::Context::default();
        let (mut renderer, mut terminal, _) = fixture(true);
        let outer = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 477.0));
        for _ in 0..12 {
            terminal.process_input(b"line\r\n");
        }
        let mut output = ctx.run_ui(Default::default(), |_| {
            renderer.sync_glass_presentation(&ctx, true, &terminal, outer.height());
            renderer.resolve_glass_layout(&terminal, outer);
            assert!(!renderer.chat_mode);
            let metrics = (renderer.char_width, renderer.line_height);
            for _ in 0..32 {
                renderer.sync_font_metrics(&ctx);
                renderer.resolve_glass_layout(&terminal, outer);
                assert!(!renderer.chat_mode);
                assert_eq!((renderer.char_width, renderer.line_height), metrics);
            }
            terminal.process_input(b"\x1b[H\x1b[J$ ");
            renderer.resolve_glass_layout(&terminal, outer);
            assert!(renderer.chat_mode);
            terminal.process_input(b"echo running\r\n\x1b]133;C\x07");
            renderer.resolve_glass_layout(&terminal, outer);
            assert!(renderer.chat_mode && renderer.foreground_footer_rect.is_some());
            terminal.process_input(b"done\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
            renderer.resolve_glass_layout(&terminal, outer);
            assert!(renderer.chat_mode && renderer.foreground_footer_rect.is_none());
            renderer.sync_glass_presentation(&ctx, false, &terminal, outer.height());
            renderer.resolve_glass_layout(&terminal, outer);
            assert!(renderer.chat_mode && !renderer.glass_chat_requested);
            assert!(!renderer.chat_command_bubbles);
            let block_metrics = (renderer.char_width, renderer.line_height);
            renderer.sync_font_metrics(&ctx);
            assert_eq!((renderer.char_width, renderer.line_height), block_metrics);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn unified_bookmark_skips_clipped_rows_until_the_marker_fits() {
        let row = |top| egui::Rect::from_min_max(egui::pos2(20.0, top), egui::pos2(380.0, 330.0));
        assert_eq!(unified_bookmark_y(row(326.75), 336.75), None);
        assert_eq!(unified_bookmark_y(row(324.0), 334.0), Some(327.0));
        assert_eq!(unified_bookmark_y(row(310.0), 320.0), Some(320.0));
        assert_eq!(unified_bookmark_y(row(310.0), 300.0), Some(313.0));
    }

    #[test]
    fn unified_chrome_provides_selection_and_context_targets_without_block_cards() {
        let (mut renderer, mut terminal, mut policy) = fixture(false);
        renderer.select_presentation(crate::config::TerminalMode::Unified);
        policy.set_block_chrome(false, 0);
        policy.set_block_spacing(false);
        policy.set_retain_identity_canvas(true);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let retained =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(renderer
            .block_chrome_snapshot(&terminal, &retained, retained.rows())
            .is_none());
        let entries = renderer
            .unified_chrome_snapshot(&terminal, &retained, retained.rows())
            .expect("Unified mode should produce lightweight chrome entries");
        let finished = entries
            .iter()
            .find(|entry| !entry.live)
            .expect("completed command should be visible in Unified chrome");
        let content = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
        let hit_pos = egui::pos2(
            content.left() + 16.0,
            content.top() + (finished.span.first_row as f32 + 0.5) * renderer.line_height,
        );
        let target = renderer
            .unified_block_at_position(
                &entries,
                hit_pos,
                content,
                renderer.line_height,
                retained.rows(),
            )
            .expect("right-click inside Unified completed zone should resolve target");
        assert_eq!(target.id, finished.id);
    }

    #[test]
    fn unified_inline_quick_actions_respect_blank_tail_and_hit_targets() {
        let (mut renderer, mut terminal, mut policy) = fixture(false);
        renderer.select_presentation(crate::config::TerminalMode::Unified);
        policy.set_block_chrome(false, 0);
        policy.set_block_spacing(false);
        policy.set_retain_identity_canvas(true);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let retained =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(renderer
            .block_chrome_snapshot(&terminal, &retained, retained.rows())
            .is_none());
        let mut entries = renderer
            .unified_chrome_snapshot(&terminal, &retained, retained.rows())
            .expect("Unified mode should produce lightweight chrome entries");
        let finished_idx = entries
            .iter()
            .position(|entry| !entry.live)
            .expect("completed command should be visible in Unified chrome");
        let content = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
        let mut grid = retained.cells().to_vec();
        let row_idx = entries[finished_idx].span.first_row;

        // Unhovered entries do not show inline quick-actions.
        assert!(renderer
            .unified_quick_actions_for_entry(
                &entries[finished_idx],
                true,
                &grid,
                content,
                renderer.char_width,
                renderer.line_height,
            )
            .is_none());

        // Hovering a completed zone exposes Copy and ⋮ on verified blank trailing cells.
        entries[finished_idx].hovered = true;
        let layout = renderer
            .unified_quick_actions_for_entry(
                &entries[finished_idx],
                true,
                &grid,
                content,
                renderer.char_width,
                renderer.line_height,
            )
            .expect("hovered completed entry with blank tail should expose quick actions");
        let copy_rect = layout
            .copy_rect
            .expect("command with text should include Copy quick action");
        assert!(content.contains_rect(copy_rect));
        assert!(content.contains_rect(layout.menu_rect));
        assert!(copy_rect.right() < layout.menu_rect.left());
        assert_eq!(layout.cluster_left, copy_rect.left());

        let expected_id = entries[finished_idx].id.clone();
        assert_eq!(
            renderer.unified_quick_action_at_position(
                &entries,
                &terminal,
                &grid,
                copy_rect.center(),
                content,
                renderer.char_width,
                renderer.line_height,
            ),
            Some((
                expected_id.clone(),
                UnifiedQuickActionKind::CopyCommand,
                copy_rect,
            ))
        );
        assert_eq!(
            renderer.unified_quick_action_at_position(
                &entries,
                &terminal,
                &grid,
                layout.menu_rect.center(),
                content,
                renderer.char_width,
                renderer.line_height,
            ),
            Some((
                expected_id,
                UnifiedQuickActionKind::ActionsMenu,
                layout.menu_rect,
            ))
        );
        // Non-blank command cells on the left must never be claimed by quick actions.
        assert!(renderer
            .unified_quick_action_at_position(
                &entries,
                &terminal,
                &grid,
                egui::pos2(content.left() + 4.0, copy_rect.center().y),
                content,
                renderer.char_width,
                renderer.line_height,
            )
            .is_none());

        // A glyph overlapping Copy's column drops Copy while keeping ⋮ on blank tail.
        let copy_col = ((copy_rect.left() - content.left()) / renderer.char_width).floor() as usize;
        grid[row_idx][copy_col].character = 'X';
        let menu_only = renderer
            .unified_quick_actions_for_entry(
                &entries[finished_idx],
                true,
                &grid,
                content,
                renderer.char_width,
                renderer.line_height,
            )
            .expect("⋮ should remain when its own trailing cells stay blank");
        assert!(menu_only.copy_rect.is_none());
        assert_eq!(menu_only.cluster_left, menu_only.menu_rect.left());

        // A glyph overlapping ⋮'s column suppresses quick actions completely.
        let menu_col =
            ((layout.menu_rect.left() - content.left()) / renderer.char_width).floor() as usize;
        grid[row_idx][menu_col].character = 'Z';
        assert!(renderer
            .unified_quick_actions_for_entry(
                &entries[finished_idx],
                true,
                &grid,
                content,
                renderer.char_width,
                renderer.line_height,
            )
            .is_none());
    }

    #[test]
    fn bookmarked_block_marker_fractions_tracks_only_bookmarked_completed_records() {
        let (_renderer, terminal, _policy) = fixture(false);
        let empty = std::collections::HashSet::new();
        assert!(TerminalRenderer::bookmarked_block_marker_fractions(&terminal, &empty).is_empty());

        let completed: Vec<u64> = terminal
            .command_records()
            .iter()
            .filter(|record| record.complete)
            .map(|record| record.sequence)
            .collect();
        assert!(
            completed.len() >= 2,
            "fixture should contain at least two completed commands"
        );
        let live_seq = terminal
            .command_records()
            .iter()
            .find(|record| !record.complete)
            .map(|record| record.sequence);

        let mut single = std::collections::HashSet::new();
        single.insert(completed[0]);
        if let Some(seq) = live_seq {
            single.insert(seq);
        }
        let one = TerminalRenderer::bookmarked_block_marker_fractions(&terminal, &single);
        assert_eq!(one.len(), 1);
        assert!((0.0..=1.0).contains(&one[0]));

        let mut two_set = std::collections::HashSet::new();
        two_set.insert(completed[0]);
        two_set.insert(*completed.last().unwrap());
        let two = TerminalRenderer::bookmarked_block_marker_fractions(&terminal, &two_set);
        assert_eq!(two.len(), 2);
        assert!(two[0] < two[1]);
        assert!((0.0..=1.0).contains(&two[1]));
    }

    #[test]
    fn unified_left_rail_bookmark_indicator_stays_strictly_clear_of_column_zero() {
        for content_left in [4.0_f32, 6.0, 8.0, 16.0] {
            for rail_width in [2.5_f32, 3.0, 3.5] {
                let rail_left = (content_left - rail_width - 1.5).max(content_left - 6.0);
                let rail_right = (rail_left + rail_width).min(content_left - 0.5);
                let rail_rect = egui::Rect::from_min_max(
                    egui::pos2(rail_left, 10.0),
                    egui::pos2(rail_right.max(rail_left + 1.0), 40.0),
                );
                let (center, dot_radius, halo_radius) =
                    unified_rail_bookmark_indicator(rail_rect, content_left, 20.0)
                        .expect("rail with >= 4px left padding should fit bookmark indicator");
                assert!(
                    center.x + dot_radius <= content_left - 0.5 + 1e-4,
                    "dot must never cross column 0: center={center:?} dot={dot_radius} content_left={content_left}"
                );
                assert!(
                    center.x + halo_radius <= content_left - 0.5 + 1e-4,
                    "halo must never cross column 0: center={center:?} halo={halo_radius} content_left={content_left}"
                );
                assert!(center.x - dot_radius >= 0.0);
            }
        }
        // Zero/tiny padding leaves no room left of column 0: fail closed.
        let tight_rail = egui::Rect::from_min_max(egui::pos2(0.0, 10.0), egui::pos2(1.0, 40.0));
        assert!(unified_rail_bookmark_indicator(tight_rail, 1.0, 20.0).is_none());

        // Verify content_size() columns never change when toggling continuous_block.
        let (mut renderer, _, _) = fixture(false);
        let available = egui::vec2(640.0, 400.0);
        renderer.block_mode = true;
        renderer.continuous_block = false;
        let block_dims = renderer.grid_dimensions(available);
        renderer.continuous_block = true;
        let unified_dims = renderer.grid_dimensions(available);
        assert_eq!(block_dims, unified_dims);
    }

    #[test]
    fn unified_rail_hit_guard_blocks_col0_mouse_reporting_alt_screen_and_drag() {
        let content = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
        let rail_pos = egui::pos2(16.0, 40.0);
        let col0_pos = egui::pos2(20.0, 40.0);
        let far_left = egui::pos2(10.0, 40.0);

        assert!(unified_rail_hit_allowed(
            true, false, false, false, rail_pos, content
        ));
        // Column 0 and interior cells belong to native text selection, never the rail.
        assert!(!unified_rail_hit_allowed(
            true, false, false, false, col0_pos, content
        ));
        assert!(!unified_rail_hit_allowed(
            true, false, false, false, far_left, content
        ));
        // App mouse reporting, alt-screen, active drag, and disabled interaction all fail closed.
        assert!(!unified_rail_hit_allowed(
            true, true, false, false, rail_pos, content
        ));
        assert!(!unified_rail_hit_allowed(
            true, false, true, false, rail_pos, content
        ));
        assert!(!unified_rail_hit_allowed(
            true, false, false, true, rail_pos, content
        ));
        assert!(!unified_rail_hit_allowed(
            false, false, false, false, rail_pos, content
        ));
    }

    #[test]
    fn popup_readable_outcome_color_lifts_dark_light_theme_inks_and_keeps_bright_hues() {
        use crate::block_mode::BlockOutcome;
        // Dark ANSI inks from light terminal themes are lifted for dark glass popup legibility.
        let dark_green = Color32::from_rgb(0, 96, 32);
        let dark_red = Color32::from_rgb(130, 16, 16);
        let dark_amber = Color32::from_rgb(120, 75, 0);
        let lifted_green = popup_readable_outcome_color(dark_green, BlockOutcome::Success);
        let lifted_red = popup_readable_outcome_color(dark_red, BlockOutcome::Failed(1));
        let lifted_amber = popup_readable_outcome_color(dark_amber, BlockOutcome::Unknown);
        assert_ne!(lifted_green, dark_green);
        assert_ne!(lifted_red, dark_red);
        assert_ne!(lifted_amber, dark_amber);
        assert!(f32::from(lifted_green.g()) > 180.0);
        assert!(f32::from(lifted_red.r()) > 200.0);
        assert!(f32::from(lifted_amber.r()) > 200.0);

        // Already-bright dark-theme ANSI hues are preserved verbatim.
        let bright_green = Color32::from_rgb(120, 230, 150);
        assert_eq!(
            popup_readable_outcome_color(bright_green, BlockOutcome::Success),
            bright_green
        );
    }

    #[test]
    fn continuous_glass_block_retains_raw_rows_copy_fractional_and_reading_anchor() {
        let (mut renderer, mut terminal, mut policy) = fixture(false);
        renderer.continuous_block = true;
        policy.set_block_chrome(false, 0);
        policy.set_block_spacing(false);
        let revision = policy.revision();
        assert!(policy.set_retain_identity_canvas(true));
        assert!(policy.revision() > revision);
        let identity = terminal.projected_viewport(renderer.history_projection, true);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let retained =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(retained.is_transformed());
        // The retained identity plan must not resurrect visual cards or their hits.
        // First prove this real semantic fixture would have cards in the old style.
        renderer.continuous_block = false;
        assert!(renderer
            .block_chrome_snapshot(&terminal, &retained, retained.rows())
            .is_some());
        assert!(renderer
            .compute_projected_block_chrome(&terminal, &retained)
            .is_some());
        renderer.continuous_block = true;
        assert!(renderer
            .block_chrome_snapshot(&terminal, &retained, retained.rows())
            .is_none());
        assert!(renderer
            .compute_projected_block_chrome(&terminal, &retained)
            .is_none());
        assert_native_cells_equal(retained.cells(), identity.cells());
        let content = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
        renderer.last_content_rect = Some(content);
        let cursor = retained.cursor();
        assert!(retained.application_cell(cursor).is_some());
        let pointer = cursor_rect(
            content,
            cursor.row,
            cursor.column,
            renderer.char_width,
            renderer.line_height,
        )
        .center();
        assert!(renderer.pointer_app_mouse_eligible_projected(&terminal, &retained, pointer));
        assert!(renderer.pointer_link_eligible_projected(&terminal, &retained, pointer));
        assert_eq!(
            grid_position_from_content(
                renderer.canvas_pointer_position(pointer),
                renderer.canvas_mapping_rect(content),
                renderer.char_width,
                renderer.line_height,
                retained.columns(),
                retained.rows()
            ),
            (cursor.row, cursor.column)
        );
        assert!(!renderer.pointer_app_mouse_eligible_projected(
            &terminal,
            &retained,
            content.max + egui::vec2(1.0, 1.0)
        ));
        for row in 0..retained.rows() {
            assert_eq!(
                retained.row_kind(row),
                Some(crate::terminal::ProjectedRowKind::Raw)
            );
            for col in 0..retained.columns() {
                assert_eq!(
                    retained.raw_anchor_at(DisplayPoint::new(row, col)),
                    identity.raw_anchor_at(DisplayPoint::new(row, col))
                );
            }
        }
        terminal.start_selection((0, 0));
        terminal.update_selection((4, 10));
        let raw_copy = terminal.copy_selection();
        terminal.clear_text_selection();
        terminal.start_selection_projected(&retained, (0, 0));
        terminal.update_selection_projected(&retained, (4, 10));
        assert_eq!(terminal.copy_selection(), raw_copy);
        terminal.clear_text_selection();
        canvas.scroll(3.25, true);
        let scrolled =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(renderer.canvas_geometry.translation, 16.75);
        assert_eq!(scrolled.rows(), retained.rows() + 1);
        canvas.scroll(0.5, true);
        renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(renderer.canvas_geometry.translation, 16.25);
        canvas.scroll(87.5, true);
        let held = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let anchor = held.first_raw_anchor_in_row(0);
        let translation = renderer.canvas_geometry.translation;
        terminal.process_input(b"new output one\r\nnew output two\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(after.first_raw_anchor_in_row(0), anchor);
        assert_eq!(renderer.canvas_geometry.translation, translation);
        assert!(!state.follows_bottom());
        assert_eq!(
            (
                terminal.vt.screen.grid.row_len(),
                terminal.vt.screen.grid.rows()
            ),
            (40, 16)
        );
        terminal.process_input(b"\x1b[?1049h");
        let native =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(!native.is_transformed());
        terminal.process_input(b"\x1b[?1049l");
        assert!(renderer
            .canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx)
            .is_transformed());
    }

    #[test]
    fn transcript_canvas_chat_dock_and_pointer_stay_at_the_same_pixel() {
        let (mut renderer, mut terminal, policy) = fixture(true);
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let content = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), egui::vec2(360.0, 320.0));
        renderer.last_content_rect = Some(content);
        let row = before.cursor().row;
        let before_y = renderer.canvas_row_span(content, row, 20.0).0;
        let before_anchor = before.raw_anchor_at(DisplayPoint::new(row, 0));
        assert!(before_anchor.is_some());
        canvas.scroll(6.75, true);
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let row = after.cursor().row;
        assert_eq!(renderer.canvas_row_span(content, row, 20.0).0, before_y);
        let point = egui::pos2(content.left() + 1.0, before_y + 8.0);
        let mapped = renderer.canvas_pointer_position(point);
        let (mapped_row, mapped_col) = grid_position_from_content(
            mapped,
            renderer.canvas_mapping_rect(content),
            9.0,
            20.0,
            after.columns(),
            after.rows(),
        );
        assert_eq!(
            after.raw_anchor_at(DisplayPoint::new(mapped_row, mapped_col)),
            before_anchor
        );
        assert!(renderer.pointer_app_mouse_eligible_projected(&terminal, &after, point));
        // Repeated precision events cross whole-row boundaries without moving
        // the editor or changing which real cell receives a pointer/IME cursor.
        for _ in 0..128 {
            canvas.scroll(0.75, true);
            let frame =
                renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
            let row = frame.cursor().row;
            assert_eq!(renderer.canvas_row_span(content, row, 20.0).0, before_y);
            let mapped = renderer.canvas_pointer_position(point);
            let (row, col) = grid_position_from_content(
                mapped,
                renderer.canvas_mapping_rect(content),
                9.0,
                20.0,
                frame.columns(),
                frame.rows(),
            );
            assert_eq!(
                frame.raw_anchor_at(DisplayPoint::new(row, col)),
                before_anchor
            );
            assert_eq!(
                (
                    terminal.vt.screen.grid.row_len(),
                    terminal.vt.screen.grid.rows()
                ),
                (40, 16)
            );
        }
    }

    #[test]
    fn transcript_canvas_renderer_reuse_does_not_move_another_tab() {
        let (mut renderer, mut first, policy) = fixture(false);
        let (_, mut second, _) = fixture(false);
        let ctx = egui::Context::default();
        let mut state_a = ProjectionViewState::new();
        let mut state_b = ProjectionViewState::new();
        let mut canvas_a = TranscriptCanvas::default();
        let mut canvas_b = TranscriptCanvas::default();
        renderer.canvas_viewport(&mut first, &policy, &mut state_a, &mut canvas_a, &ctx);
        canvas_a.scroll(47.5, true);
        let first_view =
            renderer.canvas_viewport(&mut first, &policy, &mut state_a, &mut canvas_a, &ctx);
        let translation = renderer.canvas_geometry.translation;
        let second_view =
            renderer.canvas_viewport(&mut second, &policy, &mut state_b, &mut canvas_b, &ctx);
        assert_eq!(second_view.scroll_offset(), 0);
        assert_eq!(renderer.canvas_geometry.translation, 0.0);
        let restored =
            renderer.canvas_viewport(&mut first, &policy, &mut state_a, &mut canvas_a, &ctx);
        assert_eq!(
            first_view.view_document_row(0),
            restored.view_document_row(0)
        );
        assert_eq!(renderer.canvas_geometry.translation, translation);
    }

    #[test]
    fn transcript_canvas_streaming_does_not_move_a_reading_anchor() {
        let (mut renderer, mut terminal, policy) = fixture(false);
        terminal.process_input(b"printf lines\r\n\x1b]133;C\x07");
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        canvas.scroll(87.5, true);
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        let translation = renderer.canvas_geometry.translation;
        let source = (0..before.rows())
            .find_map(|row| {
                before
                    .raw_anchor_at(DisplayPoint::new(row, 0))
                    .map(|anchor| (row, anchor))
            })
            .unwrap();
        terminal.process_input(b"new one\r\nnew two\r\nnew three\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(
            after.raw_anchor_at(DisplayPoint::new(source.0, 0)),
            Some(source.1)
        );
        assert_eq!(renderer.canvas_geometry.translation, translation);
        assert!(!state.follows_bottom());
    }

    #[test]
    fn captured_selection_requests_edge_scroll_until_release() {
        let (mut renderer, _, policy) = fixture(false);
        renderer.continuous_block = true;
        let mut terminal = TerminalState::new(40, 8);
        terminal.set_inline_cli_launch(true);
        for index in 0..80 {
            terminal.process_input(format!("selected_{index:03}\r\n").as_bytes());
        }
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 200.0));
        let frame = |renderer: &mut TerminalRenderer,
                     terminal: &mut TerminalState,
                     state: &mut ProjectionViewState,
                     canvas: &mut TranscriptCanvas,
                     events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let viewport = renderer.canvas_viewport(terminal, &policy, state, canvas, &ctx);
                    renderer.set_projection_frame(terminal, viewport, &policy);
                    renderer.render_in_rect(
                        ui,
                        terminal,
                        true,
                        true,
                        false,
                        &Default::default(),
                        &[],
                        &None,
                        rect,
                    );
                },
            )
            .textures_delta
            .clear();
        };
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![],
        );
        let content = renderer.last_content_rect.unwrap();
        let start = content.min + egui::vec2(20.0, 30.0);
        let outside = egui::pos2(start.x, content.top() - 30.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![egui::Event::PointerMoved(outside)],
        );
        assert!(
            matches!(renderer.take_projected_scroll_request(), Some(ProjectedScrollRequest::SetPixelOffset(pixels)) if pixels > 0.0)
        );
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![],
        );
        assert!(renderer.take_projected_scroll_request().is_some());
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![button(outside, false)],
        );
        assert!(renderer.take_projected_scroll_request().is_none());
    }

    #[test]
    fn inline_cli_drag_keeps_the_press_cell_during_output() {
        let (mut renderer, _, policy) = fixture(false);
        renderer.continuous_block = true;
        let mut terminal = TerminalState::new(40, 8);
        terminal.set_inline_cli_launch(true);
        terminal.process_input(b"\x1b[?1002hfirst selected\r\nsecond selected\r\n");
        assert!(terminal.is_mouse_enabled());
        assert!(!terminal.application_owns_pointer());
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 200.0));
        let frame = |renderer: &mut TerminalRenderer,
                     terminal: &mut TerminalState,
                     state: &mut ProjectionViewState,
                     canvas: &mut TranscriptCanvas,
                     events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let viewport = renderer.canvas_viewport(terminal, &policy, state, canvas, &ctx);
                    renderer.set_projection_frame(terminal, viewport, &policy);
                    renderer.render_in_rect(
                        ui,
                        terminal,
                        true,
                        true,
                        false,
                        &Default::default(),
                        &[],
                        &None,
                        rect,
                    );
                },
            )
            .textures_delta
            .clear();
        };
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![],
        );
        let content = renderer.last_content_rect.unwrap();
        let point =
            |row: f32, col: f32| content.min + egui::vec2(9.0 * (col + 0.5), 20.0 * (row + 0.5));
        let start = point(0.0, 0.0);
        let end = point(1.0, 14.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        canvas.pause_follow();
        state.pause_canvas_follow();
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        terminal.process_input(b"\x1b[?2026hworking...\r\n\x1b[?2026l");
        frame(
            &mut renderer,
            &mut terminal,
            &mut state,
            &mut canvas,
            vec![egui::Event::PointerMoved(end), button(end, false)],
        );
        let selected = terminal.copy_selection().unwrap();
        assert_eq!(
            selected.lines().map(str::trim_end).collect::<Vec<_>>(),
            ["first selected", "second selected"]
        );
    }

    #[test]
    fn history_selection_copies_the_original_rows_after_output_and_resize() {
        let (renderer, _, _) = fixture(false);
        let mut terminal = TerminalState::new(36, 6);
        for row in 0..16 {
            terminal.process_input(format!("PAST {row:04} HELLO\r\n").as_bytes());
        }
        terminal.scroll(100);
        let historical = renderer.projected_viewport(&mut terminal);
        assert!(historical.scroll_offset() > 0);
        assert!(terminal.inline_text_scope().is_none());
        assert!(terminal.start_inline_text_selection(
            &historical,
            (0, 0),
            crate::terminal::SelectionMode::Block,
        ));
        terminal.update_inline_text_selection((2, 14));
        assert!(terminal.finish_inline_text_selection(true));
        let expected = "PAST 0000 HELLO\nPAST 0001 HELLO\nPAST 0002 HELLO";
        assert_eq!(terminal.copy_selection().as_deref(), Some(expected));

        terminal.process_input(b"\x1b[?2026hnew output\r\nmore output\r\n\x1b[?2026l");
        renderer.projected_viewport(&mut terminal);
        assert_eq!(terminal.copy_selection().as_deref(), Some(expected));
        terminal.on_resize(30, 4);
        terminal.scroll(-2);
        renderer.projected_viewport(&mut terminal);
        assert_eq!(terminal.copy_selection().as_deref(), Some(expected));
        terminal.clear_text_selection();
        assert_eq!(terminal.copy_selection(), None);
    }

    #[test]
    fn live_selection_extends_to_the_pane_edge_after_leaving_its_cells() {
        let (mut renderer, _, _) = fixture(false);
        let mut terminal = TerminalState::new(40, 8);
        let line = "selected through to the very last column";
        terminal.process_input(b"\x1b[?1049h\x1b[2J\x1b[3;1H");
        terminal.process_input(line.as_bytes());
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(850.0, 200.0));
        let pane = egui::Rect::from_min_size(screen.min, egui::vec2(420.0, 200.0));
        let render = |renderer: &mut TerminalRenderer, terminal: &mut TerminalState, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    renderer.render_in_rect(
                        ui,
                        terminal,
                        true,
                        true,
                        false,
                        &Default::default(),
                        &[],
                        &None,
                        pane,
                    );
                },
            );
            output.textures_delta.clear();
        };
        render(&mut renderer, &mut terminal, Vec::new());
        let content = renderer.last_content_rect.unwrap();
        let start = content.min + egui::vec2(renderer.char_width * 0.5, renderer.line_height * 2.5);
        let beyond_edge = egui::pos2(pane.right() + 100.0, start.y);
        let primary = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        render(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerMoved(start), primary(start, true)],
        );
        render(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerMoved(beyond_edge)],
        );
        render(
            &mut renderer,
            &mut terminal,
            vec![primary(beyond_edge, false)],
        );
        assert_eq!(terminal.copy_selection().as_deref(), Some(line));

        let scrollbar_edge = egui::pos2(content.right(), start.y + renderer.line_height);
        render(
            &mut renderer,
            &mut terminal,
            vec![
                egui::Event::PointerMoved(scrollbar_edge),
                primary(scrollbar_edge, true),
            ],
        );
        render(
            &mut renderer,
            &mut terminal,
            vec![egui::Event::PointerMoved(start)],
        );
        render(&mut renderer, &mut terminal, vec![primary(start, false)]);
        assert_eq!(terminal.copy_selection().as_deref(), Some(line));
    }

    #[test]
    fn inline_cli_selection_remains_copyable_through_a_partially_painted_frame() {
        for press_in_sync in [false, true] {
            let (mut renderer, _, policy) = fixture(false);
            let mut terminal = TerminalState::new(40, 8);
            terminal.set_inline_cli_launch(true);
            terminal.process_input(b"visible alpha\r\nvisible second");
            let ctx = egui::Context::default();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 200.0));
            let cell_size = egui::vec2(renderer.char_width, renderer.line_height);
            let published = renderer.projected_viewport(&mut terminal);
            let canvas = renderer.canvas_geometry;
            let render = |renderer: &mut TerminalRenderer,
                          terminal: &mut TerminalState,
                          retain: bool,
                          events| {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(rect),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        if retain {
                            renderer.set_retained_projection_frame(
                                terminal,
                                published.clone(),
                                canvas,
                                true,
                            );
                        } else {
                            let viewport = renderer.projected_viewport(terminal);
                            renderer.set_projection_frame(terminal, viewport, &policy);
                        }
                        renderer.render_in_rect(
                            ui,
                            terminal,
                            !retain,
                            true,
                            false,
                            &Default::default(),
                            &[],
                            &None,
                            rect,
                        );
                    },
                );
                // No GPU upload in this headless interaction test.
                output.textures_delta.clear();
            };
            render(&mut renderer, &mut terminal, false, vec![]);
            let origin = renderer.last_content_rect.unwrap().min;
            let start = origin + egui::vec2(cell_size.x * 0.5, cell_size.y * 0.5);
            let end = origin + egui::vec2(cell_size.x * 12.5, cell_size.y * 1.5);
            let terminal_ptr = &terminal as *const TerminalState as usize;
            assert!(renderer.live_content_contains(terminal_ptr, start));
            assert!(!renderer.live_content_contains(usize::MAX, start));
            assert!(
                !renderer.live_content_contains(terminal_ptr, start - egui::vec2(0.0, cell_size.y))
            );
            let pointer = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let partial_update = b"\x1b[?2026h\x1b[2J\x1b[HWorking in a replacement frame";
            if press_in_sync {
                terminal.process_input(partial_update);
            }
            render(
                &mut renderer,
                &mut terminal,
                press_in_sync,
                vec![egui::Event::PointerMoved(start), pointer(start, true)],
            );
            assert!(terminal.inline_text_dragging());
            if !press_in_sync {
                terminal.process_input(partial_update);
            }
            assert!(terminal.vt.sync_output.active);
            assert!(terminal.projection_unavailable().is_none());
            render(
                &mut renderer,
                &mut terminal,
                true,
                vec![egui::Event::PointerMoved(end)],
            );
            assert!(!renderer.live_content_contains(terminal_ptr, end));
            assert_eq!(
                terminal.row_selection_cols_projected(&published, 1),
                Some((0, 12))
            );
            render(
                &mut renderer,
                &mut terminal,
                true,
                vec![pointer(end, false)],
            );
            assert!(!terminal.inline_text_dragging());
            assert!(renderer.take_retained_selection_release());
            let expected = ["visible alpha", "visible secon"];
            let selected = terminal.copy_selection().unwrap();
            assert_eq!(
                selected.lines().map(str::trim_end).collect::<Vec<_>>(),
                expected
            );
            terminal.process_input(b"\x1b[?2026l");
            render(&mut renderer, &mut terminal, false, vec![]);
            assert_eq!(
                terminal.copy_selection().as_deref(),
                Some(selected.as_str())
            );
        }
    }

    struct HistoryGesture {
        ctx: egui::Context,
        renderer: TerminalRenderer,
        terminal: TerminalState,
        policy: ProjectionPolicy,
        state: ProjectionViewState,
        canvas: TranscriptCanvas,
    }

    impl HistoryGesture {
        fn new(mode: crate::config::TerminalMode, history: bool) -> Self {
            let mut terminal = TerminalState::new(40, 8);
            if history {
                for row in 0..50 {
                    terminal.process_batch(format!("before {row:03}\r\n").as_bytes());
                }
            }
            terminal.process_batch(b"READY hello");
            let (mut renderer, _, mut policy) = fixture(false);
            renderer.select_presentation(mode);
            renderer.configure_glass_presentation(
                mode == crate::config::TerminalMode::Chat,
                &terminal,
                200.0,
            );
            policy.set_chat_mode(renderer.chat_mode);
            policy.set_chat_command_bubbles(renderer.chat_command_bubbles);
            policy.set_block_spacing(renderer.block_spacer_rows());
            let ctx = egui::Context::default();
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new("organism_system_reduced_motion"), true);
            });
            let mut scene = Self {
                ctx,
                renderer,
                terminal,
                policy,
                state: ProjectionViewState::new(),
                canvas: TranscriptCanvas::default(),
            };
            scene.frame(vec![]);
            scene.frame(vec![]);
            assert!(scene.state.follows_bottom());
            scene
        }

        fn cell(&self, column: f32, row: f32) -> egui::Pos2 {
            self.renderer.last_content_rect.unwrap().min
                + egui::vec2(
                    self.renderer.char_width * (column + 0.5),
                    self.renderer.line_height * (row + 0.5),
                )
        }

        fn primary(pos: egui::Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> ProjectedViewport {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(440.0, 200.0));
            let mut shown = None;
            self.ctx
                .run_ui(
                    egui::RawInput {
                        screen_rect: Some(rect),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        if ui.input(|input| input.pointer.primary_pressed()) {
                            let point = ui.input(|input| input.pointer.interact_pos().unwrap());
                            assert!(self.renderer.canvas_history_contains(point));
                            self.canvas.stop();
                            self.canvas.begin_history_press(self.state.follows_bottom());
                            self.state.pause_canvas_follow();
                        }
                        let viewport = self.renderer.canvas_viewport(
                            &mut self.terminal,
                            &self.policy,
                            &mut self.state,
                            &mut self.canvas,
                            &self.ctx,
                        );
                        assert!(viewport.is_transformed());
                        self.renderer.set_projection_frame(
                            &self.terminal,
                            viewport.clone(),
                            &self.policy,
                        );
                        let response = self.renderer.render_in_rect(
                            ui,
                            &mut self.terminal,
                            true,
                            true,
                            false,
                            &Default::default(),
                            &[],
                            &None,
                            rect,
                        );
                        self.renderer.finish_canvas_history_press(
                            &response,
                            &self.terminal,
                            &mut self.state,
                            &mut self.canvas,
                        );
                        shown = Some(viewport);
                    },
                )
                .textures_delta
                .clear();
            shown.unwrap()
        }

        fn output(&mut self) -> ProjectedViewport {
            self.terminal
                .process_batch("\r\n行\r\n".repeat(32).as_bytes());
            self.terminal.process_batch(b"DONE");
            self.frame(vec![])
        }
    }

    #[test]
    fn transcript_canvas_plain_click_at_live_tail_releases_the_temporary_pause() {
        use crate::config::TerminalMode;
        use HistoryGesture as Gesture;
        for mode in [TerminalMode::Block, TerminalMode::Chat] {
            for (in_one_frame, streaming, on_text) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (false, true, true),
            ] {
                let mut scene = Gesture::new(mode, false);
                let point = if on_text {
                    scene.cell(0.0, 0.0)
                } else {
                    scene.cell(20.0, 3.0)
                };
                let mut events = vec![
                    egui::Event::PointerMoved(point),
                    Gesture::primary(point, true),
                ];
                if !in_one_frame {
                    scene.frame(std::mem::take(&mut events));
                    assert!(
                        !scene.state.follows_bottom(),
                        "hold the anchor while pressed"
                    );
                    if streaming {
                        scene.output();
                        assert!(!scene.state.follows_bottom());
                    }
                }
                events.push(Gesture::primary(point, false));
                scene.frame(events);
                assert!(
                    !scene.terminal.has_text_selection(),
                    "{mode:?} single click"
                );
                assert!(
                    scene.state.follows_bottom(),
                    "{mode:?} must follow after click"
                );
                let view = scene.output();
                assert_eq!(view.scroll_offset(), 0);
                text_row(&view, "DONE");
            }
        }
    }

    #[test]
    fn transcript_canvas_consecutive_clicks_do_not_require_an_idle_frame() {
        for mode in [
            crate::config::TerminalMode::Block,
            crate::config::TerminalMode::Chat,
        ] {
            let mut scene = HistoryGesture::new(mode, false);
            scene
                .ctx
                .options_mut(|options| options.input_options.max_double_click_delay = 0.0);
            for point in [scene.cell(0.0, 0.0), scene.cell(20.0, 3.0)] {
                scene.frame(vec![
                    egui::Event::PointerMoved(point),
                    HistoryGesture::primary(point, true),
                ]);
                scene.frame(vec![HistoryGesture::primary(point, false)]);
                assert!(scene.state.follows_bottom(), "{mode:?} at {point:?}");
            }
            text_row(&scene.output(), "DONE");
        }
    }

    #[test]
    fn transcript_canvas_click_keeps_manual_reading_and_real_text_selection() {
        use crate::config::TerminalMode;
        use HistoryGesture as Gesture;
        for mode in [TerminalMode::Block, TerminalMode::Chat] {
            for scroll_while_pressed in [false, true] {
                let mut reading = Gesture::new(mode, true);
                let point = reading.cell(20.0, 3.0);
                let press = vec![
                    egui::Event::PointerMoved(point),
                    Gesture::primary(point, true),
                ];
                if scroll_while_pressed {
                    reading.frame(press.clone());
                }
                reading.canvas.scroll(68.5, true);
                let before = reading.frame(vec![]);
                if !scroll_while_pressed {
                    reading.frame(press);
                }
                reading.frame(vec![Gesture::primary(point, false)]);
                let after = reading.output();
                assert!(!reading.state.follows_bottom());
                let top = DisplayPoint::new(0, 0);
                assert!(before.raw_anchor_at(top).is_some());
                assert_eq!(after.raw_anchor_at(top), before.raw_anchor_at(top));
            }

            for (clicks, in_one_frame) in [(1, false), (2, false), (3, false), (2, true), (3, true)]
            {
                let mut scene = Gesture::new(mode, false);
                let start = scene.cell(0.0, 0.0);
                for _ in 0..clicks {
                    let mut events = vec![
                        egui::Event::PointerMoved(start),
                        Gesture::primary(start, true),
                    ];
                    if !in_one_frame {
                        scene.frame(std::mem::take(&mut events));
                    }
                    let end = if clicks == 1 {
                        scene.cell(4.0, 0.0)
                    } else {
                        start
                    };
                    if clicks == 1 {
                        scene.frame(vec![egui::Event::PointerMoved(end)]);
                    }
                    events.push(Gesture::primary(end, false));
                    scene.frame(events);
                }
                let selected = scene.terminal.copy_selection().unwrap();
                assert_eq!(
                    selected.trim_end(),
                    if clicks == 3 { "READY hello" } else { "READY" }
                );
                scene.output();
                assert_eq!(scene.terminal.copy_selection(), Some(selected));
                assert!(!scene.state.follows_bottom(), "{mode:?}, {clicks} clicks");
            }
        }
    }

    #[test]
    fn transcript_canvas_selection_at_live_tail_holds_the_next_output_chunk() {
        let (mut renderer, mut terminal, policy) = fixture(true);
        terminal.process_input(b"printf lines\r\n\x1b]133;C\x07");
        let ctx = egui::Context::default();
        let mut state = ProjectionViewState::new();
        let mut canvas = TranscriptCanvas::default();
        let before =
            renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(state.follows_bottom());
        let source = (0..before.rows())
            .find_map(|row| {
                before
                    .raw_anchor_at(DisplayPoint::new(row, 0))
                    .map(|anchor| (row, anchor))
            })
            .unwrap();
        canvas.pause_follow();
        state.pause_canvas_follow();
        renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(
            !state.follows_bottom(),
            "zero offset does not override selection ownership"
        );
        terminal.process_input(b"new one\r\nnew two\r\nnew three\r\nnew four\r\nnew five\r\n");
        let after = renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert_eq!(
            after.raw_anchor_at(DisplayPoint::new(source.0, 0)),
            Some(source.1)
        );
        assert!(!state.follows_bottom());
        state.scroll_to_bottom();
        renderer.canvas_viewport(&mut terminal, &policy, &mut state, &mut canvas, &ctx);
        assert!(
            state.follows_bottom(),
            "explicit live navigation resumes following"
        );
    }
}

#[cfg(test)]
mod alternate_scroll_encoder_tests {
    use super::*;
    #[test]
    fn alternate_scroll_arrow_matches_actual_native_keyboard_renderer() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let ctx = egui::Context::default();
        let consumed = std::collections::HashSet::new();
        let active_flags =
            u16::from(KITTY_DISAMBIGUATE) | KITTY_REPORT_EVENT_TYPES | KITTY_REPORT_ALL_KEYS;
        for (flags, report_all) in (0..=31).flat_map(|flags| [(flags, false), (flags, true)]) {
            let kitty_active = report_all || flags & active_flags != 0;
            for app_cursor in [false, true] {
                for up in [false, true] {
                    let key = if up {
                        egui::Key::ArrowUp
                    } else {
                        egui::Key::ArrowDown
                    };
                    let event = egui::Event::Key {
                        key,
                        physical_key: Some(key),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    };
                    let mut actual = Vec::new();
                    renderer.handle_keyboard_input(
                        &ctx,
                        &mut actual,
                        &consumed,
                        false,
                        flags,
                        report_all,
                        2,
                        1,
                        app_cursor,
                        false,
                        true,
                        true,
                        false,
                        &[event],
                    );
                    let expected = match (up, app_cursor && !kitty_active) {
                        (true, false) => b"\x1b[A",
                        (false, false) => b"\x1b[B",
                        (true, true) => b"\x1bOA",
                        (false, true) => b"\x1bOB",
                    };
                    assert_eq!(
                        actual, expected,
                        "native {flags}/{report_all}/{app_cursor}/{up}"
                    );
                    assert_eq!(
                        alternate_scroll_arrow_bytes(up, flags, report_all, app_cursor).as_deref(),
                        Some(expected.as_slice()),
                        "wheel {flags}/{report_all}/{app_cursor}/{up}"
                    );
                }
            }
        }
    }

    #[test]
    fn scalar_alt_uses_key_time_modifiers_and_consumes_only_encoded_pair() {
        let renderer = TerminalRenderer::new(
            14.0,
            8.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let alt = egui::Modifiers {
            alt: true,
            ..egui::Modifiers::NONE
        };
        let key = |modifiers, pressed| egui::Event::Key {
            key: egui::Key::X,
            physical_key: Some(egui::Key::X),
            pressed,
            repeat: false,
            modifiers,
        };
        let encode = |flags, meta_sends_escape, frame_alt, events: &[egui::Event]| {
            let mut bytes = Vec::new();
            renderer.handle_keyboard_input(
                &egui::Context::default(),
                &mut bytes,
                &std::collections::HashSet::new(),
                false,
                flags,
                false,
                0,
                0,
                false,
                false,
                false,
                meta_sends_escape,
                frame_alt,
                events,
            );
            bytes
        };
        let fast_alt = [
            key(alt, true),
            egui::Event::Text("x".into()),
            key(egui::Modifiers::NONE, false),
        ];
        assert_eq!(encode(0, true, false, &fast_alt), b"\x1bx");
        assert_eq!(encode(0, false, false, &fast_alt), b"x");
        let plain = [
            key(egui::Modifiers::NONE, true),
            egui::Event::Text("x".into()),
        ];
        assert_eq!(encode(0, true, true, &plain), b"x");
        // Text-only callers keep their existing explicit modifier fallback.
        assert_eq!(
            encode(0, true, true, &[egui::Event::Text("x".into())]),
            b"\x1bx"
        );
        // A neighboring non-printing key does not own independent text.
        let independent = [
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: alt,
            },
            egui::Event::Text("x".into()),
        ];
        assert!(key_to_terminal_sequence(egui::Key::Enter, alt, false, false).is_none());
        assert_eq!(encode(0, true, false, &independent), b"x");
        let named_then_text = [
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    shift: true,
                    ..egui::Modifiers::NONE
                },
            },
            egui::Event::Text("x".into()),
        ];
        assert_eq!(encode(1, true, false, &named_then_text), b"\x1b[13;2ux");
        let unpaired_text = [key(alt, true), egui::Event::Text("xy".into())];
        assert_eq!(encode(0, true, false, &unpaired_text), b"xy");
        let disambiguated = [
            key(alt, true),
            egui::Event::Text("x".into()),
            egui::Event::Text("tail".into()),
        ];
        assert_eq!(encode(1, true, false, &disambiguated), b"\x1b[120;3utail");
    }
}

#[cfg(test)]
mod native_rich_render_gate {
    use super::*;

    #[test]
    fn codex_motion_cannot_mix_live_clusters_with_an_outgoing_grid() {
        let mut terminal = TerminalState::new_with_host_context(
            20,
            10,
            crate::terminal::TerminalHostContext::new(None, "isolated scroll gate"),
        );
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_input(b"\x1b[?1049h\x1b[?1000h");
        for (body, eligible) in [
            ("a\r\nb\r\nc\r\nd\r\ne\r\nf", true),
            ("x\r\na\r\nb\r\nc\r\nd\r\ne\u{301}", false),
            ("a\r\nb\r\nc\r\nd\r\ne\r\nf", true),
        ] {
            terminal.process_input(format!("\x1b[H\x1b[2Jprompt\r\n{body}").as_bytes());
            let view = terminal.projected_viewport(HistoryProjection::identity(), false);
            assert!(terminal.native_grapheme_frame_available(&view));
            assert_eq!(can_interpolate_grid(&terminal, &view), eligible);
        }
    }

    #[test]
    fn cpu_colored_spaces_keep_background_when_all_text_is_padding() {
        let mut terminal = TerminalState::new_with_host_context(
            120,
            40,
            crate::terminal::TerminalHostContext::new(None, "isolated paint gate"),
        );
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_input(b"\x1b[?25l\x1b[2J");
        for row in 3..8 {
            terminal.process_input(
                format!("\x1b[{row};4H\x1b[48;2;67;233;143m{}", " ".repeat(18)).as_bytes(),
            );
        }
        let view = terminal.projected_viewport(HistoryProjection::identity(), false);
        assert!(view.scalar_only_frame());
        assert!(view
            .cells()
            .iter()
            .all(|row| cpu_text_end(row, &(0..120), true, None) == 0));
        let mut renderer = TerminalRenderer::new(
            12.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Auto,
            crate::theme::Theme::default(),
        );
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 800.0));
        let mut output = egui::Context::default().run_ui(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter().clone();
                renderer.render_grid_cpu(
                    ui,
                    &painter,
                    &terminal,
                    &view,
                    &crate::search::SearchState::new(),
                    &[],
                    view.cells(),
                    40,
                    120,
                    rect,
                    8.0,
                    20.0,
                    None,
                );
            },
        );
        output.textures_delta.clear();
        let color = Color32::from_rgb(67, 233, 143);
        let backgrounds = output
            .shapes
            .iter()
            .filter(|shape| matches!(&shape.shape, egui::Shape::Rect(rect) if rect.fill == color));
        assert_eq!(backgrounds.count(), 5 * 18);
    }

    #[test]
    fn production_cpu_paint_jobs_and_local_hits_preserve_all_six_original_clusters() {
        for text in [
            "e\u{301}",
            "👩\u{200d}💻",
            "👍🏽",
            "🇨🇳",
            "👩🏽\u{200d}💻",
            "✈\u{fe0f}",
        ] {
            let mut terminal = TerminalState::new_with_host_context(
                32,
                4,
                crate::terminal::TerminalHostContext::new(None, "isolated paint gate"),
            );
            assert!(terminal.enable_native_grapheme_model());
            terminal.process_input(format!("{text}X").as_bytes());
            let mut view_state = crate::terminal::ProjectionViewState::new();
            let viewport = terminal.projected_viewport_with_state(
                HistoryProjection::identity(),
                true,
                &crate::terminal::ProjectionPolicy::new(),
                &mut view_state,
            );
            assert!(viewport.is_available() && !viewport.is_transformed());
            let mut renderer = TerminalRenderer::new(
                12.0,
                0.0,
                1.0,
                crate::config::ScrollbarVisibility::Auto,
                crate::theme::Theme::default(),
            );
            let ctx = egui::Context::default();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(256.0, 80.0));
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter().clone();
                    renderer.render_grid_cpu(
                        ui,
                        &painter,
                        &terminal,
                        &viewport,
                        &crate::search::SearchState::new(),
                        &[],
                        viewport.cells(),
                        4,
                        32,
                        rect,
                        8.0,
                        20.0,
                        None,
                    );
                },
            );
            output.textures_delta.clear();
            #[cfg(not(all(target_os = "linux", feature = "native-rich-pango")))]
            let jobs: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(ref text) = shape.shape {
                        Some((
                            text.galley.job.text.clone(),
                            text.galley
                                .rows
                                .iter()
                                .map(|r| r.glyphs.len())
                                .sum::<usize>(),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            #[cfg(not(all(target_os = "linux", feature = "native-rich-pango")))]
            let glyphs = jobs
                .iter()
                .find(|(job, _)| job == text)
                .expect("actual CPU original cluster job")
                .1;
            #[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
            let glyphs = {
                let report = renderer
                    .native_rich_cache
                    .report(text)
                    .expect("production complex texture");
                assert!(report.ink_pixels > 0);
                if text.contains('\u{200d}') {
                    assert_eq!(report.glyphs, 1);
                }
                report.glyphs
            };
            let width = if text.starts_with('e') { 1 } else { 2 };
            let point = grid_position_from_content(
                egui::pos2((width as f32 - 0.5) * 8.0, 10.0),
                rect,
                8.0,
                20.0,
                32,
                4,
            );
            let point = native_rich_selection_point(&viewport, true, point);
            assert_eq!(point, (0, 0));
            terminal.start_selection_projected(&viewport, point);
            terminal.update_selection_projected(&viewport, point);
            assert_eq!(terminal.copy_selection().as_deref(), Some(text));
            println!(
                "NATIVE_RICH_PAINT utf8_hex={} galley_glyphs={} physical_columns={width} hit_head=true copy_exact=true",
                text.as_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                glyphs
            );
        }
    }
}

// Native cluster painting still needs only the cells intersecting this slice.
// Two extra cells retain a wide glyph whose head sits outside the scissor.
fn cpu_visible_columns(
    clip: egui::Rect,
    left: f32,
    cell: f32,
    cols: usize,
) -> std::ops::Range<usize> {
    if !clip.is_positive() {
        return 0..0;
    }
    if !cell.is_finite() || cell <= 0. || !left.is_finite() {
        return 0..cols;
    }
    let first = (((clip.left() - left) / cell).floor().max(0.) as usize)
        .saturating_sub(2)
        .min(cols);
    let last = (((clip.right() - left) / cell).ceil().max(0.) as usize)
        .saturating_add(2)
        .min(cols);
    first..last.max(first)
}

// Motion retains only scalar cells. A live cluster at (row, col) need not
// belong to the outgoing cell there. Reset on a rich frame so neither side
// of a later interpolation can depend on a revoked projection.
fn can_interpolate_grid(terminal: &TerminalState, viewport: &ProjectedViewport) -> bool {
    !terminal.native_grapheme_model_enabled()
        || (viewport.scalar_only_frame() && terminal.native_grapheme_frame_available(viewport))
}

// Only trim undecorated foreground padding. Background, selection and image
// layers have already painted. A space can still carry a cluster or a hint.
fn cpu_text_end(
    row: &[crate::terminal::TerminalCell],
    visible: &std::ops::Range<usize>,
    scalar_only: bool,
    hint: Option<&std::ops::Range<usize>>,
) -> usize {
    let mut end = visible.end.min(row.len());
    if scalar_only && hint.is_none_or(|span| span.is_empty()) {
        while end > visible.start {
            let cell = &row[end - 1];
            if cell.character != ' ' || !cell.flags.is_plain_text() {
                break;
            }
            end -= 1;
        }
    }
    end
}

// Keep one line of overscan for fallback-font ascenders, descenders and
// decorations. Row positions include dock offsets and animation translation.
fn cpu_row_visible(clip: egui::Rect, top: f32, height: f32, overscan: f32) -> bool {
    clip.is_positive() && top - overscan < clip.bottom() && top + height + overscan > clip.top()
}

#[cfg(test)]
mod codex_cpu_clip_tests {
    use super::{cpu_row_visible, cpu_text_end, cpu_visible_columns};

    #[test]
    fn cpu_text_end_preserves_decorations_clusters_and_link_hints() {
        use crate::terminal::{TerminalCell, UnderlineStyle};
        let mut row = [TerminalCell::default(); 16];
        let clip = 2..12;
        row[1].character = 'A';
        row[12].character = 'B';
        assert_eq!(cpu_text_end(&row, &clip, true, None), 2);
        assert_eq!(cpu_text_end(&row, &clip, false, None), 12);
        assert_eq!(cpu_text_end(&row, &clip, true, Some(&(5..9))), 12);
        row[4].character = '中';
        row[4].flags.set_wide(true);
        row[5].flags.set_wide_continuation(true);
        assert_eq!(cpu_text_end(&row, &clip, true, Some(&(0..0))), 6);
        row[7].flags.set_underline(UnderlineStyle::Single);
        assert_eq!(cpu_text_end(&row, &clip, true, None), 8);
        row[9].flags.set_overline(true);
        assert_eq!(cpu_text_end(&row, &clip, true, None), 10);
    }

    #[test]
    fn three_pane_scissors_visit_one_grid_with_bounded_overscan() {
        let ranges = [0..36, 37..146, 147..204];
        let visits: usize = ranges
            .iter()
            .map(|r| {
                let clip = egui::Rect::from_min_max(
                    egui::pos2(r.start as f32 * 10., 0.),
                    egui::pos2(r.end as f32 * 10., 100.),
                );
                cpu_visible_columns(clip, 0., 10., 204).len()
            })
            .sum();
        assert!(visits <= 216, "three pane slices visited {visits} cells");
        assert!(visits < 3 * 204 / 2);
    }
    #[test]
    fn native_columns_follow_fractional_slice_edges_and_wide_overscan() {
        let rect = |a, b| egui::Rect::from_min_max(egui::pos2(a, 0.), egui::pos2(b, 100.));
        assert_eq!(cpu_visible_columns(rect(310., 510.), 10., 10., 200), 28..52);
        assert_eq!(
            cpu_visible_columns(rect(310.2, 509.9), 10., 10., 200),
            28..52
        );
        assert_eq!(
            cpu_visible_columns(rect(-100., 2000.), 10., 10., 100),
            0..100
        );
        assert_eq!(
            cpu_visible_columns(egui::Rect::NOTHING, 10., 10., 100),
            0..0
        );
        assert_eq!(cpu_visible_columns(rect(20., 30.), 10., 0., 100), 0..100);
    }
    #[test]
    fn clipped_animation_rows_keep_fallback_overscan() {
        let clip = egui::Rect::from_min_max(egui::pos2(0., 100.), egui::pos2(500., 200.));
        assert!(cpu_row_visible(clip, 85., 20., 20.));
        assert!(cpu_row_visible(clip, 215., 20., 20.));
        assert!(!cpu_row_visible(clip, 60., 20., 20.));
        assert!(!cpu_row_visible(clip, 220., 20., 20.));
        assert!(!cpu_row_visible(egui::Rect::NOTHING, 100., 20., 20.));
    }
}
