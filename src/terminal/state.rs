use super::projection::{
    MaterializedProjection, OriginSpan, ProjectedTopAnchor, ProjectionMode, ProjectionPlan,
    ProjectionPlanCacheKey, ProjectionPlanRow, RawRowLayout, ResolvedCollapse,
    TransformedViewportCacheKey,
};
use super::*;
use jterm_engine::native_rich_text::NativeRichRow;
use unicode_segmentation::UnicodeSegmentation;

impl InlineTextSelection {
    fn column_bounds(
        viewport: &ProjectedViewport,
        row: usize,
        mode: SelectionMode,
    ) -> Option<(usize, usize)> {
        if !matches!(viewport.row_kind(row), Some(ProjectedRowKind::Raw)) {
            return None;
        }
        let (left, right) = viewport.real_column_bounds(row)?;
        if mode == SelectionMode::Block {
            // A rectangle includes the visible blank suffix of the selected
            // terminal row, even when history reflow gives it no raw origin.
            let last_column = viewport.cells().get(row)?.len().checked_sub(1)?;
            return Some((left, last_column));
        }
        Some((left, right))
    }

    fn point(
        viewport: &ProjectedViewport,
        (row, col): (usize, usize),
        mode: SelectionMode,
    ) -> Option<(usize, usize)> {
        let (left, right) = Self::column_bounds(viewport, row, mode)?;
        let col = col.clamp(left, right);
        let cell = viewport.cells().get(row)?.get(col)?;
        Some((
            row,
            col - usize::from(col > left && cell.flags.wide_continuation()),
        ))
    }

    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let Selection {
            anchor,
            active,
            mode,
        } = self.range;
        let (start, end) = (anchor.min(active), anchor.max(active));
        if !(start.0..=end.0).contains(&row) {
            return None;
        }
        let (left, right) = Self::column_bounds(&self.viewport, row, mode)?;
        let (start_col, end_col) = match mode {
            SelectionMode::Block => (anchor.1.min(active.1), anchor.1.max(active.1)),
            SelectionMode::Normal => (
                if row == start.0 { start.1 } else { left },
                if row == end.0 { end.1 } else { right },
            ),
        };
        let cells = self.viewport.cells().get(row)?;
        TerminalState::wide_atomic_selection_columns(
            left.max(start_col),
            right.min(end_col),
            |column| cells.get(column).map(|cell| cell.flags),
        )
    }

    fn copy(&self, preserve_soft_spaces: bool) -> Option<String> {
        if !self.extended {
            return None;
        }
        let (start, end) = (
            self.range.anchor.min(self.range.active),
            self.range.anchor.max(self.range.active),
        );
        let mut text = String::new();
        let mut previous_row = None;
        for row in start.0..=end.0 {
            let Some((left, right)) = self.columns(row) else {
                continue;
            };
            if let Some(previous) = previous_row {
                let soft_wrap = row == previous + 1
                    && self.range.mode == SelectionMode::Normal
                    && self.viewport.row_wrapped().get(previous) == Some(&true);
                if soft_wrap && !preserve_soft_spaces {
                    // The selected frame retains drawn-space occupancy. Only
                    // synthetic padding may disappear at a soft-wrap seam;
                    // explicitly printed spaces remain part of the text.
                    let padding = self
                        .columns(previous)
                        .and_then(|(left, right)| {
                            self.viewport.cells().get(previous)?.get(left..=right)
                        })
                        .map_or(0, |cells| {
                            cells
                                .iter()
                                .rev()
                                .take_while(|cell| {
                                    cell.character == ' '
                                        && !cell.flags.wide_continuation()
                                        && !cell.is_written_space()
                                })
                                .count()
                        });
                    text.truncate(text.len().saturating_sub(padding));
                } else if !soft_wrap {
                    text.push('\n');
                }
            }
            let cells = self.viewport.cells().get(row)?;
            for (column, cell) in cells.iter().enumerate().take(right + 1).skip(left) {
                if cell.flags.wide_continuation() {
                    continue;
                }
                let mut scalar = [0; 4];
                let original = self
                    .viewport
                    .native_rich_cluster(row, column)
                    .unwrap_or_else(|| cell.character.encode_utf8(&mut scalar));
                if self.viewport.native_rich_ready()
                    && original.len() > 1024 * 1024 - text.len().min(1024 * 1024)
                {
                    return None;
                }
                text.push_str(original);
            }
            previous_row = Some(row);
        }
        Some(text)
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static PROJECTION_PLAN_HISTORY_LAYOUT_VISITS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    pub(super) static PROJECTION_PLAN_ORACLE_HISTORY_DECOMPRESSES: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    pub(super) static PROJECTION_PLAN_BUILD_COUNT: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    pub(super) static PROJECTION_VIEW_HISTORY_DECOMPRESSES: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    pub(super) static VISIBLE_CELLS_RECYCLE_COUNT: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

const OUTPUT_TRUNCATION_MARKER: &str = "\n… output truncated …\n";

pub(super) fn allocate_raw_row_id_from(next: &mut u64) -> RawRowId {
    if *next == 0 {
        return RawRowId::UNTRACKED;
    }
    let id = RawRowId::new(*next);
    *next = next.checked_add(1).unwrap_or(0);
    id
}

/// Whether a cell is styled the way shells paint an inline suggestion.
///
/// There is no protocol for "this text is a preview", only a convention, and
/// the convention is a muted grey: `jsh` prints its suggestion in ANSI colour 8
/// (`ESC[38;5;8m`), zsh-autosuggestions defaults to the same colour, and `dim`
/// (SGR 2) is the other spelling. Being wrong in the permissive direction
/// accepts text the user never typed, so a cell that merely *might* be a
/// suggestion is treated as one — the cost is that a click cannot place the
/// cursor inside genuinely grey text, which is a click that does nothing.
fn is_inline_suggestion_cell(cell: &TerminalCell) -> bool {
    cell.flags.dim() || matches!(cell.foreground, Color::Indexed(8) | Color::BrightBlack)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Osc133DecodeError {
    MalformedPercentEncoding,
    TooLong,
    InvalidUtf8,
}

/// The Start-identity slots an OSC 133 `C` packet may carry.
///
/// Grouped rather than passed as three more loose arguments because they are
/// only ever meaningful together: `jterm_core::execution_journal::ExecutionLifecycle`
/// refuses to exist unless all of them, plus a jsh-shaped execution id, arrived
/// on the same `C`. Each field is independently `None` when the slot was
/// absent, repeated, or failed its own validation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Osc133StartIdentity {
    session_id: Option<String>,
    seq: Option<u64>,
    started_at_ms: Option<u64>,
    position: Option<ShellMarkerPosition>,
}

struct Osc133ExitMetadata<'a> {
    id: Option<&'a str>,
    command: Option<&'a str>,
    cwd: Option<&'a str>,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    command_truncated: bool,
    position: Option<ShellMarkerPosition>,
}

/// Captures lose the physical cell map. Recover cluster boundaries when
/// re-limiting their text, retaining scalar behavior for the legacy model.
fn visit_output_units(text: &str, rich: bool, mut visit: impl FnMut(&str)) {
    if rich && !text.is_ascii() {
        text.graphemes(true).for_each(visit);
    } else {
        for (start, ch) in text.char_indices() {
            visit(&text[start..start + ch.len_utf8()]);
        }
    }
}

/// Streaming UTF-8 head+tail collector. It retains the full value while it
/// fits; only after the first overflow does it repartition into bounded head
/// and rolling tail storage.
struct BoundedTextBuilder {
    max_bytes: usize,
    rich: bool,
    total_bytes: usize,
    head: String,
    // One queue for all text, with a head flag on each unit's first scalar.
    // This avoids an allocation per cluster and keeps eviction linear.
    tail: std::collections::VecDeque<(char, bool)>,
    tail_bytes: usize,
    tail_budget: usize,
    marker: &'static str,
    truncated: bool,
}

impl BoundedTextBuilder {
    fn new(max_bytes: usize, rich: bool) -> Self {
        Self {
            max_bytes,
            rich,
            total_bytes: 0,
            head: String::with_capacity(max_bytes.min(4096)),
            tail: std::collections::VecDeque::new(),
            tail_bytes: 0,
            tail_budget: 0,
            marker: "",
            truncated: false,
        }
    }

    fn push(&mut self, unit: &str) {
        self.total_bytes = self.total_bytes.saturating_add(unit.len());
        if !self.truncated && self.total_bytes <= self.max_bytes {
            self.head.push_str(unit);
            return;
        }

        if !self.truncated {
            self.truncated = true;
            self.marker = if self.max_bytes >= OUTPUT_TRUNCATION_MARKER.len() + 2 {
                OUTPUT_TRUNCATION_MARKER
            } else {
                ""
            };
            let payload_budget = self.max_bytes.saturating_sub(self.marker.len());
            let requested_head_bytes = payload_budget / 2;
            let previous = std::mem::take(&mut self.head);
            self.tail_budget = payload_budget;
            let mut in_head = true;
            visit_output_units(&previous, self.rich, |prior| {
                if in_head && self.head.len() + prior.len() <= requested_head_bytes {
                    self.head.push_str(prior);
                    self.tail_budget -= prior.len();
                } else {
                    in_head = false;
                    self.push_tail(prior);
                }
            });
        }
        self.push_tail(unit);
    }

    fn push_tail(&mut self, unit: &str) {
        while self.tail_bytes.saturating_add(unit.len()) > self.tail_budget
            || matches!(self.tail.front(), Some((_, false)))
        {
            let Some((removed, _)) = self.tail.pop_front() else {
                break;
            };
            self.tail_bytes -= removed.len_utf8();
        }
        if unit.len() <= self.tail_budget {
            self.tail
                .extend(unit.char_indices().map(|(i, ch)| (ch, i == 0)));
            self.tail_bytes += unit.len();
        }
    }

    fn finish(mut self) -> ExtractedText {
        if self.truncated {
            self.head.push_str(self.marker);
            self.head.extend(self.tail.into_iter().map(|(ch, _)| ch));
        }
        debug_assert!(self.head.len() <= self.max_bytes);
        ExtractedText {
            text: self.head,
            truncated: self.truncated,
            total_bytes: self.total_bytes,
        }
    }
}

struct BlockChromePrompts {
    headers: Vec<(RawCellAnchor, u64)>,
    status: Option<(RawCellAnchor, usize)>,
}

type IdentityProjectionGeometry = (
    Vec<OriginSpan>,
    Vec<Option<super::projection::RawRowSource>>,
    Vec<(usize, usize)>,
);

impl super::TerminalState {
    /// DECSC / CSI s:保存完整光标状态(含 SGR、字符集、模式)。
    #[cfg(test)]
    pub(super) fn save_cursor_state(&mut self) {
        self.vt.screen.save_cursor_state(&self.vt.protocol);
    }

    /// DECRC / CSI u:恢复 save_cursor_state 保存的完整状态;
    /// 若从未保存过,按规范复位到原点。
    #[cfg(test)]
    pub(super) fn restore_cursor_state(&mut self) {
        self.vt.screen.restore_cursor_state(&mut self.vt.protocol);
    }

    /// Construct a local terminal after application identity initialization.
    pub fn new(cols: usize, rows: usize) -> Self {
        let mut terminal =
            Self::new_with_host_context(cols, rows, TerminalHostContext::resolve_local());
        if std::env::var_os("EMBER_EXPERIMENTAL_NATIVE_GRAPHEMES").as_deref()
            == Some(std::ffi::OsStr::new("1"))
        {
            terminal.enable_native_grapheme_model();
        }
        terminal
    }

    /// Enable original-cluster capture before the native UI launches a PTY.
    /// Headless library consumers keep their own choice of rendering profile.
    pub fn new_native_session(cols: usize, rows: usize) -> Self {
        let mut terminal = Self::new(cols, rows);
        if cfg!(all(feature = "native-rich-pango", target_os = "linux"))
            && std::env::var_os("EMBER_EXPERIMENTAL_NATIVE_GRAPHEMES").is_none()
        {
            terminal.enable_native_grapheme_model();
            if std::env::var_os("JTERM_UNICODE_PROFILE").as_deref() == Some("vte".as_ref()) {
                use jterm_engine::native_graphemes::NativeGraphemeInput;

                // Remove this fallback when the release pin includes the
                // inherent constructor. Keep older locked builds usable.
                #[allow(dead_code)]
                trait LegacyWidths: Default {
                    fn vte_widths() -> Self {
                        log::warn!("VTE widths require a newer jterm_engine");
                        Self::default()
                    }
                }
                impl LegacyWidths for NativeGraphemeInput {}
                if let Some(rich) = terminal.native_rich.as_mut() {
                    rich.input = NativeGraphemeInput::vte_widths();
                }
            }
        }
        terminal
    }

    /// Construct a terminal with explicit host inputs, without resolving any
    /// environment, filesystem or process-global application identity.
    pub fn new_with_host_context(
        cols: usize,
        rows: usize,
        host_context: TerminalHostContext,
    ) -> Self {
        Self::new_with_host_context_and_sync_output_clock(
            cols,
            rows,
            host_context,
            SyncOutputClock::default(),
        )
    }

    /// Construct with explicit host inputs and a dedicated DEC 2026 watchdog
    /// clock. This clock never controls clipboard authorization or other timeouts.
    pub fn new_with_host_context_and_sync_output_clock(
        cols: usize,
        rows: usize,
        host_context: TerminalHostContext,
        sync_output_clock: SyncOutputClock,
    ) -> Self {
        let (cols, rows) = clamp_terminal_dimensions(cols, rows);
        let (mut screen, protocol) = jterm_engine::native_reset::fresh_ember_state(rows, cols);
        screen.enable_extended_rendition();
        let mut next_raw_row_id = 1u64;
        for id in screen
            .grid
            .row_ids_mut()
            .iter_mut()
            .chain(screen.alt_grid.row_ids_mut().iter_mut())
        {
            *id = allocate_raw_row_id_from(&mut next_raw_row_id);
        }

        let mut dirty_region = DirtyRegion::new();
        // Mark all rows as dirty on initialization to ensure first frame renders correctly
        dirty_region.mark_all(rows);
        let mut kitty_graphics = KittyGraphicsState::new();
        kitty_graphics.resize(cols, rows);

        let mut parser = jterm_engine::parser::Parser::with_bounded_profile(
            jterm_engine::parser::ParserLimits {
                pending_bytes: MAX_PENDING_ESCAPE,
                kitty_recovery_bytes: jterm_core::kitty_graphics::MAX_CONTROL_BYTES + 1,
            },
            jterm_engine::parser::ParserProfile::EmberV1,
        )
        .expect("fixed Ember parser limits are valid");
        parser.enable_inline_media_packets();
        TerminalState {
            native_rich: None,
            native_rich_enabled: false,
            #[cfg(test)]
            replay_legacy_alternate: false,
            vt: jterm_engine::native_terminal::NativeTerminal::adopt(
                jterm_engine::native_terminal::NativeProfile::Ember,
                screen,
                protocol,
                parser,
            ),
            pty_window_pixels: None,
            host_context,
            scrollback: RetainedHistory::default(),
            selection: None,
            projected_selection: None,
            word_selection_origin: None,
            inline_text_selection: None,
            selection_link_text: None,
            selection_revision: 1,
            search_source_epoch: search_chunk::next_source_epoch(),
            search_source_revision: 1,
            search_scrollback_epoch: search_chunk::next_source_epoch(),
            scroll_offset: 0,
            max_scrollback: 10000,
            titles: jterm_engine::titles::TitleState::default(),
            announced_jsh_session_id: None,
            current_working_dir: None,
            organism_working_dir: None,
            global_bg: Color::Default,

            ime_enabled: false,
            preedit_text: String::new(),
            preedit_cursor: 0,

            host_window_focused: false,
            output_buffer: Vec::new(),
            reply_ownership: false,
            reply_fragment_active: false,
            current_reply_owner: None,
            control_reply_owner: None,
            owned_protocol_output: Default::default(),
            clipboard_reply_destination: None,
            dropped_unowned_replies: 0,
            osc5522: Default::default(),
            kitty_graphics,
            dirty_region,
            keyboard_generation_base: 0,
            alternate_scroll_generation: Some(1),
            grid_version: 1,
            // IMPORTANT: row_versions must match grid.rows(), not the parameter 'rows'
            // This ensures dirty tracking works correctly even with scrollback
            row_versions: vec![1; rows], // Use 'rows' here since grid.rows() == rows at init
            chat_pending_submit: None,
            chat_native_takeover_sequence: None,
            inline_cli_launch_floor: None,
            inline_cli_command_scope: None,
            visible_cells_cache: None,
            projected_viewport_cache: None,
            projection_plan_cache: None,
            projection_failure: None,
            projection_last_policy: None,
            projection_frame_source: None,
            projection_budget_cache: std::cell::RefCell::new(None),
            projection_query_cache: std::cell::Cell::new(None),
            projection_raw_budget_cache: std::cell::Cell::new(None),
            projection_materialization_failure: None,
            #[cfg(test)]
            projection_query_evaluations: std::cell::Cell::new(0),
            #[cfg(test)]
            projection_raw_evaluations: std::cell::Cell::new(0),
            projection_frame_valid: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            #[cfg(test)]
            projection_test_budget: None,
            transformed_viewport_cache: None,
            next_projection_plan_revision: 1,
            viewport_mapping_exact_cache: std::cell::Cell::new(None),
            hyperlinks: hyperlink::HyperlinkTable::default(),

            sync_output_clock,
            last_archived_screen_snapshot: Vec::new(),
            last_synced_primary_screen_snapshot: Vec::new(),
            osc52: jterm_engine::clipboard::Osc52Clipboard::default(),

            osc_reply_terminator: jterm_engine::osc::ST,
            colors: ColorState::new(TerminalDefaultColors::default()),
            pending_notifications: Vec::new(),
            pending_bell: false,
            codex_cli: false,
            total_lines_scrolled: 0,
            next_raw_row_id,
            row_identity_revision: 1,
            full_screen_scroll_revision: 1,
            command_marks: VecDeque::new(),
            watch: super::watch::ParserWatch::default(),
            command_records: VecDeque::new(),
            shell_marker_clock: ShellMarkerClock::default(),
            output_stream: None,
            next_command_sequence: 1,
            completed_history_revision: 0,
            consumed_command_ids: VecDeque::new(),
            finished_output_provenance: HashMap::new(),
            finished_output_owners: HashMap::new(),
            resize_clips: Default::default(),
            finished_output_revision: 1,
            active_output_provenance: None,
            pending_completed_command_outputs: VecDeque::new(),
            captured_command_output_bytes: 0,
            cleared_blocks_stash: None,
            agent_prompt_input_tainted: false,
            armed_agent_execution: None,
        }
    }

    pub(super) fn decode_base64(value: &str) -> Option<String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value)
            .ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Apply application theme inputs; only subscribed scheme changes reply.
    pub fn set_default_colors(&mut self, colors: TerminalDefaultColors) {
        let effects = self
            .colors
            .set_theme(colors, self.vt.protocol.modes().contains(&2031));
        self.apply_local_semantic_effects(effects);
    }

    #[cfg(test)]
    pub(super) fn effective_default_background(&self) -> (u8, u8, u8) {
        self.colors.effective_background()
    }

    pub(super) fn color_scheme_report(&self) -> u8 {
        self.colors.color_scheme_report()
    }

    pub(super) fn append_osc_5522_status(&mut self, metadata: &str, payload: Option<&str>) {
        jterm_engine::osc::append_clipboard_status(
            &mut self.output_buffer,
            self.osc_reply_terminator,
            metadata,
            payload,
        );
    }

    pub(super) fn handle_osc_color(&mut self, command: &str, value: &str) {
        let effects = self
            .colors
            .apply_ember_osc(command, value, self.osc_reply_terminator);
        self.apply_local_semantic_effects(effects);
    }

    /// An OSC 7 payload longer than this cannot percent-decode to a directory
    /// the shared cwd validator would accept: `%XX` is the densest encoding at
    /// three raw bytes per decoded byte, so three times the 4 KiB cwd budget
    /// plus a `file://<host>` prefix already exceeds any acceptable path. The
    /// gate is checked before decoding, so a pending-escape payload of several
    /// megabytes cannot buy an allocation of the same size on the PTY thread.
    /// Same number as the shared parser's own OSC 7 budget.
    pub(super) const MAX_OSC7_URI_BYTES: usize = 16 * 1024;

    /// Decode one OSC 7 working-directory announcement to a local filesystem
    /// path. Accepts either `file://host/path` (whose path is percent-encoded)
    /// or a raw path, and returns `None` when the payload is empty or
    /// malformed. A non-local hostname is rejected: persisting an SSH server's
    /// `/etc` as a local cwd would restore the next session in the wrong host
    /// directory.
    ///
    /// The result is not display text: it is cloned onto every command record,
    /// shaped into the pane header and bottom bar each frame, and handed to
    /// `Pty::new_with_pinned_cwd` as the working directory of a session split
    /// from this pane. It was stored with no length bound and no character
    /// rule at all, so a PTY could park megabytes in terminal state and could
    /// name a directory whose displayed spelling — via a bidi override or a
    /// zero-width joiner — is not the directory a new shell would start in.
    /// [`jterm_core::execution_journal::is_valid_jsh_cwd`] is the family's one
    /// answer to "a cwd this terminal will record": 4 KiB, non-empty, no
    /// controls, no visual spoofing. The OSC 133 cwd path already uses it.
    pub(super) fn decode_osc7_cwd(&self, value: &str) -> Option<String> {
        if value.len() > Self::MAX_OSC7_URI_BYTES {
            return None;
        }
        jterm_engine::shell_markers::decode_osc7_cwd(
            value,
            |host| self.host_context.osc7_host_is_local(host),
            jterm_core::review_input::is_terminal_visual_spoofing_character,
        )
    }

    #[cfg(test)]
    pub(super) fn parse_color_spec(spec: &str) -> Option<(u8, u8, u8)> {
        ColorState::parse_color_spec(spec)
    }

    pub(super) fn handle_osc_52(&mut self, value: &str) {
        self.osc52.admit(
            value,
            self.osc_reply_terminator,
            Self::decode_base64,
            jterm_core::review_input::is_visual_spoofing_character,
        );
    }

    #[cfg(test)]
    pub(super) fn original_handle_osc_52(&mut self, value: &str) {
        // OSC 52 format: <selection>;<base64-data>
        // selection: c=clipboard, p=primary, s=select (we treat all as clipboard)
        // data: ? means query, base64 means set.
        //
        // Cap on payload size: a remote process should not be able to push
        // arbitrary multi-MB blobs into the host clipboard. xterm uses 100 KB
        // by default; we match that.
        const OSC52_MAX_BYTES: usize = 100 * 1024;
        if let Some((_sel, data)) = value.split_once(';') {
            if data == "?" {
                if self.osc52.pending_queries.len() < 8 {
                    self.osc52
                        .pending_queries
                        .push_back(self.osc_reply_terminator);
                }
            } else if !data.is_empty() {
                if data.len() > OSC52_MAX_BYTES.saturating_mul(4) / 3 + 8 {
                    // Reject before even attempting to decode.
                    crate::debug_log!(
                        "[OSC52] rejecting clipboard set: encoded {} bytes exceeds limit",
                        data.len()
                    );
                    return;
                }
                if let Some(decoded) = Self::decode_base64(data) {
                    if decoded.len() <= OSC52_MAX_BYTES
                        && !Self::osc52_clipboard_text_is_unsafe(&decoded)
                    {
                        self.osc52.pending_set = Some(decoded);
                    } else if decoded.len() > OSC52_MAX_BYTES {
                        crate::debug_log!(
                            "[OSC52] rejecting clipboard set: decoded {} bytes exceeds {}",
                            decoded.len(),
                            OSC52_MAX_BYTES
                        );
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn osc52_clipboard_text_is_unsafe(text: &str) -> bool {
        text.chars().any(|character| {
            if matches!(character, '\n' | '\t' | '\r') {
                false
            } else {
                character.is_control()
                    || character == '\u{fffd}'
                    || jterm_core::review_input::is_visual_spoofing_character(character)
            }
        })
    }

    pub(super) fn handle_osc_5522(&mut self, metadata: &str, payload: Option<&str>) {
        crate::debug_log!("[OSC5522] metadata={} payload={:?}", metadata, payload);
        let enabled = self.is_paste_events_enabled();
        if let Some(status) = self.osc5522.admit(
            metadata,
            payload,
            enabled,
            std::time::Instant::now,
            Self::decode_base64,
        ) {
            self.append_osc_5522_status(status, None);
        }
    }

    pub fn is_focus_event_mode(&self) -> bool {
        self.vt.protocol.modes().contains(&1004)
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native focus reconciliation reads this state")
    )]
    pub(crate) fn host_window_focused(&self) -> bool {
        self.host_window_focused
    }

    /// Remember whether this terminal owns host input and emit CSI I/O when
    /// DECSET 1004 is active and the value actually changed.
    pub fn set_host_window_focused(&mut self, focused: bool) {
        if self.host_window_focused == focused {
            return;
        }
        self.host_window_focused = focused;
        if focused {
            self.emit_focus_in();
        } else {
            self.emit_focus_out();
        }
    }

    fn emit_focus_in(&mut self) {
        if self.is_focus_event_mode() {
            self.output_buffer.extend_from_slice(b"\x1b[I");
        }
    }

    fn emit_focus_out(&mut self) {
        if self.is_focus_event_mode() {
            self.output_buffer.extend_from_slice(b"\x1b[O");
        }
    }

    /// Compose a combining mark onto the most recently written cell using NFC.
    /// Only single-codepoint compositions are applied (the cell stores one char).
    #[cfg(test)]
    pub(super) fn apply_combining_mark(&mut self, mark: char) {
        if let Some(effect) = self.vt.screen.compose_combining_mark(mark) {
            self.apply_screen_mutation(effect);
        }
    }

    #[cfg(test)]
    pub(super) fn put_char(&mut self, ch: char) {
        jterm_engine::native_terminal::NativeTerminal::write_ember(self, ch);
    }

    pub(super) fn apply_graphic_write(
        &mut self,
        operation: jterm_engine::graphic_write::GraphicWrite,
    ) {
        jterm_engine::native_terminal::NativeTerminal::graphic(self, operation);
    }
    pub(super) fn apply_graphic_step(&mut self, effect: jterm_engine::graphic_write::GraphicStep) {
        use jterm_engine::graphic_write::GraphicStep;
        match effect {
            GraphicStep::Wrap => {
                #[cfg(test)]
                graphic_write_oracles::observe(self, "wrap");
                self.wrap_to_next_line();
            }
            GraphicStep::Composed(mutation) => {
                #[cfg(test)]
                graphic_write_oracles::observe(self, "compose");
                self.apply_screen_mutation(mutation);
            }
            GraphicStep::Written { mutation, .. } => {
                #[cfg(test)]
                graphic_write_oracles::observe(self, "write");
                self.apply_screen_mutation(mutation);
            }
            GraphicStep::ObserveIdle { .. } => unreachable!("Frost-only idle effect"),
        }
    }

    #[cfg(test)]
    pub(super) fn put_ascii_run(&mut self, bytes: &[u8]) {
        jterm_engine::native_terminal::NativeTerminal::ascii_ember(self, bytes);
    }
    pub(super) fn apply_ascii_step(&mut self, effect: jterm_engine::ascii_write::NativeAsciiStep) {
        use jterm_engine::ascii_write::NativeAsciiStep;
        match effect {
            NativeAsciiStep::Wrap => {
                #[cfg(test)]
                ascii_batch_oracles::observe(self, "wrap");
                self.wrap_to_next_line();
            }
            NativeAsciiStep::Written { mutation, .. } => {
                #[cfg(test)]
                ascii_batch_oracles::observe(self, "write");
                self.apply_screen_mutation(mutation);
            }
            NativeAsciiStep::ObserveIdle { .. } => {
                unreachable!("Frost-only idle effect")
            }
            NativeAsciiStep::Graphic(write) => self.apply_graphic_write(write),
        }
    }

    /// 自动换行时推进到下一行,受 DECSTBM 滚动区底边距约束(与 LF 行为一致)。
    /// 恰在底边距时区域上滚(全屏区会把顶行压入 scrollback);否则在网格内下移光标。
    /// 此前换行只与 grid.rows() 比较并调用全屏 scroll_down(),会让区内文本溢出到
    /// 底边距下方,破坏 pager/分屏 TUI 布局。
    pub(super) fn wrap_to_next_line(&mut self) {
        let departure = self.apply_vertical_motion(VerticalMotion::Wrap).unwrap();
        self.rebase_active_output_start_after_initial_wrap(departure.row_id);
    }

    /// The engine owns physical cursor motion and row replacement. Complete
    /// every host region effect before returning to LF ownership or wrap rebase.
    pub(super) fn apply_vertical_motion(
        &mut self,
        motion: VerticalMotion,
    ) -> Option<VerticalDeparture> {
        let (transfer_outgoing, allow_alt_scrollback) =
            self.vertical_archive_admission(self.vt.screen.scroll_region_top);
        let next = &mut self.next_raw_row_id;
        let effect = self
            .vt
            .screen
            .vertical_motion(motion, transfer_outgoing, || allocate_raw_row_id_from(next));
        if let Some(region) = effect.region {
            self.apply_vertical_region_effects(region, transfer_outgoing, allow_alt_scrollback);
        }
        effect.departure
    }

    pub(super) fn create_blank_cell(&self) -> TerminalCell {
        self.vt.screen.create_blank_cell()
    }

    pub(super) fn blank_line(&self, cols: usize) -> Vec<TerminalCell> {
        vec![self.create_blank_cell(); cols]
    }

    pub(super) fn normalize_line_width(
        &self,
        mut line: Vec<TerminalCell>,
        cols: usize,
    ) -> Vec<TerminalCell> {
        match line.len().cmp(&cols) {
            std::cmp::Ordering::Equal => line,
            std::cmp::Ordering::Greater => {
                line.truncate(cols);
                line
            }
            std::cmp::Ordering::Less => {
                line.resize(cols, self.create_blank_cell());
                line
            }
        }
    }

    pub(super) fn line_is_blank(&self, row: usize) -> bool {
        let blank = self.create_blank_cell();
        let grid = &self.vt.screen.grid;
        grid[row].iter().enumerate().all(|(col, cell)| {
            cell.character == blank.character
                && cell.foreground == blank.foreground
                && cell.background == blank.background
                && cell.flags == blank.flags
                && cell.hyperlink_id == blank.hyperlink_id
                && (!self.native_rich_enabled
                    || NativeRichRow::live_cluster(grid, row, col).is_none())
        })
    }

    pub(super) fn archive_visible_screen_to_scrollback(&mut self) {
        self.archive_visible_screen_to_scrollback_with_options(false, false);
    }

    fn visible_screen_bounds(&self) -> Option<(usize, usize)> {
        let mut rows = 0..self.vt.screen.grid.rows();
        let first = rows.find(|&row| !self.line_is_blank(row))?;
        let last = rows.rfind(|&row| !self.line_is_blank(row)).unwrap_or(first);
        Some((first, last))
    }

    // This is only a deduplication key. Keep the existing maximum UTF-8
    // payload (one scalar per physical cell) even when clusters are longer.
    // A frame that cannot fit must still be archived, never compared partially.
    fn snapshot_key(&self, first: usize, last: usize) -> Option<Vec<String>> {
        let mut remaining = MAX_TERMINAL_ROWS * MAX_TERMINAL_COLS * char::MAX.len_utf8();
        let grid = &self.vt.screen.grid;
        (first..=last)
            .map(|row| {
                let cells = &grid[row];
                if !self.native_rich_enabled {
                    return Some(cells.iter().map(|cell| cell.character).collect());
                }
                let mut text = String::with_capacity(cells.len());
                for (col, cell) in cells.iter().enumerate() {
                    if let Some(original) = NativeRichRow::live_cluster(grid, row, col) {
                        text.push_str(original);
                    } else {
                        text.push(cell.character);
                    }
                }
                remaining = remaining.checked_sub(text.len())?;
                Some(text)
            })
            .collect()
    }

    pub(super) fn visible_screen_snapshot(&self) -> Option<Vec<String>> {
        let (first, last) = self.visible_screen_bounds()?;
        self.snapshot_key(first, last)
    }

    pub(super) fn archive_primary_screen_unless_last_synced_snapshot(&mut self) {
        if self
            .visible_screen_snapshot()
            .is_some_and(|snapshot| snapshot == self.last_synced_primary_screen_snapshot)
        {
            return;
        }
        self.archive_visible_screen_to_scrollback();
    }

    pub(super) fn archive_visible_screen_to_scrollback_with_options(
        &mut self,
        allow_alt_buffer: bool,
        dedupe_snapshot: bool,
    ) {
        // A CLI redraw replaces its native screen; only real scroll-region
        // transfers belong to its transcript, never copied composer frames.
        if self.inline_cli_owner_active() {
            return;
        }
        if (self.vt.screen.use_alt_buffer && !allow_alt_buffer) || self.vt.screen.grid.rows() == 0 {
            return;
        }

        let Some((first, last)) = self.visible_screen_bounds() else {
            return;
        };

        if dedupe_snapshot {
            let snapshot = self.snapshot_key(first, last).unwrap_or_default();
            if !snapshot.is_empty() && snapshot == self.last_archived_screen_snapshot {
                return;
            }
            self.last_archived_screen_snapshot = snapshot;
        }

        // A synchronized TUI frame is copied into scrollback while the live
        // grid stays in place. Raw selections use `scrollback + grid` row
        // coordinates, so history growth must move every live-grid anchor by
        // the same amount. Codex redraws this way on every frame.
        let old_grid_base = self.scrollback.len();
        // These are copies: prefix eviction must move historical endpoints,
        // while live-grid endpoints follow the final grid base only.
        let selection = self.selection.take();
        for row in first..=last {
            // Capture the same text annotations as an ordinary scroll. The
            // copy receives a fresh identity below while the live row stays put.
            let line = if self.native_rich_enabled {
                self.vt.screen.archive_frost_rich_text_row(row)
            } else {
                ScrollbackLine::compress(
                    &self.vt.screen.grid[row],
                    self.vt.screen.grid.row_wrapped[row],
                )
            };
            self.push_scrollback_compressed_with_options(
                line,
                allow_alt_buffer,
                Some(self.vt.screen.grid.row_id(row)),
            );
        }
        self.selection = selection;
        let removed_prefix = old_grid_base
            .saturating_add(last - first + 1)
            .saturating_sub(self.scrollback.len());
        self.rebase_raw_selection_for_grid_base_change(
            old_grid_base,
            self.scrollback.len(),
            removed_prefix,
        );
    }

    fn rebase_raw_selection_for_grid_base_change(
        &mut self,
        old_base: usize,
        new_base: usize,
        removed_prefix: usize,
    ) {
        let Some(mut selection) = self.selection else {
            return;
        };
        for point in [&mut selection.anchor, &mut selection.active] {
            if point.0 < old_base {
                // A copied screen can evict old history; a retired snapshot
                // can remove its tail. Neither may retarget a lost endpoint.
                let Some(row) = point
                    .0
                    .checked_sub(removed_prefix)
                    .filter(|row| *row < new_base)
                else {
                    self.selection = None;
                    self.bump_selection_revision();
                    return;
                };
                point.0 = row;
            } else {
                point.0 = new_base.saturating_add(point.0 - old_base);
            }
        }
        self.selection = Some(selection);
        self.bump_selection_revision();
    }

    fn rebase_raw_selection_after_prefix_trim(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let Some(mut selection) = self.selection else {
            return;
        };
        match (
            selection.anchor.0.checked_sub(count),
            selection.active.0.checked_sub(count),
        ) {
            (Some(anchor), Some(active)) => {
                selection.anchor.0 = anchor;
                selection.active.0 = active;
                self.selection = Some(selection);
            }
            _ => self.selection = None,
        }
        self.bump_selection_revision();
    }

    #[allow(dead_code)] // Test/internal copy entrypoint; production uses options explicitly.
    pub(super) fn push_scrollback_compressed(&mut self, line: ScrollbackLine) {
        self.push_scrollback_compressed_with_options(line, false, None);
    }

    pub(super) fn fresh_raw_row_id(&mut self) -> RawRowId {
        allocate_raw_row_id_from(&mut self.next_raw_row_id)
    }

    fn mark_row_identity_changed_preserving_scroll_journal(&mut self) {
        self.invalidate_search_source();
        self.row_identity_revision = self.row_identity_revision.wrapping_add(1);
        self.visible_cells_cache = None;
        self.projected_viewport_cache = None;
        // Keep the stale full-document plan available for the strictly
        // validated full-screen-scroll append fast path. Other identity
        // changes miss its exact key and replace it with a full rebuild.
        self.transformed_viewport_cache = None;
    }

    pub(super) fn mark_row_identity_changed(&mut self) {
        self.mark_row_identity_changed_preserving_scroll_journal();
    }

    fn fill_untracked_grid_row_ids(&mut self) {
        for row in 0..self.vt.screen.grid.rows() {
            if !self.vt.screen.grid.row_id(row).is_tracked() {
                let id = self.fresh_raw_row_id();
                self.vt.screen.grid.row_ids_mut()[row] = id;
            }
        }
        for row in 0..self.vt.screen.alt_grid.rows() {
            if !self.vt.screen.alt_grid.row_id(row).is_tracked() {
                let id = self.fresh_raw_row_id();
                self.vt.screen.alt_grid.row_ids_mut()[row] = id;
            }
        }
    }

    #[inline]
    pub(super) fn invalidate_scrollback_view_cache(&mut self) {
        self.visible_cells_cache = None;
        self.projected_viewport_cache = None;
        self.transformed_viewport_cache = None;
        self.viewport_mapping_exact_cache.set(None);
    }

    pub(super) fn push_scrollback_compressed_with_options(
        &mut self,
        mut line: ScrollbackLine,
        allow_alt_buffer: bool,
        copied_from: Option<RawRowId>,
    ) {
        if self.vt.screen.use_alt_buffer && !allow_alt_buffer {
            return;
        }
        // Archival/snapshot callers copy a row rather than move it. Always
        // allocate a distinct identity so the same origin cannot resolve at
        // both the snapshot and its still-live source.
        line.set_raw_row_id(self.fresh_raw_row_id());
        if let Some(source) = copied_from {
            self.resize_clips.copy_row(source, line.raw_row_id());
        }
        self.push_scrollback_line(line, allow_alt_buffer);
    }

    fn push_scrollback_transferred_with_options(
        &mut self,
        line: ScrollbackLine,
        allow_alt_buffer: bool,
    ) {
        // A real top-margin scroll moves the physical row into scrollback;
        // preserve even UNTRACKED so allocator exhaustion stays fail-closed.
        self.push_scrollback_line(line, allow_alt_buffer);
    }

    fn push_scrollback_line(&mut self, line: ScrollbackLine, allow_alt_buffer: bool) {
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(
            self,
            "history-enter",
            format!("{:?}", line.raw_row_id()),
        );
        if self.vt.screen.use_alt_buffer && !allow_alt_buffer {
            return;
        }
        let mut line = line;
        let row_id = line.raw_row_id();
        let mut trimmed = 0;
        let retained = loop {
            if !self.scrollback.needs_room_for(&line, self.max_scrollback) {
                match self.scrollback.try_push_back(line) {
                    Ok(()) => break true,
                    Err(rejected) => line = rejected,
                }
            }
            let Some(evicted) = self.scrollback.pop_front() else {
                break false;
            };
            self.forget_output_provenance_for_raw_row(evicted.raw_row_id());
            trimmed += 1;
        };
        if !retained {
            self.resize_clips.remove(row_id);
        }
        self.rebase_raw_selection_after_prefix_trim(trimmed);
        self.total_lines_scrolled = self.total_lines_scrolled.saturating_add(1);
        // Pin the viewport while the user is reading history. `scroll_offset`
        // is a distance from the BOTTOM of scrollback, so every push moves the
        // text under a stationary offset: start_idx = scrollback.len() -
        // (scroll_offset + rows) drifts by one row per line, and a build or a
        // tail walks the reader back to the live edge one line at a time.
        // Past the scrollback cap the increment is still right — eviction
        // shifts content indices down by one while len() stays put — and the
        // clamp only bites when the reader is already at the very top, where
        // the line they were looking at has genuinely been evicted.
        if self.scroll_offset > 0 {
            self.scroll_offset =
                (self.scroll_offset + usize::from(retained)).min(self.scrollback.len());
        }
        self.mark_row_identity_changed_preserving_scroll_journal();
        self.invalidate_scrollback_view_cache();
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(self, "history-complete", String::new());
    }

    #[cfg(test)]
    pub(super) fn scroll_region_down(&mut self, top: usize, bottom: usize) {
        let next = &mut self.next_raw_row_id;
        let Some(effect) =
            self.vt
                .screen
                .scroll_region_one(RegionDirection::Down, top, bottom, false, || {
                    allocate_raw_row_id_from(next)
                })
        else {
            return;
        };
        self.apply_vertical_region_effects(effect, false, false);
    }

    fn vertical_archive_admission(&self, top: usize) -> (bool, bool) {
        // Real primary top-margin transfers remain eligible during an inline
        // CLI session. Alternate rows transfer only during sync output without
        // an inline owner; copied frame archival has its separate host policy.
        let allow_alt_scrollback = self.vt.screen.use_alt_buffer
            && self.vt.sync_output.active
            && !self.inline_cli_owner_active();
        let transfer_outgoing =
            top == 0 && (!self.vt.screen.use_alt_buffer || allow_alt_scrollback);
        (transfer_outgoing, allow_alt_scrollback)
    }

    #[cfg(test)]
    pub(super) fn scroll_region_up(&mut self, top: usize, bottom: usize) {
        let (transfer_outgoing, allow_alt_scrollback) = self.vertical_archive_admission(top);
        let next = &mut self.next_raw_row_id;
        let Some(effect) = self.vt.screen.scroll_region_one(
            RegionDirection::Up,
            top,
            bottom,
            transfer_outgoing,
            || allocate_raw_row_id_from(next),
        ) else {
            return;
        };
        self.apply_vertical_region_effects(effect, transfer_outgoing, allow_alt_scrollback);
    }

    fn apply_vertical_region_effects(
        &mut self,
        effect: RegionMutation,
        transfer_outgoing: bool,
        allow_alt_scrollback: bool,
    ) {
        self.apply_region_identity_effects(&effect);
        match effect.direction {
            RegionDirection::Up => self.kitty_graphics.scroll_region_up(
                effect.top,
                effect.bottom,
                effect.count,
                transfer_outgoing,
            ),
            RegionDirection::Down => {
                self.kitty_graphics
                    .scroll_region_down(effect.top, effect.bottom, effect.count)
            }
        }

        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(self, "kitty-complete", String::new());
        self.dirty_region.mark_rows(effect.top, effect.bottom);
        self.mark_rows_dirty(effect.top, effect.bottom);
        for removed in effect.removed {
            if let Some(line) = removed.captured {
                // Transfer the original ID, never allocate a copied-snapshot ID.
                self.push_scrollback_transferred_with_options(line, allow_alt_scrollback);
                if !self.vt.screen.use_alt_buffer
                    && effect.bottom + 1 == self.vt.screen.grid.rows()
                    && self.full_screen_scroll_revision != 0
                {
                    self.full_screen_scroll_revision =
                        self.full_screen_scroll_revision.checked_add(1).unwrap_or(0);
                }
            }
        }
    }

    /// Consume captured original IDs before any later host observation. Engine
    /// shifts are atomic to the host, so invalidation never resolves an outgoing
    /// identity from the already-shifted grid. A transferred row keeps ownership.
    fn apply_region_identity_effects(&mut self, effect: &RegionMutation) {
        #[cfg(test)]
        region_ops_oracles::observe(self, effect);
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe_identity(self, effect);
        for removed in &effect.removed {
            if removed.captured.is_none() {
                self.forget_output_provenance_for_raw_row(removed.row_id);
            }
        }
        match effect.direction {
            RegionDirection::Up => self.mark_row_identity_changed_preserving_scroll_journal(),
            RegionDirection::Down => self.mark_row_identity_changed(),
        }
        // A subsequent history append deliberately marks identity a second
        // time. The incremental projection journal requires two per appended row.
    }

    pub(super) fn apply_csi_region_step(&mut self, step: jterm_engine::region_ops::RegionStep) {
        use jterm_engine::region_ops::RegionStep;
        match step {
            RegionStep::Scroll {
                mutation,
                transfer_outgoing,
                allow_alt_scrollback,
                ..
            } => {
                self.apply_vertical_region_effects(
                    mutation,
                    transfer_outgoing,
                    allow_alt_scrollback,
                );
            }
            RegionStep::Lines { mutation, dirty } => {
                if let Some(effect) = mutation {
                    self.apply_region_identity_effects(&effect);
                    match effect.direction {
                        RegionDirection::Up => self.kitty_graphics.scroll_region_up(
                            effect.top,
                            effect.bottom,
                            effect.count,
                            false,
                        ),
                        RegionDirection::Down => self.kitty_graphics.scroll_region_down(
                            effect.top,
                            effect.bottom,
                            effect.count,
                        ),
                    }
                }
                self.mark_rows_dirty(*dirty.start(), *dirty.end());
            }
        }
    }

    #[cfg(test)]
    pub(super) fn edit_grid_lines(&mut self, direction: RegionDirection, count: usize) {
        let top = self.vt.screen.cursor_row;
        let bottom = self.vt.screen.scroll_region_bottom;
        if top < self.vt.screen.scroll_region_top || top > bottom {
            return;
        }
        let next = &mut self.next_raw_row_id;
        let Some(effect) = self
            .vt
            .screen
            .edit_lines(direction, top, bottom, count, || {
                allocate_raw_row_id_from(next)
            })
        else {
            return;
        };
        self.apply_region_identity_effects(&effect);
        match direction {
            RegionDirection::Up => {
                self.kitty_graphics
                    .scroll_region_up(top, bottom, effect.count, false)
            }
            RegionDirection::Down => {
                self.kitty_graphics
                    .scroll_region_down(top, bottom, effect.count)
            }
        }
        // Parser retains IL/DL's original row-version notification, including
        // its out-of-margin no-op behavior. Neither IL nor DL archives content.
    }

    fn expanded_cell_mutation_span(&self, row: usize, start: usize, end: usize) -> (usize, usize) {
        self.vt.screen.expanded_cell_mutation_span(row, start, end)
    }

    /// Erase only the eligible runs, so selective erase does not invalidate
    /// completed-command provenance for protected cells that remain intact.
    #[cfg(test)]
    pub(super) fn erase_grid_span(
        &mut self,
        row: usize,
        start: usize,
        end: usize,
        selective: bool,
    ) {
        let effects = self.vt.screen.erase_span(row, start, end, selective);
        for effect in effects {
            self.apply_screen_mutation(effect);
        }
    }

    /// Consume engine effects synchronously, before the parser can observe the
    /// next OSC 133 boundary. Collateral erasure invalidates ownership but is
    /// never credited as printable output.
    pub(super) fn apply_screen_mutation(&mut self, effect: RowMutation) {
        self.resize_clips.on_mutation(&self.vt.screen, &effect);
        #[cfg(test)]
        super::parser::display_erase_dispatch_oracles::observe(self, &effect);
        self.invalidate_finished_output_spans(&[(
            effect.row_id,
            effect.changed.start,
            effect.changed.end,
        )]);
        self.dirty_region.mark_row(effect.row);
        self.mark_row_dirty(effect.row);
        if let Some(printed) = effect.printed {
            self.note_output_write(effect.row, effect.row_id, printed.start, printed.end);
        }
    }

    /// P3 优化：批量处理输入数据，只在处理完成后触发一次网格版本更新
    /// 相比多次 process_input，这个方法避免了多次网格版本递增
    pub fn process_batch(&mut self, input: &[u8]) {
        self.grid_version = self.grid_version.wrapping_add(1);
        self.process_input(input);
    }

    #[inline]
    pub(super) fn mark_row_dirty(&mut self, row: usize) {
        if row < self.row_versions.len() {
            self.row_versions[row] = self.grid_version;
        }
    }

    #[inline]
    pub(super) fn mark_rows_dirty(&mut self, start: usize, end: usize) {
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(
            self,
            "dirty",
            format!("{:?}", (start, end)),
        );
        for row in start..=end.min(self.row_versions.len().saturating_sub(1)) {
            self.row_versions[row] = self.grid_version;
        }
    }

    /// P4：获取上次渲染后修改过的行索引
    pub fn get_dirty_rows(&self, last_rendered_version: u64, out: &mut Vec<usize>) {
        out.clear();
        for (i, &v) in self.row_versions.iter().enumerate() {
            if v > last_rendered_version {
                out.push(i);
            }
        }
    }

    /// P4：获取网格版本号（用于缓存比较）
    pub fn get_grid_version(&self) -> u64 {
        self.grid_version
    }

    /// Resolve the compact hyperlink reference carried by a cell.
    pub fn hyperlink_uri(&self, id: HyperlinkId) -> Option<&str> {
        self.hyperlinks.resolve(id)
    }

    pub fn take_osc52_clipboard_set(&mut self) -> Option<String> {
        self.osc52.take_set()
    }

    /// True when at least one BEL arrived since the previous take.
    pub fn take_pending_bell(&mut self) -> bool {
        std::mem::take(&mut self.pending_bell)
    }

    pub fn take_osc52_clipboard_query(&mut self) -> Option<&'static [u8]> {
        self.osc52.take_query()
    }

    /// Check if sync output timed out (>1s) and auto-clear if so
    pub fn check_sync_output_timeout(&mut self) {
        let clock = &self.sync_output_clock;
        if let Some(command) = self.vt.sync_output.timeout_with(|| clock.now()) {
            self.apply_sync_end(command);
        }
    }

    pub(crate) fn sync_output_timeout_delay(&self) -> Option<std::time::Duration> {
        self.vt
            .sync_output
            .timeout_delay_with(|| self.sync_output_clock.now())
    }

    pub(super) fn apply_sync_end(
        &mut self,
        mut command: jterm_engine::synchronized_output::NativeSyncEnd,
    ) {
        use jterm_engine::synchronized_output::SyncEndEffect;
        while let Some(effect) = command.step(&mut self.vt.sync_output, &mut self.vt.protocol) {
            #[cfg(test)]
            sync_output_oracles::observe(self, effect);
            match effect {
                SyncEndEffect::Archive => {
                    if self.vt.screen.use_alt_buffer {
                        self.archive_visible_screen_to_scrollback_with_options(true, true);
                    } else {
                        self.last_synced_primary_screen_snapshot =
                            self.visible_screen_snapshot().unwrap_or_default();
                    }
                }
                SyncEndEffect::Dirty => {
                    self.dirty_region.mark_all(self.vt.screen.grid.rows());
                    self.mark_rows_dirty(0, self.vt.screen.grid.rows().saturating_sub(1));
                }
            }
        }
    }
}

impl super::TerminalState {
    pub(super) fn hard_reset(&mut self) {
        let rich_enabled = self.native_rich_enabled;
        let rich_saved = self.native_rich.take();
        self.record_reset_interrupted_agent_command();
        // Completion events are application-owned once produced. RIS clears
        // terminal history, but must not erase an already-finished event or
        // the Agent interruption emitted immediately above before the app can
        // drain it.
        let pending_completed_command_outputs =
            std::mem::take(&mut self.pending_completed_command_outputs);
        let consumed_command_ids = std::mem::take(&mut self.consumed_command_ids);
        let shell_marker_clock = std::mem::take(&mut self.shell_marker_clock);
        let output_stream = self.output_stream;
        let cols = self.vt.screen.grid.row_len();
        let rows = self.vt.screen.grid.rows();
        let max_scrollback = self.max_scrollback;
        let cell_size = self.kitty_graphics.cell_size_pixels();
        let pty_window_pixels = self.pty_window_pixels;
        // Theme colours belong to the app, not to the program that sent RIS.
        let default_colors = self.colors.defaults();
        let next_raw_row_id = self.next_raw_row_id;
        let row_identity_revision = self.row_identity_revision;
        let next_command_sequence = self.next_command_sequence;
        let completed_history_revision = self.completed_history_revision;
        let had_completed_history = self
            .command_records
            .iter()
            .any(|record| record.output_source.is_some());
        let direct_inline_cli = self.inline_cli_launch_floor.is_some();
        self.watch.prompt();
        let watch = std::mem::take(&mut self.watch);
        let next_keyboard_generation = self.keyboard_report_state().1.wrapping_add(1);
        let wheel_generation = self
            .alternate_scroll_generation
            .and_then(|value| value.checked_add(1));
        let host_window_focused = self.host_window_focused;
        let reply_ownership = self.reply_ownership;
        let reply_fragment_active = self.reply_fragment_active;
        let current_reply_owner = self.current_reply_owner;
        let owned_protocol_output = std::mem::take(&mut self.owned_protocol_output);
        let clipboard_reply_destination = self.clipboard_reply_destination;
        let dropped_unowned_replies = self.dropped_unowned_replies;
        let mut previous_graphics = std::mem::take(&mut self.kitty_graphics);
        let mut previous_protocol = std::mem::take(&mut self.vt.protocol);
        #[cfg(test)]
        let replay_legacy_alternate = self.replay_legacy_alternate;
        *self = Self::new_with_host_context_and_sync_output_clock(
            cols,
            rows,
            self.host_context.clone(),
            self.sync_output_clock.clone(),
        );
        self.kitty_graphics
            .inherit_resident_budget(&mut previous_graphics);
        drop(previous_graphics);
        self.reply_ownership = reply_ownership;
        self.reply_fragment_active = reply_fragment_active;
        self.current_reply_owner = current_reply_owner;
        self.owned_protocol_output = owned_protocol_output;
        self.clipboard_reply_destination = clipboard_reply_destination;
        self.dropped_unowned_replies = dropped_unowned_replies;
        #[cfg(test)]
        {
            self.replay_legacy_alternate = replay_legacy_alternate;
        }
        self.native_rich_enabled = rich_enabled;
        if let Some(mut rich) = rich_saved {
            rich.input.invalidate();
            if let Some(scope) = jterm_engine::native_graphemes::NativeGraphemeInput::fresh_scope()
            {
                rich.scope = scope;
                self.native_rich = Some(rich);
            } else {
                self.native_rich_enabled = false;
            }
        }
        if previous_protocol.modes().supports_pixel_mouse() {
            self.enable_pixel_mouse();
        }
        self.vt
            .protocol
            .take_rendition_stack_from(&mut previous_protocol);
        self.pty_window_pixels = pty_window_pixels;
        self.host_window_focused = host_window_focused;
        self.watch = watch;
        self.keyboard_generation_base = next_keyboard_generation;
        self.alternate_scroll_generation = wheel_generation;
        self.pending_completed_command_outputs = pending_completed_command_outputs;
        self.consumed_command_ids = consumed_command_ids;
        self.shell_marker_clock = shell_marker_clock;
        self.output_stream = output_stream;
        self.colors = ColorState::new(default_colors);
        // A reset replaces every physical row but must never restart the
        // allocator and let an old external origin retarget into the new grid.
        self.next_raw_row_id = next_raw_row_id;
        self.row_identity_revision = row_identity_revision;
        self.next_command_sequence = next_command_sequence;
        self.completed_history_revision = completed_history_revision;
        if had_completed_history {
            self.mark_completed_history_changed();
        }
        self.set_inline_cli_launch(direct_inline_cli);
        self.vt.screen.grid.row_ids_mut().fill(RawRowId::UNTRACKED);
        self.vt
            .screen
            .alt_grid
            .row_ids_mut()
            .fill(RawRowId::UNTRACKED);
        self.fill_untracked_grid_row_ids();
        self.mark_row_identity_changed();
        self.set_max_scrollback(max_scrollback);
        self.kitty_graphics
            .set_cell_size_pixels(cell_size.0, cell_size.1);
    }

    /// Arm direct launches before the first PTY byte is parsed. An OSC shell
    /// execution independently owns its scope by command sequence.
    pub fn set_inline_cli_launch(&mut self, enabled: bool) {
        self.inline_cli_launch_floor = enabled.then_some(self.total_lines_scrolled);
    }

    /// Execution ownership survives a temporary native transcript/alternate
    /// screen even though that screen owns its own input and has no host rail.
    pub(super) fn inline_cli_owner_active(&self) -> bool {
        self.inline_cli_owner_floor().is_some()
    }

    pub fn inline_cli_scope_floor(&self) -> Option<u64> {
        if self.vt.screen.use_alt_buffer {
            None
        } else {
            self.inline_cli_owner_floor()
        }
    }

    pub(crate) fn inline_text_scope(&self) -> Option<(u64, Option<u64>)> {
        self.inline_cli_scope_floor().map(|floor| {
            (
                floor,
                self.inline_cli_command_scope.map(|(sequence, _)| sequence),
            )
        })
    }

    fn inline_cli_owner_floor(&self) -> Option<u64> {
        if let Some(record) = self
            .command_records
            .back()
            .filter(|record| !record.complete && record.state == CommandState::Running)
        {
            return self
                .inline_cli_command_scope
                .filter(|(sequence, _)| *sequence == record.sequence)
                .map(|(_, floor)| floor);
        }
        self.inline_cli_launch_floor
    }

    pub(super) fn inline_cli_screen_erased(&mut self) {
        if self.inline_cli_scope_floor().is_none() {
            return;
        }
        if let Some((_, floor)) = &mut self.inline_cli_command_scope {
            *floor = (*floor).min(self.total_lines_scrolled);
        }
        if let Some(floor) = &mut self.inline_cli_launch_floor {
            *floor = (*floor).min(self.total_lines_scrolled);
        }
    }

    pub fn max_scrollback(&self) -> usize {
        self.max_scrollback
    }

    /// 当前 scrollback 已有的行数(滚动上界)。
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// 当前是否处于备用屏幕缓冲(此时滚轮不滚动 scrollback)。
    pub fn is_alt_buffer(&self) -> bool {
        self.vt.screen.use_alt_buffer
    }

    pub fn set_max_scrollback(&mut self, max_scrollback: usize) {
        self.invalidate_search_source();
        self.max_scrollback = max_scrollback.max(1);
        self.scrollback
            .scale_byte_limit_for_rows(self.max_scrollback);
        self.kitty_graphics
            .set_max_scrollback_rows(self.max_scrollback);

        let old_len = self.scrollback.len();
        while self.scrollback.over_budget(self.max_scrollback) {
            let evicted = self
                .scrollback
                .pop_front()
                .expect("scrollback has charged rows");
            self.forget_output_provenance_for_raw_row(evicted.raw_row_id());
        }
        if self.scrollback.len() != old_len {
            self.rebase_raw_selection_after_prefix_trim(old_len - self.scrollback.len());
            self.invalidate_scrollback_view_cache();
        }

        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn register_finished_output_provenance(&mut self, provenance: FinishedOutputProvenance) {
        let zone_id = provenance.range.zone_id;
        self.unregister_finished_output_zone(zone_id);
        for row in &provenance.rows {
            self.finished_output_owners
                .entry(row.row_id)
                .or_default()
                .push(FinishedOutputOwner {
                    zone_id,
                    start_col: row.start_col,
                    end_col: row.end_col,
                });
        }
        self.finished_output_provenance.insert(zone_id, provenance);
        self.mark_finished_output_provenance_changed();
    }

    fn unregister_finished_output_zone(&mut self, zone_id: u64) {
        let Some(provenance) = self.finished_output_provenance.remove(&zone_id) else {
            return;
        };
        for row in provenance.rows {
            let remove_bucket =
                if let Some(owners) = self.finished_output_owners.get_mut(&row.row_id) {
                    owners.retain(|owner| owner.zone_id != zone_id);
                    owners.is_empty()
                } else {
                    false
                };
            if remove_bucket {
                self.finished_output_owners.remove(&row.row_id);
            }
        }
        self.mark_finished_output_provenance_changed();
    }

    fn mark_finished_output_provenance_changed(&mut self) {
        self.invalidate_search_source();
        if self.finished_output_revision != 0 {
            self.finished_output_revision =
                self.finished_output_revision.checked_add(1).unwrap_or(0);
        }
        // Even if the diagnostic counter is exhausted, clearing both exact
        // caches prevents a mutation from reusing the previous ownership map.
        self.projection_plan_cache = None;
        self.transformed_viewport_cache = None;
    }

    pub(super) fn invalidate_finished_output_spans(&mut self, spans: &[(RawRowId, usize, usize)]) {
        if self.vt.screen.use_alt_buffer || spans.is_empty() {
            return;
        }
        let mut zones = HashSet::new();
        for &(row_id, start_col, end_col) in spans {
            if !row_id.is_tracked() || start_col >= end_col {
                continue;
            }
            if let Some(owners) = self.finished_output_owners.get(&row_id) {
                zones.extend(
                    owners
                        .iter()
                        .filter(|owner| start_col < owner.end_col && owner.start_col < end_col)
                        .map(|owner| owner.zone_id),
                );
            }
        }
        for zone_id in zones {
            self.unregister_finished_output_zone(zone_id);
        }
    }

    pub(super) fn invalidate_grid_mutation_spans(&mut self, spans: &[(usize, usize, usize)]) {
        self.resize_clips.on_erase(&self.vt.screen.grid, spans);
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let raw_spans: Vec<_> = spans
            .iter()
            .filter_map(|&(row, start, end)| {
                if row >= self.vt.screen.grid.rows() {
                    return None;
                }
                let (start, end) = self.expanded_cell_mutation_span(row, start, end);
                (start < end).then_some((self.vt.screen.grid.row_id(row), start, end))
            })
            .collect();
        self.invalidate_finished_output_spans(&raw_spans);
    }

    fn forget_output_provenance_for_raw_row(&mut self, row_id: RawRowId) {
        self.resize_clips.remove(row_id);
        if !row_id.is_tracked() {
            return;
        }
        let zones: Vec<_> = self
            .finished_output_owners
            .get(&row_id)
            .into_iter()
            .flatten()
            .map(|owner| owner.zone_id)
            .collect();
        #[cfg(test)]
        FINISHED_OUTPUT_EVICTION_ROW_CHECKS.with(|checks| {
            checks.set(checks.get().saturating_add(zones.len()));
        });
        for zone_id in zones {
            self.unregister_finished_output_zone(zone_id);
        }
        if self.active_output_provenance.is_some_and(|active| {
            active.start_row_id == row_id || active.extent_row_id == Some(row_id)
        }) {
            self.active_output_provenance = None;
        }
    }

    pub(super) fn clear_scrollback_with_projection_provenance(&mut self) {
        self.invalidate_search_scrollback_seals();
        self.invalidate_search_source();
        let evicted: HashSet<_> = self
            .scrollback
            .iter()
            .map(ScrollbackLine::raw_row_id)
            .filter(|row| row.is_tracked())
            .collect();
        self.resize_clips.forget_history(&evicted);
        let zones: HashSet<_> = evicted
            .iter()
            .filter_map(|row| self.finished_output_owners.get(row))
            .flatten()
            .map(|owner| owner.zone_id)
            .collect();
        for zone_id in zones {
            self.unregister_finished_output_zone(zone_id);
        }
        self.rebase_raw_selection_after_prefix_trim(self.scrollback.len());
        self.scrollback.clear();
        if self.active_output_provenance.is_some_and(|active| {
            evicted.contains(&active.start_row_id)
                || active
                    .extent_row_id
                    .is_some_and(|row| evicted.contains(&row))
        }) {
            self.active_output_provenance = None;
        }
    }

    pub fn is_cursor_visible(&self) -> bool {
        // Cursor is visible when mode 25 is SET (via \x1b[?25h)
        // Hidden when mode 25 is RESET (via \x1b[?25l)
        // While viewing scrollback we intentionally hide the live cursor,
        // because the viewport no longer tracks the active prompt line.
        self.vt.protocol.modes().contains(&25) && self.scroll_offset == 0
    }

    /// The displayed projection owns cursor visibility. A Chat composer can
    /// remain docked while its history is scrolled, and the legacy offset may
    /// still describe the VTE view that preceded this transformed document.
    pub fn is_projected_cursor_visible(&self, viewport: &ProjectedViewport) -> bool {
        if !viewport.is_transformed() {
            return self.is_cursor_visible();
        }
        self.vt.protocol.modes().contains(&25)
            && viewport.raw_anchor_at(viewport.cursor()).is_some()
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
    }

    /// Current stable buffer boundary. When DEC's delayed-wrap flag is set,
    /// the cursor is visually parked on the last cell even though the logical
    /// boundary is after it; represent that as `column == cols` so output
    /// extraction does not drop the final character.
    fn current_buffer_anchor(&self) -> BufferAnchor {
        let column = if self.vt.screen.pending_wrap {
            self.vt.screen.grid.row_len()
        } else {
            self.vt.screen.cursor_col
        };
        BufferAnchor {
            line_id: self
                .total_lines_scrolled
                .saturating_add(self.vt.screen.cursor_row as u64),
            column,
        }
    }

    pub(super) fn retained_raw_row(&self, absolute_row: usize) -> Option<(RawRowId, usize)> {
        if let Some(line) = self.scrollback.get(absolute_row) {
            return Some((line.raw_row_id(), line.columns()));
        }
        let grid_row = absolute_row.checked_sub(self.scrollback.len())?;
        (grid_row < self.vt.screen.grid.rows()).then(|| {
            (
                self.vt.screen.grid.row_id(grid_row),
                self.vt.screen.grid.row_len(),
            )
        })
    }

    /// Stable physical-row identity at an absolute primary-buffer row.
    pub fn raw_row_id_at_absolute(&self, absolute_row: usize) -> Option<RawRowId> {
        self.retained_raw_row(absolute_row)
            .map(|(row_id, _)| row_id)
    }

    /// Convert an exact raw-cell origin back to the terminal's stable
    /// line-id coordinate space. Trimmed and untracked rows fail closed.
    pub fn raw_cell_anchor_to_buffer_anchor(&self, anchor: RawCellAnchor) -> Option<BufferAnchor> {
        let absolute = self.retained_absolute_for_raw(anchor.row_id)?;
        let (_, width) = self.retained_raw_row(absolute)?;
        (anchor.column <= width)
            .then(|| self.absolute_to_buffer_anchor((absolute, anchor.column)))?
    }

    /// Resolve a retained physical row by stable identity. The positional
    /// anchor is the O(1) common path (including full-screen scroll into
    /// history); the bounded live-grid fallback covers identity-preserving
    /// partial-region IL/DL/RI moves without scanning deep scrollback.
    pub(crate) fn retained_raw_row_absolute(
        &self,
        row_id: RawRowId,
        preferred: Option<BufferAnchor>,
    ) -> Option<(usize, usize)> {
        if !row_id.is_tracked() {
            return None;
        }
        if let Some(anchor) = preferred {
            if let Some((absolute, _)) = self.buffer_anchor_to_absolute(anchor) {
                if let Some((candidate, width)) = self.retained_raw_row(absolute) {
                    if candidate == row_id {
                        return Some((absolute, width));
                    }
                }
            }
        }
        self.vt
            .screen
            .grid
            .row_ids()
            .iter()
            .position(|candidate| *candidate == row_id)
            .map(|row| (self.scrollback.len() + row, self.vt.screen.grid.row_len()))
    }

    fn retained_cell_is_wide_continuation(&self, absolute_row: usize, col: usize) -> Option<bool> {
        if let Some(line) = self.scrollback.get(absolute_row) {
            return line
                .decompress()
                .get(col)
                .map(|cell| cell.flags.wide_continuation());
        }
        let grid_row = absolute_row.checked_sub(self.scrollback.len())?;
        (grid_row < self.vt.screen.grid.rows() && col < self.vt.screen.grid.row_len()).then(|| {
            self.vt
                .screen
                .grid
                .get(grid_row, col)
                .flags
                .wide_continuation()
        })
    }

    fn note_output_write(
        &mut self,
        grid_row: usize,
        row_id: RawRowId,
        start_col: usize,
        end_col: usize,
    ) {
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let Some(snapshot) = self.active_output_provenance else {
            return;
        };
        if snapshot.invalid {
            return;
        }
        let write_start = BufferAnchor {
            line_id: self.total_lines_scrolled.saturating_add(grid_row as u64),
            column: start_col.min(self.vt.screen.grid.row_len()),
        };
        let extent = BufferAnchor {
            line_id: write_start.line_id,
            column: end_col.min(self.vt.screen.grid.row_len()),
        };
        let Some((write_absolute, _)) = self.retained_raw_row_absolute(row_id, Some(write_start))
        else {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        };
        let Some((start_absolute, _)) =
            self.retained_raw_row_absolute(snapshot.start_row_id, Some(snapshot.start))
        else {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        };
        if write_absolute < start_absolute {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        }

        let previous_extent_absolute = snapshot.extent_row_id.and_then(|extent_row_id| {
            self.retained_raw_row_absolute(extent_row_id, snapshot.extent)
                .map(|(absolute, _)| absolute)
        });
        let Some(active) = self.active_output_provenance.as_mut() else {
            return;
        };
        if write_absolute == start_absolute {
            if active.start_row_id != row_id {
                active.invalid = true;
                return;
            }
            if start_col < active.start.column {
                active.start.column = start_col;
            }
        }
        active.last_write_end = Some(extent);
        active.semantic_end = Some(extent);
        active.cursor_moved_since_output = false;
        match (active.extent, previous_extent_absolute) {
            (None, _) => {
                active.extent = Some(extent);
                active.extent_row_id = Some(row_id);
            }
            (Some(_), Some(previous_absolute)) if write_absolute > previous_absolute => {
                active.extent = Some(extent);
                active.extent_row_id = Some(row_id);
            }
            (Some(previous), Some(previous_absolute)) if write_absolute == previous_absolute => {
                if active.extent_row_id != Some(row_id) {
                    active.invalid = true;
                    return;
                }
                if extent.column > previous.column {
                    active.extent = Some(extent);
                }
            }
            (Some(_), Some(_)) => {}
            (Some(_), None) => active.invalid = true,
        }
    }

    /// Record a real hard line advance (LF/IND), never an explicit cursor move.
    /// `departed_*` describes the physical row before the move and
    /// `next_boundary` is the logical boundary immediately after it.
    pub(super) fn note_output_hard_line_advance(
        &mut self,
        departed_row_id: RawRowId,
        departed_boundary: BufferAnchor,
        next_boundary: BufferAnchor,
    ) {
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(
            self,
            "hard-boundary",
            format!("{:?}", (departed_row_id, departed_boundary, next_boundary)),
        );
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let Some(snapshot) = self.active_output_provenance else {
            return;
        };
        if snapshot.invalid {
            return;
        }
        let Some((departed_absolute, departed_width)) =
            self.retained_raw_row_absolute(departed_row_id, Some(departed_boundary))
        else {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        };
        let Some((start_absolute, _)) =
            self.retained_raw_row_absolute(snapshot.start_row_id, Some(snapshot.start))
        else {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        };
        if departed_absolute < start_absolute {
            if let Some(active) = self.active_output_provenance.as_mut() {
                active.invalid = true;
            }
            return;
        }
        let extent = BufferAnchor {
            line_id: departed_boundary.line_id,
            column: departed_width,
        };
        let previous_extent_absolute = snapshot.extent_row_id.and_then(|extent_row_id| {
            self.retained_raw_row_absolute(extent_row_id, snapshot.extent)
                .map(|(absolute, _)| absolute)
        });
        let Some(active) = self.active_output_provenance.as_mut() else {
            return;
        };
        match (active.extent, previous_extent_absolute) {
            (None, _) => {
                active.extent = Some(extent);
                active.extent_row_id = Some(departed_row_id);
            }
            (Some(_), Some(previous_absolute)) if departed_absolute > previous_absolute => {
                active.extent = Some(extent);
                active.extent_row_id = Some(departed_row_id);
            }
            (Some(previous), Some(previous_absolute))
                if departed_absolute == previous_absolute && previous.column < departed_width =>
            {
                if active.extent_row_id != Some(departed_row_id) {
                    active.invalid = true;
                    return;
                }
                active.extent = Some(extent);
            }
            (Some(_), Some(_)) => {}
            (Some(_), None) => {
                active.invalid = true;
                return;
            }
        }
        active.semantic_end = Some(next_boundary);
        active.cursor_moved_since_output = false;
    }

    /// Mark a cursor-only control within an active output lifecycle. Horizontal
    /// moves may be resolved by a later write/LF; non-linear vertical moves are
    /// conservatively ineligible because a single contiguous raw range cannot
    /// prove that skipped or revisited rows belong to command output.
    pub(super) fn note_output_cursor_reposition(&mut self, non_linear: bool) {
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(
            self,
            "reposition",
            format!("{}", non_linear),
        );
        if self.vt.screen.use_alt_buffer {
            return;
        }
        if let Some(active) = self.active_output_provenance.as_mut() {
            active.cursor_moved_since_output = true;
            active.invalid |= non_linear;
        }
    }

    /// An automatic soft wrap before the first output cell must not make the
    /// already-full command/header row part of the output. Rebase C to the new
    /// physical row; later wraps retain the original output start.
    fn rebase_active_output_start_after_initial_wrap(&mut self, departed_row_id: RawRowId) {
        #[cfg(test)]
        super::parser::vertical_motion_oracles::observe(
            self,
            "wrap-rebase",
            format!("{:?}", departed_row_id),
        );
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let should_rebase = self.active_output_provenance.is_some_and(|active| {
            !active.invalid
                && active.start_row_id == departed_row_id
                && active.extent.is_none()
                && active.last_write_end.is_none()
        });
        if !should_rebase {
            return;
        }
        let start = BufferAnchor {
            line_id: self
                .total_lines_scrolled
                .saturating_add(self.vt.screen.cursor_row as u64),
            column: 0,
        };
        let row_id = self.vt.screen.grid.row_id(self.vt.screen.cursor_row);
        if let Some(active) = self.active_output_provenance.as_mut() {
            active.start = start;
            active.start_row_id = row_id;
        }
    }

    pub(super) fn bind_finished_output_provenance(
        &self,
        zone_id: u64,
        start_row: usize,
        start_col: usize,
        end_row: usize,
        end_col: usize,
    ) -> Option<FinishedOutputProvenance> {
        if start_row > end_row {
            return None;
        }
        let (start_id, start_width) = self.retained_raw_row(start_row)?;
        let (end_id, end_width) = self.retained_raw_row(end_row)?;
        if !start_id.is_tracked() || !end_id.is_tracked() {
            return None;
        }
        let mut start_col = start_col.min(start_width);
        if start_col > 0
            && start_col < start_width
            && self.retained_cell_is_wide_continuation(start_row, start_col)?
        {
            start_col -= 1;
        }
        let mut end_col = end_col.min(end_width);
        if end_col < end_width && self.retained_cell_is_wide_continuation(end_row, end_col)? {
            end_col = end_col.saturating_add(1).min(end_width);
        }
        if start_row == end_row && start_col >= end_col {
            return None;
        }
        let rows: Vec<_> = (start_row..=end_row)
            .map(|row| {
                let (row_id, width) = self.retained_raw_row(row)?;
                Some(FinishedOutputRow {
                    row_id,
                    start_col: if row == start_row { start_col } else { 0 },
                    end_col: if row == end_row { end_col } else { width },
                })
            })
            .collect::<Option<_>>()?;
        if rows
            .iter()
            .any(|row| !row.row_id.is_tracked() || row.start_col >= row.end_col)
        {
            return None;
        }
        Some(FinishedOutputProvenance {
            range: FinishedOutputRange {
                zone_id,
                start: RawCellBoundary {
                    row: start_id,
                    col: start_col,
                },
                end: RawCellBoundary {
                    row: end_id,
                    col: end_col,
                },
            },
            start_line_id: self.absolute_to_buffer_anchor((start_row, 0))?.line_id,
            rows,
        })
    }

    fn finish_active_output_provenance(
        &mut self,
        zone_id: u64,
    ) -> Option<(FinishedOutputProvenance, BufferAnchor, BufferAnchor)> {
        let active = self.active_output_provenance.take()?;
        if active.zone_id != zone_id || active.invalid || active.cursor_moved_since_output {
            return None;
        }
        let (start_row, _) =
            self.retained_raw_row_absolute(active.start_row_id, Some(active.start))?;
        let start_col = active.start.column;
        let (Some(extent), Some(extent_row_id)) = (active.extent, active.extent_row_id) else {
            return None;
        };
        let (extent_row, _) = self.retained_raw_row_absolute(extent_row_id, Some(extent))?;
        if start_row > extent_row {
            return None;
        };
        let provenance = self.bind_finished_output_provenance(
            zone_id,
            start_row,
            start_col,
            extent_row,
            extent.column,
        )?;
        let output_start =
            self.absolute_to_buffer_anchor((start_row, provenance.range.start.col))?;
        let cell_end = self.absolute_to_buffer_anchor((extent_row, provenance.range.end.col))?;
        let output_end = active
            .semantic_end
            .filter(|end| *end >= output_start && self.buffer_anchor_to_absolute(*end).is_some())
            .map_or(cell_end, |end| end.max(cell_end));
        Some((provenance, output_start, output_end))
    }

    /// Highest still-visible primary-grid row containing output at or after a
    /// semantic output anchor. A full-screen program can print below the
    /// cursor and then CUP back upward; mouse ownership must continue to cover
    /// those displayed rows even though the cursor no longer reaches them.
    pub(crate) fn primary_content_extent_from(&self, start: BufferAnchor) -> Option<u64> {
        if self.vt.screen.use_alt_buffer {
            return None;
        }
        let first_row = start
            .line_id
            .saturating_sub(self.total_lines_scrolled)
            .min(self.vt.screen.grid.rows() as u64) as usize;
        (first_row..self.vt.screen.grid.rows())
            .rfind(|row| !self.line_is_blank(*row))
            .map(|row| self.total_lines_scrolled.saturating_add(row as u64))
    }

    /// Translate a recorded `line_id` to its current `scrollback` index, or
    /// `None` if the line has been evicted (or now lives in the live grid,
    /// which means it's already on screen).
    fn line_id_to_scrollback_index(&self, line_id: u64) -> Option<usize> {
        if line_id >= self.total_lines_scrolled {
            // Line is either in the live grid (>= total_lines_scrolled) or
            // hasn't happened yet (impossible via this API). The grid is
            // already on screen, so caller can scroll to bottom.
            return None;
        }
        let first_scrollback_line_id = self
            .total_lines_scrolled
            .saturating_sub(self.scrollback.len() as u64);
        if line_id < first_scrollback_line_id {
            // Evicted from scrollback.
            return None;
        }
        Some((line_id - first_scrollback_line_id) as usize)
    }

    /// Drop marks that point to lines no longer in scrollback. Called
    /// lazily before navigation rather than on every scrollback push.
    fn prune_evicted_marks(&mut self) {
        let first_scrollback_line_id = self
            .total_lines_scrolled
            .saturating_sub(self.scrollback.len() as u64);
        while self
            .command_marks
            .front()
            .map(|m| m.line_id < first_scrollback_line_id)
            .unwrap_or(false)
        {
            self.command_marks.pop_front();
        }
    }

    /// Decode one OSC 133 metadata field without ever accepting a prefix as
    /// the complete value. Exact command actions depend on this distinction:
    /// an over-limit or invalid UTF-8 field must be rejected, not shortened
    /// and subsequently labelled exact.
    fn percent_decode_osc_133(value: &str, max_bytes: usize) -> Result<String, Osc133DecodeError> {
        let bytes = value.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len().min(max_bytes));
        let mut i = 0;
        while i < bytes.len() {
            let byte = if bytes[i] == b'%' {
                if i + 2 >= bytes.len() {
                    return Err(Osc133DecodeError::MalformedPercentEncoding);
                }
                let high = (bytes[i + 1] as char)
                    .to_digit(16)
                    .ok_or(Osc133DecodeError::MalformedPercentEncoding)?
                    as u8;
                let low = (bytes[i + 2] as char)
                    .to_digit(16)
                    .ok_or(Osc133DecodeError::MalformedPercentEncoding)?
                    as u8;
                i += 3;
                (high << 4) | low
            } else {
                let byte = bytes[i];
                i += 1;
                byte
            };
            if decoded.len() == max_bytes {
                return Err(Osc133DecodeError::TooLong);
            }
            decoded.push(byte);
        }

        String::from_utf8(decoded).map_err(|_| Osc133DecodeError::InvalidUtf8)
    }

    fn valid_osc_133_id(value: &str) -> Option<String> {
        let id = Self::percent_decode_osc_133(value, MAX_OSC_133_ID_BYTES).ok()?;
        // An execution id is rendered — the Commands sidebar and the block
        // export both print it — and it is a routing key the user is expected
        // to be able to tell apart from a neighbour. The shared parser refuses
        // the visual-spoofing class here for exactly that reason; ember checked
        // only for controls, so a right-to-left override or an invisible
        // joiner inside an id passed straight through to the UI.
        if id.is_empty()
            || id.starts_with(ARCHIVED_COMMAND_ID_PREFIX)
            || id.chars().any(char::is_control)
            || id
                .chars()
                .any(jterm_core::review_input::is_terminal_visual_spoofing_character)
        {
            return None;
        }
        Some(id)
    }

    fn local_command_id(sequence: u64) -> String {
        format!("local:{sequence}")
    }

    fn next_command_identity(&mut self) -> Option<(u64, String)> {
        loop {
            let sequence = self.next_command_sequence;
            if sequence == 0 {
                return None;
            }
            self.next_command_sequence = sequence.checked_add(1).unwrap_or(0);
            let id = Self::local_command_id(sequence);
            // A shell may legitimately choose a future local:<n> spelling.
            // Never let the fallback allocator reuse that routing key for a
            // different record, including after clear or RIS hid the record.
            let stashed = self
                .cleared_blocks_stash
                .as_ref()
                .is_some_and(|stash| stash.records.iter().any(|record| record.id == id));
            if self.record_index_for_id(&id).is_none()
                && !self.command_id_was_consumed(&id)
                && !stashed
            {
                return Some((sequence, id));
            }
        }
    }

    fn record_index_for_id(&self, id: &str) -> Option<usize> {
        self.command_records
            .iter()
            .rposition(|record| record.id == id)
    }

    pub(super) fn command_id_was_consumed(&self, id: &str) -> bool {
        self.consumed_command_ids
            .iter()
            .any(|consumed| consumed == id)
    }

    pub(super) fn remember_consumed_command_id(&mut self, id: Option<&str>) {
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return;
        };
        if self.command_id_was_consumed(id) {
            return;
        }
        if self.consumed_command_ids.len() >= MAX_CONSUMED_COMMAND_IDS {
            self.consumed_command_ids.pop_front();
        }
        self.consumed_command_ids.push_back(id.to_string());
    }

    fn active_record_index(&self) -> Option<usize> {
        self.command_records
            .iter()
            .rposition(|record| !record.complete)
    }

    fn adopt_record_id(&mut self, index: usize, requested_id: Option<&str>) {
        let Some(requested_id) = requested_id.and_then(Self::valid_osc_133_id) else {
            return;
        };
        if self.command_id_was_consumed(&requested_id) {
            return;
        }
        if self
            .command_records
            .iter()
            .enumerate()
            .any(|(other, record)| other != index && record.id == requested_id)
        {
            return;
        }
        if let Some(record) = self.command_records.get_mut(index) {
            record.id = requested_id;
        }
    }

    /// Decode one OSC 133 `cwd`/`cwd_url` field into a directory this terminal
    /// is willing to record and later spawn in.
    ///
    /// The shared journal validator bundles every rule that matters here — the
    /// 4 KiB budget, non-emptiness, control rejection, and the visual-spoofing
    /// class — and ember must apply the same one: a recorded cwd is shown in
    /// the pane header and the Commands sidebar, is what `is_valid_jsh_cwd`
    /// gates on the journal side, and becomes the working directory of a new
    /// session split from this block. A path carrying a bidi override or an
    /// invisible joiner would display as a directory the user did not choose.
    fn decode_osc_133_cwd(value: &str) -> Option<String> {
        Self::percent_decode_osc_133(value, MAX_OSC_133_CWD_BYTES)
            .ok()
            .filter(|cwd| jterm_core::execution_journal::is_valid_jsh_cwd(cwd))
    }

    fn apply_record_metadata(
        &mut self,
        index: usize,
        id: Option<&str>,
        command: Option<&str>,
        cwd: Option<&str>,
        command_truncated: bool,
    ) {
        self.adopt_record_id(index, id);
        let decoded_command =
            command.map(|value| Self::percent_decode_osc_133(value, MAX_OSC_133_COMMAND_BYTES));
        let decoded_cwd = cwd.and_then(Self::decode_osc_133_cwd);
        if let Some(record) = self.command_records.get_mut(index) {
            // The disclosure is sticky and is honoured on whichever mark
            // carries it, not only on `C`. A shell that discloses the
            // shortening on `A` or `B` has said the recorded text cannot
            // authorize a re-run; dropping the flag on those marks left the
            // record looking like an ordinary complete command.
            if command_truncated {
                record.command = None;
                record.command_exact = false;
                record.command_truncated = true;
            }
            match decoded_command {
                Some(Ok(command)) => {
                    record.command = Some(command);
                    record.command_exact = true;
                }
                Some(Err(Osc133DecodeError::TooLong)) => {
                    // Preserve the execution row, but never expose a decoded
                    // prefix through exact copy/fill/rerun actions.
                    record.command = None;
                    record.command_exact = false;
                    record.command_truncated = true;
                }
                Some(Err(
                    Osc133DecodeError::MalformedPercentEncoding | Osc133DecodeError::InvalidUtf8,
                ))
                | None => {}
            }
            if let Some(cwd) = decoded_cwd {
                record.cwd = Some(cwd);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_command_record(
        &mut self,
        anchor: BufferAnchor,
        id: Option<&str>,
        command: Option<&str>,
        cwd: Option<&str>,
        command_truncated: bool,
        start_mark_seen: bool,
    ) -> Option<usize> {
        let (sequence, local_id) = self.next_command_identity()?;
        if self.command_records.len() >= MAX_COMMAND_MARKS {
            if let Some(evicted) = self.command_records.pop_front() {
                if evicted.output_source.is_some() {
                    self.mark_completed_history_changed();
                }
                self.unregister_finished_output_zone(evicted.sequence);
                if self
                    .active_output_provenance
                    .is_some_and(|active| active.zone_id == evicted.sequence)
                {
                    self.active_output_provenance = None;
                }
                self.captured_command_output_bytes = self
                    .captured_command_output_bytes
                    .saturating_sub(evicted.captured_bytes());
            }
        }
        self.command_records.push_back(CommandRecord {
            id: local_id,
            archived_shell_id: None,
            sequence,
            command: None,
            command_exact: false,
            command_truncated: false,
            cwd: self.current_working_dir.clone(),
            cwd_after: None,
            session_id: None,
            seq: None,
            started_at_ms: None,
            prompt_start: anchor,
            command_start: None,
            output_start: None,
            output_end: None,
            end: None,
            exit_code: None,
            duration_ms: None,
            state: CommandState::Prompt,
            complete: false,
            start_mark_seen,
            completion_provenance: crate::block_mode::CompletionProvenance::Unknown,
            started_at: None,
            finished_at: None,
            agent_generation: None,
            captured_output: None,
            capture_clipped_by_resize: false,
            captured_annotations: None,
            output_source: None,
            running_output_source: None,
            output_preview: String::new(),
            started_instant: None,
        });
        // A new prompt changes display-only card boundaries even before any
        // output is finalized. Reuse the structural revision, never grid bytes.
        self.mark_finished_output_provenance_changed();
        let index = self.command_records.len() - 1;
        self.apply_record_metadata(index, id, command, cwd, command_truncated);
        Some(index)
    }

    fn ensure_active_record(&mut self) -> Option<usize> {
        if let Some(index) = self.active_record_index() {
            return Some(index);
        }
        let anchor = self.current_buffer_anchor();
        let index = self.push_command_record(anchor, None, None, None, false, false)?;
        if self.command_marks.len() >= MAX_COMMAND_MARKS {
            self.command_marks.pop_front();
        }
        self.command_marks.push_back(CommandMark {
            line_id: anchor.line_id,
            exit_code: None,
        });
        Some(index)
    }

    fn record_prompt_start_with_metadata(
        &mut self,
        id: Option<&str>,
        command: Option<&str>,
        cwd: Option<&str>,
        command_truncated: bool,
        position: Option<ShellMarkerPosition>,
    ) {
        // Bypass the alt buffer entirely (less / vim emit no marks; if they
        // did, they'd contaminate the primary-screen command history).
        if self.vt.screen.use_alt_buffer {
            return;
        }
        self.codex_cli = false;
        // A/B alone may be emitted by an application. A latched takeover
        // survives them until a shell-reported D and a later safe prompt.
        if self.chat_native_takeover_sequence.is_some()
            && self.command_records.back().is_some_and(|record| {
                record.complete
                    && record.completion_provenance
                        == crate::block_mode::CompletionProvenance::ShellReported
            })
            && !self.is_mouse_enabled()
            && self.kitty_graphics.get_placements().is_empty()
        {
            self.chat_native_takeover_sequence = None;
        }
        // A fresh shell prompt is the only unambiguous boundary that clears
        // local input and any approval that never reached command start.
        self.agent_prompt_input_tainted = false;
        self.record_abandoned_armed_agent_command(true);
        // A client that exits without popping kitty keyboard flags must not
        // leave the next prompt encoding CSI-u / Shift+Enter-as-newline.
        self.vt.protocol.reset_keyboard_enhancement();
        let anchor = self.current_buffer_anchor();

        // Only coalesce truly duplicated A markers. A new A on the same row
        // after a completed zero-output command is still a distinct command.
        if let Some(index) = self.command_records.len().checked_sub(1) {
            let duplicate = self
                .command_records
                .get(index)
                .map(|record| {
                    !record.complete
                        && record.state == CommandState::Prompt
                        && record.prompt_start == anchor
                })
                .unwrap_or(false);
            if duplicate {
                self.apply_record_metadata(index, id, command, cwd, command_truncated);
                return;
            }
        }

        self.watch.prompt();
        // If a shell omitted D, preserve a closed semantic range rather than
        // leaving an earlier record permanently "running".
        if let Some(index) = self.active_record_index() {
            self.finish_command_record(
                index,
                anchor,
                None,
                None,
                crate::block_mode::CompletionProvenance::BoundaryInferred,
                position,
            );
        }

        if self
            .push_command_record(anchor, id, command, cwd, command_truncated, false)
            .is_some()
        {
            if self.command_marks.len() >= MAX_COMMAND_MARKS {
                self.command_marks.pop_front();
            }
            self.command_marks.push_back(CommandMark {
                line_id: anchor.line_id,
                exit_code: None,
            });
        }
    }

    fn record_command_start(
        &mut self,
        id: Option<&str>,
        command: Option<&str>,
        cwd: Option<&str>,
        command_truncated: bool,
    ) {
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let Some(index) = self.ensure_active_record() else {
            return;
        };
        self.chat_pending_submit = None;
        self.apply_record_metadata(index, id, command, cwd, command_truncated);
        let anchor = self.current_buffer_anchor();
        if let Some(record) = self.command_records.get_mut(index) {
            if matches!(record.state, CommandState::Prompt | CommandState::Editing) {
                record.command_start.get_or_insert(anchor);
                record.state = CommandState::Editing;
            }
        }
    }

    /// Store only a valid, bounded observation, before making another copy.
    /// The parser calls this in wire order; no frame guesses which report won.
    pub(super) fn observe_organism_directory(slot: &mut Option<String>, cwd: Option<&str>) {
        let bounded = cwd.filter(|cwd| {
            cwd.starts_with('/')
                && cwd.len() <= 2048
                && jterm_core::execution_journal::is_valid_jsh_cwd(cwd)
        });
        if slot.as_deref() != bounded {
            *slot = bounded.map(str::to_owned);
        }
    }

    pub fn organism_working_dir(&self) -> Option<&str> {
        (!self.vt.screen.use_alt_buffer)
            .then_some(self.organism_working_dir.as_deref())
            .flatten()
    }

    fn record_output_start(
        &mut self,
        id: Option<&str>,
        command: Option<&str>,
        cwd: Option<&str>,
        command_truncated: bool,
        start_identity: Osc133StartIdentity,
    ) {
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let Some(index) = self.ensure_active_record() else {
            return;
        };
        let anchor = self.current_buffer_anchor();
        let reconstructed = self
            .command_records
            .get(index)
            .filter(|record| record.command.is_none() && command.is_none() && !command_truncated)
            .and_then(|record| record.command_start)
            .and_then(|start| self.extract_text_range(start, anchor, MAX_OSC_133_COMMAND_BYTES))
            .map(|extracted| extracted.text.trim_end_matches(['\r', '\n']).to_string())
            .filter(|command| !command.is_empty());

        self.apply_record_metadata(index, id, command, cwd, command_truncated);
        let mut initialize_provenance = false;
        let grid_size = (
            self.vt.screen.grid.row_len() as u16,
            self.vt.screen.grid.rows() as u16,
        );
        if let Some(record) = self.command_records.get_mut(index) {
            if record.command.is_none() && !record.command_truncated {
                record.command = reconstructed;
            }
            if record.output_start.is_none() {
                record.output_start = Some(anchor);
                initialize_provenance = true;
            }
            record.state = CommandState::Running;
            // Start identity is captured once, on the first `C` this record
            // sees. jsh emits exactly one `C` per execution; a repeated mark
            // carrying a different session, sequence or start timestamp would
            // otherwise rebind an already-observed Start generation to output
            // that was captured for the first one.
            if !record.start_mark_seen {
                record.running_output_source = start_identity
                    .position
                    .map(|position| RunningExecutionSource::new(position, grid_size));
                Self::observe_organism_directory(
                    &mut self.organism_working_dir,
                    record.cwd.as_deref(),
                );
                self.watch.start(record.sequence);
                record.session_id = start_identity.session_id;
                record.seq = start_identity.seq;
                record.started_at_ms = start_identity.started_at_ms;
            }
            record.start_mark_seen = true;
            record
                .started_at
                .get_or_insert_with(std::time::SystemTime::now);
            record
                .started_instant
                .get_or_insert_with(std::time::Instant::now);
        }
        if initialize_provenance {
            self.inline_cli_command_scope = self
                .command_records
                .get(index)
                .filter(|record| {
                    record
                        .command
                        .as_deref()
                        .is_some_and(crate::agent_cli::is_inline_session)
                })
                .map(|record| (record.sequence, anchor.line_id));
            self.active_output_provenance = self.command_records.get(index).and_then(|record| {
                let (absolute_row, _) = self.buffer_anchor_to_absolute(anchor)?;
                let (start_row_id, _) = self.retained_raw_row(absolute_row)?;
                start_row_id.is_tracked().then_some(ActiveOutputProvenance {
                    zone_id: record.sequence,
                    start: anchor,
                    start_row_id,
                    extent: None,
                    extent_row_id: None,
                    last_write_end: None,
                    semantic_end: None,
                    cursor_moved_since_output: false,
                    invalid: false,
                })
            });
        }

        // Bind the local one-shot generation only after the shell begins the
        // exact command that was reviewed. OSC ids/commands are PTY input and
        // therefore never supply this authorization identity themselves.
        let armed_generation = self
            .armed_agent_execution
            .as_ref()
            .filter(|armed| {
                !self.agent_prompt_input_tainted
                    && self.command_records.get(index).is_some_and(|record| {
                        record.sequence == armed.command_sequence
                            && record.command.as_deref() == Some(armed.command.as_str())
                    })
            })
            .map(|armed| armed.generation);
        if let Some(record) = self.command_records.get_mut(index) {
            record.agent_generation = armed_generation;
        }
        if armed_generation.is_some() {
            self.armed_agent_execution = None;
        } else {
            // C arrived for a different/tainted command. Release the approval
            // generation now, but do not tombstone this record's id: it belongs
            // to the unrelated command that is legitimately still running.
            self.record_abandoned_armed_agent_command(false);
        }
    }

    pub(super) fn store_captured_command_output(
        &mut self,
        index: usize,
        output: ExtractedText,
        annotations: Option<ArchiveAnnotations>,
    ) {
        let previous_bytes = self
            .command_records
            .get_mut(index)
            .map_or(0, CommandRecord::retire_capture);
        self.captured_command_output_bytes = self
            .captured_command_output_bytes
            .saturating_sub(previous_bytes);

        let annotations = annotations.filter(|attributes| {
            output.text.len() + attributes.retained_bytes() <= MAX_CAPTURED_COMMAND_OUTPUT_BYTES
        });
        let output_bytes = output.text.len()
            + annotations
                .as_ref()
                .map_or(0, ArchiveAnnotations::retained_bytes);
        while self
            .captured_command_output_bytes
            .saturating_add(output_bytes)
            > MAX_CAPTURED_COMMAND_OUTPUT_BYTES
        {
            let Some(evict_index) =
                self.command_records
                    .iter()
                    .enumerate()
                    .find_map(|(candidate, record)| {
                        (candidate != index && record.captured_output.is_some())
                            .then_some(candidate)
                    })
            else {
                break;
            };
            let evicted = &mut self.command_records[evict_index];
            let source_changed = evicted.output_source.is_some();
            self.captured_command_output_bytes = self
                .captured_command_output_bytes
                .saturating_sub(evicted.retire_capture());
            if source_changed {
                self.mark_completed_history_changed();
            }
        }

        if output_bytes <= MAX_CAPTURED_COMMAND_OUTPUT_BYTES {
            self.captured_command_output_bytes = self
                .captured_command_output_bytes
                .saturating_add(output_bytes);
            if let Some(record) = self.command_records.get_mut(index) {
                record.output_preview = crate::fold_preview::from_plain(&output.text);
                record.captured_output = Some(output);
                record.captured_annotations = annotations.map(Arc::new);
            }
        }
    }

    fn capture_and_queue_completed_command_output(&mut self, index: usize) {
        let Some(record_before_capture) = self.command_records.get(index).cloned() else {
            return;
        };
        let (extracted, annotations, clipped) = record_before_capture
            .output_start
            .zip(record_before_capture.output_end)
            .and_then(|(start, end)| {
                self.extract_finished_output(start, end, MAX_COMPLETED_COMMAND_OUTPUT_BYTES)
            })
            .map_or((None, None, false), |(text, annotations, clipped)| {
                (Some(text), annotations, clipped)
            });
        let output_available = extracted.is_some();
        let head_dropped = record_before_capture.output_start.is_some_and(|start| {
            start.line_id
                < self
                    .total_lines_scrolled
                    .saturating_sub(self.scrollback.len() as u64)
        });
        if let Some(source) = self.command_records[index].output_source.as_mut() {
            source.execution.head_dropped = head_dropped;
        }
        if let Some(output) = extracted.as_ref() {
            self.store_captured_command_output(index, output.clone(), annotations);
            let stored = &mut self.command_records[index];
            stored.capture_clipped_by_resize = clipped && stored.captured_output.is_some();
        }
        let Some(record) = self.command_records.get(index).cloned() else {
            return;
        };
        let extracted = extracted.unwrap_or_default();
        if self.pending_completed_command_outputs.len() >= MAX_PENDING_COMPLETED_COMMANDS {
            self.pending_completed_command_outputs.pop_front();
        }
        self.pending_completed_command_outputs
            .push_back(CompletedCommandEvent {
                start_mark_seen: record.start_mark_seen,
                completion_provenance: record.completion_provenance,
                completed: CompletedCommandOutput {
                    id: record.id,
                    session_id: record.session_id,
                    seq: record.seq,
                    started_at_ms: record.started_at_ms,
                    command: record.command,
                    cwd: record.cwd,
                    exit_code: record.exit_code,
                    duration_ms: record.duration_ms,
                    output: extracted.text,
                    output_available,
                    truncated: extracted.truncated || clipped,
                    total_bytes: extracted.total_bytes,
                    agent_generation: record.agent_generation,
                },
            });
    }

    fn queue_agent_termination(
        &mut self,
        id: String,
        command: Option<String>,
        cwd: Option<String>,
        generation: u64,
        start_mark_seen: bool,
        remember_id: bool,
    ) {
        let completed = CompletedCommandEvent {
            start_mark_seen,
            completion_provenance: crate::block_mode::CompletionProvenance::BoundaryInferred,
            completed: CompletedCommandOutput {
                id,
                // A boundary-inferred termination observed no `C` identity of
                // its own; leaving these empty keeps such an event out of the
                // journal by construction rather than by the trust check alone.
                session_id: None,
                seq: None,
                started_at_ms: None,
                command,
                cwd,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
                output_available: false,
                truncated: false,
                total_bytes: 0,
                agent_generation: Some(generation),
            },
        };
        let consumed_id = completed.completed.id.clone();
        if self.pending_completed_command_outputs.len() >= MAX_PENDING_COMPLETED_COMMANDS {
            self.pending_completed_command_outputs.pop_front();
        }
        self.pending_completed_command_outputs.push_back(completed);
        if remember_id {
            self.remember_consumed_command_id(Some(&consumed_id));
        }
    }

    /// An approval can be locally armed before OSC 133 `C` arrives. A fresh
    /// prompt proves that execution never entered the correlated lifecycle;
    /// publish an explicit degraded event instead of silently dropping the
    /// generation and leaving the Agent panel waiting forever.
    fn record_abandoned_armed_agent_command(&mut self, remember_id: bool) {
        let Some(armed) = self.armed_agent_execution.take() else {
            return;
        };
        let record = self
            .command_records
            .iter()
            .find(|record| record.sequence == armed.command_sequence);
        let id = record
            .map(|record| record.id.clone())
            .unwrap_or_else(|| Self::local_command_id(armed.command_sequence));
        let cwd = record.and_then(|record| record.cwd.clone());
        self.queue_agent_termination(
            id,
            Some(armed.command),
            cwd,
            armed.generation,
            false,
            remember_id,
        );
    }

    /// Publish a boundary-inferred termination before RIS replaces the whole
    /// terminal. Prefer an execution already correlated at C; otherwise seal
    /// an approval still armed at the prompt. Ordinary semantic history stays
    /// subject to RIS clearing.
    fn record_reset_interrupted_agent_command(&mut self) {
        let active = self
            .active_record_index()
            .and_then(|index| self.command_records.get(index))
            .and_then(|record| {
                Some((
                    record.id.clone(),
                    record.command.clone(),
                    record.cwd.clone(),
                    record.agent_generation?,
                ))
            });
        if let Some((id, command, cwd, generation)) = active {
            self.queue_agent_termination(id, command, cwd, generation, true, true);
        } else {
            self.record_abandoned_armed_agent_command(true);
        }
    }

    fn finish_command_record(
        &mut self,
        index: usize,
        anchor: BufferAnchor,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        completion_provenance: crate::block_mode::CompletionProvenance,
        position: Option<ShellMarkerPosition>,
    ) {
        let publish_completion = completion_provenance
            == crate::block_mode::CompletionProvenance::ShellReported
            || self
                .command_records
                .get(index)
                .is_some_and(|record| record.start_mark_seen);
        let exact_output = self
            .command_records
            .get(index)
            .map(|record| record.sequence)
            .and_then(|zone_id| self.finish_active_output_provenance(zone_id));
        if let Some((provenance, _, _)) = exact_output.as_ref() {
            self.register_finished_output_provenance(provenance.clone());
        }
        let capture_size = (
            self.vt.screen.grid.row_len() as u16,
            self.vt.screen.grid.rows() as u16,
        );
        if let Some(record) = self.command_records.get_mut(index) {
            if let Some((start, end)) = record.running_output_source.take().zip(position) {
                let stream = *self.output_stream.get_or_insert_with(uuid::Uuid::new_v4);
                record.output_source =
                    start
                        .finish(stream, end)
                        .map(|execution| CapturedExecutionSource {
                            execution,
                            capture_size,
                        });
            }
            if let Some((_, output_start, output_end)) = exact_output {
                record.output_start = Some(output_start);
                record.output_end = Some(output_end);
                record.end = Some(output_end);
            } else {
                record.output_end = Some(anchor);
                record.end = Some(anchor);
            }
            record.exit_code = exit_code;
            record.duration_ms = if completion_provenance
                == crate::block_mode::CompletionProvenance::ShellReported
            {
                duration_ms.or_else(|| {
                    record
                        .started_instant
                        .map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
                })
            } else {
                None
            };
            self.watch.finish(record.sequence);
            record.state = CommandState::Complete;
            record.complete = true;
            record.completion_provenance = completion_provenance;
            record.finished_at = (completion_provenance
                == crate::block_mode::CompletionProvenance::ShellReported)
                .then(std::time::SystemTime::now);
            record.started_instant = None;
        }
        if publish_completion {
            self.capture_and_queue_completed_command_output(index);
        }
        if self
            .command_records
            .get(index)
            .is_some_and(|record| record.output_source.is_some())
        {
            self.mark_completed_history_changed();
        }
        let consumed_id = self
            .command_records
            .get(index)
            .map(|record| record.id.clone());
        self.remember_consumed_command_id(consumed_id.as_deref());
    }

    fn record_command_exit_with_metadata(&mut self, metadata: Osc133ExitMetadata<'_>) {
        let Osc133ExitMetadata {
            id,
            command,
            cwd,
            exit_code,
            duration_ms,
            command_truncated,
            position,
        } = metadata;
        if self.vt.screen.use_alt_buffer {
            return;
        }
        let decoded_id = id.and_then(Self::valid_osc_133_id);
        // An explicitly malformed id is not the same as an omitted id. It
        // cannot authorize a fallback close of whichever block happens to be
        // current.
        if id.is_some() && decoded_id.is_none() {
            return;
        }
        if decoded_id
            .as_deref()
            .is_some_and(|id| self.command_id_was_consumed(id))
        {
            return;
        }
        let active = self.active_record_index();
        let index = match decoded_id.as_deref() {
            None => active,
            Some(decoded_id) => match self.record_index_for_id(decoded_id) {
                Some(index) => self
                    .command_records
                    .get(index)
                    .is_some_and(|record| !record.complete)
                    .then_some(index),
                None => {
                    // Some integrations first supply the execution id on D. A
                    // terminal-local placeholder may adopt it; an already
                    // shell-named active record may not be closed by a stale
                    // or out-of-order id belonging to another execution.
                    active.filter(|&index| {
                        self.command_records.get(index).is_some_and(|record| {
                            record.id == Self::local_command_id(record.sequence)
                        })
                    })
                }
            },
        };
        let Some(index) = index else {
            return;
        };
        if self
            .command_records
            .get(index)
            .map(|record| record.complete)
            .unwrap_or(true)
        {
            return;
        }
        // D's cwd is the post-command directory. It must not overwrite the
        // cwd captured at C, which is the authority for Retry/task provenance.
        self.apply_record_metadata(index, id, command, None, command_truncated);
        let cwd_after = cwd.and_then(Self::decode_osc_133_cwd);
        if cwd.is_some() {
            Self::observe_organism_directory(&mut self.organism_working_dir, cwd_after.as_deref());
        }
        if let Some(cwd_after) = cwd_after {
            if let Some(record) = self.command_records.get_mut(index) {
                record.cwd_after = Some(cwd_after.clone());
            }
            self.current_working_dir = Some(cwd_after);
        }
        let anchor = self.current_buffer_anchor();
        self.finish_command_record(
            index,
            anchor,
            exit_code,
            duration_ms,
            crate::block_mode::CompletionProvenance::ShellReported,
            position,
        );
        if let Some(mark) = self.command_marks.back_mut() {
            mark.exit_code = exit_code;
        }
    }

    /// Decode the one outcome slot supported by an OSC 133 `D` packet.
    ///
    /// FinalTerm places the status positionally, while the family's own
    /// integrations also spell it `exit`/`exit_code`/`exit_status`. A named
    /// spelling is a slot even when its value is junk, so a trailing
    /// `exit=oops` cannot quietly erase a status already read positionally;
    /// an attempted *second* slot is ambiguous whichever way either value
    /// parses, so it yields no status at all rather than letting a repeat flip
    /// a failure badge to success. A bare non-numeric field is an unknown
    /// extension flag, not an outcome.
    ///
    /// This mirrors `jterm_core::parser::parse_osc133_exit_status`; the two
    /// decoders read the same packets and must agree about what a status is.
    fn parse_osc_133_exit_status<'a>(fields: impl Iterator<Item = &'a str>) -> Option<i32> {
        let mut seen = false;
        let mut parsed = None;
        for field in fields {
            let candidate = match field.split_once('=') {
                Some(("exit" | "exit_code" | "exit_status", value)) => {
                    Some(value.trim().parse::<i32>().ok())
                }
                Some(_) => None,
                None => field.trim().parse::<i32>().ok().map(Some),
            };
            let Some(candidate) = candidate else {
                continue;
            };
            if std::mem::replace(&mut seen, true) {
                return None;
            }
            parsed = candidate;
        }
        parsed
    }

    /// Parse and apply one OSC 133 payload (the part after `133;`). Supports
    /// FinalTerm A/B/C/D, Kitty `cmdline_url`, and jsh correlation metadata.
    ///
    /// Aliases name one semantic slot, and every slot is single-assignment.
    /// The payload is untrusted PTY output: last-wins would let a second
    /// spelling of the same key overwrite a journal correlation id, a command,
    /// a cwd or a truncation disclosure that the honest first spelling already
    /// established. A repeated slot therefore degrades to "absent" — except the
    /// truncation disclosure, where "absent" would mean "the command is
    /// complete", so a repeat fails closed to truncated instead. This is
    /// `jterm_core::parser::CommandMeta::from_fields`'s rule, and the two
    /// decoders read the same packets.
    pub(super) fn handle_osc_133(&mut self, value: &str, position: Option<ShellMarkerPosition>) {
        let mut parts = value.split(';');
        let kind = parts.next().unwrap_or("");
        // `session_id`, `seq` and `started_at_ms` are Start identity: jsh sends
        // them on `C` and never on `D`, so accepting them anywhere else would
        // let a completion packet mint a lifecycle token for a Start generation
        // this terminal never observed. Same gate as the shared parser's
        // `accept_start_identity`.
        let accept_start_identity = kind == "C";
        let exit_code = (kind == "D")
            .then(|| Self::parse_osc_133_exit_status(parts.clone()))
            .flatten();
        let mut id = None;
        let mut session_id = None;
        let mut seq = None;
        let mut started_at_ms = None;
        let mut command = None;
        let mut cwd = None;
        let mut duration_ms = None;
        let mut command_truncated = false;
        let mut seen_id = false;
        let mut seen_session_id = false;
        let mut seen_seq = false;
        let mut seen_started_at_ms = false;
        let mut seen_command = false;
        let mut seen_cwd = false;
        let mut seen_duration = false;
        let mut seen_command_truncated = false;

        for part in parts {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            match key {
                "id" | "jsh_id" | "execution_id" | "command_id" => {
                    if std::mem::replace(&mut seen_id, true) {
                        id = None;
                        continue;
                    }
                    id = Some(value);
                }
                "session_id" => {
                    if !accept_start_identity {
                        continue;
                    }
                    if std::mem::replace(&mut seen_session_id, true) {
                        session_id = None;
                        continue;
                    }
                    // Percent-decoded, then held to jsh's exact session
                    // grammar: this value becomes a journal routing key.
                    session_id = Self::percent_decode_osc_133(value, MAX_OSC_133_SESSION_ID_BYTES)
                        .ok()
                        .filter(|id| jterm_core::execution_journal::is_valid_jsh_session_id(id));
                }
                "seq" => {
                    if !accept_start_identity {
                        continue;
                    }
                    if std::mem::replace(&mut seen_seq, true) {
                        seq = None;
                        continue;
                    }
                    // Integers, not text: jsh emits them unencoded and the
                    // shared parser reads them the same way.
                    seq = value.parse::<u64>().ok();
                }
                "started_at_ms" => {
                    if !accept_start_identity {
                        continue;
                    }
                    if std::mem::replace(&mut seen_started_at_ms, true) {
                        started_at_ms = None;
                        continue;
                    }
                    started_at_ms = value.parse::<u64>().ok();
                }
                "cmdline_url" | "command_url" | "command" | "cmdline" => {
                    if std::mem::replace(&mut seen_command, true) {
                        command = None;
                        continue;
                    }
                    command = Some(value);
                }
                "cwd" | "cwd_url" => {
                    if std::mem::replace(&mut seen_cwd, true) {
                        cwd = None;
                        continue;
                    }
                    cwd = Some(value);
                }
                "duration" | "duration_ms" => {
                    if std::mem::replace(&mut seen_duration, true) {
                        duration_ms = None;
                        continue;
                    }
                    duration_ms = value.trim().parse::<u64>().ok();
                }
                "cmd_truncated" | "command_truncated" => {
                    if std::mem::replace(&mut seen_command_truncated, true) {
                        // A second disclosure is ambiguous. "Not truncated" is
                        // the answer that re-enables replay of a partial
                        // command, so it is the one a repeat may not produce.
                        command_truncated = true;
                        continue;
                    }
                    let value = value.trim();
                    command_truncated = match value {
                        "0" => false,
                        "1" => true,
                        value if value.eq_ignore_ascii_case("false") => false,
                        value if value.eq_ignore_ascii_case("true") => true,
                        // The producer chose to send the disclosure but did not
                        // encode its state. That is inexact, not the default
                        // `false` that claims the command is complete.
                        _ => true,
                    };
                }
                _ => {}
            }
        }

        // jsh emits either an exact command or `cmd_truncated=1`, never both.
        // A contradictory producer must not smuggle a partial prefix into the
        // exact-command path merely by attaching the honest disclosure too.
        if command_truncated {
            command = None;
        }

        match kind {
            "A" => {
                self.record_prompt_start_with_metadata(
                    id,
                    command,
                    cwd,
                    command_truncated,
                    position,
                );
            }
            "B" => self.record_command_start(id, command, cwd, command_truncated),
            "C" => self.record_output_start(
                id,
                command,
                cwd,
                command_truncated,
                Osc133StartIdentity {
                    session_id,
                    seq,
                    started_at_ms,
                    position,
                },
            ),
            "D" => self.record_command_exit_with_metadata(Osc133ExitMetadata {
                id,
                command,
                cwd,
                exit_code,
                duration_ms,
                command_truncated,
                position,
            }),
            _ => {}
        }
    }

    /// Canonical semantic command history in execution order. Records remain
    /// listed after their terminal rows are evicted; range extraction/jumping
    /// then returns `None`/`false` for the unavailable anchors.
    pub fn command_records(&self) -> &VecDeque<CommandRecord> {
        &self.command_records
    }

    pub fn command_record(&self, id: &str) -> Option<&CommandRecord> {
        self.record_index_for_id(id)
            .and_then(|index| self.command_records.get(index))
    }

    /// Remove every finalized OSC 133 record while leaving the live prompt (or
    /// the command currently running) intact — the terminal-state half of
    /// Warp's "Clear Blocks", adapted from frost's `clear_completed_blocks`.
    ///
    /// frost also discards the cleared blocks' buffer rows. ember deliberately
    /// keeps them: the record deque is the canonical block representation here
    /// (records already survive row eviction), and row surgery could not be
    /// undone cell-exactly through the projection/raw-row-id layers. Cleared
    /// output therefore stays as ordinary scrollback text while every badge,
    /// gutter stripe, navigation target, and export record derived from the
    /// removed blocks disappears; the records themselves are stashed so
    /// [`Self::undo_clear_blocks`] can restore them. Legacy `command_marks`
    /// navigation keeps working against the retained rows. Record sequences
    /// stay monotonic, so a stale UI id can never target a record created
    /// after the clear.
    ///
    /// Returns how many records were cleared. An empty result leaves any
    /// existing undo stash untouched, so a reflexive second clear cannot
    /// destroy a real undo snapshot (anvil/forge semantics).
    pub fn clear_completed_blocks(&mut self) -> usize {
        let mut retained = VecDeque::with_capacity(self.command_records.len());
        let mut cleared = Vec::new();
        for record in std::mem::take(&mut self.command_records) {
            if record.complete {
                cleared.push(record);
            } else {
                retained.push_back(record);
            }
        }
        self.command_records = retained;
        let cleared_count = cleared.len();
        if cleared_count == 0 {
            return 0;
        }

        let mut captured_output_bytes = 0usize;
        let mut provenance = Vec::new();
        for record in &cleared {
            captured_output_bytes = captured_output_bytes.saturating_add(record.captured_bytes());
            if let Some(entry) = self
                .finished_output_provenance
                .get(&record.sequence)
                .cloned()
            {
                provenance.push(entry);
            }
            self.unregister_finished_output_zone(record.sequence);
        }
        self.captured_command_output_bytes = self
            .captured_command_output_bytes
            .saturating_sub(captured_output_bytes);
        self.mark_finished_output_provenance_changed();
        self.cleared_blocks_stash = Some(ClearedBlocksStash {
            records: cleared,
            provenance,
            captured_output_bytes,
        });
        self.mark_completed_history_changed();
        cleared_count
    }

    /// Restore the records removed by the most recent
    /// [`Self::clear_completed_blocks`]. They are older than anything created
    /// since, so they re-enter ahead of the retained deque (anvil/forge
    /// prepend semantics) together with their finished-output sidecars.
    ///
    /// The `MAX_COMMAND_MARKS` bound is then enforced exactly like a natural
    /// eviction: the oldest restored records are dropped first, and a still
    /// live prompt/running record is never evicted. The buffer was never
    /// touched by the clear, so restored anchors and provenance revalidate
    /// against the same rows unless ordinary scrollback eviction removed them
    /// in the meantime — in which case the existing fail-closed paths apply.
    /// Returns how many records were actually restored; consumes the stash
    /// either way (single-level undo).
    pub fn undo_clear_blocks(&mut self) -> usize {
        let Some(stash) = self.cleared_blocks_stash.take() else {
            return 0;
        };
        let stashed = stash.records.len();
        if stashed == 0 {
            return 0;
        }
        for entry in stash.provenance {
            self.register_finished_output_provenance(entry);
        }
        for record in stash.records.into_iter().rev() {
            self.command_records.push_front(record);
        }
        self.captured_command_output_bytes = self
            .captured_command_output_bytes
            .saturating_add(stash.captured_output_bytes);

        let mut evicted = 0usize;
        while self.command_records.len() > MAX_COMMAND_MARKS
            && self
                .command_records
                .front()
                .is_some_and(|record| record.complete)
        {
            if let Some(record) = self.command_records.pop_front() {
                evicted = evicted.saturating_add(1);
                self.unregister_finished_output_zone(record.sequence);
                self.captured_command_output_bytes = self
                    .captured_command_output_bytes
                    .saturating_sub(record.captured_bytes());
            }
        }
        // Clear moved the old payloads outside the live cache budget; new
        // output could fill that budget again before undo. Restore metadata
        // for every retained record, but shed the oldest snapshots just as
        // normal capture does instead of accumulating another budget per undo.
        for record in &mut self.command_records {
            if self.captured_command_output_bytes <= MAX_CAPTURED_COMMAND_OUTPUT_BYTES {
                break;
            }
            self.captured_command_output_bytes = self
                .captured_command_output_bytes
                .saturating_sub(record.retire_capture());
        }
        self.mark_finished_output_provenance_changed();
        self.mark_completed_history_changed();
        stashed.saturating_sub(evicted.min(stashed))
    }

    /// Exact half-open raw output range for one completed command sequence.
    /// Every retained row identity is revalidated so eviction, replacement,
    /// resize, or stale ids fail closed instead of retargeting terminal cells.
    #[allow(dead_code)] // Public terminal contract; projection policy wiring lands next.
    pub fn finished_output_range(&self, zone_id: u64) -> Option<FinishedOutputRange> {
        self.command_records
            .iter()
            .any(|record| record.sequence == zone_id && record.complete)
            .then_some(())?;
        self.retained_finished_output_range(zone_id)
    }

    /// Resolve selected output ownership with one completed-record scan. A
    /// large selection must not scan the entire timeline once per block.
    /// Missing or replaced row identities remain unavailable individually.
    pub fn finished_output_ranges(
        &self,
        zone_ids: &[u64],
    ) -> std::collections::HashMap<u64, FinishedOutputRange> {
        let wanted = zone_ids
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        self.command_records
            .iter()
            .filter(|record| record.complete && wanted.contains(&record.sequence))
            .filter_map(|record| {
                self.retained_finished_output_range(record.sequence)
                    .map(|range| (record.sequence, range))
            })
            .collect()
    }

    fn retained_finished_output_range(&self, zone_id: u64) -> Option<FinishedOutputRange> {
        let provenance = self.finished_output_provenance.get(&zone_id)?;
        if provenance.range.zone_id != zone_id || provenance.rows.is_empty() {
            return None;
        }
        let preferred_start = BufferAnchor {
            line_id: provenance.start_line_id,
            column: provenance.range.start.col,
        };
        let (start_absolute, _) =
            self.retained_raw_row_absolute(provenance.range.start.row, Some(preferred_start))?;
        for (offset, expected) in provenance.rows.iter().enumerate() {
            if self
                .retained_raw_row(start_absolute.saturating_add(offset))?
                .0
                != expected.row_id
            {
                return None;
            }
        }
        let end_absolute = start_absolute.checked_add(provenance.rows.len().checked_sub(1)?)?;
        let (start_id, start_width) = self.retained_raw_row(start_absolute)?;
        let (end_id, end_width) = self.retained_raw_row(end_absolute)?;
        (start_id == provenance.range.start.row
            && end_id == provenance.range.end.row
            && provenance.range.start.col <= start_width
            && provenance.range.end.col <= end_width
            && (start_absolute < end_absolute
                || provenance.range.start.col < provenance.range.end.col))
            .then_some(provenance.range)
    }

    /// Revision of the retained completed-output ownership index. Callers may
    /// use this to avoid revalidating unchanged collapse ids every frame.
    pub fn finished_output_revision(&self) -> u64 {
        self.finished_output_revision
    }

    /// Whether the current editable prompt is provably empty. Block recall is
    /// intentionally stricter than an ordinary paste: it must never erase or
    /// append to text the user already entered while reviewing a selection.
    pub fn prompt_input_is_empty(&self) -> bool {
        if self.agent_prompt_input_tainted || !self.shell_is_prompt_ready() {
            return false;
        }
        let Some(record) = self.command_records.back() else {
            return false;
        };
        let Some(start) = record.command_start else {
            return false;
        };
        self.extract_text_range(
            start,
            self.current_buffer_anchor(),
            MAX_OSC_133_COMMAND_BYTES,
        )
        .is_some_and(|text| text.text.is_empty())
    }

    /// The command the shell reported as running via OSC 133, if any.
    ///
    /// Only the newest record can be running; an earlier one still marked
    /// `Running` means its `D` was lost, and reporting it in a pane header
    /// would pin a stale command there forever.
    pub fn running_command(&self) -> Option<&str> {
        self.command_records
            .back()
            .filter(|record| !record.complete && record.state == CommandState::Running)
            .and_then(|record| record.command.as_deref())
            .map(str::trim)
            .filter(|command| !command.is_empty())
    }

    /// Elapsed wall time for the newest live OSC 133 command. This is
    /// renderer-only state: completed records still prefer the shell-reported
    /// duration at `D`, while the live block badge uses this monotonic clock.
    pub fn running_duration_ms(&self) -> Option<u64> {
        self.command_records
            .back()
            .filter(|record| !record.complete && record.state == CommandState::Running)
            .and_then(|record| record.started_instant)
            .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    /// True after B and before C. This is the safe state for placing a
    /// command into the shell editor without racing a running foreground job.
    pub fn shell_is_prompt_ready(&self) -> bool {
        self.command_records
            .back()
            .map(|record| !record.complete && record.state == CommandState::Editing)
            .unwrap_or(false)
    }

    /// Whether this terminal has observed at least one OSC 133 prompt mark.
    ///
    /// Block actions use this to distinguish an ordinary empty result from a
    /// pane whose shell is not reporting semantic command boundaries at all.
    pub fn has_prompt_marks(&self) -> bool {
        !self.command_records.is_empty() || !self.command_marks.is_empty()
    }

    /// Record accepted non-Agent input before PTY echo arrives. Clearing the
    /// visible line does not silently re-authorize an approval; only a fresh
    /// OSC 133 prompt resets this bit.
    pub fn note_user_input(&mut self, input: &[u8]) {
        if !input.is_empty() && self.shell_is_prompt_ready() {
            self.agent_prompt_input_tainted = true;
        }
    }

    /// Arm one approved command on the current fresh, empty prompt. The
    /// generation is application-local and is consumed at OSC 133 C.
    pub fn arm_agent_execution(
        &mut self,
        generation: u64,
        command: &str,
    ) -> Result<(), &'static str> {
        if generation == 0 || command.is_empty() {
            return Err("invalid Agent execution identity");
        }
        if crate::review_text::validate_single_line(
            command,
            crate::review_text::MAX_AGENT_COMMAND_BYTES,
        )
        .is_err()
        {
            return Err("the Agent command is unsafe to review or execute");
        }
        if self.agent_prompt_input_tainted {
            return Err("the shell prompt already contains local input");
        }
        if self.armed_agent_execution.is_some() {
            return Err("another Agent command is already armed");
        }
        let Some(record) = self.command_records.back() else {
            return Err("shell integration has not reported a prompt");
        };
        if record.complete || record.state != CommandState::Editing {
            return Err("the shell is not waiting at an editable prompt");
        }
        let sequence = record.sequence;
        let visible_input = record
            .command_start
            .and_then(|start| {
                self.extract_text_range(
                    start,
                    self.current_buffer_anchor(),
                    MAX_OSC_133_COMMAND_BYTES,
                )
            })
            .map(|text| text.text.trim().is_empty())
            // A missing/evicted anchor means we cannot prove the prompt is
            // empty, so approval must fail closed.
            .unwrap_or(false);
        if !visible_input {
            return Err("the shell prompt is not empty");
        }
        self.armed_agent_execution = Some(ArmedAgentExecution {
            generation,
            command_sequence: sequence,
            command: command.to_string(),
        });
        Ok(())
    }

    pub fn disarm_agent_execution(&mut self, generation: u64) {
        if self
            .armed_agent_execution
            .as_ref()
            .is_some_and(|armed| armed.generation == generation)
        {
            self.armed_agent_execution = None;
        }
    }

    #[allow(dead_code)] // Public library compatibility; the app consumes provenance-aware events.
    pub fn take_completed_command_outputs(&mut self) -> Vec<CompletedCommandOutput> {
        self.pending_completed_command_outputs
            .drain(..)
            .filter(|event| {
                event.completion_provenance
                    == crate::block_mode::CompletionProvenance::ShellReported
            })
            .map(|event| event.completed)
            .collect()
    }

    /// Provenance-aware completion drain for application consumers. The
    /// source-compatible output-only API above remains available to library
    /// users that do not yet distinguish inferred lifecycle termination.
    pub fn take_completed_command_events(&mut self) -> Vec<CompletedCommandEvent> {
        self.pending_completed_command_outputs.drain(..).collect()
    }

    /// Resolve a stable line-id anchor into the current raw terminal buffer
    /// (`scrollback` followed by the live grid).
    pub fn buffer_anchor_to_absolute(&self, anchor: BufferAnchor) -> Option<(usize, usize)> {
        let first_scrollback_line_id = self
            .total_lines_scrolled
            .saturating_sub(self.scrollback.len() as u64);
        let absolute_row = if anchor.line_id < self.total_lines_scrolled {
            if anchor.line_id < first_scrollback_line_id {
                return None;
            }
            (anchor.line_id - first_scrollback_line_id) as usize
        } else {
            let grid_row = (anchor.line_id - self.total_lines_scrolled) as usize;
            if grid_row >= self.vt.screen.grid.rows() {
                return None;
            }
            self.scrollback.len().saturating_add(grid_row)
        };
        Some((absolute_row, anchor.column))
    }

    /// Monotonic line id of the top visible viewport row. Only a meaningful
    /// per-row mapping when [`Self::viewport_buffer_mapping_is_exact`]; block
    /// chrome shares that gate with search overlays.
    pub fn viewport_top_line_id(&self) -> u64 {
        self.total_lines_scrolled
            .saturating_sub(self.scroll_offset as u64)
    }

    pub(crate) fn search_projection_source_is_current(&self, viewport: &ProjectedViewport) -> bool {
        let key = viewport.key();
        key.grid_version == self.grid_version
            && key.total_lines_scrolled == self.total_lines_scrolled
            && key.scrollback_len == self.scrollback.len()
            && key.row_identity_revision == self.row_identity_revision
    }

    /// Whether raw scrollback rows and the currently rendered visual rows have
    /// a one-to-one coordinate mapping. Historical lines are reflowed lazily
    /// after a width change; until the terminal model exposes per-cell origins,
    /// drawing a raw-column search span there would confidently highlight the
    /// wrong cell. Callers should omit that overlay instead.
    pub fn viewport_buffer_mapping_is_exact(&self) -> bool {
        if self.projection_failure.is_some() {
            return false;
        }
        if self.scroll_offset == 0 {
            return true;
        }
        let cols = self.vt.screen.grid.row_len();
        let rows = self.vt.screen.grid.rows();
        let cache_key = ViewportMappingExactCache {
            cols,
            rows,
            scroll_offset: self.scroll_offset,
            scrollback_len: self.scrollback.len(),
            total_lines_scrolled: self.total_lines_scrolled,
            exact: false,
        };
        let cached_exact = self.viewport_mapping_exact_cache.get().and_then(|cached| {
            (cached.cols == cache_key.cols
                && cached.rows == cache_key.rows
                && cached.scroll_offset == cache_key.scroll_offset
                && cached.scrollback_len == cache_key.scrollback_len
                && cached.total_lines_scrolled == cache_key.total_lines_scrolled)
                .then_some(cached.exact)
        });
        if let Some(exact) = cached_exact {
            return exact;
        }
        let mut start = self
            .scrollback
            .len()
            .saturating_sub(self.scroll_offset.saturating_add(rows));
        while start > 0 && self.scrollback[start - 1].is_wrapped {
            start -= 1;
        }
        let exact = self
            .scrollback
            .iter()
            .skip(start)
            .all(|line| line.columns() == cols && !line.is_wrapped);
        self.viewport_mapping_exact_cache
            .set(Some(ViewportMappingExactCache { exact, ..cache_key }));
        exact
    }

    /// Resolve a stable buffer anchor into the current viewport using the
    /// same absolute-row semantics as text selection. This intentionally
    /// keeps search and selection aligned across resize/reflow until both can
    /// share a richer logical-line mapping.
    pub fn buffer_anchor_to_viewport(&self, anchor: BufferAnchor) -> Option<(usize, usize)> {
        if !self.viewport_buffer_mapping_is_exact() {
            return None;
        }
        let (absolute_row, column) = self.buffer_anchor_to_absolute(anchor)?;
        self.absolute_row_to_viewport(absolute_row)
            .map(|viewport_row| (viewport_row, column))
    }

    /// Resolve a stable buffer anchor through the exact provenance of a
    /// projected viewport. Hidden cells and structural rows fail closed.
    pub fn buffer_anchor_to_projected(
        &self,
        viewport: &ProjectedViewport,
        anchor: BufferAnchor,
    ) -> Option<DisplayPoint> {
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return None;
        }
        let (absolute_row, column) = self.buffer_anchor_to_absolute(anchor)?;
        let row_id = self.raw_row_id_at_absolute(absolute_row)?;
        viewport.display_point_for(RawCellAnchor { row_id, column })
    }

    /// Map a marker through this exact frame's full document without changing
    /// scroll state. The cached plan is shared with selection and painting.
    pub fn projected_document_row(
        &self,
        viewport: &ProjectedViewport,
        anchor: BufferAnchor,
    ) -> Option<usize> {
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return None;
        }
        let (absolute, column) = self.buffer_anchor_to_absolute(anchor)?;
        if !viewport.is_transformed() {
            return Some(absolute);
        }
        let (key, plan) = self.projection_plan_cache.as_ref()?;
        if viewport.plan_revision() != Some(plan.plan_revision)
            || !self.projection_plan_key_matches_current_source(key)
        {
            return None;
        }
        let raw = RawCellAnchor {
            row_id: self.raw_row_id_at_absolute(absolute)?,
            column,
        };
        // Raw placements are retained in source order. Do not scan the full
        // history once per scrollbar marker on every frame.
        let placement = plan.raw_rows.get(absolute)?;
        if placement.raw_row != raw.row_id {
            return None;
        }
        let first = placement
            .first_view_row?
            .checked_sub(plan.display_row_base)?;
        let last = placement
            .last_view_row?
            .checked_sub(plan.display_row_base)?;
        (first..=last)
            .find(|row| {
                plan.rows.get(*row).is_some_and(|row| {
                    row.raw_slices.iter().any(|slice| {
                        slice.origin.is_some_and(|origin| {
                            origin.row == raw.row_id
                                && raw.column >= origin.col_start
                                && raw.column < origin.col_start.saturating_add(slice.len)
                        })
                    })
                })
            })
            .or(Some(first))
    }

    /// Classify and, when visible, reveal a stable buffer anchor in the exact
    /// current projected plan. Hidden output is reported to the caller but is
    /// never expanded here; stale or ambiguous provenance fails closed.
    #[allow(dead_code)] // Public library/search hook; binary wiring may be feature-gated.
    pub fn reveal_buffer_anchor_in_projection(
        &mut self,
        policy: &ProjectionPolicy,
        view_state: &mut ProjectionViewState,
        anchor: BufferAnchor,
    ) -> ProjectedBufferAnchorLocation {
        if self.projection_unavailable().is_some() {
            return ProjectedBufferAnchorLocation::Unmapped;
        }
        if let Err(reason) = self.source_budget(Some(policy)) {
            self.fail_projection(reason);
            return ProjectedBufferAnchorLocation::Unmapped;
        }
        if policy.is_identity() || self.vt.screen.use_alt_buffer {
            return ProjectedBufferAnchorLocation::Identity;
        }
        let Some((absolute_row, column)) = self.buffer_anchor_to_absolute(anchor) else {
            return ProjectedBufferAnchorLocation::Unmapped;
        };
        let Some(row_id) = self.raw_row_id_at_absolute(absolute_row) else {
            return ProjectedBufferAnchorLocation::Unmapped;
        };
        let raw = RawCellAnchor { row_id, column };
        let cols = self.vt.screen.grid.row_len().max(1);
        let plan_key = self.projection_plan_cache_key(cols, policy);
        let Ok(Some(plan)) = self.cached_collapsed_projection_plan(cols, policy) else {
            return if self
                .projection_plan_cache
                .as_ref()
                .is_some_and(|(cached_key, plan)| *cached_key == plan_key && !plan.has_transforms())
            {
                ProjectedBufferAnchorLocation::Identity
            } else {
                ProjectedBufferAnchorLocation::Unmapped
            };
        };
        if plan.plan_revision == 0 || !self.projection_plan_key_matches_current_source(&plan_key) {
            return ProjectedBufferAnchorLocation::Unmapped;
        }
        if let Some(summary_row) = plan.summary_owning_raw_cell(raw) {
            return match plan.row(summary_row).map(|row| row.kind) {
                Some(ProjectedRowKind::CollapsedSummary { key, .. })
                    if key.policy_revision == policy.revision() =>
                {
                    ProjectedBufferAnchorLocation::Hidden {
                        zone_id: key.zone_id,
                    }
                }
                _ => ProjectedBufferAnchorLocation::Unmapped,
            };
        }
        let Some(document_row) = plan
            .raw_cell_document_row(raw)
            .or_else(|| plan.raw_row_document_row(raw.row_id))
        else {
            return ProjectedBufferAnchorLocation::Unmapped;
        };
        let max_start = plan
            .document_rows()
            .saturating_sub(self.vt.screen.grid.rows());
        view_state.offset_from_bottom = max_start.saturating_sub(document_row.min(max_start));
        view_state.follow_bottom = false;
        view_state.top_anchor = Some(ProjectedTopAnchor::RawCell(raw));
        view_state.last_plan_key = Some(plan_key);
        ProjectedBufferAnchorLocation::Visible { document_row }
    }

    /// Reveal the exact synthetic row owned by one effective collapse without
    /// changing the requested policy. This is used by block-bottom navigation:
    /// a hidden raw edge must land on its summary, never a neighbouring row.
    pub fn reveal_collapsed_summary(
        &mut self,
        policy: &ProjectionPolicy,
        view_state: &mut ProjectionViewState,
        zone_id: u64,
    ) -> bool {
        if self.projection_unavailable().is_some() {
            return false;
        }
        if let Err(reason) = self.source_budget(Some(policy)) {
            self.fail_projection(reason);
            return false;
        }
        if self.vt.screen.use_alt_buffer || !policy.is_collapsed(zone_id) {
            return false;
        }
        let cols = self.vt.screen.grid.row_len().max(1);
        let plan_key = self.projection_plan_cache_key(cols, policy);
        let Ok(Some(plan)) = self.cached_collapsed_projection_plan(cols, policy) else {
            return false;
        };
        let Some((document_row, hidden_range)) =
            plan.rows
                .iter()
                .enumerate()
                .find_map(|(row, planned)| match planned.kind {
                    ProjectedRowKind::CollapsedSummary {
                        key, hidden_range, ..
                    } if key.zone_id == zone_id && key.policy_revision == policy.revision() => {
                        Some((row, hidden_range))
                    }
                    _ => None,
                })
        else {
            return false;
        };
        let max_start = plan
            .document_rows()
            .saturating_sub(self.vt.screen.grid.rows());
        view_state.offset_from_bottom = max_start.saturating_sub(document_row.min(max_start));
        view_state.follow_bottom = false;
        view_state.top_anchor = Some(ProjectedTopAnchor::Summary {
            zone_id,
            hidden_range,
        });
        view_state.last_plan_key = Some(plan_key);
        true
    }

    /// Cheap render invalidation token for terminal text selection. The raw
    /// selection value remains public for compatibility; transformed changes
    /// advance this token without exposing projected document coordinates.
    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    /// Scroll enough to reveal a stable buffer anchor. Historical matches are
    /// placed at the top of the viewport; live-grid matches return to the live
    /// tail. If the row is already visible, the current viewport is preserved.
    pub fn scroll_to_buffer_anchor(&mut self, anchor: BufferAnchor) -> bool {
        let Some((absolute_row, _)) = self.buffer_anchor_to_absolute(anchor) else {
            return false;
        };
        if self.absolute_row_to_viewport(absolute_row).is_some() {
            return true;
        }

        if absolute_row < self.scrollback.len() {
            self.scroll_offset = self
                .scrollback
                .len()
                .saturating_sub(absolute_row)
                .min(self.scrollback.len());
        } else {
            self.scroll_offset = 0;
        }
        true
    }

    /// Convert a current raw-buffer coordinate to a stable line-id anchor.
    #[allow(dead_code)] // Public library surface for other jterm frontends.
    pub fn absolute_to_buffer_anchor(&self, absolute: (usize, usize)) -> Option<BufferAnchor> {
        let (row, column) = absolute;
        let line_id = if row < self.scrollback.len() {
            self.total_lines_scrolled
                .saturating_sub(self.scrollback.len() as u64)
                .saturating_add(row as u64)
        } else {
            let grid_row = row - self.scrollback.len();
            if grid_row >= self.vt.screen.grid.rows() {
                return None;
            }
            self.total_lines_scrolled.saturating_add(grid_row as u64)
        };
        Some(BufferAnchor { line_id, column })
    }

    fn absolute_row_cells(
        &self,
        absolute_row: usize,
    ) -> Option<std::borrow::Cow<'_, [TerminalCell]>> {
        use std::borrow::Cow;
        if let Some(line) = self.scrollback.get(absolute_row) {
            return Some(Cow::Owned(line.decompress()));
        }
        let grid_row = absolute_row - self.scrollback.len();
        self.vt.screen.grid.row_slice(grid_row).map(Cow::Borrowed)
    }

    /// Original UTF-8 for a multi-scalar head in physical buffer coordinates.
    /// The parser temporarily takes `native_rich` while dispatching OSC 133,
    /// so captures during a feed must use the model flag and row annotations.
    pub(crate) fn native_cluster_at(&self, absolute_row: usize, column: usize) -> Option<&str> {
        if !self.native_rich_enabled {
            return None;
        }
        if let Some(line) = self.scrollback.get(absolute_row) {
            NativeRichRow::retained_cluster(line, column)
        } else {
            let row = absolute_row - self.scrollback.len();
            let grid = &self.vt.screen.grid;
            if row >= grid.rows() {
                return None;
            }
            NativeRichRow::live_cluster(grid, row, column)
        }
    }

    /// Keep command capture, hit navigation and resumable search aligned.
    /// A space carrying a combining mark is content, even at the margin.
    pub(super) fn output_row_columns(
        &self,
        absolute: usize,
        cells: &[TerminalCell],
        start: usize,
        end: usize,
    ) -> std::ops::Range<usize> {
        let start = start.min(cells.len());
        let mut end = end.min(cells.len());
        while end > start
            && matches!(cells[end - 1].character, ' ' | '\0')
            && !cells[end - 1].flags.wide_continuation()
            && self.native_cluster_at(absolute, end - 1).is_none()
        {
            end -= 1;
        }
        start..end
    }

    pub(crate) fn absolute_row_is_wrapped(&self, absolute_row: usize) -> Option<bool> {
        if absolute_row < self.scrollback.len() {
            return self
                .scrollback
                .get(absolute_row)
                .map(|line| line.is_wrapped);
        }
        let grid_row = absolute_row - self.scrollback.len();
        self.vt.screen.grid.row_wrapped.get(grid_row).copied()
    }

    /// Extract normalized display text from `[start, end)`. Soft-wrapped rows
    /// are joined without a newline, hard row boundaries retain one newline,
    /// right-padding and wide-character continuation cells are omitted, and
    /// the returned allocation never exceeds `max_bytes`.
    pub fn extract_text_range(
        &self,
        start: BufferAnchor,
        end: BufferAnchor,
        max_bytes: usize,
    ) -> Option<ExtractedText> {
        let mut extracted = BoundedTextBuilder::new(max_bytes, self.native_rich_enabled);
        self.visit_text_range(start, end, |unit, _| extracted.push(unit))?;
        Some(extracted.finish())
    }

    fn extract_finished_output(
        &self,
        start: BufferAnchor,
        end: BufferAnchor,
        max_bytes: usize,
    ) -> Option<(ExtractedText, Option<ArchiveAnnotations>, bool)> {
        let mut extracted = BoundedTextBuilder::new(max_bytes, self.native_rich_enabled);
        let mut attributes = ArchiveAnnotationBuilder::default();
        let clipped = self.visit_text_range(start, end, |unit, cell| {
            let offset = extracted.total_bytes;
            extracted.push(unit);
            if let Some(cell) = cell {
                attributes.push(
                    offset..extracted.total_bytes,
                    ArchiveStyle::from_rendition(
                        cell.foreground,
                        cell.background,
                        Color::Default,
                        cell.flags,
                    ),
                    self.hyperlink_uri(cell.hyperlink_id),
                );
            }
        })?;
        let mut annotations = attributes.finish();
        if let Some(attributes) = annotations.as_mut().filter(|_| extracted.truncated) {
            let total = extracted.total_bytes;
            attributes.retain_head_tail(
                extracted.head.len(),
                total.saturating_sub(extracted.tail_bytes)..total,
                extracted.head.len() + extracted.marker.len(),
            );
        }
        let output = extracted.finish();
        let annotations =
            annotations.filter(|snapshot| !snapshot.is_empty() && snapshot.valid_for(&output.text));
        Some((output, annotations, clipped))
    }

    fn visit_text_range(
        &self,
        start: BufferAnchor,
        end: BufferAnchor,
        mut visit: impl FnMut(&str, Option<&TerminalCell>),
    ) -> Option<bool> {
        if end < start {
            return None;
        }
        let (start_row, start_col) = self.buffer_anchor_to_absolute(start)?;
        let (end_row, end_col) = self.buffer_anchor_to_absolute(end)?;
        if end_row < start_row || (end_row == start_row && end_col < start_col) {
            return None;
        }

        let mut clipped = false;
        for absolute_row in start_row..=end_row {
            let cells = self.absolute_row_cells(absolute_row)?;
            let columns = self.output_row_columns(
                absolute_row,
                &cells,
                if absolute_row == start_row {
                    start_col
                } else {
                    0
                },
                if absolute_row == end_row {
                    end_col
                } else {
                    cells.len()
                },
            );
            if !clipped && !self.resize_clips.is_empty() && !columns.is_empty() {
                clipped = self
                    .resize_clips
                    .contains(self.raw_row_id_at_absolute(absolute_row)?);
            }
            for column in columns {
                let cell = &cells[column];
                if cell.flags.wide_continuation() {
                    continue;
                }
                let mut scalar = [0; 4];
                let unit = self
                    .native_cluster_at(absolute_row, column)
                    .unwrap_or_else(|| cell.character.encode_utf8(&mut scalar));
                visit(unit, Some(cell));
            }

            if absolute_row < end_row
                && !self.absolute_row_is_wrapped(absolute_row).unwrap_or(false)
            {
                visit("\n", None);
            }
        }
        Some(clipped)
    }

    /// Same extraction API for callers that already hold raw absolute buffer
    /// coordinates (for example selection/search results).
    #[allow(dead_code)] // Public library surface for other jterm frontends.
    pub fn extract_absolute_text_range(
        &self,
        start: (usize, usize),
        end: (usize, usize),
        max_bytes: usize,
    ) -> Option<ExtractedText> {
        let start = self.absolute_to_buffer_anchor(start)?;
        let end = self.absolute_to_buffer_anchor(end)?;
        self.extract_text_range(start, end, max_bytes)
    }

    /// Extract full rows for an inclusive stable line-id range.
    #[allow(dead_code)] // Public library surface for other jterm frontends.
    pub fn extract_text_by_line_ids(
        &self,
        start_line_id: u64,
        end_line_id: u64,
        max_bytes: usize,
    ) -> Option<ExtractedText> {
        if end_line_id < start_line_id {
            return None;
        }
        let end_absolute = self.buffer_anchor_to_absolute(BufferAnchor {
            line_id: end_line_id,
            column: 0,
        })?;
        let (_, end_width) = self.retained_raw_row(end_absolute.0)?;
        self.extract_text_range(
            BufferAnchor {
                line_id: start_line_id,
                column: 0,
            },
            BufferAnchor {
                line_id: end_line_id,
                column: end_width,
            },
            max_bytes,
        )
    }

    pub fn command_output_text(&self, id: &str, max_bytes: usize) -> Option<ExtractedText> {
        let record = self.command_record(id)?;
        if let Some(captured) = record.captured_output.as_ref() {
            if captured.text.len() <= max_bytes {
                // Consumers of the portable text have no access to row
                // provenance. Keep the internal byte-limit flag separate.
                let mut output = captured.clone();
                output.truncated |= record.capture_clipped_by_resize;
                return Some(output);
            }
            let mut builder = BoundedTextBuilder::new(max_bytes, self.native_rich_enabled);
            visit_output_units(&captured.text, self.native_rich_enabled, |unit| {
                builder.push(unit)
            });
            let mut recapped = builder.finish();
            recapped.total_bytes = captured.total_bytes;
            recapped.truncated = true;
            return Some(recapped);
        }
        let start = record.output_start?;
        let end = record
            .output_end
            .unwrap_or_else(|| self.current_buffer_anchor());
        self.extract_text_range(start, end, max_bytes)
    }

    /// Bound display work as well as bytes. A running command can span all
    /// of scrollback while the inspector refreshes on each PTY update.
    #[allow(dead_code)] // Used by the native inspector in the binary target.
    pub(crate) fn command_output_preview(
        &self,
        record: &CommandRecord,
        max_bytes: usize,
    ) -> Option<CommandOutputPreview> {
        const MAX_PREVIEW_ROWS: u64 = 64;

        let (output, recent_rows_only) = if record.captured_output.is_some() {
            (self.command_output_text(&record.id, max_bytes)?, false)
        } else {
            if self.vt.screen.use_alt_buffer {
                return None;
            }
            let start = record.output_start?;
            if record.complete {
                self.buffer_anchor_to_absolute(start)?;
            }
            let end = record
                .output_end
                .unwrap_or_else(|| self.current_buffer_anchor());
            let first_retained = self.absolute_to_buffer_anchor((0, 0))?.line_id;
            let recent_start = BufferAnchor {
                line_id: first_retained.max(end.line_id.saturating_sub(MAX_PREVIEW_ROWS - 1)),
                column: 0,
            };
            (
                self.extract_text_range(start.max(recent_start), end, max_bytes)?,
                start < recent_start,
            )
        };
        Some(CommandOutputPreview {
            text: output.text,
            truncated: output.truncated,
            recent_rows_only,
        })
    }

    /// Scroll directly to a semantic command by id.
    pub fn scroll_to_command(&mut self, id: &str) -> bool {
        if self.vt.screen.use_alt_buffer {
            return false;
        }
        let Some(anchor) = self.command_record(id).map(|record| record.prompt_start) else {
            return false;
        };
        if self.buffer_anchor_to_absolute(anchor).is_none() {
            return false;
        }
        self.scroll_to_line_id(anchor.line_id)
    }

    /// Resolve the retained physical row containing a 1-based logical output
    /// line. Soft-wrapped rows stay in one logical line. Captured snapshots
    /// may outlive their raw anchors, so failure is expected and callers fall
    /// back to the block header without guessing a coordinate.
    pub fn command_output_line_anchor(&self, id: &str, line_no: usize) -> Option<BufferAnchor> {
        if self.vt.screen.use_alt_buffer || line_no == 0 {
            return None;
        }
        let record = self.command_record(id)?;
        // Search indexes the captured head+tail text. Once truncated, its
        // logical line numbers (including the synthetic marker) no longer
        // identify original rows. Without retained line provenance, fail
        // closed for both line fallback and exact match navigation.
        if record
            .captured_output
            .as_ref()
            .is_some_and(|captured| captured.truncated)
        {
            return None;
        }
        let start = record.output_start?;
        let end = record.output_end?;
        let (start_row, start_col) = self.buffer_anchor_to_absolute(start)?;
        let (end_row, end_col) = self.buffer_anchor_to_absolute(end)?;
        if end_row < start_row || (end_row == start_row && end_col < start_col) {
            return None;
        }
        let last_row = if end_col == 0 && end_row > start_row {
            end_row - 1
        } else {
            end_row
        };
        let mut logical_line = 1usize;
        for row in start_row..=last_row {
            if logical_line == line_no {
                // The prompt can remain visible before hidden same-row output.
                let column = if row == start_row { start_col } else { 0 };
                return self.absolute_to_buffer_anchor((row, column));
            }
            if row < last_row && !self.absolute_row_is_wrapped(row)? {
                logical_line = logical_line.checked_add(1)?;
            }
        }
        None
    }

    /// Resolve the retained physical cell containing the start of a cached
    /// search match. `match_start..match_end` is a Unicode-scalar range in the
    /// complete original logical line. The walk mirrors `extract_text_range`:
    /// the first output column is honored, trailing padding and wide
    /// continuations do not become characters, and soft wraps concatenate.
    /// The whole span is validated, so a captured snapshot that outlived or
    /// diverged from live rows fails closed instead of targeting unrelated
    /// terminal content.
    pub fn command_output_match_anchor(
        &self,
        id: &str,
        line_no: usize,
        match_start: usize,
        match_end: usize,
    ) -> Option<BufferAnchor> {
        if self.vt.screen.use_alt_buffer || line_no == 0 || match_start >= match_end {
            return None;
        }
        let record = self.command_record(id)?;
        let output_start = record.output_start?;
        let output_end = record.output_end?;
        let (output_start_row, output_start_col) = self.buffer_anchor_to_absolute(output_start)?;
        let (output_end_row, output_end_col) = self.buffer_anchor_to_absolute(output_end)?;
        if output_end_row < output_start_row
            || (output_end_row == output_start_row && output_end_col < output_start_col)
        {
            return None;
        }
        let line_start = self.command_output_line_anchor(id, line_no)?;
        let (line_start_row, _) = self.buffer_anchor_to_absolute(line_start)?;
        let last_row = if output_end_col == 0 && output_end_row > output_start_row {
            output_end_row - 1
        } else {
            output_end_row
        };
        if line_start_row > last_row {
            return None;
        }

        let mut offset = 0usize;
        let mut target = None;
        for row in line_start_row..=last_row {
            let cells = self.absolute_row_cells(row)?;
            let columns = self.output_row_columns(
                row,
                &cells,
                if row == output_start_row {
                    output_start_col
                } else {
                    0
                },
                if row == output_end_row {
                    output_end_col
                } else {
                    cells.len()
                },
            );
            for column in columns {
                if cells[column].flags.wide_continuation() {
                    continue;
                }
                let scalars = self
                    .native_cluster_at(row, column)
                    .map_or(1, |text| text.chars().count());
                offset = offset.checked_add(scalars)?;
                if target.is_none() && match_start < offset {
                    target = self.absolute_to_buffer_anchor((row, column));
                }
                if match_end <= offset {
                    return target;
                }
            }
            if !self.absolute_row_is_wrapped(row)? {
                return None;
            }
        }
        None
    }

    /// Scroll the selected block's semantic top or bottom edge into view.
    /// Bottom navigation aligns the edge with the viewport bottom when it is
    /// retained, matching the private-scroll card action in anvil/forge while
    /// keeping Ember's one continuous grid.
    pub fn command_edge_anchor(&self, id: &str, bottom: bool) -> Option<BufferAnchor> {
        if self.vt.screen.use_alt_buffer {
            return None;
        }
        let index = self.record_index_for_id(id)?;
        let cols = self.vt.screen.grid.row_len();
        let normalized = |anchor: BufferAnchor| {
            if cols > 0 && anchor.column >= cols {
                anchor.line_id.saturating_add(1)
            } else {
                anchor.line_id
            }
        };
        let start = normalized(self.command_records[index].prompt_start);
        let target = if bottom {
            self.command_records
                .get(index + 1)
                .map(|record| normalized(record.prompt_start).saturating_sub(1))
                .or_else(|| self.command_records[index].end.map(normalized))
                .unwrap_or(start)
        } else {
            start
        };
        let anchor = BufferAnchor {
            line_id: target,
            column: 0,
        };
        self.buffer_anchor_to_absolute(anchor)?;
        Some(anchor)
    }

    pub fn scroll_to_command_edge(&mut self, id: &str, bottom: bool) -> bool {
        let Some(target) = self.command_edge_anchor(id, bottom) else {
            return false;
        };
        if !bottom {
            return self.scroll_to_line_id(target.line_id);
        }
        let desired_top = target
            .line_id
            .saturating_sub(self.vt.screen.grid.rows().saturating_sub(1) as u64);
        self.scroll_to_line_id(desired_top) || self.scroll_to_line_id(target.line_id)
    }

    /// Scroll the viewport so the row at `line_id` lands at the top of
    /// the visible area (or as close as possible). Returns true if the
    /// jump did anything.
    fn scroll_to_line_id(&mut self, line_id: u64) -> bool {
        if let Some(scrollback_idx) = self.line_id_to_scrollback_index(line_id) {
            // Target a scrollback row; scroll_offset = scrollback.len() - idx
            // puts that row at the top of the viewport.
            let new_offset = self.scrollback.len().saturating_sub(scrollback_idx);
            self.scroll_offset = new_offset.min(self.scrollback.len());
            true
        } else if line_id >= self.total_lines_scrolled {
            // Already in the live grid; just snap to the bottom.
            self.scroll_offset = 0;
            true
        } else {
            false
        }
    }

    /// Move the viewport to the prompt mark immediately before the
    /// currently-visible top row. Returns true on a successful jump.
    pub fn jump_to_prev_command(&mut self) -> bool {
        if self.vt.screen.use_alt_buffer {
            return false;
        }
        self.prune_evicted_marks();

        // The "current top" line id of the viewport.
        let top_line_id = self
            .total_lines_scrolled
            .saturating_sub(self.scroll_offset as u64);

        // Find the latest mark strictly before the current top.
        let target = self
            .command_marks
            .iter()
            .rev()
            .find(|m| m.line_id < top_line_id)
            .copied();

        match target {
            Some(mark) => self.scroll_to_line_id(mark.line_id),
            None => false,
        }
    }

    /// Move the viewport to the next prompt mark after the currently-visible
    /// top row. Returns true on a successful jump.
    pub fn jump_to_next_command(&mut self) -> bool {
        if self.vt.screen.use_alt_buffer {
            return false;
        }
        self.prune_evicted_marks();

        let top_line_id = self
            .total_lines_scrolled
            .saturating_sub(self.scroll_offset as u64);

        let target = self
            .command_marks
            .iter()
            .find(|m| m.line_id > top_line_id)
            .copied();

        match target {
            Some(mark) => self.scroll_to_line_id(mark.line_id),
            None => {
                // No further mark; if we were scrolled up, snap to live view.
                if self.scroll_offset != 0 {
                    self.scroll_offset = 0;
                    true
                } else {
                    false
                }
            }
        }
    }

    #[allow(dead_code)] // Public library API; the app supplies typed coordinates.
    pub fn get_mouse_report(&self, button: u8, col: usize, row: usize) -> Option<Vec<u8>> {
        self.vt.protocol.modes().get_mouse_report(button, col, row)
    }

    pub(crate) fn enable_pixel_mouse(&mut self) {
        self.vt.protocol.modes_mut().enable_pixel_mouse();
    }

    pub(crate) fn install_pty_window_pixels(&mut self, pixels: Option<super::PtyWindowPixels>) {
        // A change in physical size can leave the grid dimensions unchanged.
        // Retire positions measured before that resize, including after an ABA.
        if self.pty_window_pixels != pixels && self.vt.protocol.modes().contains(&1016) {
            self.retire_alternate_scroll();
        }
        self.pty_window_pixels = pixels;
    }

    #[allow(dead_code)] // Public library API; the app supplies typed coordinates.
    pub fn get_mouse_release_report(&self, button: u8, col: usize, row: usize) -> Option<Vec<u8>> {
        self.vt
            .protocol
            .modes()
            .get_mouse_release_report(button, col, row)
    }

    /// Inline agent transcripts are a native reading surface even if the
    /// agent enables mouse reporting for its own TUI.
    pub fn application_owns_pointer(&self) -> bool {
        self.is_mouse_enabled() && self.inline_cli_scope_floor().is_none()
    }

    pub fn is_mouse_enabled(&self) -> bool {
        self.vt.protocol.modes().is_mouse_enabled()
    }

    pub fn should_report_mouse_motion(&self, button_down: bool) -> bool {
        self.vt
            .protocol
            .modes()
            .should_report_mouse_motion(button_down)
    }

    pub fn is_alt_buffer_active(&self) -> bool {
        self.vt.screen.use_alt_buffer
    }

    pub fn codex_image_paste_flags(&self) -> Option<u16> {
        (self.codex_cli && self.is_alt_buffer_active()).then(|| self.keyboard_enhancement_flags())
    }

    pub fn is_bracketed_paste_enabled(&self) -> bool {
        self.vt.protocol.modes().contains(&2004)
    }

    pub fn is_application_cursor_keys(&self) -> bool {
        self.vt.protocol.modes().contains(&1)
    }

    pub fn is_application_keypad(&self) -> bool {
        self.vt.protocol.modes().contains(&66)
    }

    pub fn backarrow_mode(&self) -> bool {
        self.vt.protocol.modes().contains(&67)
    }

    pub fn alternate_scroll_generation(&self) -> Option<u64> {
        self.alternate_scroll_generation
    }
    pub(super) fn retire_alternate_scroll(&mut self) {
        self.alternate_scroll_generation = self
            .alternate_scroll_generation
            .and_then(|value| value.checked_add(1));
    }

    /// DECSET 1007: wheel on the alternate screen becomes cursor keys while
    /// mouse reporting is off. Defaults on, matching xterm `alternateScroll`.
    pub fn is_alternate_scroll(&self) -> bool {
        self.vt.protocol.modes().contains(&1007)
    }

    pub fn is_meta_sends_escape(&self) -> bool {
        self.vt.protocol.modes().contains(&1036)
    }

    /// 1-indexed (row, col) for CPR / DECXCPR. Origin mode counts from the
    /// top margin; a deferred wrap reports one past the last column so a
    /// client that wrote the last cell is not told it is still on it.
    #[allow(dead_code)] // Public library compatibility API; binary dispatch is engine-owned.
    pub fn reported_cursor_position(&self) -> (usize, usize) {
        jterm_engine::semantics::reported_cursor_position(&self.vt.screen)
    }

    pub fn is_paste_events_enabled(&self) -> bool {
        self.vt.protocol.modes().contains(&5522)
    }

    pub fn keyboard_enhancement_flags(&self) -> u16 {
        self.vt.protocol.keyboard_enhancement_flags()
    }

    /// Also detects screen or protocol transitions between two input batches
    /// that leave the same flags visible to the UI.
    pub fn keyboard_report_state(&self) -> (u16, u64) {
        (
            self.keyboard_enhancement_flags(),
            self.keyboard_generation_base
                .wrapping_add(self.vt.protocol.keyboard_report_generation()),
        )
    }

    pub fn xterm_modify_other_keys(&self) -> u16 {
        self.vt.protocol.xterm_modify_other_keys()
    }

    pub fn xterm_format_other_keys(&self) -> u16 {
        self.vt.protocol.xterm_format_other_keys()
    }

    /// True only when the app asked for every key press as an escape code, i.e.
    /// the Kitty "report all keys" flag (0b1000). Private mode 2031 is *not* a
    /// keyboard mode: it is the in-band light/dark theme-change notification
    /// (VTE/foot/contour), which Claude Code and neovim enable on startup.
    /// Reading it as a keyboard mode overrode the flags those apps did push.
    pub fn is_report_all_keys_enabled(&self) -> bool {
        (self.vt.protocol.keyboard_enhancement_flags() & 0b1000) != 0
    }

    /// Build the unsolicited MIME list sent only after a real user paste
    /// action. The returned password grants one short-lived read of one of the
    /// MIME types in this exact list.
    pub fn build_paste_event(&mut self, mime_types: &[String]) -> Vec<u8> {
        let enabled = self.is_paste_events_enabled();
        self.osc5522.issue_paste(
            enabled,
            mime_types,
            || {
                (
                    uuid::Uuid::new_v4().to_string(),
                    std::time::Instant::now() + OSC_5522_PASTE_GRANT_TTL,
                )
            },
            |value| base64::engine::general_purpose::STANDARD.encode(value.as_bytes()),
        )
    }

    pub fn take_clipboard_read_requests(&mut self) -> Vec<ClipboardReadRequest> {
        self.osc5522.take_requests()
    }

    /// Plan the complete identity document before any viewport slicing.
    ///
    /// Scrollback contributes cached geometry only: this path neither decodes
    /// compressed cell records nor scans their bytes. The live grid is already
    /// at display width, so its rows are appended as hard, full-width
    /// boundaries without inspecting their cells.
    #[allow(dead_code)] // Dormant P1 planner; viewport/collapse wiring lands later.
    pub(super) fn identity_projection_plan(&self, cols: usize) -> ProjectionPlan {
        let cols = cols.max(1);
        let source_base = usize::try_from(
            self.total_lines_scrolled
                .saturating_sub(self.scrollback.len() as u64),
        )
        .unwrap_or(usize::MAX.saturating_sub(self.scrollback.len()));
        let history_layouts = self
            .scrollback
            .iter()
            .enumerate()
            .map(|(absolute_row, line)| {
                #[cfg(test)]
                PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|visits| {
                    visits.set(visits.get().saturating_add(1));
                });
                RawRowLayout::new(
                    source_base.saturating_add(absolute_row),
                    line.raw_row_id(),
                    line.reference_content_len(),
                    line.reflow_wide_continuations()
                        .iter()
                        .copied()
                        .map(usize::from),
                    line.is_wrapped,
                )
            });
        let history_len = self.scrollback.len();
        let grid_layouts = (0..self.vt.screen.grid.rows()).map(|grid_row| {
            RawRowLayout::new(
                source_base
                    .saturating_add(history_len)
                    .saturating_add(grid_row),
                self.vt.screen.grid.row_id(grid_row),
                cols,
                std::iter::empty(),
                self.vt.screen.grid.row_wrapped[grid_row],
            )
        });

        ProjectionPlan::identity(history_layouts, grid_layouts, cols)
    }

    /// Resolve requested collapse ids to exact retained raw coordinates before
    /// building a full-document plan. Invalid, stale and overlapping ranges
    /// fail closed; two disjoint ranges on the same physical row remain valid.
    fn resolved_collapses(&self, policy: &ProjectionPolicy) -> Vec<ResolvedCollapse> {
        let source_base = usize::try_from(
            self.total_lines_scrolled
                .saturating_sub(self.scrollback.len() as u64),
        )
        .unwrap_or(usize::MAX.saturating_sub(self.scrollback.len()));
        let mut candidates = Vec::new();
        for zone_id in policy.collapsed_zone_ids() {
            let Some(range) = self.finished_output_range(zone_id) else {
                continue;
            };
            let Some(provenance) = self.finished_output_provenance.get(&zone_id) else {
                continue;
            };
            let preferred = BufferAnchor {
                line_id: provenance.start_line_id,
                column: range.start.col,
            };
            let Some((start_absolute, _)) =
                self.retained_raw_row_absolute(range.start.row, Some(preferred))
            else {
                continue;
            };
            let Some(end_absolute) = start_absolute.checked_add(provenance.rows.len() - 1) else {
                continue;
            };
            if self
                .retained_raw_row(end_absolute)
                .is_none_or(|(row, _)| row != range.end.row)
            {
                continue;
            }
            candidates.push(ResolvedCollapse {
                range,
                start_absolute: source_base.saturating_add(start_absolute),
                end_absolute: source_base.saturating_add(end_absolute),
            });
        }
        candidates.sort_unstable_by_key(|collapse| {
            (
                collapse.start_absolute,
                collapse.range.start.col,
                collapse.end_absolute,
                collapse.range.end.col,
                collapse.range.zone_id,
            )
        });

        // Reject an entire connected overlap component. Silently choosing one
        // owner would make a stale policy retarget neighbouring block output.
        let mut resolved = Vec::with_capacity(candidates.len());
        let mut index = 0usize;
        while index < candidates.len() {
            let component_start = index;
            let mut component_end = (
                candidates[index].end_absolute,
                candidates[index].range.end.col,
            );
            index += 1;
            while let Some(candidate) = candidates.get(index) {
                let start = (candidate.start_absolute, candidate.range.start.col);
                if start >= component_end {
                    break;
                }
                component_end =
                    component_end.max((candidate.end_absolute, candidate.range.end.col));
                index += 1;
            }
            if index == component_start + 1 {
                resolved.push(candidates[component_start]);
            }
        }
        resolved
    }

    fn block_spacing_prompts(&self) -> Vec<RawCellAnchor> {
        let mut prompts = Vec::new();
        let mut seen = HashSet::new();
        let mut shared = HashSet::new();
        for (index, record) in self.command_records.iter().enumerate() {
            let anchor = record.prompt_start;
            let Some((absolute, _)) = self.buffer_anchor_to_absolute(anchor) else {
                continue;
            };
            let Some(row_id) = self
                .raw_row_id_at_absolute(absolute)
                .filter(|id| id.is_tracked())
            else {
                continue;
            };
            if !seen.insert(row_id) {
                shared.insert(row_id);
            }
            // A nonzero column may be a true shared-row prompt OR an old-width
            // pending-wrap sentinel. The recording width is not retained, so
            // current width cannot distinguish them after resize. Only a
            // recorded column-zero boundary can safely gain whitespace.
            if index > 0 && anchor.column == 0 {
                prompts.push(RawCellAnchor { row_id, column: 0 });
            }
        }
        prompts.retain(|anchor| !shared.contains(&anchor.row_id));
        prompts
    }

    fn block_chrome_prompts(&self, policy: &ProjectionPolicy) -> BlockChromePrompts {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let mut shared = HashSet::new();
        for record in &self.command_records {
            let Some((absolute, _)) = self.buffer_anchor_to_absolute(record.prompt_start) else {
                continue;
            };
            let Some(row_id) = self
                .raw_row_id_at_absolute(absolute)
                .filter(|id| id.is_tracked())
            else {
                continue;
            };
            if !seen.insert(row_id) {
                shared.insert(row_id);
            }
            if record.prompt_start.column == 0 {
                candidates.push((RawCellAnchor { row_id, column: 0 }, record));
            }
        }
        candidates.retain(|(anchor, _)| !shared.contains(&anchor.row_id));
        let headers = candidates
            .iter()
            // Reserve the metadata lane as soon as output starts. Inserting
            // it only on completion moves every existing result line down a
            // row, which breaks the continuous canvas's writing origin.
            .filter(|(_, record)| {
                policy.block_headers() && (record.complete || record.state == CommandState::Running)
            })
            .map(|(anchor, record)| (*anchor, record.sequence))
            .collect();
        let status = candidates
            .last()
            .filter(|(_, record)| !record.complete && policy.companion_status_rows() > 0)
            .map(|(anchor, _)| (*anchor, policy.companion_status_rows()));
        BlockChromePrompts { headers, status }
    }

    /// Actual prompt extent, including cursor, styled blanks and completion tail.
    /// No text is copied or trimmed to measure this presentation budget.
    pub fn native_prompt_input_rows(&self) -> Option<usize> {
        if !self.chat_surface().composer_docked() {
            return None;
        }
        let prompt = self.command_records.back()?.prompt_start;
        let (start, _) = self.buffer_anchor_to_absolute(prompt)?;
        let mut policy = ProjectionPolicy::new();
        policy.set_chat_mode(true);
        let end = self
            .scrollback
            .len()
            .checked_add(self.block_chrome_tail_keep(&policy))?;
        end.checked_sub(start).map(|rows| rows.max(1))
    }

    fn block_chrome_tail_keep(&self, policy: &ProjectionPolicy) -> usize {
        if (!policy.chat_mode() && !policy.block_headers() && policy.companion_status_rows() == 0)
            || !self.kitty_graphics.get_placements().is_empty()
        {
            return self.vt.screen.grid.rows();
        }
        // A rendition-aware erase cell is not proof of empty presentation:
        // preserve styled, colored, linked and wide blank cells exactly.
        let blank = TerminalCell::default();
        let last_content_row = (0..self.vt.screen.grid.rows())
            .rfind(|row| {
                self.vt.screen.grid.row_wrapped[*row]
                    || self.vt.screen.grid[*row].iter().any(|cell| {
                        cell.character != blank.character
                            || cell.foreground != blank.foreground
                            || cell.background != blank.background
                            || cell.flags != blank.flags
                            || cell.hyperlink_id != blank.hyperlink_id
                    })
            })
            .map(|row| {
                // A wrapped blank row and its continuation are terminal
                // content, even after CUP moved the cursor above them.
                row.saturating_add(usize::from(self.vt.screen.grid.row_wrapped[row]))
                    .min(self.vt.screen.grid.rows().saturating_sub(1))
            })
            .unwrap_or(0);
        let content = self
            .total_lines_scrolled
            .saturating_add(last_content_row.max(self.vt.screen.cursor_row) as u64);
        let end = self
            .command_records
            .back()
            .filter(|record| !record.complete)
            .map_or(content.saturating_add(1), |record| {
                if policy.chat_mode() {
                    // The reference composer retains the actual native input rows.
                    // Retain all real cursor/content/completion rows; only
                    // proven blank tail differs from Block's six-row floor.
                    content
                        .saturating_add(1)
                        .max(record.prompt_start.line_id.saturating_add(1))
                } else {
                    crate::block_mode::live_block_end_exclusive(
                        record.prompt_start.line_id,
                        content,
                    )
                }
            });
        end.saturating_sub(self.total_lines_scrolled)
            .min(self.vt.screen.grid.rows() as u64) as usize
    }

    pub(super) fn projection_plan_cache_key(
        &self,
        cols: usize,
        policy: &ProjectionPolicy,
    ) -> ProjectionPlanCacheKey {
        ProjectionPlanCacheKey {
            total_lines_scrolled: self.total_lines_scrolled,
            row_identity_revision: self.row_identity_revision,
            finished_output_revision: self.finished_output_revision,
            scrollback_len: self.scrollback.len(),
            rows: self.vt.screen.grid.rows(),
            cols,
            row_wrapped: self.vt.screen.grid.row_wrapped.iter().copied().collect(),
            policy_revision: policy.revision(),
            policy_ids: policy.ids(),
            block_spacing: policy.block_spacing(),
            retain_identity_canvas: policy.retain_identity_canvas(),
            inline_scope_floor: policy.inline_scope_floor(),
            block_headers: policy.block_headers(),
            companion_status_rows: policy.companion_status_rows(),
            chrome_tail_keep: self.block_chrome_tail_keep(policy),
            chat_mode: policy.chat_mode(),
            chat_command_bubbles: policy.chat_command_bubbles(),
            chat_footer_rows: policy.chat_footer_rows(),
            chat_prompt_ready: policy.chat_mode() && self.chat_surface().composer_docked(),
            chat_content_revision: if policy.chat_mode() {
                self.chat_content_revision()
            } else {
                0
            },
            full_screen_scroll_revision: self.full_screen_scroll_revision,
        }
    }

    fn projection_source_base(&self) -> Option<usize> {
        usize::try_from(
            self.total_lines_scrolled
                .checked_sub(self.scrollback.len() as u64)?,
        )
        .ok()
    }

    pub(super) fn projection_source_to_absolute(&self, source: usize) -> Option<usize> {
        let absolute = source.checked_sub(self.projection_source_base()?)?;
        (absolute
            < self
                .scrollback
                .len()
                .saturating_add(self.vt.screen.grid.rows()))
        .then_some(absolute)
    }

    /// Return an exact cached full-document plan. A stale policy is resolved
    /// first and exits here without visiting historical layout metadata.
    fn cached_collapsed_projection_plan(
        &mut self,
        cols: usize,
        policy: &ProjectionPolicy,
    ) -> Result<Option<std::sync::Arc<ProjectionPlan>>, ProjectionUnavailable> {
        if let Err(reason) = self.plan_budget(cols, policy) {
            self.fail_projection(reason);
            return Err(reason);
        }
        let plan = self.cached_collapsed_projection_plan_unchecked(cols, policy);
        match self.projection_failure {
            Some(reason) => Err(reason),
            None => Ok(plan),
        }
    }

    fn cached_collapsed_projection_plan_unchecked(
        &mut self,
        cols: usize,
        policy: &ProjectionPolicy,
    ) -> Option<std::sync::Arc<ProjectionPlan>> {
        let key = self.projection_plan_cache_key(cols, policy);
        if let Some((cached_key, plan)) = &self.projection_plan_cache {
            if self.finished_output_revision != 0 && *cached_key == key {
                return (plan.has_transforms() || policy.retain_identity_canvas())
                    .then(|| std::sync::Arc::clone(plan));
            }
        }

        if let Some((cached_key, mut cached_plan)) = self.projection_plan_cache.take() {
            if let Some(plan) = std::sync::Arc::get_mut(&mut cached_plan) {
                if self.try_advance_collapsed_projection_plan(&cached_key, &key, plan) {
                    if !plan.has_transforms() && !policy.retain_identity_canvas() {
                        self.projection_plan_cache = Some((key, cached_plan));
                        return None;
                    }
                    let plan_revision = self.next_projection_plan_revision;
                    if plan_revision != 0 {
                        let incremental_appended_rows = usize::try_from(
                            key.total_lines_scrolled
                                .saturating_sub(cached_key.total_lines_scrolled),
                        )
                        .unwrap_or(usize::MAX);
                        plan.incremental_from = Some(cached_key);
                        plan.incremental_appended_rows = incremental_appended_rows;
                        plan.plan_revision = plan_revision;
                        self.next_projection_plan_revision =
                            plan_revision.checked_add(1).unwrap_or(0);
                        self.projection_plan_cache =
                            Some((key, std::sync::Arc::clone(&cached_plan)));
                        return Some(cached_plan);
                    }
                }
            }
        }

        let resolved = self.resolved_collapses(policy);
        if !policy.retain_identity_canvas()
            && !policy.chat_mode()
            && resolved.is_empty()
            && !policy.block_spacing()
            && !policy.block_headers()
            && policy.companion_status_rows() == 0
        {
            return None;
        }
        #[cfg(test)]
        PROJECTION_PLAN_BUILD_COUNT.with(|count| count.set(count.get().saturating_add(1)));
        let mut plan = self
            .identity_projection_plan(cols)
            .splice_collapses(&resolved, policy.revision());
        if let Some(floor) = policy.inline_scope_floor() {
            plan.retain_source_suffix(floor);
        }

        if policy.block_spacing() {
            let prompts = self.block_spacing_prompts();
            plan = plan.splice_block_spacing(&prompts);
        }
        if policy.block_headers() || policy.companion_status_rows() > 0 {
            let BlockChromePrompts { headers, status } = self.block_chrome_prompts(policy);
            plan = plan.splice_block_chrome(
                &headers,
                status,
                key.chrome_tail_keep,
                self.vt.screen.grid.rows(),
            );
        }
        if policy.chat_mode() {
            self.apply_chat_plan(
                &mut plan,
                key.chrome_tail_keep,
                policy.chat_command_bubbles(),
                policy.chat_footer_rows(),
            );
        }
        if !plan.has_transforms() && !policy.retain_identity_canvas() {
            self.projection_plan_cache = Some((key, std::sync::Arc::new(plan)));
            return None;
        }
        let plan_revision = self.next_projection_plan_revision;
        if plan_revision == 0 {
            return None;
        }
        plan.plan_revision = plan_revision;
        self.next_projection_plan_revision = plan_revision.checked_add(1).unwrap_or(0);
        let plan = std::sync::Arc::new(plan);
        self.projection_plan_cache = Some((key, std::sync::Arc::clone(&plan)));
        Some(plan)
    }

    fn try_advance_collapsed_projection_plan(
        &self,
        old_key: &ProjectionPlanCacheKey,
        new_key: &ProjectionPlanCacheKey,
        plan: &mut ProjectionPlan,
    ) -> bool {
        if old_key.inline_scope_floor.is_some() || new_key.inline_scope_floor.is_some() {
            return false;
        }
        let Some(appended) = new_key
            .total_lines_scrolled
            .checked_sub(old_key.total_lines_scrolled)
            .and_then(|rows| usize::try_from(rows).ok())
            .filter(|rows| *rows > 0)
        else {
            return false;
        };
        let Some(old_source_base) = old_key
            .total_lines_scrolled
            .checked_sub(old_key.scrollback_len as u64)
            .and_then(|base| usize::try_from(base).ok())
        else {
            return false;
        };
        // Once command capsules are entirely in the immutable history prefix,
        // streaming output can reuse the existing O(viewport + appended) plan
        // advance. A dock or a mutable command row still requires a cold plan.
        let chat_incremental = old_key.chat_mode
            && new_key.chat_mode
            && !old_key.chat_prompt_ready
            && !new_key.chat_prompt_ready
            && old_key.chat_content_revision == new_key.chat_content_revision
            && plan.chat_dock_start.is_none()
            && plan
                .chat_commands
                .iter()
                .all(|command| command.rows.end <= plan.rows.len().saturating_sub(old_key.rows));
        if old_key.retain_identity_canvas != new_key.retain_identity_canvas
            || old_key.chat_footer_rows != new_key.chat_footer_rows
            || old_key.chat_command_bubbles != new_key.chat_command_bubbles
            || old_key.chat_mode != new_key.chat_mode
            || new_key.chat_mode && !chat_incremental
            || old_key.block_headers != new_key.block_headers
            || old_key.companion_status_rows != new_key.companion_status_rows
            || old_key.chrome_tail_keep != old_key.rows
            || new_key.chrome_tail_keep != new_key.rows
            || old_key.finished_output_revision == 0
            || old_key.full_screen_scroll_revision == 0
            || new_key.full_screen_scroll_revision == 0
            || new_key
                .full_screen_scroll_revision
                .checked_sub(old_key.full_screen_scroll_revision)
                != Some(appended as u64)
            || new_key
                .row_identity_revision
                .checked_sub(old_key.row_identity_revision)
                != Some((appended as u64).saturating_mul(2))
            || old_key.finished_output_revision != new_key.finished_output_revision
            || old_key.policy_revision != new_key.policy_revision
            || old_key.policy_ids != new_key.policy_ids
            || old_key.block_spacing != new_key.block_spacing
            || old_key.cols != new_key.cols
            || old_key.rows != new_key.rows
            || plan.history_rows != old_key.scrollback_len
            || plan.raw_absolute_base != old_source_base
            || old_key.row_wrapped.iter().any(|wrapped| *wrapped)
            || new_key.row_wrapped.iter().any(|wrapped| *wrapped)
            || old_key.scrollback_len > 0
                && self
                    .scrollback
                    .get(new_key.scrollback_len.saturating_sub(appended + 1))
                    .is_some_and(|line| line.is_wrapped)
        {
            return false;
        }
        let Some(expected_history) = old_key.scrollback_len.checked_add(appended) else {
            return false;
        };
        // Incremental append precedes prefix eviction. Budget its transient
        // peak, not merely the eventual current-document size; otherwise use
        // the already-preflighted cold builder without mutating the old plan.
        let limits = self.projection_limits();
        let mut appended_upper = new_key.rows;
        for row in self
            .scrollback
            .iter()
            .rev()
            .take(appended.min(self.scrollback.len()))
        {
            let extra = row
                .reference_content_len()
                .div_ceil(new_key.cols.saturating_sub(1).max(1))
                .max(1);
            let Some(sum) = appended_upper.checked_add(extra) else {
                return false;
            };
            appended_upper = sum;
        }
        if plan
            .rows
            .len()
            .checked_add(appended_upper)
            .is_none_or(|n| n > limits.view_rows)
            || plan
                .raw_slice_count
                .checked_add(appended_upper)
                .and_then(|n| n.checked_add(appended.min(self.scrollback.len())))
                .is_none_or(|n| n > limits.raw_slices)
            || plan
                .raw_rows
                .len()
                .checked_add(appended.min(self.scrollback.len()))
                .and_then(|n| n.checked_add(new_key.rows))
                .is_none_or(|n| n > limits.source_rows)
        {
            return false;
        }
        let evicted = expected_history.saturating_sub(new_key.scrollback_len);
        if expected_history < new_key.scrollback_len || evicted > old_key.scrollback_len {
            return false;
        }
        let evicted_old_history = evicted.min(old_key.scrollback_len);
        if !plan.front_rows_are_independently_evictable(evicted_old_history) {
            return false;
        }
        let Some(old_grid_start) = plan.raw_rows.get(old_key.scrollback_len) else {
            return false;
        };
        if plan
            .resolved_collapses
            .iter()
            .any(|collapse| collapse.end_absolute >= old_grid_start.absolute_row)
        {
            return false;
        }
        if new_key.scrollback_len > 0 {
            let retained_new_history = appended.min(new_key.scrollback_len);
            if new_key.scrollback_len > retained_new_history {
                let Some(expected_front) = plan
                    .raw_rows
                    .get(evicted_old_history)
                    .map(|row| row.raw_row)
                else {
                    return false;
                };
                if self.scrollback.front().map(ScrollbackLine::raw_row_id) != Some(expected_front) {
                    return false;
                }
            }
        }

        let source_base = match self.projection_source_base() {
            Some(base) => base,
            None => return false,
        };
        let retained_new_history = appended.min(new_key.scrollback_len);
        let appended_start = new_key.scrollback_len.saturating_sub(retained_new_history);
        let appended_layouts = (appended_start..new_key.scrollback_len).map(|absolute| {
            let line = &self.scrollback[absolute];
            #[cfg(test)]
            PROJECTION_PLAN_HISTORY_LAYOUT_VISITS.with(|visits| {
                visits.set(visits.get().saturating_add(1));
            });
            RawRowLayout::new(
                source_base.saturating_add(absolute),
                line.raw_row_id(),
                line.reference_content_len(),
                line.reflow_wide_continuations()
                    .iter()
                    .copied()
                    .map(usize::from),
                line.is_wrapped,
            )
        });
        let grid_layouts = (0..self.vt.screen.grid.rows()).map(|row| {
            RawRowLayout::new(
                source_base
                    .saturating_add(self.scrollback.len())
                    .saturating_add(row),
                self.vt.screen.grid.row_id(row),
                self.vt.screen.grid.row_len(),
                std::iter::empty(),
                self.vt.screen.grid.row_wrapped[row],
            )
        });
        let previous_base = plan.display_row_base;
        let advanced =
            plan.advance_full_screen_scroll(evicted_old_history, appended_layouts, grid_layouts);
        if advanced && plan.chat_mode {
            let evicted = plan.display_row_base.saturating_sub(previous_base);
            plan.chat_commands.retain_mut(|command| {
                command.rows = command.rows.start.saturating_sub(evicted)
                    ..command.rows.end.saturating_sub(evicted);
                !command.rows.is_empty()
            });
        }
        advanced
    }

    fn bump_selection_revision(&mut self) {
        self.selection_revision = self.selection_revision.checked_add(1).unwrap_or(1);
    }

    /// Raw and transformed document coordinates are intentionally exclusive.
    /// A transformed selection is re-anchored through retained raw identities
    /// when a compatible plan replaces the one it was created against.
    fn enter_transformed_selection_space(&mut self, plan: &ProjectionPlan) {
        let raw_changed = self.selection.take().is_some();
        let previous = self.projected_selection.clone();
        if plan.plan_revision == 0 {
            self.projected_selection = None;
        } else if self
            .projected_selection
            .as_ref()
            .is_some_and(|selection| selection.plan_revision != plan.plan_revision)
        {
            self.reanchor_projected_selection(plan);
        }
        let projected_changed = self.projected_selection != previous;
        if raw_changed || projected_changed {
            self.bump_selection_revision();
        }
    }

    /// Carry a normal transformed selection across a safe plan rebuild.
    /// Width changes, column selections, hidden-set changes and lost/ambiguous
    /// endpoint identities all fail closed to the previous clear behavior.
    fn reanchor_projected_selection(&mut self, plan: &ProjectionPlan) {
        let Some(selection) = self.projected_selection.clone() else {
            return;
        };
        if selection.mode == SelectionMode::Block
            || selection.plan_cols != plan.cols
            || selection.hidden != plan.effective_collapsed
        {
            self.projected_selection = None;
            return;
        }
        let (Some(anchor), Some(active)) = (
            plan.selection_point_for_anchor(selection.anchor.anchor),
            plan.selection_point_for_anchor(selection.active.anchor),
        ) else {
            self.projected_selection = None;
            return;
        };
        self.projected_selection = Some(ProjectedSelection {
            plan_revision: plan.plan_revision,
            anchor: ProjectedSelectionEndpoint {
                point: anchor,
                ..selection.anchor
            },
            active: ProjectedSelectionEndpoint {
                point: active,
                ..selection.active
            },
            ..selection
        });
    }

    fn new_projected_selection(
        viewport: &ProjectedViewport,
        plan_revision: u64,
        anchor: ProjectedSelectionEndpoint,
        active: ProjectedSelectionEndpoint,
        mode: SelectionMode,
    ) -> ProjectedSelection {
        ProjectedSelection {
            plan_revision,
            plan_cols: viewport.columns(),
            hidden: viewport.effective_collapsed().clone(),
            anchor,
            active,
            mode,
        }
    }

    fn leave_transformed_selection_space(&mut self) {
        if self.projected_selection.take().is_some() {
            self.bump_selection_revision();
        }
    }

    fn materialize_projection_plan(
        &self,
        plan: &ProjectionPlan,
        document_start: usize,
        viewport_rows: usize,
    ) -> MaterializedProjection {
        let document_start = document_start.min(plan.document_rows());
        let visible_rows = plan
            .document_rows()
            .saturating_sub(document_start)
            .min(viewport_rows);
        let top_padding = viewport_rows.saturating_sub(visible_rows);
        let mut cells = Vec::with_capacity(viewport_rows);
        let mut row_wrapped = Vec::with_capacity(viewport_rows);
        let mut row_kinds = Vec::with_capacity(viewport_rows);
        let mut row_sources = Vec::with_capacity(viewport_rows);
        let mut origins = Vec::new();
        for _ in 0..top_padding {
            cells.push(vec![TerminalCell::default(); plan.cols]);
            row_wrapped.push(false);
            row_kinds.push(ProjectedRowKind::Padding);
            row_sources.push(None);
        }

        let mut history_cache: Option<(usize, Vec<TerminalCell>)> = None;
        for planned_row in plan.rows.iter().skip(document_start).take(visible_rows) {
            let display_row = cells.len();
            let mut line = vec![TerminalCell::default(); plan.cols];
            for slice in &planned_row.raw_slices {
                let Some(source_absolute) =
                    self.projection_source_to_absolute(slice.source.absolute_row)
                else {
                    continue;
                };
                let source = if source_absolute < self.scrollback.len() {
                    if history_cache.as_ref().map(|(row, _)| *row) != Some(source_absolute) {
                        #[cfg(test)]
                        PROJECTION_VIEW_HISTORY_DECOMPRESSES.with(|count| {
                            count.set(count.get().saturating_add(1));
                        });
                        history_cache = Some((
                            source_absolute,
                            self.scrollback[source_absolute].decompress(),
                        ));
                    }
                    history_cache.as_ref().expect("decoded source").1.as_slice()
                } else {
                    let Some(grid_row) = source_absolute
                        .checked_sub(self.scrollback.len())
                        .filter(|row| *row < self.vt.screen.grid.rows())
                    else {
                        continue;
                    };
                    &self.vt.screen.grid[grid_row]
                };
                let Some(source_end) = slice.source.col_start.checked_add(slice.len) else {
                    continue;
                };
                let Some(view_end) = slice.view_col_start.checked_add(slice.len) else {
                    continue;
                };
                if source_end > source.len() || view_end > line.len() {
                    continue;
                }
                line[slice.view_col_start..view_end]
                    .copy_from_slice(&source[slice.source.col_start..source_end]);
                if slice.narrow_wide_body {
                    line[slice.view_col_start].flags.set_wide(false);
                }
                if let Some(origin) = slice.origin {
                    origins.push(OriginSpan {
                        display_start: DisplayPoint::new(display_row, slice.view_col_start),
                        raw_start: RawCellAnchor {
                            row_id: origin.row,
                            column: origin.col_start,
                        },
                        len: slice.len,
                        source_line_id: Some(slice.source.absolute_row as u64),
                    });
                }
            }
            cells.push(line);
            row_wrapped.push(planned_row.wrapped);
            row_kinds.push(planned_row.kind);
            row_sources.push(planned_row.row_source.and_then(|source| {
                Some(super::projection::RawRowSource {
                    raw_row: source.raw_row,
                    raw_absolute_row: self
                        .projection_source_to_absolute(source.raw_absolute_row)?,
                })
            }));
        }

        MaterializedProjection {
            cells,
            row_wrapped,
            row_kinds,
            row_sources,
            origins,
            document_start,
            top_padding,
        }
    }

    fn projected_top_anchor(&self, viewport: &ProjectedViewport) -> Option<ProjectedTopAnchor> {
        viewport.stable_top_anchor().or_else(|| {
            let view_row = viewport.top_padding();
            let absolute = viewport
                .view_row_absolute(view_row)
                .unwrap_or_else(|| viewport.legacy_absolute_row(view_row));
            let (row, _) = self.retained_raw_row(absolute)?;
            row.is_tracked().then_some(ProjectedTopAnchor::RawRow(row))
        })
    }

    fn retained_absolute_for_raw(&self, row: RawRowId) -> Option<usize> {
        if !row.is_tracked() {
            return None;
        }
        self.scrollback
            .iter()
            .position(|line| line.raw_row_id() == row)
            .or_else(|| {
                self.vt
                    .screen
                    .grid
                    .row_ids()
                    .iter()
                    .position(|candidate| *candidate == row)
                    .map(|grid_row| self.scrollback.len().saturating_add(grid_row))
            })
    }

    fn restore_identity_scroll_from_projection(&mut self, state: &ProjectionViewState) {
        if state.follow_bottom {
            self.scroll_offset = 0;
            return;
        }
        let row = match state.top_anchor {
            Some(ProjectedTopAnchor::RawCell(anchor))
            | Some(ProjectedTopAnchor::Spacer { before: anchor })
            | Some(ProjectedTopAnchor::Decoration { before: anchor, .. }) => Some(anchor.row_id),
            Some(ProjectedTopAnchor::RawRow(row)) => Some(row),
            Some(ProjectedTopAnchor::Summary { hidden_range, .. }) => Some(hidden_range.start.row),
            None => None,
        };
        let Some(absolute) = row.and_then(|row| self.retained_absolute_for_raw(row)) else {
            self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
            return;
        };
        let desired_start = absolute.min(self.scrollback.len());
        self.scroll_offset = self.scrollback.len().saturating_sub(desired_start);
    }

    /// Materialize a primary-screen block document after applying the
    /// session-owned policy. Identity, bypass and ineffective policies return
    /// the exact P0 viewport allocation. Rebuilds preserve a stable top raw or
    /// synthetic anchor, while offset zero continues following the bottom.
    pub fn projected_viewport_with_state(
        &mut self,
        projection: HistoryProjection,
        block_mode: bool,
        policy: &ProjectionPolicy,
        view_state: &mut ProjectionViewState,
    ) -> ProjectedViewport {
        self.projected_viewport_with_rows(projection, block_mode, policy, view_state, None)
    }

    /// The native grid remains PTY-owned. A retained Prompt may present extra
    /// structural canvas rows for its shared composer without sending SIGWINCH
    /// or changing raw row identity. Identity/TUI bypasses keep native rows.
    pub fn projected_viewport_with_rows(
        &mut self,
        projection: HistoryProjection,
        block_mode: bool,
        policy: &ProjectionPolicy,
        view_state: &mut ProjectionViewState,
        presentation_rows: Option<usize>,
    ) -> ProjectedViewport {
        let frame = self.projected_viewport_with_rows_unstamped(
            projection,
            block_mode,
            policy,
            view_state,
            presentation_rows,
        );
        self.stamp_native_rich_viewport(frame)
    }

    fn stamp_native_rich_viewport(&mut self, frame: ProjectedViewport) -> ProjectedViewport {
        let Some(state) = self.native_rich.as_ref() else {
            return frame;
        };
        let source = (state.scope.get(), self.search_source_revision);
        if frame.native_rich_source() == Some(source) && frame.native_rich_ready() {
            return frame;
        }
        let Some(snapshot) = self.collect_native_rich_snapshot(&frame, source) else {
            return frame.native_rich_unavailable();
        };
        // Media repaints can reuse the same text viewport for many frames.
        // Cache only completed scalar scans. Revision zero denotes overflow.
        if snapshot.heads.is_empty() && source.1 != 0 && frame.is_available() {
            if let Some(cached) = &mut self.projected_viewport_cache {
                cached.remember_scalar_source(&frame, source);
            }
            if let Some((_, cached)) = &mut self.transformed_viewport_cache {
                cached.remember_scalar_source(&frame, source);
            }
        }
        frame.with_native_rich_snapshot(source, snapshot)
    }

    fn collect_native_rich_snapshot(
        &self,
        frame: &ProjectedViewport,
        source: (u64, u64),
    ) -> Option<super::projection::NativeRichSnapshot> {
        let mut pending = Vec::new();
        let mut bytes = 128usize;
        let mut secondary_rows = HashMap::new();
        for (span, cells) in frame.native_cluster_spans(source) {
            let row = span.display_start.row;
            let id = span.raw_start.row_id;
            // A live row already names its physical position. Verify it
            // before use, resolving secondary reflow origins by identity.
            // Do this once per span instead of searching history per row
            // and looking up a point and hash key for every column.
            let absolute = frame
                .view_row_absolute(row)
                .filter(|&absolute| {
                    id.is_tracked() && self.raw_row_id_at_absolute(absolute) == Some(id)
                })
                .or_else(|| {
                    *secondary_rows
                        .entry(id)
                        .or_insert_with(|| self.retained_absolute_for_raw(id))
                });
            let Some(absolute) = absolute else {
                // A continuation-only fragment never contributed a head.
                if cells.iter().all(|cell| cell.flags.wide_continuation()) {
                    continue;
                }
                return None;
            };
            for (offset, cell) in cells.iter().enumerate() {
                if cell.flags.wide_continuation() {
                    continue;
                }
                if let Some(text) =
                    self.native_cluster_at(absolute, span.raw_start.column.saturating_add(offset))
                {
                    bytes = bytes.saturating_add(640 + text.len());
                    if bytes > 512 * 1024 {
                        return None;
                    }
                    pending.push(((row, span.display_start.column + offset), text));
                }
            }
        }
        static PROCESS: std::sync::OnceLock<
            Arc<jterm_engine::retained_bytes::RetainedBytesBudget>,
        > = std::sync::OnceLock::new();
        let budget = PROCESS.get_or_init(|| {
            Arc::new(jterm_engine::retained_bytes::RetainedBytesBudget::new(
                32 * 1024 * 1024,
            ))
        });
        let lease = budget.reserve(bytes)?;
        let heads = pending
            .into_iter()
            .map(|(point, text)| (point, Arc::from(text)))
            .collect::<std::collections::BTreeMap<_, _>>();
        Some(super::projection::NativeRichSnapshot {
            heads,
            _lease: lease,
        })
    }

    fn projected_viewport_with_rows_unstamped(
        &mut self,
        projection: HistoryProjection,
        block_mode: bool,
        policy: &ProjectionPolicy,
        view_state: &mut ProjectionViewState,
        presentation_rows: Option<usize>,
    ) -> ProjectedViewport {
        view_state.active_transformed = false;
        self.observe_chat_native_takeover();
        let bypass = !block_mode
            || self.vt.screen.use_alt_buffer
            || policy.chat_mode() && self.chat_native_takeover()
            || policy.is_identity();
        let request_key = projection_budget::MaterializationFailureKey {
            source: self.projection_assessment_key(),
            policy: policy.clone(),
            intent: (
                view_state.offset_from_bottom,
                view_state.follow_bottom,
                view_state.canvas_margin,
                view_state.canvas_managed,
            ),
            presentation_rows,
            bypass,
        };
        if let Some((cached, reason)) = &self.projection_materialization_failure {
            if *cached == request_key {
                let reason = *reason;
                self.fail_projection(reason);
                return self.unavailable_viewport(projection);
            }
        }
        self.projection_materialization_failure = None;
        let allowed = if bypass {
            self.raw_budget()
        } else {
            self.plan_budget(self.vt.screen.grid.row_len().max(1), policy)
        };
        if let Err(reason) = allowed {
            self.fail_projection(reason);
            view_state.top_anchor = None;
            view_state.last_plan_key = None;
            view_state.last_viewport_rows = None;
            view_state.active_transformed = false;
            return self.unavailable_viewport(projection);
        }
        self.begin_projection_frame(if bypass { None } else { Some(policy) });
        self.resume_projection();
        if !block_mode
            || self.vt.screen.use_alt_buffer
            || policy.chat_mode() && self.chat_native_takeover()
        {
            self.leave_transformed_selection_space();
            return self.projected_viewport(projection, block_mode && !policy.chat_mode());
        }
        if policy.is_identity() {
            self.leave_transformed_selection_space();
            if view_state.last_plan_key.is_some() {
                self.restore_identity_scroll_from_projection(view_state);
                self.begin_projection_frame(None);
                self.resume_projection();
                view_state.last_plan_key = None;
            }
            return self.projected_viewport(projection, true);
        }

        if view_state.last_plan_key.is_none() && self.scroll_offset > 0 && self.raw_budget().is_ok()
        {
            let identity = self.projected_viewport(projection, true);
            view_state.top_anchor = self.projected_top_anchor(&identity);
            view_state.follow_bottom = false;
        }

        let cols = self.vt.screen.grid.row_len().max(1);
        let plan_key = self.projection_plan_cache_key(cols, policy);
        let Ok(Some(plan)) = self.cached_collapsed_projection_plan(cols, policy) else {
            if self.projection_failure.is_some() {
                view_state.top_anchor = None;
                view_state.last_plan_key = None;
                view_state.last_viewport_rows = None;
                view_state.active_transformed = false;
                return self.unavailable_viewport(projection);
            }
            self.leave_transformed_selection_space();
            if view_state.last_plan_key.is_some() {
                self.restore_identity_scroll_from_projection(view_state);
                self.begin_projection_frame(Some(policy));
                self.resume_projection();
                view_state.last_plan_key = None;
            }
            return self.projected_viewport(projection, true);
        };
        self.enter_transformed_selection_space(&plan);
        let visible_rows = presentation_rows
            .unwrap_or(self.vt.screen.grid.rows())
            .clamp(1, super::MAX_TERMINAL_ROWS);
        let view_rows_changed = view_state.last_viewport_rows != Some(visible_rows);
        let max_offset = plan.document_rows().saturating_sub(visible_rows);
        if view_state.last_plan_key.as_ref() != Some(&plan_key) || view_rows_changed {
            if view_state.follow_bottom {
                view_state.offset_from_bottom = 0;
            } else if !view_rows_changed
                && plan.incremental_from.as_ref() == view_state.last_plan_key.as_ref()
            {
                view_state.offset_from_bottom = view_state
                    .offset_from_bottom
                    .saturating_add(plan.incremental_appended_rows)
                    .min(max_offset);
            } else if let Some(target) = view_state
                .top_anchor
                .and_then(|anchor| plan.document_row_for_anchor(anchor))
            {
                view_state.offset_from_bottom = max_offset.saturating_sub(target.min(max_offset));
            } else {
                view_state.offset_from_bottom = view_state.offset_from_bottom.min(max_offset);
            }
        }
        let margin = view_state.canvas_margin && view_state.offset_from_bottom > 0;
        let viewport_rows = visible_rows + usize::from(margin);
        let document_start = max_offset.saturating_sub(view_state.offset_from_bottom);
        if let Err(reason) = self.materialization_budget(&plan, document_start, viewport_rows) {
            view_state.offset_from_bottom = request_key.intent.0;
            view_state.follow_bottom = request_key.intent.1;
            self.projection_materialization_failure = Some((request_key, reason));
            self.fail_projection(reason);
            view_state.top_anchor = None;
            view_state.last_plan_key = None;
            view_state.last_viewport_rows = None;
            view_state.active_transformed = false;
            return self.unavailable_viewport(projection);
        }
        let cursor_row_id = self.vt.screen.grid.row_id(
            self.vt
                .screen
                .cursor_row
                .min(self.vt.screen.grid.rows() - 1),
        );
        let viewport_key = TransformedViewportCacheKey {
            plan: plan_key.clone(),
            projection_revision: plan.plan_revision,
            grid_version: self.grid_version,
            document_start,
            viewport_rows,
            cursor_row: cursor_row_id,
            cursor_col: self.vt.screen.cursor_col,
        };
        let viewport = match &self.transformed_viewport_cache {
            Some((cached_key, viewport)) if *cached_key == viewport_key => viewport.clone(),
            _ => {
                let viewport = self
                    .materialize_chat_or_block_viewport(
                        &plan,
                        document_start,
                        viewport_rows,
                        cursor_row_id,
                        view_state.offset_from_bottom,
                    )
                    .with_canvas_margin(margin);
                let margins = self.projected_link_wrap_margins(&viewport, Some(&plan));
                let boundaries = self.projected_reference_boundaries(&viewport, &plan);
                viewport.with_reference_provenance(margins, boundaries, &self.resize_clips)
            }
        };
        let viewport = viewport.with_validity(std::sync::Arc::clone(&self.projection_frame_valid));
        if self
            .transformed_viewport_cache
            .as_ref()
            .is_none_or(|(key, _)| *key != viewport_key)
        {
            self.transformed_viewport_cache = Some((viewport_key, viewport.clone()));
        }
        view_state.offset_from_bottom = viewport.scroll_offset();
        // Pixel follow can temporarily stand above the tail while retaining
        // ownership of live output. The canvas caller preserves that intent.
        if !view_state.canvas_managed {
            view_state.follow_bottom = view_state.offset_from_bottom == 0;
        }
        view_state.top_anchor = (!view_state.follow_bottom)
            .then(|| self.projected_top_anchor(&viewport))
            .flatten();
        view_state.last_plan_key = Some(plan_key);
        view_state.last_viewport_rows = Some(visible_rows);
        view_state.active_transformed = true;
        viewport
    }

    /// Test oracle for the future viewport materializer. It intentionally
    /// reads only `RawSlice::source`: an untracked row has no stable origin,
    /// but its terminal bytes must still survive identity projection.
    #[cfg(test)]
    pub(super) fn materialize_identity_projection_plan(
        &self,
        plan: &ProjectionPlan,
    ) -> (Vec<Vec<TerminalCell>>, Vec<bool>) {
        let mut history_cache: HashMap<usize, Vec<TerminalCell>> = HashMap::new();
        let rows = plan
            .rows
            .iter()
            .map(|planned_row| {
                let mut cells = vec![TerminalCell::default(); plan.cols];
                for slice in &planned_row.raw_slices {
                    let source_absolute = self
                        .projection_source_to_absolute(slice.source.absolute_row)
                        .expect("planned source should remain retained");
                    let source = if source_absolute < self.scrollback.len() {
                        history_cache
                            .entry(source_absolute)
                            .or_insert_with(|| {
                                PROJECTION_PLAN_ORACLE_HISTORY_DECOMPRESSES.with(|count| {
                                    count.set(count.get().saturating_add(1));
                                });
                                self.scrollback[source_absolute].decompress()
                            })
                            .as_slice()
                    } else {
                        let grid_row = source_absolute - self.scrollback.len();
                        &self.vt.screen.grid[grid_row]
                    };
                    let source_end = slice
                        .source
                        .col_start
                        .checked_add(slice.len)
                        .expect("planned source slice overflow");
                    let view_end = slice
                        .view_col_start
                        .checked_add(slice.len)
                        .expect("planned view slice overflow");
                    cells[slice.view_col_start..view_end]
                        .copy_from_slice(&source[slice.source.col_start..source_end]);
                    if slice.narrow_wide_body {
                        cells[slice.view_col_start].flags.set_wide(false);
                    }
                }
                cells
            })
            .collect();
        let wrapped = plan.rows.iter().map(|row| row.wrapped).collect();
        (rows, wrapped)
    }

    /// Return the next joined logical-line boundary and the number of visual
    /// rows that logical line occupies at `new_cols`.
    ///
    /// `ScrollbackLine` caches the number of cells retained by the historical
    /// trailing-blank rule, so this counting pass performs no decompression.
    fn reflow_span(
        lines: &VecDeque<ScrollbackLine>,
        start: usize,
        end: usize,
        new_cols: usize,
    ) -> (usize, usize) {
        debug_assert!(start < end);
        debug_assert!(new_cols > 0);

        let mut next = start;
        let mut logical_cells = 0usize;
        loop {
            let line = &lines[next];
            logical_cells = logical_cells.saturating_add(line.reference_content_len());
            next += 1;
            if !line.is_wrapped || next >= end {
                break;
            }
        }

        let visual_rows = if logical_cells == 0 {
            1
        } else {
            logical_cells.div_ceil(new_cols)
        };
        (next, visual_rows)
    }

    /// Lazily materialize only the historical rows that can enter the current
    /// viewport.  The old path cloned every compressed line in the scrollback
    /// tail, decoded all of them, recompressed all reflowed rows, and finally
    /// decoded the visible handful again.
    ///
    /// This implementation first counts visual rows from cached per-line
    /// lengths, then decodes only logical lines intersecting the requested
    /// range.  Recompressing the selected rows keeps byte-for-byte historical
    /// cell semantics (including the existing style normalization) while
    /// bounding that work to `viewport_rows`.
    fn reflowed_viewport_rows(
        lines: &VecDeque<ScrollbackLine>,
        start: usize,
        end: usize,
        new_cols: usize,
        scroll_offset: usize,
        viewport_rows: usize,
        blank_cell: &TerminalCell,
    ) -> Vec<Vec<TerminalCell>> {
        if start >= end || viewport_rows == 0 {
            return Vec::new();
        }

        let mut total_visual_rows = 0usize;
        let mut source = start;
        while source < end {
            let (next, visual_rows) = Self::reflow_span(lines, source, end, new_cols);
            total_visual_rows = total_visual_rows.saturating_add(visual_rows);
            source = next;
        }

        // This is the same range selected by the former `skip` /
        // `visible_start` calculation: begin `scroll_offset` visual rows from
        // the tail, then retain at most one terminal viewport.
        let target_start = total_visual_rows.saturating_sub(scroll_offset);
        let target_end = target_start
            .saturating_add(viewport_rows)
            .min(total_visual_rows);
        let mut result = Vec::with_capacity(target_end.saturating_sub(target_start));

        source = start;
        let mut visual_start = 0usize;
        while source < end && visual_start < target_end {
            let (next, visual_rows) = Self::reflow_span(lines, source, end, new_cols);
            let visual_end = visual_start.saturating_add(visual_rows);

            if visual_end > target_start {
                let mut logical_line = Vec::new();
                for line in lines.range(source..next) {
                    let decompressed = line.decompress();
                    let extent = line.reference_content_len().min(decompressed.len());
                    logical_line.extend_from_slice(&decompressed[..extent]);
                }

                let first_chunk = target_start.saturating_sub(visual_start);
                let last_chunk = target_end.saturating_sub(visual_start).min(visual_rows);
                for chunk_index in first_chunk..last_chunk {
                    let mut row = if logical_line.is_empty() {
                        vec![*blank_cell; new_cols]
                    } else {
                        let cell_start = chunk_index.saturating_mul(new_cols);
                        let cell_end = cell_start.saturating_add(new_cols).min(logical_line.len());
                        logical_line[cell_start..cell_end].to_vec()
                    };
                    row.resize(new_cols, *blank_cell);

                    // Preserve the exact cell normalization of reflow_lines()
                    // without recompressing the entire historical tail.
                    let normalized =
                        ScrollbackLine::compress(&row, chunk_index + 1 < visual_rows).decompress();
                    result.push(normalized);
                }
            }

            visual_start = visual_end;
            source = next;
        }

        result
    }

    pub fn get_visible_cells(&mut self) -> std::sync::Arc<Vec<Vec<TerminalCell>>> {
        if self.projection_unavailable().is_some() {
            return std::sync::Arc::new(Vec::new());
        }
        if let Err(reason) = self.raw_budget() {
            self.fail_projection(reason);
            return std::sync::Arc::new(Vec::new());
        }
        // The alternate screen owns one native viewport. A stale host rail
        // offset must never make primary-shell history visible inside it.
        if self.vt.screen.use_alt_buffer {
            self.scroll_offset = 0;
        }
        if let Some((cached_version, cached_offset, ref cells)) = self.visible_cells_cache {
            if cached_version == self.grid_version && cached_offset == self.scroll_offset {
                return std::sync::Arc::clone(cells);
            }
        }

        // Cache miss - rebuild
        let rows = self.vt.screen.grid.rows();
        let cols = if rows > 0 {
            self.vt.screen.grid.row_len()
        } else {
            80
        };

        // Try to recycle the previous allocation. The renderer drops its returned
        // Arc each frame, so by the next miss we are usually the sole owner and can
        // refill the existing nested Vecs in place instead of reallocating per row.
        let prev = self.visible_cells_cache.take();
        let prev_version = prev.as_ref().map(|(v, _, _)| *v);
        let prev_offset = prev.as_ref().map(|(_, o, _)| *o);
        let mut recycled = prev.map(|(_, _, a)| a);

        if self.scroll_offset == 0 {
            // Fast path: copy current grid, reusing inner Vec capacity when possible.
            if let Some(mut arc) = recycled.take() {
                if let Some(buf) = std::sync::Arc::get_mut(&mut arc) {
                    #[cfg(test)]
                    VISIBLE_CELLS_RECYCLE_COUNT.with(|count| {
                        count.set(count.get().saturating_add(1));
                    });
                    // Incremental path: if the recycled buffer already holds a same-sized
                    // snapshot taken at scroll_offset==0, only re-copy rows whose
                    // row_versions changed since that snapshot. Untouched rows already
                    // hold valid data, turning an O(rows*cols) copy into O(dirty cells).
                    let can_incremental = prev_offset == Some(0)
                        && buf.len() == rows
                        && buf.iter().all(|r| r.len() == cols);
                    if can_incremental {
                        let base = prev_version.unwrap_or(0);
                        for (r, (dst, chunk)) in
                            buf.iter_mut().zip(self.vt.screen.grid.iter()).enumerate()
                        {
                            if self.row_versions[r] > base {
                                dst.clear();
                                dst.extend_from_slice(chunk);
                            }
                        }
                    } else {
                        buf.resize_with(rows, Vec::new);
                        for (dst, chunk) in buf.iter_mut().zip(self.vt.screen.grid.iter()) {
                            dst.clear();
                            dst.extend_from_slice(chunk);
                        }
                    }
                    self.visible_cells_cache = Some((
                        self.grid_version,
                        self.scroll_offset,
                        std::sync::Arc::clone(&arc),
                    ));
                    return arc;
                }
                // 仍被他处共享,无法原地复用;放回供下方 fallback 分支重建。
                recycled = Some(arc);
            }
        }

        let cells = if self.scroll_offset == 0 {
            // Fast path (shared allocation): fresh copy of current grid.
            self.vt.screen.grid.to_vec()
        } else {
            // Historical path: count from cached compressed-line metadata and
            // materialize only rows that can enter this viewport.
            let blank_cell = self.create_blank_cell();

            let mut start_idx = self
                .scrollback
                .len()
                .saturating_sub(self.scroll_offset + rows);
            while start_idx > 0 && self.scrollback[start_idx - 1].is_wrapped {
                start_idx -= 1;
            }
            let end_idx = self.scrollback.len();
            let mut result = Self::reflowed_viewport_rows(
                &self.scrollback,
                start_idx,
                end_idx,
                cols,
                self.scroll_offset,
                rows,
                &blank_cell,
            );

            for row in self.vt.screen.grid.iter() {
                if result.len() < rows {
                    result.push(self.normalize_line_width(row.to_vec(), cols));
                } else {
                    break;
                }
            }

            while result.len() < rows {
                result.push(self.blank_line(cols));
            }

            result
        };

        // Reuse the recycled Arc's outer allocation if we still solely own it.
        let arc = match recycled.take() {
            Some(mut arc) => match std::sync::Arc::get_mut(&mut arc) {
                Some(buf) => {
                    *buf = cells;
                    arc
                }
                None => std::sync::Arc::new(cells),
            },
            None => std::sync::Arc::new(cells),
        };
        self.visible_cells_cache = Some((
            self.grid_version,
            self.scroll_offset,
            std::sync::Arc::clone(&arc),
        ));
        arc
    }

    fn append_projected_origin_span(
        origins: &mut Vec<super::projection::OriginSpan>,
        display_start: DisplayPoint,
        raw_start: RawCellAnchor,
        len: usize,
    ) {
        if len == 0 || !raw_start.row_id.is_tracked() {
            return;
        }

        // Preserve one affine run whenever both coordinate spaces continue
        // contiguously. This keeps lookup metadata proportional to raw rows,
        // not viewport cells, in the common identity case.
        if let Some(previous) = origins.last_mut() {
            let display_contiguous = previous.display_start.row == display_start.row
                && previous.display_start.column.saturating_add(previous.len)
                    == display_start.column;
            let raw_contiguous = previous.raw_start.row_id == raw_start.row_id
                && previous.raw_start.column.saturating_add(previous.len) == raw_start.column;
            if display_contiguous && raw_contiguous {
                previous.len = previous.len.saturating_add(len);
                return;
            }
        }

        origins.push(super::projection::OriginSpan {
            display_start,
            raw_start,
            len,
            source_line_id: None,
        });
    }

    /// Build stable raw-cell provenance for the exact rows materialized by
    /// `get_visible_cells`. This mirrors the existing lazy reflow window but
    /// never changes it: retained content gets an affine origin span and the
    /// blank cells introduced only to pad a projected row remain unmapped.
    ///
    /// Returns cell origins AND per-display-row provenance. `row_sources` is
    /// reflow-aware: it names the raw row that OWNS each display row, which is
    /// what `ProjectedViewport::view_row_absolute` — and therefore block
    /// chrome — needs. The legacy
    /// `scrollback.len() - scroll_offset + display_row` arithmetic is only
    /// correct while every retained line is full width and unwrapped, so
    /// deriving it here is what lets command cards survive scrolling back over
    /// ordinary soft-wrapped output.
    fn identity_projection_geometry(
        &self,
        row_wrapped: &mut [bool],
        cols: usize,
    ) -> IdentityProjectionGeometry {
        let viewport_rows = row_wrapped.len();
        if viewport_rows == 0 || cols == 0 {
            return (Vec::new(), vec![None; viewport_rows], Vec::new());
        }

        let mut origins = Vec::with_capacity(viewport_rows);
        let mut reference_boundaries = Vec::new();
        let mut row_sources: Vec<Option<super::projection::RawRowSource>> =
            vec![None; viewport_rows];
        let grid_source = |grid_row: usize| super::projection::RawRowSource {
            raw_row: self.vt.screen.grid.row_id(grid_row),
            raw_absolute_row: self.scrollback.len().saturating_add(grid_row),
        };
        if self.scroll_offset == 0 {
            for (row, slot) in row_sources
                .iter_mut()
                .enumerate()
                .take(viewport_rows.min(self.vt.screen.grid.rows()))
            {
                Self::append_projected_origin_span(
                    &mut origins,
                    DisplayPoint::new(row, 0),
                    RawCellAnchor {
                        row_id: self.vt.screen.grid.row_id(row),
                        column: 0,
                    },
                    cols.min(self.vt.screen.grid[row].len()),
                );
                *slot = Some(grid_source(row));
            }
            return (origins, row_sources, reference_boundaries);
        }

        let start_idx = self
            .scrollback
            .len()
            .saturating_sub(self.scroll_offset.saturating_add(viewport_rows));
        let mut start_idx = start_idx;
        while start_idx > 0 && self.scrollback[start_idx - 1].is_wrapped {
            start_idx -= 1;
        }
        let end_idx = self.scrollback.len();

        let mut total_visual_rows = 0usize;
        let mut source = start_idx;
        while source < end_idx {
            let (next, visual_rows) = Self::reflow_span(&self.scrollback, source, end_idx, cols);
            total_visual_rows = total_visual_rows.saturating_add(visual_rows);
            source = next;
        }
        let target_start = total_visual_rows.saturating_sub(self.scroll_offset);
        let target_end = target_start
            .saturating_add(viewport_rows)
            .min(total_visual_rows);
        source = start_idx;
        let mut visual_start = 0usize;
        let mut display_row = 0usize;
        while source < end_idx && visual_start < target_end {
            let (next, visual_rows) = Self::reflow_span(&self.scrollback, source, end_idx, cols);
            let visual_end = visual_start.saturating_add(visual_rows);
            if visual_end > target_start {
                let first_chunk = target_start.saturating_sub(visual_start);
                let last_chunk = target_end.saturating_sub(visual_start).min(visual_rows);

                for chunk_index in first_chunk..last_chunk {
                    let chunk_start = chunk_index.saturating_mul(cols);
                    let chunk_end = chunk_start.saturating_add(cols);
                    // Match reflowed_viewport_rows, including a continuation
                    // below the viewport. Never offer the first chunk of an
                    // intact history row as a separate, shorter reference.
                    row_wrapped[display_row] = chunk_index + 1 < visual_rows;
                    let mut logical_start = 0usize;
                    // The raw row that owns this display row. An entirely
                    // empty logical line produces no origin span at all
                    // (`reflow_span` still gives it one visual row), so
                    // provenance cannot be derived from `origins` alone — that
                    // row still belongs to its command card. Default to the
                    // span's FIRST row and upgrade to the first row whose
                    // content actually reaches this chunk.
                    let mut owner = source;
                    let mut owner_found = false;
                    for (raw_index, raw_row) in
                        self.scrollback.iter().enumerate().take(next).skip(source)
                    {
                        let raw_len = raw_row.reference_content_len();
                        let raw_end = logical_start.saturating_add(raw_len);
                        if !owner_found && raw_end > chunk_start {
                            owner = raw_index;
                            owner_found = true;
                        }
                        let intersection_start = chunk_start.max(logical_start);
                        let intersection_end = chunk_end.min(raw_end);
                        if intersection_start < intersection_end {
                            if raw_index > source
                                && intersection_start == logical_start
                                && self.retained_reference_boundary_before(raw_index)
                            {
                                reference_boundaries
                                    .push((display_row, intersection_start - chunk_start));
                            }
                            Self::append_projected_origin_span(
                                &mut origins,
                                DisplayPoint::new(display_row, intersection_start - chunk_start),
                                RawCellAnchor {
                                    row_id: raw_row.raw_row_id(),
                                    column: intersection_start - logical_start,
                                },
                                intersection_end - intersection_start,
                            );
                        }
                        logical_start = raw_end;
                    }
                    if !row_wrapped[display_row] && self.scrollback[next - 1].is_wrapped {
                        // History is materialized independently of the live
                        // grid. Its trailing padding cannot join a live row.
                        reference_boundaries.push((display_row, logical_start - chunk_start));
                    }
                    if let Some(slot) = row_sources.get_mut(display_row) {
                        *slot = Some(super::projection::RawRowSource {
                            raw_row: self.scrollback[owner].raw_row_id(),
                            raw_absolute_row: owner,
                        });
                    }
                    display_row = display_row.saturating_add(1);
                }
            }
            visual_start = visual_end;
            source = next;
        }

        // The legacy materializer fills any remaining viewport rows from the
        // live grid and finally with structural blank rows. Only the former
        // have a stable primary-buffer origin.
        for grid_row in 0..self.vt.screen.grid.rows() {
            if display_row >= viewport_rows {
                break;
            }
            row_wrapped[display_row] = self.vt.screen.grid.row_wrapped[grid_row];
            Self::append_projected_origin_span(
                &mut origins,
                DisplayPoint::new(display_row, 0),
                RawCellAnchor {
                    row_id: self.vt.screen.grid.row_id(grid_row),
                    column: 0,
                },
                cols.min(self.vt.screen.grid[grid_row].len()),
            );
            if let Some(slot) = row_sources.get_mut(display_row) {
                *slot = Some(grid_source(grid_row));
            }
            display_row = display_row.saturating_add(1);
        }

        (origins, row_sources, reference_boundaries)
    }

    fn retained_reference_boundary_before(&self, absolute: usize) -> bool {
        let Some(previous) = absolute.checked_sub(1) else {
            return false;
        };
        if let Some(line) = self.scrollback.get(previous) {
            return line.has_uncertain_reference_boundary();
        }
        self.vt
            .screen
            .grid
            .wrap_margin(previous - self.scrollback.len())
            == jterm_engine::WrapMargin::Resized
    }

    fn projected_reference_boundaries(
        &self,
        viewport: &ProjectedViewport,
        plan: &ProjectionPlan,
    ) -> Vec<(usize, usize)> {
        let mut boundaries = Vec::new();
        for row in 0..viewport.rows() {
            let Some(planned) = viewport
                .view_document_row(row)
                .and_then(|row| plan.row(row))
            else {
                continue;
            };
            for slice in &planned.raw_slices {
                let Some(origin) = slice.origin.filter(|origin| origin.col_start == 0) else {
                    continue;
                };
                let display = DisplayPoint::new(row, slice.view_col_start);
                if self
                    .projection_source_to_absolute(slice.source.absolute_row)
                    .is_some_and(|absolute| self.retained_reference_boundary_before(absolute))
                    && viewport.raw_anchor_at(display)
                        == Some(RawCellAnchor {
                            row_id: origin.row,
                            column: 0,
                        })
                {
                    boundaries.push((row, slice.view_col_start));
                }
            }
        }
        boundaries
    }

    /// A projection may pad rows, reflow history or separate a dock from its
    /// source. Certify a link seam only when the next displayed glyph still
    /// starts the next raw row and the displayed edge maps to its predecessor.
    fn projected_link_wrap_margins(
        &self,
        viewport: &ProjectedViewport,
        plan: Option<&ProjectionPlan>,
    ) -> Vec<jterm_engine::WrapMargin> {
        use jterm_engine::WrapMargin;

        let mut margins = vec![WrapMargin::Unknown; viewport.rows()];
        for (row, pair) in viewport.cells().windows(2).enumerate() {
            let Some(edge) = pair[0].len().checked_sub(1) else {
                continue;
            };
            if viewport.row_kind(row) != Some(ProjectedRowKind::Raw)
                || viewport.row_kind(row + 1) != Some(ProjectedRowKind::Raw)
            {
                continue;
            }

            let raw_wrapped = viewport.row_wrapped().get(row) == Some(&true);
            let next = viewport.row_source_at(row + 1);
            let previous = next.and_then(|next| next.raw_absolute_row.checked_sub(1));
            let next_origin_is_raw = next.is_some_and(|next| {
                viewport.raw_anchor_at(DisplayPoint::new(row + 1, 0))
                    == Some(RawCellAnchor {
                        row_id: next.raw_row,
                        column: 0,
                    })
            });
            if let Some(previous) = previous {
                if raw_wrapped && next_origin_is_raw && previous >= self.scrollback.len() {
                    let grid_row = previous - self.scrollback.len();
                    if self.vt.screen.grid.wrap_margin(grid_row) == WrapMargin::Resized
                        && viewport.raw_anchor_at(DisplayPoint::new(row, edge))
                            == Some(RawCellAnchor {
                                row_id: self.vt.screen.grid.row_id(grid_row),
                                column: edge,
                            })
                    {
                        margins[row] = WrapMargin::Resized;
                        continue;
                    }
                }
            }
            if pair[0][edge].character != ' '
                || pair[0][edge].flags.wide_continuation()
                || !pair[1].first().is_some_and(|cell| cell.flags.wide())
            {
                continue;
            }
            // A wide glyph may wrap at a different cell after the view is
            // resized. Trust the projected seam only between consecutive
            // planned rows, and omit only padding recorded by the planner.
            if let Some(planned) = plan.filter(|_| raw_wrapped).and_then(|plan| {
                let document = viewport.view_document_row(row)?;
                let next = viewport.view_document_row(row + 1)?;
                (document.checked_add(1) == Some(next))
                    .then(|| plan.row(document))
                    .flatten()
            }) {
                let edge_anchor = viewport.raw_anchor_at(DisplayPoint::new(row, edge));
                let next_anchor = viewport.raw_anchor_at(DisplayPoint::new(row + 1, 0));
                if next_anchor.is_some() {
                    if planned.wide_wrap_padding && edge_anchor.is_none() {
                        margins[row] = WrapMargin::SyntheticGap;
                        continue;
                    }
                    if pair[0][edge].is_written_space() && edge_anchor.is_some() {
                        margins[row] = WrapMargin::WrittenSpace;
                        continue;
                    }
                }
            }

            if !next_origin_is_raw {
                continue;
            }
            let Some(absolute) = previous else {
                continue;
            };
            let Some((row_id, columns)) = self.retained_raw_row(absolute) else {
                continue;
            };
            let Some(column) = columns.checked_sub(1) else {
                continue;
            };
            let at_display_edge = |display_column, raw_column| {
                viewport.raw_anchor_at(DisplayPoint::new(row, display_column))
                    == Some(RawCellAnchor {
                        row_id,
                        column: raw_column,
                    })
            };
            let backed = at_display_edge(edge, column);
            let margin = if let Some(line) = self.scrollback.get(absolute) {
                // The legacy scrolled view does not expose historical wraps.
                // A retained source may supply one only at an exact raw edge.
                if !line.is_wrapped || (viewport.is_transformed() && !raw_wrapped) {
                    continue;
                }
                if line.synthetic_margin_gap() == Some(column) {
                    // Reflow can already have dropped the raw gap and then
                    // left an unmapped cell when placing the next wide glyph.
                    let projected_gap = edge > 0
                        && column > 0
                        && viewport
                            .raw_anchor_at(DisplayPoint::new(row, edge))
                            .is_none()
                        && at_display_edge(edge - 1, column - 1);
                    if backed || projected_gap {
                        WrapMargin::SyntheticGap
                    } else {
                        WrapMargin::Unknown
                    }
                } else if backed && pair[0][edge].is_written_space() {
                    WrapMargin::WrittenSpace
                } else {
                    WrapMargin::Unknown
                }
            } else if raw_wrapped && backed {
                self.vt
                    .screen
                    .grid
                    .wrap_margin(absolute - self.scrollback.len())
            } else {
                WrapMargin::Unknown
            };
            margins[row] = margin;
        }
        margins
    }

    /// Materialize the current viewport through the versioned history
    /// projection boundary. P0 is deliberately identity-only: it shares the
    /// exact visible-cell allocation and wraps it with stable provenance and
    /// pass-through geometry used by all viewport consumers.
    pub fn projected_viewport(
        &mut self,
        projection: HistoryProjection,
        block_mode: bool,
    ) -> ProjectedViewport {
        let frame = self.projected_viewport_unstamped(projection, block_mode);
        self.stamp_native_rich_viewport(frame)
    }
    fn projected_viewport_unstamped(
        &mut self,
        projection: HistoryProjection,
        block_mode: bool,
    ) -> ProjectedViewport {
        if self.projection_failure.is_some() {
            return self.unavailable_viewport(projection);
        }
        if let Err(reason) = self.raw_budget() {
            self.fail_projection(reason);
            return self.unavailable_viewport(projection);
        }
        self.leave_transformed_selection_space();
        if self.vt.screen.use_alt_buffer {
            self.scroll_offset = 0;
        }
        let rows = self.vt.screen.grid.rows();
        let columns = self.vt.screen.grid.row_len();
        let mode = if !block_mode || self.vt.screen.use_alt_buffer {
            super::projection::ProjectionMode::Bypass
        } else {
            super::projection::ProjectionMode::Identity
        };
        let key = ProjectionCacheKey::new(
            self.grid_version,
            projection.revision(),
            self.total_lines_scrolled,
            self.row_identity_revision,
            self.scrollback.len(),
            self.scroll_offset,
            rows,
            columns,
            self.vt.screen.use_alt_buffer,
            mode,
        );
        if let Some(cached) = self.projected_viewport_cache.as_ref().filter(|cached| {
            cached.key() == key
                && cached.cursor()
                    == DisplayPoint::new(self.vt.screen.cursor_row, self.vt.screen.cursor_col)
        }) {
            return cached.clone();
        }

        // A stale identity/bypass viewport owns one extra clone of the same
        // cells Arc as `visible_cells_cache`. Release that internal clone
        // before asking the legacy cache to rebuild, otherwise Arc::get_mut
        // can never recycle the allocation even after the renderer dropped
        // its previous-frame viewport. A caller-held viewport remains an
        // external owner and correctly keeps the rebuild copy-on-write.
        self.projected_viewport_cache = None;

        // Identity fast path: do not clone cells. `get_visible_cells` already
        // owns the legacy incremental/live and lazy historical caches.
        let cells = self.get_visible_cells();
        let mut row_wrapped = self.get_visible_row_wrapped();
        let (origins, row_sources, boundaries) =
            self.identity_projection_geometry(&mut row_wrapped, columns);
        let viewport = ProjectedViewport::new(
            key,
            cells,
            row_wrapped,
            origins,
            row_sources,
            DisplayPoint::new(self.vt.screen.cursor_row, self.vt.screen.cursor_col),
        );
        let margins = self.projected_link_wrap_margins(&viewport, None);
        let viewport = viewport
            .with_reference_provenance(margins, boundaries, &self.resize_clips)
            .with_validity(std::sync::Arc::clone(&self.projection_frame_valid));
        self.projected_viewport_cache = Some(viewport.clone());
        viewport
    }

    pub fn get_cursor_pos(&self) -> (usize, usize) {
        (self.vt.screen.cursor_row, self.vt.screen.cursor_col)
    }

    /// How much of the shell's work this terminal can actually see.
    fn shell_phase(&self) -> click_cursor::ShellPhase {
        match self.command_records.back() {
            Some(record) if record.complete => click_cursor::ShellPhase::Unknown,
            Some(record) => match record.state {
                CommandState::Running => click_cursor::ShellPhase::Running,
                CommandState::Editing => click_cursor::ShellPhase::Editing,
                _ => click_cursor::ShellPhase::Unknown,
            },
            // A shell without OSC 133 integration. Staying `Unknown` keeps the
            // feature working under plain bash.
            None => click_cursor::ShellPhase::Unknown,
        }
    }

    /// The cells a click is allowed to travel over: the whole soft-wrapped
    /// logical line the cursor sits on, ending one past its last character.
    ///
    /// The prompt is inside this span. That is deliberate — clicking it means
    /// "go to the start of the line", and a line editor ignores the extra
    /// `Left`s once the buffer start is reached. The *end* is what has to be
    /// exact: a `Right` past the buffer end is what accepts jsh's inline
    /// suggestion.
    fn editable_span(&self) -> Option<click_cursor::InputSpan> {
        let rows = self.vt.screen.grid.rows();
        let cols = self.vt.screen.grid.cols();
        if rows == 0 || cols == 0 {
            return None;
        }

        let cursor_row = self.vt.screen.cursor_row.min(rows - 1);
        let mut first = cursor_row;
        while first > 0 && self.vt.screen.grid.row_wrapped[first - 1] {
            first -= 1;
        }
        let mut last = cursor_row;
        while last + 1 < rows && self.vt.screen.grid.row_wrapped[last] {
            last += 1;
        }

        let occupied = |row: usize, col: usize| {
            let cell = self.vt.screen.grid.get(row, col);
            // A wide character's continuation cell holds a blank but is
            // still occupied, so trailing CJK must not be trimmed away.
            cell.flags.wide_continuation() || !matches!(cell.character, ' ' | '\0' | '\u{a0}')
        };
        // One past the last occupied cell, looking only at columns before
        // `col_bound` on `row_bound` itself.
        let scan_back = |row_bound: usize, col_bound: usize| {
            let mut end = click_cursor::Cell::new(first as i64, 0);
            'scan: for row in (first..=row_bound).rev() {
                let cols_here = if row == row_bound { col_bound } else { cols };
                for col in (0..cols_here).rev() {
                    if occupied(row, col) {
                        end = click_cursor::Cell::new(row as i64, col as i64 + 1);
                        break 'scan;
                    }
                }
            }
            end
        };
        let mut end = scan_back(last, cols);

        // A right-aligned decoration — jsh and fish paint the previous
        // command's duration flush with the right edge of the input row — is
        // on the row but not in the buffer. Its shape gives it away: a
        // trailing run that reaches the right edge, parted from everything
        // before it by a wide blank gap, entirely right of the cursor. Clip
        // it, or a click in the gap overshoots the buffer end — and past-end
        // `Right`s are how jsh accepts an inline suggestion, even one that is
        // not on screen at the moment.
        if end.col + 1 >= cols as i64 && end.col > 0 {
            let end_row = end.row as usize;
            let mut run_start = end.col as usize;
            while run_start > 0 && occupied(end_row, run_start - 1) {
                run_start -= 1;
            }
            let mut gap_start = run_start;
            while gap_start > 0 && !occupied(end_row, gap_start - 1) {
                gap_start -= 1;
            }
            if run_start - gap_start >= 3
                && (end_row as i64, run_start as i64)
                    > (cursor_row as i64, self.vt.screen.cursor_col as i64)
            {
                end = scan_back(end_row, gap_start);
            }
        }

        // Trailing spaces the user typed are part of the buffer even though the
        // scan above cannot tell them from padding, so never place the end
        // before where the shell has its cursor.
        let cursor = click_cursor::Cell::new(cursor_row as i64, self.vt.screen.cursor_col as i64);
        if (end.row, end.col) < (cursor.row, cursor.col) {
            end = cursor;
        }

        // A fish-style shell paints its inline suggestion past the cursor and
        // then parks the cursor back at the end of what was typed. Those cells
        // are a preview, not buffer — the backwards scan above cannot tell them
        // from typed text, and every `Right` spent on them is the shell
        // *accepting* the suggestion. Cut the span at the first one.
        if let Some(ghost) = self.inline_suggestion_start(cursor, end) {
            end = ghost;
        }

        Some(click_cursor::InputSpan {
            start: click_cursor::Cell::new(first as i64, 0),
            end,
        })
    }

    /// Where inline-suggestion ("ghost") text begins between `from` and `end`,
    /// if it begins at all.
    ///
    /// The scan runs forward from the cursor because that is where a suggestion
    /// starts: shells only offer one when the caret is at the end of the
    /// buffer, so the first suggestion-styled cell at or after the cursor is
    /// where the real input stops.
    fn inline_suggestion_start(
        &self,
        from: click_cursor::Cell,
        end: click_cursor::Cell,
    ) -> Option<click_cursor::Cell> {
        let rows = self.vt.screen.grid.rows();
        let cols = self.vt.screen.grid.cols();
        let mut row = from.row.max(0) as usize;
        let mut col = from.col.max(0) as usize;
        while row < rows && (row as i64, col as i64) < (end.row, end.col) {
            if col >= cols {
                row += 1;
                col = 0;
                continue;
            }
            if is_inline_suggestion_cell(self.vt.screen.grid.get(row, col)) {
                return Some(click_cursor::Cell::new(row as i64, col as i64));
            }
            col += 1;
        }
        None
    }

    /// Arrow-key bytes that walk the shell's line editor to a clicked cell, or
    /// nothing when this click must not move it.
    ///
    /// `click_row`/`click_col` are viewport coordinates, which only line up
    /// with the grid while the scrollback is at the bottom — the
    /// `scrolled_back` guard is what makes that assumption safe.
    pub fn click_cursor_move(&self, click_row: usize, click_col: usize, enabled: bool) -> Vec<u8> {
        if self.projection_unavailable().is_some() {
            return Vec::new();
        }
        let guards = click_cursor::Guards {
            enabled,
            mouse_reporting: self.is_mouse_enabled(),
            alt_screen: self.is_alt_buffer_active(),
            scrolled_back: self.scroll_offset != 0,
            phase: self.shell_phase(),
        };
        if !click_cursor::click_may_move_cursor(&guards) {
            return Vec::new();
        }

        let columns = self.vt.screen.grid.cols() as i64;
        let cursor = click_cursor::Cell::new(
            self.vt.screen.cursor_row as i64,
            self.vt.screen.cursor_col as i64,
        );
        let click = click_cursor::Cell::new(click_row as i64, click_col as i64);
        let Some(span) = self.editable_span() else {
            return Vec::new();
        };
        // The pinned core still clamps every out-of-span click to Home/End.
        // Refuse rows belonging to completed blocks here so selecting history
        // cannot silently move the live shell cursor.
        let first_row = span.start.row.min(span.end.row);
        let last_row = span.start.row.max(span.end.row);
        if click.row < first_row || click.row > last_row {
            return Vec::new();
        }
        let Some(target) = click_cursor::target_cell(cursor, click, columns, Some(span)) else {
            return Vec::new();
        };

        let steps = click_cursor::char_steps(cursor, target, columns, |row, col| {
            row >= 0
                && col >= 0
                && (row as usize) < self.vt.screen.grid.rows()
                && (col as usize) < self.vt.screen.grid.cols()
                && self
                    .vt
                    .screen
                    .grid
                    .get(row as usize, col as usize)
                    .flags
                    .wide_continuation()
        });
        click_cursor::arrow_bytes(steps, self.is_application_cursor_keys())
    }

    /// 获取当前可见行的wrapped状态，用于跨行链接检测
    pub fn get_visible_row_wrapped(&self) -> Vec<bool> {
        if self.projection_unavailable().is_some() {
            return Vec::new();
        }
        let rows = self.vt.screen.grid.rows();

        if self.scroll_offset == 0 {
            // Fast path: just get current grid wrapped flags
            self.vt.screen.grid.row_wrapped.clone()
        } else {
            // The legacy absolute-row API has no reflow coordinates.
            // Projected frames fill these flags in identity_projection_geometry.
            vec![false; rows]
        }
    }

    pub fn get_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output_buffer)
    }

    #[inline]
    pub(super) fn viewport_row_to_absolute(&self, viewport_row: usize) -> usize {
        self.scrollback.len().saturating_sub(self.scroll_offset) + viewport_row
    }

    #[inline]
    pub fn absolute_row_to_viewport(&self, absolute_row: usize) -> Option<usize> {
        let top = self.viewport_row_to_absolute(0);
        let viewport_row = absolute_row.checked_sub(top)?;
        (viewport_row < self.vt.screen.grid.rows()).then_some(viewport_row)
    }

    pub fn clear_text_selection(&mut self) {
        self.word_selection_origin = None;
        self.selection_link_text = None;
        let raw = self.selection.take();
        let projected = self.projected_selection.take();
        let inline = self.inline_text_selection.take();
        if raw.is_some() || projected.is_some() || inline.is_some() {
            self.bump_selection_revision();
        }
    }

    #[allow(dead_code)] // Public library compatibility; UI may query raw storage directly.
    pub fn has_text_selection(&self) -> bool {
        self.selection.is_some()
            || self.projected_selection.is_some()
            || self.inline_text_selection.is_some()
    }

    fn set_raw_selection(&mut self, selection: Selection) {
        self.selection_link_text = None;
        self.inline_text_selection = None;
        self.projected_selection = None;
        self.selection = Some(selection);
        self.bump_selection_revision();
    }

    fn set_projected_selection(&mut self, selection: ProjectedSelection) {
        self.selection_link_text = None;
        self.inline_text_selection = None;
        self.selection = None;
        self.projected_selection = Some(selection);
        self.bump_selection_revision();
    }

    pub(crate) fn inline_text_dragging(&self) -> bool {
        self.inline_text_selection
            .as_ref()
            .is_some_and(|selection| selection.dragging)
    }

    #[allow(dead_code)] // The binary workspace controls frame publication.
    pub(crate) fn inline_drag_holds_frame(&self) -> bool {
        self.inline_text_selection
            .as_ref()
            .is_some_and(|selection| {
                if self.native_rich_enabled && selection.viewport.native_rich_ready() {
                    return selection.dragging
                        && !self.native_grapheme_view_current(&selection.viewport);
                }
                let key = selection.viewport.key();
                selection.dragging
                    && (key.grid_version != self.grid_version
                        || key.row_identity_revision != self.row_identity_revision
                        || key.total_lines_scrolled != self.total_lines_scrolled
                        || key.scrollback_len != self.scrollback.len())
            })
    }

    pub(crate) fn start_inline_text_selection(
        &mut self,
        viewport: &ProjectedViewport,
        point: (usize, usize),
        mode: SelectionMode,
    ) -> bool {
        if self.native_rich_enabled && std::env::var_os("EMBER_P06_TRACE").is_some() {
            eprintln!("P06_INLINE point={point:?} ready={} available={} transformed={} offset={} composer={:?} alt={} current={}",viewport.native_rich_ready(),viewport.is_available(),viewport.is_transformed(),viewport.scroll_offset(),viewport.chat_composer_rows(),viewport.key().alt_screen,self.native_grapheme_view_current(viewport));
        }
        // History bytes are selected from the painted frame. A later live
        // output batch can replace the projection without replacing that text.
        if (!self.native_rich_enabled
            && self.inline_text_scope().is_none()
            && viewport.scroll_offset() == 0)
            || self.projection_unavailable().is_some()
            || viewport.unavailable_reason().is_some()
            || viewport.key().alt_screen
            || viewport.chat_composer_rows().is_some()
        {
            return false;
        }
        let Some(anchor) = InlineTextSelection::point(viewport, point, mode) else {
            if self.native_rich_enabled && std::env::var_os("EMBER_P06_TRACE").is_some() {
                eprintln!(
                    "P06_POINT_NONE kind={:?} bounds={:?}",
                    viewport.row_kind(point.0),
                    viewport.real_column_bounds(point.0)
                );
            }
            return false;
        };
        self.clear_text_selection();
        self.inline_text_selection = Some(InlineTextSelection {
            viewport: viewport.clone(),
            range: Selection {
                anchor,
                active: anchor,
                mode,
            },
            dragging: true,
            extended: false,
        });
        self.bump_selection_revision();
        true
    }

    pub(crate) fn update_inline_text_selection(&mut self, point: (usize, usize)) {
        if self.native_rich_enabled && std::env::var_os("EMBER_P06_TRACE").is_some() {
            eprintln!(
                "P06_UPDATE point={point:?} prior={:?}",
                self.inline_text_selection.as_ref().map(|s| s.range)
            );
        }
        let Some(selection) = self
            .inline_text_selection
            .as_mut()
            .filter(|selection| selection.dragging)
        else {
            return;
        };
        if let Some(point) =
            InlineTextSelection::point(&selection.viewport, point, selection.range.mode)
        {
            if !selection.extended || point != selection.range.active {
                selection.extended = true;
                selection.range.active = point;
                self.bump_selection_revision();
            }
        }
    }

    pub(crate) fn finish_inline_text_selection(&mut self, keep: bool) -> bool {
        if self.native_rich_enabled && std::env::var_os("EMBER_P06_TRACE").is_some() {
            eprintln!(
                "P06_FINISH keep={keep} range={:?}",
                self.inline_text_selection.as_ref().map(|s| s.range)
            );
        }
        let Some(selection) = self
            .inline_text_selection
            .as_mut()
            .filter(|selection| selection.dragging)
        else {
            return false;
        };
        if keep && selection.extended {
            selection.dragging = false;
            true
        } else {
            self.clear_text_selection();
            false
        }
    }

    fn projection_plan_key_matches_current_source(&self, key: &ProjectionPlanCacheKey) -> bool {
        self.finished_output_revision != 0
            && key.finished_output_revision != 0
            && key.total_lines_scrolled == self.total_lines_scrolled
            && key.row_identity_revision == self.row_identity_revision
            && key.finished_output_revision == self.finished_output_revision
            && key.scrollback_len == self.scrollback.len()
            && key.rows == self.vt.screen.grid.rows()
            && key.cols == self.vt.screen.grid.row_len().max(1)
            && key.row_wrapped.as_slice() == self.vt.screen.grid.row_wrapped.as_slice()
            && (!key.chat_mode
                || (key.chat_content_revision == self.chat_content_revision()
                    && key.chat_prompt_ready == self.chat_surface().composer_docked()))
            && (!(key.chat_mode || key.block_headers || key.companion_status_rows > 0)
                || key.chrome_tail_keep == {
                    let mut policy = ProjectionPolicy::new();
                    policy.set_block_chrome(key.block_headers, key.companion_status_rows);
                    policy.set_chat_mode(key.chat_mode);
                    self.block_chrome_tail_keep(&policy)
                })
    }

    fn projected_selection_plan_revision(&self, viewport: &ProjectedViewport) -> Option<u64> {
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return None;
        }
        if self.projection_failure.is_some() {
            return None;
        }
        let revision = viewport.plan_revision()?;
        let (key, plan) = self.projection_plan_cache.as_ref()?;
        (plan.plan_revision == revision
            && self.projection_plan_key_matches_current_source(key)
            && plan.document_rows() == viewport.document_rows())
        .then_some(revision)
    }

    /// Normalize a wide continuation to its glyph body, then return a stable
    /// projected-document coordinate. A structural hole in a partial row is
    /// not selectable; a genuine empty tracked raw row is.
    fn projected_selection_point(
        viewport: &ProjectedViewport,
        display_pos: (usize, usize),
    ) -> Option<ProjectedSelectionEndpoint> {
        let mut point = DisplayPoint::new(display_pos.0, display_pos.1);
        if viewport
            .cells()
            .get(point.row)?
            .get(point.column)?
            .flags
            .wide_continuation()
            && point.column > 0
        {
            point.column -= 1;
        }
        let anchor = match viewport.raw_anchor_at(point) {
            Some(anchor) => ProjectedSelectionAnchor::Cell(anchor),
            None => {
                if viewport.row_has_origin(point.row) {
                    return None;
                }
                let source = viewport.row_source_at(point.row)?;
                if !source.raw_row.is_tracked()
                    || !matches!(viewport.row_kind(point.row), Some(ProjectedRowKind::Raw))
                {
                    return None;
                }
                ProjectedSelectionAnchor::Row {
                    row: source.raw_row,
                    column: point.column,
                }
            }
        };
        Some(ProjectedSelectionEndpoint {
            point: (viewport.view_document_row(point.row)?, point.column),
            anchor,
        })
    }

    fn wide_atomic_selection_columns(
        mut left: usize,
        mut right: usize,
        mut flags_at: impl FnMut(usize) -> Option<StyleFlags>,
    ) -> Option<(usize, usize)> {
        if left > right {
            return None;
        }
        if flags_at(left).is_some_and(|flags| flags.wide_continuation()) {
            left = left.checked_sub(1)?;
        }
        if flags_at(right).is_some_and(|flags| flags.wide()) {
            let continuation = right.checked_add(1)?;
            if flags_at(continuation).is_some_and(|flags| flags.wide_continuation()) {
                right = continuation;
            }
        }
        Some((left, right))
    }

    fn projected_plan_cell_flags(
        &self,
        planned: &ProjectionPlanRow,
        view_column: usize,
        history_cache: &mut Option<(usize, Vec<TerminalCell>)>,
    ) -> Option<StyleFlags> {
        let slice = planned.raw_slices.iter().find(|slice| {
            view_column >= slice.view_col_start
                && view_column < slice.view_col_start.saturating_add(slice.len)
        })?;
        let source_column = slice
            .source
            .col_start
            .checked_add(view_column.checked_sub(slice.view_col_start)?)?;
        let source_absolute = self.projection_source_to_absolute(slice.source.absolute_row)?;
        if source_absolute < self.scrollback.len() {
            if history_cache.as_ref().map(|(row, _)| *row) != Some(source_absolute) {
                *history_cache = Some((
                    source_absolute,
                    self.scrollback.get(source_absolute)?.decompress(),
                ));
            }
            return history_cache
                .as_ref()?
                .1
                .get(source_column)
                .map(|cell| cell.flags);
        }
        let grid_row = slice.source.absolute_row;
        let grid_row = self
            .projection_source_to_absolute(grid_row)?
            .checked_sub(self.scrollback.len())?;
        (grid_row < self.vt.screen.grid.rows())
            .then(|| self.vt.screen.grid[grid_row].get(source_column))
            .flatten()
            .map(|cell| cell.flags)
    }

    /// Start a new selection at a viewport-relative position.
    /// Converts to absolute buffer coordinates internally.
    #[allow(dead_code)] // Public library compatibility; UI uses the projected variant.
    pub fn start_selection(&mut self, viewport_pos: (usize, usize)) {
        if self.projection_unavailable().is_some() {
            return;
        }
        self.start_selection_with_mode(viewport_pos, SelectionMode::Normal);
    }

    pub fn start_selection_projected(
        &mut self,
        viewport: &ProjectedViewport,
        display_pos: (usize, usize),
    ) {
        self.word_selection_origin = None;
        if self.native_rich_enabled && !self.native_grapheme_view_current(viewport) {
            return;
        }
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return;
        }
        self.start_selection_with_projected_mode(viewport, display_pos, SelectionMode::Normal);
    }

    #[allow(dead_code)] // Public library compatibility; UI uses the projected variant.
    pub fn start_block_selection(&mut self, viewport_pos: (usize, usize)) {
        self.start_selection_with_mode(viewport_pos, SelectionMode::Block);
    }

    pub fn start_block_selection_projected(
        &mut self,
        viewport: &ProjectedViewport,
        display_pos: (usize, usize),
    ) {
        self.word_selection_origin = None;
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return;
        }
        self.start_selection_with_projected_mode(viewport, display_pos, SelectionMode::Block);
    }

    #[allow(dead_code)]
    pub(super) fn start_selection_with_mode(
        &mut self,
        viewport_pos: (usize, usize),
        mode: SelectionMode,
    ) {
        let abs = (
            self.viewport_row_to_absolute(viewport_pos.0),
            viewport_pos.1,
        );
        self.set_raw_selection(Selection {
            anchor: abs,
            active: abs,
            mode,
        });
    }

    fn start_selection_with_projected_mode(
        &mut self,
        viewport: &ProjectedViewport,
        display_pos: (usize, usize),
        mode: SelectionMode,
    ) {
        if viewport.is_transformed() {
            let Some(plan_revision) = self.projected_selection_plan_revision(viewport) else {
                self.clear_text_selection();
                return;
            };
            let Some(point) = Self::projected_selection_point(viewport, display_pos) else {
                self.clear_text_selection();
                return;
            };
            self.set_projected_selection(Self::new_projected_selection(
                viewport,
                plan_revision,
                point,
                point,
                mode,
            ));
            return;
        }
        let abs = (viewport.legacy_absolute_row(display_pos.0), display_pos.1);
        self.set_raw_selection(Selection {
            anchor: abs,
            active: abs,
            mode,
        });
    }

    /// Update the active end of the current selection with a viewport-relative position.
    #[allow(dead_code)] // Public library compatibility; UI uses the projected variant.
    pub fn update_selection(&mut self, viewport_pos: (usize, usize)) {
        if self.projection_unavailable().is_some() {
            return;
        }
        let abs_row = self.viewport_row_to_absolute(viewport_pos.0);
        if let Some(ref mut sel) = self.selection {
            sel.active = (abs_row, viewport_pos.1);
            self.bump_selection_revision();
        }
    }

    pub fn update_selection_projected(
        &mut self,
        viewport: &ProjectedViewport,
        display_pos: (usize, usize),
    ) {
        if self.native_rich_enabled && !self.native_grapheme_view_current(viewport) {
            return;
        }
        self.selection_link_text = None;
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return;
        }
        if viewport.is_transformed() {
            let Some(plan_revision) = self.projected_selection_plan_revision(viewport) else {
                self.clear_text_selection();
                return;
            };
            if let Some(selection) = &self.projected_selection {
                if let Some(composer) = viewport.chat_composer_rows() {
                    if let Some(composer_document) = viewport.view_document_row(composer.start) {
                        let anchor_in_composer = selection.anchor.point.0 >= composer_document;
                        if anchor_in_composer != composer.contains(&display_pos.0) {
                            return;
                        }
                    }
                }
            }
            let Some(point) = Self::projected_selection_point(viewport, display_pos) else {
                // Dragging across a summary/padding row keeps the last valid
                // endpoint; synthetic rows never become anchors themselves.
                return;
            };
            let Some(selection) = self.projected_selection.as_mut() else {
                return;
            };
            if selection.plan_revision != plan_revision {
                self.clear_text_selection();
                return;
            }
            if selection.active.point != point.point {
                selection.active = point;
                self.bump_selection_revision();
            }
            return;
        }
        self.projected_selection = None;
        let abs_row = viewport.legacy_absolute_row(display_pos.0);
        if let Some(ref mut sel) = self.selection {
            sel.active = (abs_row, display_pos.1);
            self.bump_selection_revision();
        }
    }

    /// Select the word at the given (row, col) position in the visible grid.
    /// Word boundaries are determined by character class: alphanumeric/underscore,
    /// whitespace, or punctuation/symbols.
    #[allow(dead_code)] // Public library compatibility; UI uses the projected variant.
    pub fn select_word_at(&mut self, row: usize, col: usize) {
        if self.projection_unavailable().is_some() {
            return;
        }
        let visible = self.get_visible_cells();
        let wrapped = self.get_visible_row_wrapped();
        let viewport_base = self.viewport_row_to_absolute(0);
        self.select_word_in_view(visible.as_ref(), &wrapped, row, col, |viewport_row| {
            viewport_base.saturating_add(viewport_row)
        });
    }

    pub fn select_word_at_projected(
        &mut self,
        viewport: &ProjectedViewport,
        row: usize,
        col: usize,
    ) {
        self.word_selection_origin = None;
        self.select_word_at_projected_inner(viewport, row, col);
        self.remember_word_selection_origin();
    }

    pub fn extend_line_selection_projected(&mut self, viewport: &ProjectedViewport, row: usize) {
        let Some(line) = viewport.cells().get(row) else {
            return;
        };
        let right = line.len().saturating_sub(1);
        if viewport.is_transformed() {
            let Some(origin) = self.projected_selection.as_ref() else {
                return;
            };
            let Some(point) = Self::projected_selection_point(viewport, (row, 0)) else {
                return;
            };
            let before = point.point.0 < origin.anchor.point.0;
            self.update_selection_projected(viewport, (row, if before { 0 } else { right }));
        } else if let Some(origin) = self.selection {
            let before = viewport.legacy_absolute_row(row) < origin.anchor.0;
            self.update_selection_projected(viewport, (row, if before { 0 } else { right }));
        }
    }

    pub fn remember_word_selection_origin(&mut self) {
        self.word_selection_origin = Some((
            self.grid_version,
            self.selection,
            self.projected_selection.clone(),
        ));
    }

    pub fn extend_word_selection_projected(
        &mut self,
        viewport: &ProjectedViewport,
        row: usize,
        col: usize,
    ) {
        if self.word_selection_origin.is_none() {
            self.remember_word_selection_origin();
        }
        let Some((version, raw, projected)) = self.word_selection_origin.clone() else {
            return;
        };
        if version != self.grid_version
            || !viewport.is_available()
            || self.projection_unavailable().is_some()
        {
            self.clear_text_selection();
            return;
        }
        let Some((start, end)) = self.word_span_in_projected_view(viewport, row, col) else {
            return;
        };
        if let Some(origin) = projected {
            let Some(revision) = self.projected_selection_plan_revision(viewport) else {
                self.clear_text_selection();
                return;
            };
            if origin.plan_revision != revision {
                self.clear_text_selection();
                return;
            }
            let (Some(first), Some(last)) = (
                Self::projected_selection_point(viewport, start),
                Self::projected_selection_point(viewport, end),
            ) else {
                return;
            };
            if let Some(composer) = viewport.chat_composer_rows() {
                if let Some(dock) = viewport.view_document_row(composer.start) {
                    let surface = origin.anchor.point.0 >= dock;
                    if (first.point.0 >= dock) != surface || (last.point.0 >= dock) != surface {
                        return;
                    }
                }
            }
            let (left, right) = if origin.anchor.point <= origin.active.point {
                (origin.anchor, origin.active)
            } else {
                (origin.active, origin.anchor)
            };
            let mut selected = origin;
            if first.point < left.point {
                selected.anchor = right;
                selected.active = first;
            } else {
                selected.anchor = left;
                selected.active = last;
            }
            self.set_projected_selection(selected);
        } else if let Some(origin) = raw {
            let first = (viewport.legacy_absolute_row(start.0), start.1);
            let last = (viewport.legacy_absolute_row(end.0), end.1);
            let left = origin.anchor.min(origin.active);
            let right = origin.anchor.max(origin.active);
            self.set_raw_selection(if first < left {
                Selection {
                    anchor: right,
                    active: first,
                    mode: SelectionMode::Normal,
                }
            } else {
                Selection {
                    anchor: left,
                    active: last,
                    mode: SelectionMode::Normal,
                }
            });
        }
    }

    fn select_word_at_projected_inner(
        &mut self,
        viewport: &ProjectedViewport,
        row: usize,
        col: usize,
    ) {
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return;
        }
        if viewport.is_transformed() {
            let Some(plan_revision) = self.projected_selection_plan_revision(viewport) else {
                self.clear_text_selection();
                return;
            };
            let Some((start, end)) = self.word_span_in_projected_view(viewport, row, col) else {
                return;
            };
            let (Some(anchor), Some(active)) = (
                Self::projected_selection_point(viewport, start),
                Self::projected_selection_point(viewport, end),
            ) else {
                self.clear_text_selection();
                return;
            };
            self.set_projected_selection(Self::new_projected_selection(
                viewport,
                plan_revision,
                anchor,
                active,
                SelectionMode::Normal,
            ));
            return;
        }
        if let Some((start, end)) = self.word_span_in_projected_view(viewport, row, col) {
            self.set_raw_selection(Selection {
                anchor: (viewport.legacy_absolute_row(start.0), start.1),
                active: (viewport.legacy_absolute_row(end.0), end.1),
                mode: SelectionMode::Normal,
            });
        }
    }

    fn select_word_in_view(
        &mut self,
        visible: &[Vec<TerminalCell>],
        wrapped: &[bool],
        row: usize,
        col: usize,
        to_absolute_row: impl Fn(usize) -> usize,
    ) {
        let Some((anchor, active)) = Self::word_span_in_view(visible, wrapped, &[], row, col)
        else {
            return;
        };
        self.set_raw_selection(Selection {
            anchor: (to_absolute_row(anchor.0), anchor.1),
            active: (to_absolute_row(active.0), active.1),
            mode: SelectionMode::Normal,
        });
    }

    fn word_span_in_projected_view(
        &self,
        viewport: &ProjectedViewport,
        row: usize,
        col: usize,
    ) -> Option<((usize, usize), (usize, usize))> {
        let plan = self
            .projection_plan_cache
            .as_ref()
            .map(|(_, plan)| plan.as_ref());
        let margins = self.projected_link_wrap_margins(viewport, plan);
        Self::word_span_in_view(viewport.cells(), viewport.row_wrapped(), &margins, row, col)
    }

    fn word_span_in_view(
        visible: &[Vec<TerminalCell>],
        wrapped: &[bool],
        margins: &[jterm_engine::WrapMargin],
        row: usize,
        col: usize,
    ) -> Option<((usize, usize), (usize, usize))> {
        let line = visible.get(row)?;
        line.get(col)?;
        let mut first = row;
        while first > 0 && wrapped.get(first - 1) == Some(&true) {
            first -= 1;
        }
        let mut last = row;
        while last + 1 < visible.len() && wrapped.get(last) == Some(&true) {
            last += 1;
        }
        // A single row needs no temporary cells or coordinate table.
        if first == last {
            let (left, right) = jterm_engine::selection::word_span(line, col)?;
            return Some(((row, left), (row, right)));
        }
        // Only row starts are needed to map the engine's inclusive span back
        // to the viewport. A wide glyph's synthetic wrap gap has no source.
        let mut cells = Vec::new();
        let mut offsets = Vec::with_capacity(last - first + 1);
        for (index, line) in visible.iter().enumerate().take(last + 1).skip(first) {
            let gap =
                index < last && margins.get(index) == Some(&jterm_engine::WrapMargin::SyntheticGap);
            let width = line.len().saturating_sub(usize::from(gap));
            if index == row && col >= width {
                return None;
            }
            offsets.push(cells.len());
            cells.extend_from_slice(&line[..width]);
        }
        let (left, right) = jterm_engine::selection::word_span(&cells, offsets[row - first] + col)?;
        let point = |column| {
            let index = offsets.partition_point(|&start| start <= column) - 1;
            (first + index, column - offsets[index])
        };
        Some((point(left), point(right)))
    }

    #[allow(dead_code)] // Public library compatibility; UI uses the projected variant.
    pub fn select_line_at(&mut self, row: usize) {
        if self.projection_unavailable().is_some() {
            return;
        }
        let visible = self.get_visible_cells();
        let viewport_base = self.viewport_row_to_absolute(0);
        self.select_line_in_view(visible.as_ref(), row, |viewport_row| {
            viewport_base.saturating_add(viewport_row)
        });
    }

    pub fn select_line_at_projected(&mut self, viewport: &ProjectedViewport, row: usize) {
        self.word_selection_origin = None;
        if self.projection_unavailable().is_some() || !viewport.is_available() {
            return;
        }
        if viewport.is_transformed() {
            let Some(plan_revision) = self.projected_selection_plan_revision(viewport) else {
                self.clear_text_selection();
                return;
            };
            let Some((left, mut right)) = viewport.real_column_bounds(row) else {
                self.clear_text_selection();
                return;
            };
            let Some(line) = viewport.cells().get(row) else {
                self.clear_text_selection();
                return;
            };
            while right > left {
                let cell = &line[right];
                if !cell.flags.wide_continuation() && cell.character != ' ' {
                    break;
                }
                right -= 1;
            }
            if line
                .get(right)
                .is_some_and(|cell| cell.flags.wide() && right + 1 < line.len())
            {
                right += 1;
            }
            let (Some(anchor), Some(active)) = (
                Self::projected_selection_point(viewport, (row, left)),
                Self::projected_selection_point(viewport, (row, right)),
            ) else {
                self.clear_text_selection();
                return;
            };
            self.set_projected_selection(Self::new_projected_selection(
                viewport,
                plan_revision,
                anchor,
                active,
                SelectionMode::Normal,
            ));
            return;
        }
        self.select_line_in_view(viewport.cells(), row, |display_row| {
            viewport.legacy_absolute_row(display_row)
        });
    }

    fn select_line_in_view(
        &mut self,
        visible: &[Vec<TerminalCell>],
        row: usize,
        to_absolute_row: impl Fn(usize) -> usize,
    ) {
        if row >= visible.len() {
            return;
        }

        let line = &visible[row];
        let mut right = line.len().saturating_sub(1);
        while right > 0 {
            let cell = &line[right];
            if !cell.flags.wide_continuation() && cell.character != ' ' {
                break;
            }
            right -= 1;
        }

        if line
            .get(right)
            .is_some_and(|cell| cell.flags.wide() && right + 1 < line.len())
        {
            right += 1;
        }

        let abs_row = to_absolute_row(row);
        self.set_raw_selection(Selection {
            anchor: (abs_row, 0),
            active: (abs_row, right),
            mode: SelectionMode::Normal,
        });
    }

    #[cfg(test)]
    pub(super) fn select_extended_token_span(
        line: &[TerminalCell],
        start_col: usize,
    ) -> Option<(usize, usize)> {
        jterm_engine::selection::extended_token_span(line, start_col)
    }

    // Word hit testing joins across a certified wide-glyph gap. Use the same
    // source-aware copy path in the live grid and in projected views. A
    // printed space still separates the words and survives a drag across it.
    fn current_word_selection(&self) -> bool {
        self.word_selection_origin
            .as_ref()
            .is_some_and(|(version, _, _)| *version == self.grid_version)
    }

    fn selection_source_row(
        &self,
        row: usize,
    ) -> Result<
        jterm_engine::native_rich_text::NativeRichRow<'_>,
        jterm_engine::native_rich_text::CopyError,
    > {
        if row < self.scrollback.len() {
            NativeRichRow::retained(&self.scrollback[row], MAX_TERMINAL_COLS)
        } else {
            NativeRichRow::live(
                &self.vt.screen.grid,
                row - self.scrollback.len(),
                MAX_TERMINAL_COLS,
            )
        }
    }

    fn copy_projected_selection(&self) -> Option<String> {
        if self.projection_failure.is_some() {
            return None;
        }
        let selection = self.projected_selection.as_ref()?;
        let (plan_key, plan) = self.projection_plan_cache.as_ref()?;
        if selection.plan_revision == 0
            || plan.plan_revision != selection.plan_revision
            || !self.projection_plan_key_matches_current_source(plan_key)
        {
            return None;
        }
        let (start, end) = if selection.anchor.point <= selection.active.point {
            (selection.anchor.point, selection.active.point)
        } else {
            (selection.active.point, selection.anchor.point)
        };
        if start.0 >= plan.document_rows() || end.0 >= plan.document_rows() {
            return None;
        }

        let mut result = String::new();
        // Projected slices are monotonic in raw document order, so retaining
        // only the most recently decoded history row bounds memory while
        // sharing a source used by multiple visible fragments.
        let mut history_cache: Option<(usize, Vec<TerminalCell>)> = None;
        let mut hard_break_pending = false;
        let use_source = self.native_rich_enabled
            || (selection.mode == SelectionMode::Normal && self.current_word_selection());
        let mut source_cache = None;
        for document_row in start.0..=end.0 {
            let planned = plan.row(document_row)?;
            let (selected_left, selected_right) = if selection.mode == SelectionMode::Block {
                (
                    selection.anchor.point.1.min(selection.active.point.1),
                    selection.anchor.point.1.max(selection.active.point.1),
                )
            } else {
                (
                    if document_row == start.0 { start.1 } else { 0 },
                    if document_row == end.0 {
                        end.1
                    } else {
                        plan.cols.saturating_sub(1)
                    },
                )
            };
            let (selected_left, selected_right) =
                Self::wide_atomic_selection_columns(selected_left, selected_right, |column| {
                    self.projected_plan_cell_flags(planned, column, &mut history_cache)
                })?;

            if matches!(planned.kind, ProjectedRowKind::CollapsedSummary { .. }) {
                hard_break_pending = !result.ends_with('\n');
                continue;
            }
            if !matches!(planned.kind, ProjectedRowKind::Raw) {
                continue;
            }
            if hard_break_pending {
                result.push('\n');
                hard_break_pending = false;
            }
            if planned.raw_slices.is_empty()
                && planned.row_source.is_some()
                && selected_left <= selected_right
            {
                result.extend(std::iter::repeat_n(
                    ' ',
                    selected_right
                        .min(plan.cols.saturating_sub(1))
                        .saturating_sub(selected_left)
                        .saturating_add(1),
                ));
            }
            for slice in &planned.raw_slices {
                let slice_start = slice.view_col_start;
                let slice_end = slice_start.checked_add(slice.len)?;
                let overlap_start = slice_start.max(selected_left);
                let overlap_end = slice_end.min(selected_right.saturating_add(1));
                if overlap_start >= overlap_end {
                    continue;
                }
                let source_absolute =
                    self.projection_source_to_absolute(slice.source.absolute_row)?;
                let source_start = slice
                    .source
                    .col_start
                    .checked_add(overlap_start - slice_start)?;
                let source_end = source_start.checked_add(overlap_end - overlap_start)?;
                if use_source {
                    if source_cache.as_ref().map(|(row, _)| *row) != Some(source_absolute) {
                        source_cache = Some((
                            source_absolute,
                            self.selection_source_row(source_absolute).ok()?,
                        ));
                    }
                    let rich = &source_cache.as_ref()?.1;
                    if source_end > rich.columns()
                        || slice
                            .origin
                            .is_some_and(|origin| rich.row_id() != origin.row)
                    {
                        return None;
                    }
                    result.push_str(
                        &rich
                            .copy_columns(
                                source_start..source_end,
                                1024 * 1024 - result.len().min(1024 * 1024),
                            )
                            .ok()?,
                    );
                    continue;
                }
                let source = if source_absolute < self.scrollback.len() {
                    if history_cache.as_ref().map(|(row, _)| *row) != Some(source_absolute) {
                        history_cache = Some((
                            source_absolute,
                            self.scrollback.get(source_absolute)?.decompress(),
                        ));
                    }
                    history_cache.as_ref()?.1.as_slice()
                } else {
                    let grid_row = source_absolute - self.scrollback.len();
                    if grid_row >= self.vt.screen.grid.rows() {
                        return None;
                    }
                    &self.vt.screen.grid[grid_row]
                };
                for cell in source.get(source_start..source_end)? {
                    if !cell.flags.wide_continuation() {
                        result.push(cell.character);
                    }
                }
            }
            if document_row < end.0 && (selection.mode == SelectionMode::Block || !planned.wrapped)
            {
                result.push('\n');
                hard_break_pending = false;
            }
        }
        if use_source && result.len() > 1024 * 1024 {
            return None;
        }
        Some(result)
    }

    pub(crate) fn select_link_in_projection(
        &mut self,
        viewport: &ProjectedViewport,
        link: &crate::link::Link,
        links: &[crate::link::Link],
    ) {
        self.word_selection_origin = None;
        let (start, end) = link.selection_bounds(links);
        self.start_selection_projected(viewport, start);
        if start != end {
            self.update_selection_projected(viewport, end);
        }
        self.remember_link_selection(link);
    }

    /// If a normal drag covered the exact link, copy its logical destination.
    /// Any larger range or rectangular selection keeps the original layout.
    pub(crate) fn normalize_link_selection(
        &mut self,
        viewport: &ProjectedViewport,
        links: &[crate::link::Link],
    ) {
        for link in links
            .iter()
            .filter(|link| link.group == Some((link.line, link.col_start)))
        {
            let (start, end) = link.selection_bounds(links);
            if self.selection_matches_link(viewport, start, end) {
                self.remember_link_selection(link);
                break;
            }
        }
    }

    fn selection_matches_link(
        &self,
        viewport: &ProjectedViewport,
        start: (usize, usize),
        end: (usize, usize),
    ) -> bool {
        let matches = |anchor: (usize, usize), active: (usize, usize), start, end| {
            (anchor.min(active), anchor.max(active)) == (start, end)
        };
        if let Some(selection) = &self.inline_text_selection {
            let (Some(start), Some(end)) = (
                InlineTextSelection::point(viewport, start, SelectionMode::Normal),
                InlineTextSelection::point(viewport, end, SelectionMode::Normal),
            ) else {
                return false;
            };
            return selection.viewport.key() == viewport.key()
                && selection.range.mode == SelectionMode::Normal
                && matches(selection.range.anchor, selection.range.active, start, end);
        }
        if let Some(selection) = &self.projected_selection {
            let (Some(start), Some(end)) = (
                Self::projected_selection_point(viewport, start),
                Self::projected_selection_point(viewport, end),
            ) else {
                return false;
            };
            return selection.mode == SelectionMode::Normal
                && matches(
                    selection.anchor.point,
                    selection.active.point,
                    start.point,
                    end.point,
                );
        }
        self.selection.is_some_and(|selection| {
            selection.mode == SelectionMode::Normal
                && matches(
                    selection.anchor,
                    selection.active,
                    (viewport.legacy_absolute_row(start.0), start.1),
                    (viewport.legacy_absolute_row(end.0), end.1),
                )
        })
    }

    fn remember_link_selection(&mut self, link: &crate::link::Link) {
        if let Some(displayed) = self.copy_displayed_selection() {
            let exact_file = link.link_type == crate::link::LinkType::FilePath
                && link.group.is_some()
                && self
                    .copy_displayed_selection_with_soft_spaces(true)
                    .as_deref()
                    == Some(link.text.as_str());
            if displayed != link.text
                && (exact_file
                    || (link.link_type != crate::link::LinkType::FilePath
                        && displayed.lines().map(str::trim).collect::<String>() == link.text))
            {
                self.selection_link_text = Some((displayed, link.text.clone(), exact_file));
            }
        }
    }

    pub fn copy_selection(&self) -> Option<String> {
        if self.native_rich_enabled && std::env::var_os("EMBER_P06_TRACE").is_some() {
            eprintln!(
                "P06_COPY raw={:?} projected={} inline={} failure={:?}",
                self.selection,
                self.projected_selection.is_some(),
                self.inline_text_selection.is_some(),
                self.projection_unavailable()
            );
        }
        let displayed = self.copy_displayed_selection()?;
        if let Some((original, target, exact_file)) = &self.selection_link_text {
            if displayed == *original
                && (!exact_file
                    || self
                        .copy_displayed_selection_with_soft_spaces(true)
                        .as_deref()
                        == Some(target.as_str()))
            {
                return Some(target.clone());
            }
        }
        Some(displayed)
    }

    fn copy_displayed_selection(&self) -> Option<String> {
        self.copy_displayed_selection_with_soft_spaces(false)
    }

    // For exact file-link selection validation only: compare the selected
    // source bytes before legacy soft-wrap padding removal. Never infer where
    // missing spaces belonged from a whitespace-normalized string.
    fn copy_displayed_selection_with_soft_spaces(
        &self,
        preserve_soft_spaces: bool,
    ) -> Option<String> {
        if self.projection_unavailable().is_some() {
            return None;
        }
        if let Some(selection) = &self.inline_text_selection {
            return (!self.is_alt_buffer_active())
                .then(|| selection.copy(preserve_soft_spaces))
                .flatten();
        }
        if self.projected_selection.is_some() {
            return self.copy_projected_selection();
        }
        use jterm_engine::selection::{SelectionCopy, SelectionRange, SoftWrapSpaces};
        let scrollback_len = self.scrollback.len();
        let total_rows = scrollback_len + self.vt.screen.grid.rows();
        let sel = self.selection?;
        let rectangular = sel.mode == SelectionMode::Block;
        let word = !rectangular && self.current_word_selection();
        let spaces = if preserve_soft_spaces || word {
            SoftWrapSpaces::Preserve
        } else {
            SoftWrapSpaces::Trim
        };
        if self.native_rich_enabled || word {
            return SelectionRange::new(sel.anchor, sel.active, total_rows, rectangular)
                .copy_native_rich(self.vt.screen.grid.cols(), spaces, 1024 * 1024, |row| {
                    self.selection_source_row(row)
                })
                .ok();
        }
        let mut copied = SelectionCopy::new(
            sel.anchor,
            sel.active,
            self.vt.screen.grid.row_len(),
            total_rows,
            rectangular,
            spaces,
        );
        for row in copied.rows() {
            if row < scrollback_len {
                let line = self.scrollback[row].decompress();
                copied.push_row(row, &line, self.scrollback[row].is_wrapped);
            } else {
                let grid_row = row - scrollback_len;
                let wrapped = self
                    .vt
                    .screen
                    .grid
                    .row_wrapped
                    .get(grid_row)
                    .copied()
                    .unwrap_or(false);
                copied.push_row(row, &self.vt.screen.grid[grid_row], wrapped);
            }
        }
        Some(copied.finish())
    }

    pub fn scroll(&mut self, lines: isize) {
        // Don't scroll ordinary alternate-screen apps (less, vim, git log, etc.).
        // Synchronized TUIs such as Codex may archive snapshots into local
        // scrollback, in which case wheel/scrollbar navigation should work.
        if self.vt.screen.use_alt_buffer && self.scrollback.is_empty() {
            return;
        }

        if lines > 0 {
            // Scroll up (show earlier lines)
            self.scroll_offset = self.scroll_offset.saturating_add(lines as usize);
        } else {
            // Scroll down (show later lines)
            self.scroll_offset = self.scroll_offset.saturating_sub((-lines) as usize);
        }

        // Clamp scroll_offset to valid range
        let max_scroll = self.scrollback.len();
        self.scroll_offset = self.scroll_offset.min(max_scroll);

        // Selection endpoints are absolute buffer coordinates, so moving the
        // viewport must not discard them. `row_selection_cols` remaps the same
        // selection onto whichever part is currently visible; a later plain
        // primary click is responsible for clearing it.

        // When scrolling to bottom (offset 0), reset to live view
        if self.scroll_offset == 0 {
            self.scroll_offset = 0;
        }
    }

    #[cfg(test)]
    pub(super) fn strip_trailing_blanks(cells: &[TerminalCell]) -> &[TerminalCell] {
        let mut end = cells.len();
        while end > 0 && cells[end - 1].is_reflow_trimmable_blank() {
            end -= 1;
        }
        &cells[..end]
    }

    #[cfg(test)]
    pub(super) fn reflow_lines(
        lines: &[ScrollbackLine],
        new_cols: usize,
        blank_cell: &TerminalCell,
    ) -> Vec<ScrollbackLine> {
        let mut result = Vec::new();
        let len = lines.len();
        let mut i = 0;

        while i < len {
            let mut logical_line: Vec<TerminalCell> = Vec::new();
            let decompressed = lines[i].decompress();
            logical_line.extend_from_slice(Self::strip_trailing_blanks(&decompressed));
            while i < len && lines[i].is_wrapped {
                i += 1;
                if i < len {
                    let dc = lines[i].decompress();
                    logical_line.extend_from_slice(Self::strip_trailing_blanks(&dc));
                }
            }
            i += 1;

            if logical_line.is_empty() {
                result.push(ScrollbackLine::compress(
                    &vec![*blank_cell; new_cols],
                    false,
                ));
                continue;
            }

            let chunks: Vec<&[TerminalCell]> = logical_line.chunks(new_cols).collect();
            let num_chunks = chunks.len();
            for (ci, chunk) in chunks.into_iter().enumerate() {
                if chunk.len() == new_cols {
                    result.push(ScrollbackLine::compress(chunk, ci + 1 < num_chunks));
                } else {
                    let mut cells = chunk.to_vec();
                    cells.resize(new_cols, *blank_cell);
                    result.push(ScrollbackLine::compress(&cells, ci + 1 < num_chunks));
                }
            }
        }

        result
    }

    pub fn on_resize(&mut self, cols: usize, rows: usize) {
        if cols == 0 || rows == 0 {
            return;
        }

        let (cols, rows) = clamp_terminal_dimensions(cols, rows);

        // A forced render pass may repeat the current PTY dimensions (for
        // example after focusing the already-active tab). Treat that as the
        // no-op it is: clearing scroll_offset here would undo a semantic
        // command jump performed earlier in the same frame.
        if cols == self.vt.screen.grid.row_len() && rows == self.vt.screen.grid.rows() {
            return;
        }

        if let Some(rich) = &mut self.native_rich {
            rich.input.invalidate();
        }
        self.retire_alternate_scroll();
        self.invalidate_search_source();
        self.invalidate_search_scrollback_seals();

        // Reflow and grid resize can keep a RawRowId while changing its cell
        // geometry or contents. Exact output ownership is therefore sealed
        // to the dimensions at D; a real resize invalidates both completed
        // and in-flight provenance. Same-size repaint requests returned above.
        if !self.finished_output_provenance.is_empty() || !self.finished_output_owners.is_empty() {
            self.finished_output_provenance.clear();
            self.finished_output_owners.clear();
            self.mark_finished_output_provenance_changed();
        }
        self.active_output_provenance = None;

        // Dimensions and row contents are part of every renderer/search cache
        // key. A resize can happen while the PTY is otherwise idle, so it must
        // invalidate them independently of new parser input.
        self.grid_version = self.grid_version.saturating_add(1);
        self.invalidate_scrollback_view_cache();

        let old_rows = self.vt.screen.grid.rows();
        // Archive policy stays with the host: only a shrinking primary screen
        // transfers old top rows, after discarding trimmable blanks below the
        // cursor first. Alternate applications redraw after SIGWINCH.
        let transfer_top = if !self.vt.screen.use_alt_buffer {
            jterm_engine::screen::rows_to_archive_on_height_shrink(
                old_rows,
                rows,
                self.vt.screen.cursor_row,
                |row| {
                    self.vt.screen.grid[row]
                        .iter()
                        .all(TerminalCell::is_reflow_trimmable_blank)
                },
            )
        } else {
            0
        };
        self.resize_clips
            .before_resize(&self.vt.screen.grid, cols, rows, transfer_top);
        self.resize_clips
            .before_resize(&self.vt.screen.alt_grid, cols, rows, 0);
        let next = &mut self.next_raw_row_id;
        let effect = self
            .vt
            .screen
            .resize_geometry(rows, cols, transfer_top, || allocate_raw_row_id_from(next))
            .expect("validated resize dimensions and top transfer count");

        // The engine captures only rows physically transferred at their old
        // widths and IDs. History pinning/selection and revision effects still
        // run in their original order before the final geometry notification.
        // No allocator call occurs in these transferred-row pushes.
        for line in effect.transferred {
            self.push_scrollback_transferred_with_options(line, false);
        }
        if transfer_top > 0 {
            self.kitty_graphics.scroll_region_up(
                0,
                effect.old_rows.saturating_sub(1),
                transfer_top,
                true,
            );
        }
        self.mark_row_identity_changed();
        self.kitty_graphics.resize(effect.cols, effect.rows);

        // Resize independently of parser input: every final row needs a fresh
        // renderer version, and retained history stays pinned rather than reset.
        self.row_versions.resize(effect.rows, self.grid_version);
        self.row_versions.fill(self.grid_version);
        self.dirty_region.mark_all(effect.dirty_rows.end);
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    pub fn get_dimensions(&self) -> (usize, usize) {
        if self.vt.screen.grid.is_empty() {
            (0, 0)
        } else {
            (self.vt.screen.grid.row_len(), self.vt.screen.grid.rows())
        }
    }

    #[inline]
    #[allow(dead_code)] // Public library compatibility; renderer uses projected rows.
    pub fn row_selection_cols(&self, viewport_row: usize) -> Option<(usize, usize)> {
        self.row_selection_cols_at_absolute(self.viewport_row_to_absolute(viewport_row))
    }

    pub fn row_selection_cols_projected(
        &self,
        viewport: &ProjectedViewport,
        display_row: usize,
    ) -> Option<(usize, usize)> {
        if let Some(selection) = &self.inline_text_selection {
            return (viewport.unavailable_reason().is_none()
                && viewport.key() == selection.viewport.key())
            .then(|| selection.columns(display_row))
            .flatten();
        }
        if viewport.is_transformed() {
            let selection = self.projected_selection.as_ref()?;
            if self.projected_selection_plan_revision(viewport)? != selection.plan_revision
                || !matches!(viewport.row_kind(display_row), Some(ProjectedRowKind::Raw))
            {
                return None;
            }
            let document_row = viewport.view_document_row(display_row)?;
            let (start, end) = if selection.anchor.point <= selection.active.point {
                (selection.anchor.point, selection.active.point)
            } else {
                (selection.active.point, selection.anchor.point)
            };
            if document_row < start.0 || document_row > end.0 {
                return None;
            }
            let (mut left, mut right) = if selection.mode == SelectionMode::Block {
                (
                    selection.anchor.point.1.min(selection.active.point.1),
                    selection.anchor.point.1.max(selection.active.point.1),
                )
            } else {
                (
                    if document_row == start.0 { start.1 } else { 0 },
                    if document_row == end.0 {
                        end.1
                    } else {
                        usize::MAX
                    },
                )
            };
            let (real_left, real_right) = viewport.real_column_bounds(display_row)?;
            left = left.max(real_left);
            right = right.min(real_right);
            let cells = viewport.cells().get(display_row)?;
            (left, right) = Self::wide_atomic_selection_columns(left, right, |column| {
                cells.get(column).map(|cell| cell.flags)
            })?;
            return (left <= right).then_some((left, right));
        }
        self.row_selection_cols_at_absolute(viewport.legacy_absolute_row(display_row))
    }

    fn row_selection_cols_at_absolute(&self, abs_row: usize) -> Option<(usize, usize)> {
        let sel = self.selection?;
        let (start, end) = if sel.anchor <= sel.active {
            (sel.anchor, sel.active)
        } else {
            (sel.active, sel.anchor)
        };

        if abs_row < start.0 || abs_row > end.0 {
            return None;
        }

        match sel.mode {
            SelectionMode::Block => {
                let col_min = sel.anchor.1.min(sel.active.1);
                let col_max = sel.anchor.1.max(sel.active.1);
                Some((col_min, col_max))
            }
            SelectionMode::Normal => {
                let col_start = if abs_row == start.0 { start.1 } else { 0 };
                let col_end = if abs_row == end.0 { end.1 } else { usize::MAX };
                Some((col_start, col_end))
            }
        }
    }

    // IME support methods
    pub fn set_preedit(&mut self, text: String, cursor: usize) {
        self.preedit_text = text;
        self.preedit_cursor = cursor;
    }

    pub fn clear_preedit(&mut self) {
        self.preedit_text.clear();
        self.preedit_cursor = 0;
    }
}

#[path = "chat.rs"]
mod chat;

#[test]
fn rich_command_truncation_relocates_style_spans_at_whole_cluster_edges() {
    let mut t = TerminalState::new(64, 2);
    assert!(t.enable_native_grapheme_model());
    let content = format!("A👍🏽{}e\u{301}Z", "x".repeat(40));
    t.process_input(format!("\x1b[1m{content}\x1b[0m").as_bytes());
    let (output, attrs, clipped) = t
        .extract_finished_output(
            t.absolute_to_buffer_anchor((0, 0)).unwrap(),
            t.current_buffer_anchor(),
            OUTPUT_TRUNCATION_MARKER.len() + 8,
        )
        .unwrap();
    let expected = format!("A{OUTPUT_TRUNCATION_MARKER}xxxe\u{301}Z");
    assert!(!clipped);
    assert_eq!(output.text, expected);
    assert_eq!(output.total_bytes, content.len());
    let attrs = attrs.unwrap();
    assert!(attrs.valid_for(&output.text));
    assert_eq!(attrs.spans.len(), 2);
    assert_eq!(attrs.spans[0].bytes, 0..1);
    assert_eq!(attrs.spans[1].bytes, expected.len() - 7..expected.len());
}

#[cfg(test)]
#[path = "vertical_motion_frozen.rs"]
mod vertical_motion_frozen;

#[cfg(test)]
#[path = "selection_copy_oracles.rs"]
mod selection_copy_oracles;

#[cfg(test)]
#[path = "token_selection_oracles.rs"]
mod token_selection_oracles;

#[cfg(test)]
#[path = "region_ops_oracles.rs"]
mod region_ops_oracles;

#[cfg(test)]
#[path = "ris_oracles.rs"]
mod ris_oracles;

#[cfg(test)]
#[path = "graphic_write_oracles.rs"]
mod graphic_write_oracles;

#[cfg(test)]
#[path = "ascii_batch_oracles.rs"]
mod ascii_batch_oracles;

#[cfg(test)]
#[path = "osc5522_oracles.rs"]
mod osc5522_oracles;

#[cfg(test)]
#[path = "ember_csi_oracles.rs"]
pub(super) mod ember_csi_oracles;

#[cfg(test)]
#[path = "sync_output_oracles.rs"]
mod sync_output_oracles;

#[cfg(test)]
mod hist001_snapshot_copy {
    use super::*;

    fn retained(
        text: &str,
    ) -> (
        TerminalState,
        ProjectedViewport,
        (usize, usize),
        (usize, usize),
    ) {
        let mut terminal = TerminalState::new_with_host_context(
            12,
            4,
            TerminalHostContext::new(None, "HIST001 immutable copy witness"),
        );
        terminal.process_input(format!("\x1b[1;3H{text}\x1b[4;1H{}", "\r\n".repeat(8)).as_bytes());
        terminal.scroll(1000);
        let mut policy = ProjectionPolicy::new();
        policy.set_retain_identity_canvas(true);
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut ProjectionViewState::new(),
        );
        let locate = |needle| {
            viewport
                .cells()
                .iter()
                .enumerate()
                .find_map(|(row, cells)| {
                    cells
                        .iter()
                        .position(|cell| cell.character == needle)
                        .map(|col| (row, col))
                })
                .expect("the selected snapshot contains the marker")
        };
        let start = locate('A');
        let end = locate('B');
        (terminal, viewport, start, end)
    }

    #[test]
    fn an_admitted_same_cell_drag_copies_one_cell_while_a_click_stays_empty() {
        let (mut terminal, viewport, start, _) = retained("AB");
        assert!(terminal.start_inline_text_selection(&viewport, start, SelectionMode::Normal));
        assert_eq!(terminal.copy_selection(), None);
        assert!(!terminal.finish_inline_text_selection(true));

        assert!(terminal.start_inline_text_selection(&viewport, start, SelectionMode::Normal));
        terminal.update_inline_text_selection(start);
        assert_eq!(terminal.copy_selection().as_deref(), Some("A"));
        assert!(terminal.finish_inline_text_selection(true));
        assert_eq!(terminal.copy_selection().as_deref(), Some("A"));
        assert_eq!(
            terminal.row_selection_cols_projected(&viewport, start.0),
            Some((start.1, start.1))
        );
        terminal.process_input(b"replacement live text");
        assert_eq!(terminal.copy_selection().as_deref(), Some("A"));
    }

    #[test]
    fn retained_soft_wrap_keeps_explicit_spaces_from_the_selected_frame() {
        let text = "Axxxxxxx  B";
        let (mut terminal, viewport, start, end) = retained(text);
        assert!(viewport.row_wrapped()[start.0]);
        let cells = &viewport.cells()[start.0];
        assert!(cells[cells.len() - 2..]
            .iter()
            .all(TerminalCell::is_written_space));
        assert!(terminal.start_inline_text_selection(&viewport, start, SelectionMode::Normal));
        terminal.update_inline_text_selection(end);
        assert_eq!(terminal.copy_selection().as_deref(), Some(text));
        // A new live frame cannot change bytes already selected from history.
        terminal.process_input(b"\x1b[2J\x1b[Hreplacement live content");
        assert_eq!(terminal.copy_selection().as_deref(), Some(text));
    }

    #[test]
    fn retained_rectangle_keeps_visible_padding_in_both_drag_directions() {
        let (mut terminal, viewport, start, end) = retained("Axxxxxxx  B");
        assert!(viewport.row_wrapped()[start.0]);
        assert_eq!(viewport.real_column_bounds(end.0), Some((0, 0)));
        assert_eq!(end.1, 0);
        let top = (start.0, 0);
        let bottom = (end.0, 2);
        for (anchor, active) in [(top, bottom), (bottom, top)] {
            assert!(terminal.start_inline_text_selection(&viewport, anchor, SelectionMode::Block));
            terminal.update_inline_text_selection(active);
            assert!(terminal.finish_inline_text_selection(true));
            assert_eq!(terminal.copy_selection().as_deref(), Some("  A\nB  "));
            for row in [start.0, end.0] {
                assert_eq!(
                    terminal.row_selection_cols_projected(&viewport, row),
                    Some((0, 2))
                );
            }
        }
    }

    #[test]
    fn retained_early_wide_wrap_does_not_add_synthetic_padding() {
        let (mut terminal, viewport, start, end) = retained("Axxxxxxxx界B");
        assert!(terminal.start_inline_text_selection(&viewport, start, SelectionMode::Normal));
        terminal.update_inline_text_selection(end);
        assert_eq!(terminal.copy_selection().as_deref(), Some("Axxxxxxxx界B"));
    }
}
