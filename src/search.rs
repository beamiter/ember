/// 搜索功能模块
use crate::review_text::{bound_input_line, contains_spoofing_or_replacement};
use crate::terminal::search_chunk::SearchSourceVersion;
use crate::terminal::{ScrollbackLine, TerminalCell, TerminalState};
use jterm_engine::native_rich_text::NativeRichRow;
use jterm_engine::retained_history::RetainedRow;
use regex_automata::{meta::Regex as FindRegex, util::syntax, Input};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Bound both renderer work and memory when a broad query (notably a single
/// space) is run against a very large scrollback.
pub use jterm_core::terminal_find::MAX_SEARCH_MATCHES;
#[path = "search/copy.rs"]
mod copy;
/// Stop walking the buffer after this many UTF-8 bytes of line text so a
/// huge scrollback cannot stall the find overlay for one frame.
pub const MAX_SEARCH_SCAN_BYTES: usize = 8 * 1024 * 1024;
/// One-line find query budget, matching the overlay pickers so a paste cannot
/// compile an unbounded regex against scrollback.
pub(crate) const MAX_SEARCH_QUERY_BYTES: usize = jterm_core::workflows::MAX_PICKER_QUERY_BYTES;

/// Regex diagnostics quote the draft. Keep them inside one bounded UI line.
pub(crate) fn safe_regex_error(error: impl std::fmt::Display) -> String {
    let detail = error.to_string().replace('\n', " ");
    jterm_core::review_input::safe_inline_display(&format!("Invalid regex: {detail}"), 160)
}

#[allow(dead_code)] // The native Find UI is compiled only into the binary.
pub(crate) fn find_error_summary(error: &str) -> &str {
    if !error.starts_with("Invalid regex: ") {
        return error;
    }
    // The regex parser's final line contains the reason. A truncated
    // diagnostic may stop in the echoed pattern, so use the generic label.
    error
        .strip_prefix("Invalid regex: regex parse error:")
        .filter(|detail| !detail.ends_with('…'))
        .and_then(|detail| detail.rsplit_once(" error: "))
        .map(|(_, reason)| reason)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Invalid regex")
}

/// Keep draft, results and regex cache keys in sync when a mode changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SearchMode {
    use_regex: bool,
    case_sensitive: bool,
    whole_word: bool,
}

/// Cache the original query and its mode, including failed compilations.
/// Repeated Find refreshes then need no escaping or pattern construction.
#[derive(Clone, Debug)]
pub struct RegexCache {
    query: String,
    mode: SearchMode,
    compiled: Result<FindRegex, String>,
}

/// 单个搜索匹配项
#[derive(Clone, Debug, Copy, PartialEq, Eq, Hash)]
pub struct SearchMatch {
    /// Monotonic terminal-buffer line id. Unlike a scrollback index or
    /// viewport row, this remains stable while newer output moves the row
    /// through the live grid and scrollback.
    pub line_id: u64,
    /// 列起始位置
    pub col_start: usize,
    /// 列结束位置（不含）
    pub col_end: usize,
}

/// Relative actions use the hit that survived the most recent refresh.
/// Explicit endpoints always refer to the collected (possibly partial) set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindStep {
    Next,
    Previous,
    First,
    Last,
    NextRow,
    PreviousRow,
    /// One-based ordinal in the collected, oldest-to-newest result list.
    Number(usize),
}

impl SearchMatch {
    pub fn anchor(self) -> crate::terminal::BufferAnchor {
        crate::terminal::BufferAnchor {
            line_id: self.line_id,
            column: self.col_start,
        }
    }

    /// Map this stable match to the current viewport. `None` means the match
    /// has either scrolled out of view or has been evicted from scrollback.
    pub fn viewport_row(self, terminal: &crate::terminal::TerminalState) -> Option<usize> {
        terminal
            .buffer_anchor_to_viewport(self.anchor())
            .map(|(row, _)| row)
    }

    /// Use the same visible range for painting and the initial Find preview.
    /// A projected hit can be hidden even when its raw row is on screen.
    pub(crate) fn projected_span(
        self,
        terminal: &crate::terminal::TerminalState,
        viewport: &crate::terminal::ProjectedViewport,
    ) -> Option<(usize, usize, usize)> {
        if terminal.projection_unavailable().is_some() || !viewport.is_available() {
            return None;
        }
        if !viewport.is_transformed() {
            return Some((self.viewport_row(terminal)?, self.col_start, self.col_end));
        }
        let start = terminal.buffer_anchor_to_projected(viewport, self.anchor())?;
        let mut end_anchor = self.anchor();
        end_anchor.column = self.col_end.checked_sub(1)?;
        let end = terminal.buffer_anchor_to_projected(viewport, end_anchor)?;
        (start.row == end.row && start.column <= end.column).then_some((
            start.row,
            start.column,
            end.column + 1,
        ))
    }
}

/// 搜索功能的完整状态
#[derive(Clone, Debug)]
pub struct SearchState {
    /// 搜索面板是否打开
    pub is_open: bool,
    /// Keep a floating Find bar clear of its own active line. Hidden or
    /// transiently invalidated results leave the previous edge unchanged.
    pub(crate) panel_below: bool,

    /// 搜索输入框中的文本
    pub query: String,

    /// 是否使用正则表达式模式
    pub use_regex: bool,

    /// 是否大小写敏感
    pub case_sensitive: bool,

    /// Require non-word neighbors on both sides, including for punctuation.
    pub whole_word: bool,

    /// 所有匹配项的列表
    pub matches: Vec<SearchMatch>,

    /// 当前选中的匹配项索引
    pub current_match_index: usize,

    /// 搜索框是否有焦点
    pub search_focused: bool,

    /// Ephemeral input, scoped to the current query and terminal.
    pub number_draft: Option<String>,

    /// 搜索历史队列（最近在前）
    pub history: VecDeque<SearchHistoryEntry>,

    /// 历史导航位置（None 表示在输入框，Some(i) 表示在历史第 i 项）
    pub history_nav_index: Option<usize>,

    /// Draft and mode flags to restore after navigating back out of history.
    history_draft: Option<(String, SearchMode, bool)>,

    /// Never copy results of a silently filtered or truncated query.
    pub copy_feedback: Option<(&'static str, std::time::Instant)>,
    copy_needs_edit: bool,

    /// 搜索错误消息（正则表达式编译错误等）
    pub error_message: Option<String>,
    /// Projection-only navigation diagnostic. Keep this separate from regex
    /// errors so moving from a hidden match to a visible one cannot leave a
    /// stale error banner behind or erase an engine failure.
    pub projection_message: Option<String>,
    /// A hidden raw match is never expanded implicitly by Next/Previous.
    /// The search panel exposes an explicit reveal action for this owner.
    pub hidden_projection_zone: Option<u64>,
    /// Projection diagnostics are capabilities scoped to the exact policy
    /// revision that classified the current match. A later collapse/expand
    /// must reclassify before a reveal action can mutate session policy.
    pub projection_policy_revision: Option<u64>,
    /// The scan stopped at the byte or match limit. Navigation remains bounded
    /// to the matches collected from recent rows.
    pub results_truncated: bool,

    /// 当前结果所属的终端版本/会话。用于输出或 tab 变化后按需刷新，
    /// 避免搜索面板显示旧会话的匹配计数与高亮。
    pub results_grid_version: Option<u64>,
    results_source: Option<SearchSourceVersion>,
    results_alternate: bool,
    pub results_session_idx: Option<usize>,
    /// Stable owner for the result set. Session indices can be reused or
    /// reordered, while this id follows the terminal session itself.
    pub results_session_id: Option<String>,
    pub results_refreshed_at: Option<std::time::Instant>,
    /// 编译后的正则缓存;pattern 与大小写标志不变时跨刷新复用。
    pub regex_cache: Option<RegexCache>,
    history_cache: HistoryCache,
    results_criteria: Option<(String, SearchMode)>,
    navigation_pending: bool,
    // A line number can be reused in a scroll region or on the other screen.
    // Remember just the selected physical row, not one ID per search result.
    current_match_anchor: Option<(crate::terminal::RawRowId, SearchMatch)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHistoryEntry {
    pub query: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_word: bool,
    pub timestamp: String,
}

impl SearchHistoryEntry {
    fn mode(&self) -> SearchMode {
        SearchMode {
            use_regex: self.is_regex,
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
        }
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchState {
    /// Both scanners stop their match callback at MAX_SEARCH_MATCHES. A
    /// truncated scan below that count therefore exhausted the text budget.
    /// Keep this warning distinct from an exhaustive empty result.
    pub fn limit_message(&self) -> Option<&'static str> {
        if !self.results_truncated {
            None
        } else if self.matches.len() >= MAX_SEARCH_MATCHES {
            Some("Showing up to 20,000 matches in recent output.")
        } else {
            Some("Search limited to 8 MiB of recent output.")
        }
    }

    pub fn empty_match_label(&self) -> &'static str {
        if self.results_truncated {
            "0 matches (partial)"
        } else {
            "No matches"
        }
    }

    fn mode(&self) -> SearchMode {
        SearchMode {
            use_regex: self.use_regex,
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
        }
    }

    fn set_mode(&mut self, mode: SearchMode) {
        self.use_regex = mode.use_regex;
        self.case_sensitive = mode.case_sensitive;
        self.whole_word = mode.whole_word;
    }

    fn criteria_current(&self) -> bool {
        self.results_criteria
            .as_ref()
            .is_some_and(|(query, mode)| query == &self.query && *mode == self.mode())
    }

    fn same_session(&self, session_id: &str, source: SearchSourceVersion) -> bool {
        self.results_session_id.as_deref() == Some(session_id)
            && source.epoch != 0
            && self
                .results_source
                .is_some_and(|old| old.epoch == source.epoch)
    }

    pub(crate) fn content_current(&self, terminal: &TerminalState) -> bool {
        self.results_grid_version == Some(terminal.get_grid_version())
            && self.results_source.is_some_and(|source| {
                source.epoch != 0
                    && source.revision != 0
                    && source == terminal.search_source_version()
            })
    }

    fn results_current(
        &self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
    ) -> bool {
        self.content_current(terminal)
            && self.results_session_idx == Some(session_idx)
            && self.results_session_id.as_deref() == Some(session_id)
            && self.criteria_current()
    }

    /// A prompt redraw may replace a hit before the deferred Find refresh.
    /// A retained frame can also predate a freshly scanned live terminal.
    pub fn can_present(
        &self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
        frame_version: u64,
    ) -> bool {
        self.is_open
            && self.results_grid_version == Some(frame_version)
            && self.results_current(terminal, session_idx, session_id)
    }

    /// When a selected row disappears or the first hit can't be previewed,
    /// index zero is only a fallback until the next explicit navigation.
    pub fn current_match(&self) -> Option<SearchMatch> {
        if self.navigation_pending {
            return None;
        }
        self.matches.get(self.current_match_index).copied()
    }

    pub fn match_count_label(&self) -> String {
        let position = self
            .current_match()
            .map_or(0, |_| self.current_match_index + 1);
        format!(
            "{position}/{}{}",
            self.matches.len(),
            if self.results_truncated { "+" } else { "" }
        )
    }

    /// Position within the selected physical row, independent of reflow.
    pub fn match_in_row(&self) -> Option<(usize, usize)> {
        let line = self.current_match()?.line_id;
        let start = self.matches.partition_point(|hit| hit.line_id < line);
        let end = self.matches.partition_point(|hit| hit.line_id <= line);
        Some((self.current_match_index - start + 1, end - start))
    }

    /// Recheck an explicit action under the same terminal lock used to apply it.
    /// Do not follow the index-zero fallback when the user's chosen hit is gone.
    pub fn validated_match(
        &mut self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
        policy_revision: u64,
    ) -> Option<SearchMatch> {
        if !self.results_current(terminal, session_idx, session_id)
            && !self.refresh_for_terminal(terminal, session_idx, session_id, policy_revision)
        {
            return None;
        }
        self.current_match()
    }

    /// Typing must not move the viewport. Only advance past the first hit
    /// when it was visible in the pane's published frame. A selected hit
    /// that survived a live refresh keeps its place even after manual scroll.
    #[allow(dead_code)] // Called by the binary workspace.
    pub(crate) fn refresh_preview(
        &mut self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
        policy_revision: u64,
        viewport: Option<&crate::terminal::ProjectedViewport>,
    ) {
        if self.refresh_for_terminal(terminal, session_idx, session_id, policy_revision) {
            return;
        }
        let Some(hit) = self.current_match() else {
            return;
        };
        let visible = viewport.is_some_and(|viewport| {
            terminal.search_projection_source_is_current(viewport)
                // Identity mapping uses the terminal's current scroll offset.
                // Scrolling can leave an older frame with the same grid version.
                && (viewport.is_transformed() || viewport.scroll_offset() == terminal.scroll_offset)
                && hit
                    .projected_span(terminal, viewport)
                    .is_some_and(|(row, _, _)| row < viewport.visible_rows())
        });
        if !visible {
            self.navigation_pending = true;
            self.current_match_anchor = None;
        }
    }

    pub fn refresh_for_terminal(
        &mut self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
        policy_revision: u64,
    ) -> bool {
        let source = terminal.search_source_version();
        let same_session = self.same_session(session_id, source);
        let criteria_changed = !self.criteria_current();
        if criteria_changed {
            self.results_criteria = Some((self.query.clone(), self.mode()));
        }
        if criteria_changed || !same_session {
            self.copy_feedback = None;
            self.history_cache.misses.clear();
            self.navigation_pending = false;
        }
        let selected_match = (same_session && !criteria_changed)
            .then(|| self.current_match())
            .flatten();
        let (matches, error, truncated) = SearchEngine::search_with_scan_budget(
            terminal,
            &self.query,
            self.mode(),
            &mut self.regex_cache,
            MAX_SEARCH_SCAN_BYTES,
            Some(&mut self.history_cache),
        );
        let grid_version = terminal.get_grid_version();
        self.matches = matches;
        if self.matches.len() < 2
            || !same_session
            || criteria_changed
            || self.results_alternate != terminal.is_alt_buffer()
        {
            self.number_draft = None;
        }
        self.results_alternate = terminal.is_alt_buffer();
        self.error_message = error;
        self.results_truncated = truncated;
        let retained_index = selected_match.and_then(|selected| {
            let (row_id, _) = self
                .current_match_anchor
                .filter(|(_, hit)| *hit == selected)?;
            // Ordinary scrollback transfer preserves the line number. Insert
            // and delete lines can move a surviving row within the live grid.
            let (absolute, _) =
                terminal.retained_raw_row_absolute(row_id, Some(selected.anchor()))?;
            let line_id = terminal
                .absolute_to_buffer_anchor((absolute, selected.col_start))?
                .line_id;
            self.matches
                .binary_search_by_key(&(line_id, selected.col_start, selected.col_end), |hit| {
                    (hit.line_id, hit.col_start, hit.col_end)
                })
                .ok()
        });
        self.current_match_index = retained_index.unwrap_or(0);
        let selected_survived = retained_index.is_some();
        if selected_match.is_some() && !selected_survived {
            // A background refresh can lose the selected hit without a key
            // press. Index zero is only a fallback, so the next key must
            // still enter the results at its own directional edge.
            self.navigation_pending = true;
        }
        self.remember_current_match(terminal);
        if !selected_survived || self.projection_policy_revision != Some(policy_revision) {
            self.clear_projection_diagnostic();
        }
        self.results_grid_version = Some(grid_version);
        self.results_source = Some(source);
        self.results_session_idx = Some(session_idx);
        if !same_session {
            self.results_session_id = Some(session_id.to_owned());
        }
        self.results_refreshed_at = Some(std::time::Instant::now());
        selected_survived
    }

    /// Refresh before moving the cursor, independently of the render debounce.
    #[allow(dead_code)] // Retain the library's directional navigation API.
    pub fn navigate_in_terminal(
        &mut self,
        terminal: &crate::terminal::TerminalState,
        session_idx: usize,
        session_id: &str,
        policy_revision: u64,
        previous: bool,
    ) {
        let step = if previous {
            FindStep::Previous
        } else {
            FindStep::Next
        };
        self.navigate_to(terminal, session_idx, session_id, policy_revision, step);
    }

    pub fn navigate_to(
        &mut self,
        terminal: &TerminalState,
        session_idx: usize,
        session_id: &str,
        policy_revision: u64,
        step: FindStep,
    ) -> Option<SearchMatch> {
        // A number refers to the result set the user was reading. Never
        // interpret it against a different pane or a replacement query.
        if matches!(step, FindStep::Number(_))
            && (!self.criteria_current()
                || self.results_alternate != terminal.is_alt_buffer()
                || !self.same_session(session_id, terminal.search_source_version()))
        {
            return None;
        }
        let current = self.validated_match(terminal, session_idx, session_id, policy_revision);
        if let FindStep::Number(number) = step {
            // Recheck under the terminal lock. Live output can shrink the
            // list between painting the input and confirming the jump.
            if !(1..=self.matches.len()).contains(&number) {
                return None;
            }
        }
        self.number_draft = None;
        if self.matches.is_empty() {
            self.navigation_pending = true;
            return None;
        }
        self.navigation_pending = false;
        let last = self.matches.len() - 1;
        match (step, current) {
            (FindStep::Number(number), _) => self.current_match_index = number - 1,
            (FindStep::Last, _) | (FindStep::Previous | FindStep::PreviousRow, None) => {
                self.current_match_index = last;
            }
            (FindStep::First, _) | (_, None) => self.current_match_index = 0,
            (FindStep::Next, _) => self.next_match(),
            (FindStep::Previous, _) => self.prev_match(),
            // Skip a dense row in logarithmic time. Enter the destination
            // at its first hit moving forward and its last moving back.
            (FindStep::NextRow, Some(hit)) => {
                let next = self.matches.partition_point(|m| m.line_id <= hit.line_id);
                self.current_match_index = if next > last { 0 } else { next };
            }
            (FindStep::PreviousRow, Some(hit)) => {
                self.current_match_index = self
                    .matches
                    .partition_point(|m| m.line_id < hit.line_id)
                    .checked_sub(1)
                    .unwrap_or(last);
            }
        }
        self.remember_current_match(terminal);
        self.current_match()
    }

    fn remember_current_match(&mut self, terminal: &crate::terminal::TerminalState) {
        self.current_match_anchor = self.current_match().and_then(|hit| {
            let (absolute, _) = terminal.buffer_anchor_to_absolute(hit.anchor())?;
            let row_id = terminal.raw_row_id_at_absolute(absolute)?;
            row_id.is_tracked().then_some((row_id, hit))
        });
    }

    /// 创建新的搜索状态
    pub fn new() -> Self {
        Self {
            is_open: false,
            panel_below: false,
            query: String::new(),
            use_regex: false,
            case_sensitive: false,
            whole_word: false,
            matches: Vec::new(),
            current_match_index: 0,
            search_focused: false,
            number_draft: None,
            history: VecDeque::new(),
            history_nav_index: None,
            history_draft: None,
            copy_feedback: None,
            copy_needs_edit: false,
            error_message: None,
            projection_message: None,
            hidden_projection_zone: None,
            projection_policy_revision: None,
            results_truncated: false,
            results_grid_version: None,
            results_source: None,
            results_alternate: false,
            results_session_idx: None,
            results_session_id: None,
            results_refreshed_at: None,
            regex_cache: None,
            history_cache: HistoryCache::default(),
            results_criteria: None,
            navigation_pending: false,
            current_match_anchor: None,
        }
    }

    /// Replace persisted Find history without changing the visible query.
    /// Detach navigation from the old list so the first Up starts at the new
    /// front and Down returns to the current query with its original modes.
    pub fn restore_history(&mut self, entries: impl IntoIterator<Item = SearchHistoryEntry>) {
        self.history.clear();
        self.history_nav_index = None;
        self.history_draft = None;
        for mut entry in entries.into_iter().take(50) {
            entry.query = bound_input_line(&entry.query, MAX_SEARCH_QUERY_BYTES);
            if !entry.query.is_empty() {
                self.history.push_back(entry);
            }
        }
    }

    pub fn clear_projection_diagnostic(&mut self) {
        self.projection_message = None;
        self.hidden_projection_zone = None;
        self.projection_policy_revision = None;
    }

    pub fn projection_diagnostic_is_current(&self, session_id: &str, policy_revision: u64) -> bool {
        self.projection_message.is_some()
            && self.criteria_current()
            && self.results_session_id.as_deref() == Some(session_id)
            && self.projection_policy_revision == Some(policy_revision)
    }

    /// 打开并聚焦搜索。重复调用保持打开，而不是意外切换为关闭。
    pub fn open(&mut self) {
        self.is_open = true;
        self.search_focused = true;
        self.number_draft = None;
    }

    /// 关闭搜索面板
    pub fn close(&mut self) {
        self.copy_feedback = None;
        self.is_open = false;
        self.panel_below = false;
        self.search_focused = false;
        self.number_draft = None;
        self.save_to_history();
        self.history_nav_index = None;
        self.history_draft = None;
        self.history_cache = HistoryCache::default();
    }

    /// Replace the find query. Control characters are dropped and the byte
    /// budget is enforced on a char boundary so the overlay field and history
    /// restore share one contract.
    pub fn set_query(&mut self, query: impl Into<String>) {
        let raw = query.into();
        let bounded = bound_input_line(&raw, MAX_SEARCH_QUERY_BYTES);
        self.copy_needs_edit = bounded != raw;
        if bounded != self.query {
            self.query = bounded;
            self.history_nav_index = None;
            self.history_draft = None;
            self.reset_query_selection();
        }
    }

    fn reset_query_selection(&mut self) {
        self.copy_feedback = None;
        self.number_draft = None;
        // History and its draft can have identical criteria. Treat recall as
        // a fresh search so index zero never inherits a different hit's row.
        self.current_match_index = 0;
        self.current_match_anchor = None;
        self.results_criteria = None;
    }

    /// 移动到下一个匹配项
    pub fn next_match(&mut self) {
        if !self.matches.is_empty() {
            self.current_match_index = (self.current_match_index + 1) % self.matches.len();
        }
    }

    /// 移动到上一个匹配项
    pub fn prev_match(&mut self) {
        if !self.matches.is_empty() {
            self.current_match_index = self
                .current_match_index
                .checked_sub(1)
                .unwrap_or(self.matches.len() - 1);
        }
    }

    /// 保存当前搜索词到历史
    fn save_to_history(&mut self) {
        if self.query.is_empty() || self.copy_needs_edit {
            return;
        }

        // 检查重复
        if self
            .history
            .front()
            .is_some_and(|entry| entry.query == self.query && entry.mode() == self.mode())
        {
            return;
        }

        self.history.push_front(SearchHistoryEntry {
            query: self.query.clone(),
            is_regex: self.use_regex,
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| format!("{}", d.as_secs()))
                .unwrap_or_else(|_| "unknown".to_string()),
        });

        // 限制历史大小
        while self.history.len() > 50 {
            self.history.pop_back();
        }
    }

    /// 从历史中加载前一条
    pub fn history_prev(&mut self) {
        self.detach_edited_history();
        if self.history.is_empty() {
            return;
        }

        let next = match self.history_nav_index {
            Some(idx) if idx + 1 < self.history.len() => idx + 1,
            None => 0,
            _ => return,
        };
        self.restore_history_entry(next);
    }

    /// 从历史中加载后一条
    pub fn history_next(&mut self) {
        self.detach_edited_history();
        if let Some(idx) = self.history_nav_index {
            if idx > 0 {
                self.restore_history_entry(idx - 1);
            } else {
                self.history_nav_index = None;
                if let Some((query, mode, copy_needs_edit)) = self.history_draft.take() {
                    self.copy_needs_edit = copy_needs_edit;
                    self.query = query;
                    self.set_mode(mode);
                } else {
                    self.query.clear();
                }
                self.reset_query_selection();
            }
        }
    }

    fn restore_history_entry(&mut self, idx: usize) {
        let Some(entry) = self.history.get(idx) else {
            return;
        };
        if self.history_nav_index.is_none() {
            self.history_draft = Some((self.query.clone(), self.mode(), self.copy_needs_edit));
        }
        self.query = bound_input_line(&entry.query, MAX_SEARCH_QUERY_BYTES);
        self.copy_needs_edit = self.query != entry.query;
        self.set_mode(entry.mode());
        self.history_nav_index = Some(idx);
        self.reset_query_selection();
    }

    /// The mode buttons edit public flags directly. Treat those edits like
    /// typed text, rather than silently discarding them on the next arrow.
    fn detach_edited_history(&mut self) {
        if self.history_nav_index.is_some_and(|idx| {
            self.history.get(idx).is_none_or(|entry| {
                self.query != bound_input_line(&entry.query, MAX_SEARCH_QUERY_BYTES)
                    || self.mode() != entry.mode()
            })
        }) {
            self.history_nav_index = None;
            self.history_draft = None;
        }
    }
}

/// Convert monotonic UTF-8 byte offsets without rescanning the line prefix
/// for every match. Regex matches are disjoint. For overlapping literals
/// only the start needs a lookup because their scalar count is fixed.
#[derive(Default)]
struct CharOffsetCursor {
    byte: usize,
    character: usize,
}

impl CharOffsetCursor {
    fn advance(&mut self, text: &str, byte: usize) -> usize {
        self.character += text[self.byte..byte].chars().count();
        self.byte = byte;
        self.character
    }
}

/// Consecutive byte-identical overlaps or adjacent hits give a period.
/// If the next suffix repeats, the whole interval is identical, including
/// the lack of an earlier hit. Fall back to the matcher at any gap.
/// Only nonempty literals have this property. In particular, a folded
/// equivalent with different bytes must go through the ordinary matcher.
fn visit_overlapping_literals(
    text: &str,
    mut find: impl FnMut(usize) -> Option<std::ops::Range<usize>>,
    mut visit: impl FnMut(&std::ops::Range<usize>) -> bool,
) -> bool {
    let mut previous = 0..0;
    let mut offset = 0;
    while let Some(mut found) = find(offset) {
        debug_assert!(!found.is_empty());
        if visit(&found) {
            return true;
        }
        if found.start <= previous.end && text[previous.clone()] == text[found.clone()] {
            let period = found.start - previous.start;
            while text[found.end..].starts_with(&text[found.end - period..found.end]) {
                found.start += period;
                found.end += period;
                if visit(&found) {
                    return true;
                }
            }
        }
        offset = text.ceil_char_boundary(found.start + 1);
        previous = found;
    }
    false
}

/// On long rows, rule out exact matches cheaply if their last byte
/// never occurs. Short rows generally cost less to search directly.
fn may_contain_literal_bytes(text: &str, query: &str) -> bool {
    const PREFILTER_BYTES: usize = 256;
    let Some(last) = query.as_bytes().last() else {
        return false;
    };
    text.len() >= query.len()
        && (text.len() < PREFILTER_BYTES
            || query.len() == 1
            || text.as_bytes()[query.len() - 1..].contains(last))
}

/// Only escaped literals belong here. Unicode simple folding may change
/// byte lengths (K → k) but keeps one scalar per query scalar.
struct Literal<'a> {
    query: &'a str,
    folded: Option<&'a FindRegex>,
    whole_word: bool,
    chars: usize,
}

impl<'a> Literal<'a> {
    fn new(query: &'a str, folded: Option<&'a FindRegex>, whole_word: bool) -> Self {
        Self {
            query,
            folded,
            whole_word,
            chars: query.chars().count(),
        }
    }

    fn find_range(&self, text: &str, byte: usize) -> Option<std::ops::Range<usize>> {
        match self.folded {
            Some(regex) => regex
                .find(Input::new(text).range(byte..))
                .map(|found| found.range()),
            None => {
                let start = byte + text[byte..].find(self.query)?;
                Some(start..start + self.query.len())
            }
        }
    }
}

/// Align to stable line IDs so appending or evicting one row does not
/// invalidate the rest of history. Never cache text, matches or live rows.
const HISTORY_GROUP: usize = 64;

#[derive(Clone, Debug, Default)]
struct HistoryCache {
    epoch: u64,
    end: u64,
    rich: bool,
    // Native annotation flags, newest first. Independent of the query.
    rows: VecDeque<Option<bool>>,
    // First absolute line ID -> exact UTF-8 cost of a complete group
    // without hits for the current query and mode.
    misses: std::collections::HashMap<u64, usize>,
}

impl HistoryCache {
    fn prepare(&mut self, terminal: &TerminalState) -> bool {
        let Some(epoch) = terminal.find_scrollback_epoch() else {
            *self = Self::default();
            return false;
        };
        let end = terminal.total_lines_scrolled;
        let retained = terminal.scrollback.len();
        let rich = terminal.native_grapheme_model_enabled();
        if self.epoch != epoch || end < self.end || self.rich != rich {
            self.rows.clear();
            self.misses.clear();
        } else {
            let first = end.saturating_sub(retained as u64);
            self.misses.retain(|&start, _| start >= first);
            let added = usize::try_from(end - self.end).unwrap_or(usize::MAX);
            self.rows.truncate(retained.saturating_sub(added));
            if !self.rows.is_empty() {
                for _ in 0..added {
                    self.rows.push_front(None);
                }
            }
        }
        self.epoch = epoch;
        self.rich = rich;
        self.end = end;
        true
    }

    fn row(&mut self, offset: usize, line: &ScrollbackLine) -> bool {
        if offset >= self.rows.len() {
            self.rows.resize(offset + 1, None);
        }
        *self.rows[offset].get_or_insert_with(|| Self::contains_clusters(line))
    }

    fn contains_clusters(line: &ScrollbackLine) -> bool {
        // RetainedRow charges the row, backing storage and any annotation
        // owner. An encoded payload larger than the whole row must live
        // out of line. If it accounts for all backing bytes, there cannot
        // be a separate annotation. Smaller payloads could be inline, so
        // only skip those if the row has no backing storage at all.
        let row = size_of::<ScrollbackLine>();
        let charged = line.retained_bytes();
        if charged == row {
            return false;
        }
        let encoded = line.search_encoded_bytes();
        if encoded > row && charged == row + encoded {
            return false;
        }
        (0..line.reflow_content_len())
            .any(|column| NativeRichRow::retained_cluster(line, column).is_some())
    }
}

/// Reuse one text buffer and one scalar-to-column map across live and
/// archived rows. Every scalar of an original cluster points to its head.
#[derive(Default)]
struct SearchRow {
    text: String,
    columns: Vec<usize>,
}

impl SearchRow {
    fn padding(cell: &TerminalCell) -> bool {
        cell.character == ' '
            && cell.background == crate::terminal::Color::Default
            && !cell.flags.wide()
            && !cell.flags.wide_continuation()
    }

    fn push(&mut self, column: usize, cell: &TerminalCell, cluster: Option<&str>) {
        if cell.flags.wide_continuation() {
            return;
        }
        if let Some(text) = cluster {
            self.text.push_str(text);
            self.columns
                .extend(std::iter::repeat_n(column, text.chars().count()));
        } else {
            self.text.push(cell.character);
            self.columns.push(column);
        }
    }

    fn load_live(&mut self, terminal: &TerminalState, row: usize, cells: &[TerminalCell]) -> usize {
        self.text.clear();
        self.columns.clear();
        let absolute = terminal.scrollback.len() + row;
        let rich = terminal.native_grapheme_model_enabled();
        let cluster = |column| {
            if rich {
                terminal.native_cluster_at(absolute, column)
            } else {
                None
            }
        };
        let mut width = cells.len();
        while width > 0 && Self::padding(&cells[width - 1]) && cluster(width - 1).is_none() {
            width -= 1;
        }
        self.text.reserve(width);
        self.columns.reserve(width);
        for (column, cell) in cells[..width].iter().enumerate() {
            self.push(column, cell, cluster(column));
        }
        width
    }

    fn load_history(&mut self, line: &ScrollbackLine, rich: bool) -> usize {
        self.text.clear();
        self.columns.clear();
        let mut end = (0, 0, 0);
        let mut append = |column, cell: TerminalCell| {
            let cluster = if rich {
                NativeRichRow::retained_cluster(line, column)
            } else {
                None
            };
            self.push(column, &cell, cluster);
            // Match searchable_line_text: foreground alone doesn't make
            // padding searchable, but a wide continuation extends the span.
            if cluster.is_some() || !Self::padding(&cell) {
                end = (self.text.len(), self.columns.len(), column + 1);
            }
        };
        let mut visited = 0;
        line.visit_search_cells(|column, cell| {
            append(column, cell);
            visited = column + 1;
        });
        // The codec can omit trailing spaces. An annotation on such a space
        // extends the retained geometry even when no cell bytes were stored.
        if rich {
            for column in visited..line.reflow_content_len() {
                append(column, TerminalCell::default());
            }
        }
        self.text.truncate(end.0);
        self.columns.truncate(end.1);
        end.2
    }
}

/// Word boundaries see through a soft wrap, even though a single Find
/// highlight still fits one physical row. Rows arrive newest first, so the
/// following character is already known. Inspect the preceding row lazily
/// and only for a match at byte zero.
#[derive(Default)]
struct WordEdges<'a> {
    previous: Option<(&'a TerminalState, usize)>,
    next_is_word: bool,
}

impl WordEdges<'_> {
    fn wrap_width(terminal: &TerminalState, row: usize) -> Option<usize> {
        if terminal.absolute_row_is_wrapped(row) != Some(true) {
            return None;
        }
        if let Some(line) = terminal.scrollback.get(row) {
            return Some(
                line.synthetic_margin_gap()
                    .unwrap_or_else(|| line.columns()),
            );
        }
        let grid = &terminal.vt.screen.grid;
        let index = row - terminal.scrollback.len();
        let gap = grid.wrap_margin(index) == jterm_engine::WrapMargin::SyntheticGap;
        grid.row_slice(index)?.len().checked_sub(usize::from(gap))
    }

    fn previous_char(terminal: &TerminalState, row: usize) -> Option<char> {
        let last = Self::wrap_width(terminal, row)?.checked_sub(1)?;
        let (head, ch) = if let Some(line) = terminal.scrollback.get(row) {
            // No allocation or full decompression for ordinary text.
            if let crate::terminal::ScrollbackContent::Plain(..) = line.content() {
                let (text, _, width) = line.search_text();
                (
                    last,
                    if width > last {
                        text.chars().next_back()
                    } else {
                        None
                    },
                )
            } else {
                // A missing final cell is implicit padding. Do not pick up
                // the cluster of an earlier glyph before a printed space.
                let mut tail = (last, None);
                line.visit_search_cells(|col, cell| {
                    if col + usize::from(cell.flags.wide()) == last
                        && !cell.flags.wide_continuation()
                    {
                        tail = (col, Some(cell.character));
                    }
                });
                tail
            }
        } else {
            let grid = &terminal.vt.screen.grid;
            let cells = grid.row_slice(row - terminal.scrollback.len())?;
            let col = last.checked_sub(usize::from(cells[last].flags.wide_continuation()))?;
            (col, Some(cells[col].character))
        };
        terminal
            .native_cluster_at(row, head)
            .and_then(|s| s.chars().next_back())
            .or(ch)
    }

    fn previous_is_word(&self) -> bool {
        self.previous
            .and_then(|(terminal, row)| Self::previous_char(terminal, row))
            .is_some_and(crate::search_replace::is_word_char)
    }

    fn allows(&self, start: usize, end: usize, len: usize) -> bool {
        !(self.next_is_word && end == len || start == 0 && self.previous_is_word())
    }

    /// Exclude illegal edge positions before regex alternation chooses a
    /// branch. A bounded Input preserves the real row context for ^, $, and
    /// Unicode boundaries. Slicing the haystack would create false anchors.
    fn regex_input<'a>(&self, text: &'a str) -> Option<Input<'a>> {
        let start = if self.previous_is_word() {
            text.chars().next()?.len_utf8()
        } else {
            0
        };
        let end = if self.next_is_word {
            text.len() - text.chars().next_back()?.len_utf8()
        } else {
            text.len()
        };
        (start <= end).then(|| Input::new(text).span(start..end))
    }
}

/// 搜索引擎（用于在完整终端缓冲区中进行搜索）
pub struct SearchEngine;

impl SearchEngine {
    /// Search recent rows first so live output remains searchable within the
    /// budget. Results use monotonic line ids and remain in buffer order.
    #[allow(dead_code)] // Stateless library API. The native window reuses its history cache.
    pub fn search(
        terminal: &crate::terminal::TerminalState,
        query: &str,
        use_regex: bool,
        case_sensitive: bool,
        regex_cache: &mut Option<RegexCache>,
    ) -> (Vec<SearchMatch>, Option<String>, bool) {
        Self::search_with_scan_budget(
            terminal,
            query,
            SearchMode {
                use_regex,
                case_sensitive,
                whole_word: false,
            },
            regex_cache,
            MAX_SEARCH_SCAN_BYTES,
            None,
        )
    }

    fn search_with_scan_budget(
        terminal: &crate::terminal::TerminalState,
        query: &str,
        mode: SearchMode,
        regex_cache: &mut Option<RegexCache>,
        scan_budget: usize,
        history: Option<&mut HistoryCache>,
    ) -> (Vec<SearchMatch>, Option<String>, bool) {
        if query.is_empty() {
            return (Vec::new(), None, false);
        }
        if query.len() > MAX_SEARCH_QUERY_BYTES {
            return (
                Vec::new(),
                Some(format!(
                    "Query exceeds {MAX_SEARCH_QUERY_BYTES} UTF-8 bytes"
                )),
                false,
            );
        }
        if query.chars().any(char::is_control) || contains_spoofing_or_replacement(query) {
            return (
                Vec::new(),
                Some("Query contains control or visual-spoofing characters".to_string()),
                false,
            );
        }

        let (mut matches, error, truncated) = if mode.use_regex {
            Self::search_regex(terminal, query, mode, regex_cache, scan_budget, history)
        } else {
            Self::search_plaintext(terminal, query, mode, regex_cache, scan_budget, history)
        };
        // Scanning starts with the newest row, but each row is matched from
        // left to right. Restore the usual row and column order for navigation.
        matches.reverse();
        for row in matches.chunk_by_mut(|a, b| a.line_id == b.line_id) {
            row.reverse();
        }
        (matches, error, truncated)
    }

    fn compile_find(query: &str, mode: SearchMode) -> Result<FindRegex, String> {
        let owned;
        let pattern = if !mode.use_regex {
            owned = regex::escape(query);
            &owned
        } else if mode.whole_word {
            owned = crate::search_replace::whole_word_pattern(query)?;
            &owned
        } else {
            query
        };
        // Use the same engine and memory limits as regex::Regex, with
        // explicit search spans for whole words at soft wraps.
        FindRegex::builder()
            .configure(
                FindRegex::config()
                    .nfa_size_limit(Some(10 * (1 << 20)))
                    .hybrid_cache_capacity(2 * (1 << 20)),
            )
            .syntax(syntax::Config::new().case_insensitive(!mode.case_sensitive))
            .build(pattern)
            .map_err(|error| match error.syntax_error() {
                Some(detail) => safe_regex_error(detail),
                None => safe_regex_error(error),
            })
    }

    fn cached_regex<'a>(
        cache: &'a mut Option<RegexCache>,
        query: &str,
        mode: SearchMode,
    ) -> Result<&'a FindRegex, String> {
        if cache
            .as_ref()
            .is_none_or(|c| c.query != query || c.mode != mode)
        {
            let compiled = Self::compile_find(query, mode);
            *cache = Some(RegexCache {
                query: query.to_owned(),
                mode,
                compiled,
            });
        }
        cache
            .as_ref()
            .expect("cache was just rebuilt")
            .compiled
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Visit the live grid and then retained history, newest rows first.
    /// Plain history rows without cluster annotations lend their strings.
    fn for_each_line(
        terminal: &crate::terminal::TerminalState,
        scan_budget: usize,
        history: Option<&mut HistoryCache>,
        whole_word: bool,
        matches: &mut Vec<SearchMatch>,
        mut f: impl FnMut(
            &mut Vec<SearchMatch>,
            u64,
            &str,
            Option<&[usize]>,
            usize,
            WordEdges<'_>,
        ) -> bool,
    ) -> bool {
        let mut next = None;
        let mut edges = |row: usize, text: &str, width: usize| {
            if !whole_word {
                return WordEdges::default();
            }
            let next_is_word = WordEdges::wrap_width(terminal, row) == Some(width)
                && next.is_some_and(crate::search_replace::is_word_char);
            next = text.chars().next();
            let previous = row
                .checked_sub(1)
                .filter(|&r| r >= terminal.scrollback.len() || !terminal.is_alt_buffer())
                .map(|r| (terminal, r));
            WordEdges {
                previous,
                next_is_word,
            }
        };
        let mut scanned = 0usize;
        let mut scratch = SearchRow::default();
        for (line_idx, line) in terminal.vt.screen.grid.iter().enumerate().rev() {
            if scanned >= scan_budget {
                return true;
            }
            let total_cols = scratch.load_live(terminal, line_idx, line);
            scanned = scanned.saturating_add(scratch.text.len());
            if f(
                matches,
                terminal
                    .total_lines_scrolled
                    .saturating_add(line_idx as u64),
                &scratch.text,
                Some(&scratch.columns),
                total_cols,
                edges(
                    terminal.scrollback.len() + line_idx,
                    &scratch.text,
                    total_cols,
                ),
            ) {
                return true;
            }
        }

        if terminal.is_alt_buffer() {
            return false;
        }
        let rich = terminal.native_grapheme_model_enabled();
        let mut history = history.and_then(|cache| cache.prepare(terminal).then_some(cache));
        let mut end = terminal.scrollback.len();
        let first_line_id = terminal.total_lines_scrolled.saturating_sub(end as u64);
        while end > 0 {
            let newest = first_line_id.saturating_add(end as u64 - 1);
            let start = end.saturating_sub((newest % HISTORY_GROUP as u64) as usize + 1);
            let group_id = first_line_id.saturating_add(start as u64);
            // Word checks can depend on an evicted or still mutable neighbor.
            // If the budget ends in this group, scan it normally to preserve
            // the exact truncation boundary (including empty rows).
            let cacheable = !whole_word && end - start == HISTORY_GROUP;
            if cacheable {
                if let Some(&bytes) = history
                    .as_ref()
                    .and_then(|cache| cache.misses.get(&group_id))
                {
                    if bytes < scan_budget.saturating_sub(scanned) {
                        scanned += bytes;
                        end = start;
                        continue;
                    }
                }
            }
            let before = (matches.len(), scanned);
            for line_idx in (start..end).rev() {
                if scanned >= scan_budget {
                    return true;
                }
                let compressed = &terminal.scrollback[line_idx];
                let has_clusters = rich
                    && match &mut history {
                        Some(cache) => {
                            cache.row(terminal.scrollback.len() - line_idx - 1, compressed)
                        }
                        None => HistoryCache::contains_clusters(compressed),
                    };
                let plain;
                let (line_str, col_map, total_cols) = match compressed.content() {
                    crate::terminal::ScrollbackContent::Plain(..) if !has_clusters => {
                        let (text, _, width) = compressed.search_text();
                        plain = text;
                        (plain.as_ref(), None, width)
                    }
                    _ => {
                        let width = scratch.load_history(compressed, has_clusters);
                        (
                            scratch.text.as_str(),
                            Some(scratch.columns.as_slice()),
                            width,
                        )
                    }
                };
                scanned = scanned.saturating_add(line_str.len());
                if f(
                    matches,
                    first_line_id.saturating_add(line_idx as u64),
                    line_str,
                    col_map,
                    total_cols,
                    edges(line_idx, line_str, total_cols),
                ) {
                    return true;
                }
            }
            if cacheable && before.0 == matches.len() {
                if let Some(cache) = &mut history {
                    cache.misses.insert(group_id, scanned - before.1);
                }
            }
            end = start;
        }

        false
    }

    /// 字符索引 → 网格列号。col_map 为 None 表示恒等映射(Plain 行只含
    /// 窄字符,每个字符恰好占一列);越界统一落到 total_cols。
    fn column_of(col_map: Option<&[usize]>, total_cols: usize, char_idx: usize) -> usize {
        match col_map {
            Some(map) => map.get(char_idx).copied().unwrap_or(total_cols),
            None => char_idx.min(total_cols),
        }
    }

    fn append_match(
        matches: &mut Vec<SearchMatch>,
        line_id: u64,
        col_map: Option<&[usize]>,
        total_cols: usize,
        mut chars: std::ops::Range<usize>,
    ) -> bool {
        if let Some(columns) = col_map {
            // End a partial-cluster hit after its last cell, including a
            // wide tail. An empty regex hit has no position inside a cell.
            while chars.end > 0
                && chars.end < columns.len()
                && columns[chars.end] == columns[chars.end - 1]
            {
                if chars.is_empty() {
                    return false;
                }
                chars.end += 1;
            }
        }
        let hit = SearchMatch {
            line_id,
            col_start: Self::column_of(col_map, total_cols, chars.start),
            col_end: Self::column_of(col_map, total_cols, chars.end),
        };
        // Regex '.' can match every scalar of a single glyph. Navigating
        // repeatedly to exactly the same terminal span is not useful.
        if matches.last() != Some(&hit) {
            matches.push(hit);
        }
        matches.len() >= MAX_SEARCH_MATCHES
    }

    /// 普通文本搜索
    fn search_plaintext(
        terminal: &crate::terminal::TerminalState,
        query: &str,
        mode: SearchMode,
        regex_cache: &mut Option<RegexCache>,
        scan_budget: usize,
        history: Option<&mut HistoryCache>,
    ) -> (Vec<SearchMatch>, Option<String>, bool) {
        let mut matches = Vec::new();

        let folded = if mode.case_sensitive {
            None
        } else {
            match Self::cached_regex(regex_cache, query, mode) {
                Ok(regex) => Some(regex),
                Err(error) => return (matches, Some(error), false),
            }
        };
        let literal = Literal::new(query, folded, mode.whole_word);
        let truncated = Self::for_each_line(
            terminal,
            scan_budget,
            history,
            mode.whole_word,
            &mut matches,
            |matches, line_id, line_str, col_map, total_cols, edges| {
                Self::append_literal_matches(
                    matches, line_id, line_str, col_map, total_cols, &literal, edges,
                )
            },
        );
        (matches, None, truncated)
    }

    fn append_literal_matches(
        matches: &mut Vec<SearchMatch>,
        line_id: u64,
        line_str: &str,
        col_map: Option<&[usize]>,
        total_cols: usize,
        literal: &Literal<'_>,
        edges: WordEdges<'_>,
    ) -> bool {
        // Unicode folding can change the bytes and their length (K vs k).
        if literal.folded.is_none() && !may_contain_literal_bytes(line_str, literal.query) {
            return false;
        }
        let mut starts = CharOffsetCursor::default();
        visit_overlapping_literals(
            line_str,
            |byte| literal.find_range(line_str, byte),
            |found| {
                if literal.whole_word
                    && (!crate::search_replace::is_whole_word(line_str, found.start, found.end)
                        || !edges.allows(found.start, found.end, line_str.len()))
                {
                    return false;
                }
                let start_char = starts.advance(line_str, found.start);
                Self::append_match(
                    matches,
                    line_id,
                    col_map,
                    total_cols,
                    start_char..start_char + literal.chars,
                )
            },
        )
    }

    /// 正则表达式搜索
    fn search_regex(
        terminal: &crate::terminal::TerminalState,
        pattern: &str,
        mode: SearchMode,
        regex_cache: &mut Option<RegexCache>,
        scan_budget: usize,
        history: Option<&mut HistoryCache>,
    ) -> (Vec<SearchMatch>, Option<String>, bool) {
        let mut matches = Vec::new();

        let regex = match Self::cached_regex(regex_cache, pattern, mode) {
            Ok(regex) => regex,
            Err(e) => return (Vec::new(), Some(e), false),
        };
        let truncated = Self::for_each_line(
            terminal,
            scan_budget,
            history,
            mode.whole_word,
            &mut matches,
            |matches, line_id, line_str, col_map, total_cols, edges| {
                Self::append_regex_matches(
                    matches, line_id, line_str, col_map, total_cols, regex, edges,
                )
            },
        );
        (matches, None, truncated)
    }

    fn append_regex_matches(
        matches: &mut Vec<SearchMatch>,
        line_id: u64,
        line_str: &str,
        col_map: Option<&[usize]>,
        total_cols: usize,
        regex: &FindRegex,
        edges: WordEdges<'_>,
    ) -> bool {
        let mut cursor = CharOffsetCursor::default();
        let Some(input) = edges.regex_input(line_str) else {
            return false;
        };
        for mat in regex.find_iter(input) {
            let start_char = cursor.advance(line_str, mat.start());
            let end_char = cursor.advance(line_str, mat.end());
            if Self::append_match(matches, line_id, col_map, total_cols, start_char..end_char) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn closing_find_restores_the_default_overlay_position() {
        let mut state = super::SearchState::new();
        state.is_open = true;
        state.panel_below = true;
        state.close();
        assert!(!state.panel_below);
    }

    #[test]
    fn dense_overlaps_reuse_the_suffix_and_resume_after_a_gap() {
        for (unit, repeats) in [("界", 1), ("ab", 1), ("界", 64), ("ab", 64), ("🙂x", 64)] {
            let text = format!("{}◇{}", unit.repeat(256), unit.repeat(256));
            let query = unit.repeat(repeats);
            let mut probes = 0;
            let mut starts = Vec::new();
            let stopped = visit_overlapping_literals(
                &text,
                |offset| {
                    probes += 1;
                    let start = offset + text[offset..].find(&query)?;
                    Some(start..start + query.len())
                },
                |hit| {
                    starts.push(hit.start);
                    false
                },
            );
            assert!(!stopped);
            let expected: Vec<_> = text
                .char_indices()
                .filter_map(|(byte, _)| text[byte..].starts_with(&query).then_some(byte))
                .collect();
            assert_eq!(starts, expected);
            // Two probes per run and one final miss.
            assert_eq!(probes, 5);
        }
    }

    #[test]
    fn folded_literals_can_match_shorter_rows_and_different_final_bytes() {
        let regex = SearchEngine::compile_find("KK", SearchMode::default()).unwrap();
        let literal = Literal::new("KK", Some(&regex), false);
        for text in ["kk".to_string(), "k".repeat(300)] {
            let mut matches = Vec::new();
            assert!(!SearchEngine::append_literal_matches(
                &mut matches,
                1,
                &text,
                None,
                text.len(),
                &literal,
                WordEdges::default(),
            ));
            assert_eq!(matches.len(), text.len() - 1);
            assert_eq!(matches.last().unwrap().col_end, text.len());
        }
    }

    #[test]
    fn monotonic_offsets_match_prefix_counts_with_unicode_and_repeated_positions() {
        let text = "a雪İK界e\u{301}";
        let mut cursor = CharOffsetCursor::default();
        for byte in text
            .char_indices()
            .map(|(byte, _)| byte)
            .chain([text.len()])
        {
            for _ in 0..2 {
                assert_eq!(cursor.advance(text, byte), text[..byte].chars().count());
            }
        }
    }

    #[test]
    fn incremental_match_columns_preserve_unicode_overlap_and_zero_width_results() {
        let text = "雪İiKkKKKKKkKkΣς aaAa 界界界界界 e\u{301}";
        // Exercise nonidentity terminal columns as well as plain scrollback.
        let columns: Vec<usize> = (0..text.chars().count()).map(|n| n * 2).collect();
        let total = text.chars().count() * 2;
        let expected_match = |start: usize, end: usize| SearchMatch {
            line_id: 17,
            col_start: SearchEngine::column_of(
                Some(&columns),
                total,
                text[..start].chars().count(),
            ),
            col_end: SearchEngine::column_of(Some(&columns), total, text[..end].chars().count()),
        };
        for query in ["a", "aa", "界界", "k", "kk", "Kk", "σ", "i", "e\u{301}"] {
            for sensitive in [false, true] {
                let regex = regex::RegexBuilder::new(&regex::escape(query))
                    .case_insensitive(!sensitive)
                    .build()
                    .unwrap();
                let mut expected = Vec::new();
                let mut byte = 0;
                while let Some(found) = regex.find_at(text, byte) {
                    expected.push(expected_match(found.start(), found.end()));
                    byte = found.start() + text[found.start()..].chars().next().unwrap().len_utf8();
                }
                let mut actual = Vec::new();
                let folded = SearchEngine::compile_find(query, SearchMode::default()).unwrap();
                let truncated = SearchEngine::append_literal_matches(
                    &mut actual,
                    17,
                    text,
                    Some(&columns),
                    total,
                    &Literal::new(query, (!sensitive).then_some(&folded), false),
                    WordEdges::default(),
                );
                assert!(!truncated);
                assert_eq!(actual, expected, "query={query:?} sensitive={sensitive}");
            }
        }
        for pattern in ["", "^|$", r"\w+", "a?", "(?:界|a)+", "雪|İi|k"] {
            let regex = regex::Regex::new(pattern).unwrap();
            let expected: Vec<_> = regex
                .find_iter(text)
                .map(|found| expected_match(found.start(), found.end()))
                .collect();
            let mut actual = Vec::new();
            assert!(!SearchEngine::append_regex_matches(
                &mut actual,
                17,
                text,
                Some(&columns),
                total,
                &FindRegex::new(pattern).unwrap(),
                WordEdges::default(),
            ));
            assert_eq!(actual, expected, "pattern={pattern:?}");
        }
    }

    #[test]
    fn dense_matches_retain_the_existing_result_limit() {
        let text = "a".repeat(MAX_SEARCH_MATCHES * 2);
        let regex = FindRegex::new("a").unwrap();
        for mode in 0..3 {
            let mut actual = Vec::new();
            let truncated = match mode {
                0 | 1 => SearchEngine::append_literal_matches(
                    &mut actual,
                    4,
                    &text,
                    None,
                    text.len(),
                    &Literal::new("a", (mode == 1).then_some(&regex), false),
                    WordEdges::default(),
                ),
                _ => SearchEngine::append_regex_matches(
                    &mut actual,
                    4,
                    &text,
                    None,
                    text.len(),
                    &regex,
                    WordEdges::default(),
                ),
            };
            assert!(truncated);
            assert_eq!(actual.len(), MAX_SEARCH_MATCHES);
            for (column, found) in actual.iter().enumerate() {
                assert_eq!(
                    *found,
                    SearchMatch {
                        line_id: 4,
                        col_start: column,
                        col_end: column + 1
                    }
                );
            }
        }
    }

    #[test]
    fn find_paint_rejects_overwrites_and_held_frames_without_forcing_a_rescan() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle");
        let mut state = SearchState::new();
        state.open();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        let held = terminal.get_grid_version();
        assert!(state.can_present(&terminal, 0, "one", held));
        terminal.process_batch(b"\rhidden");
        let current = terminal.get_grid_version();
        assert!(!state.can_present(&terminal, 0, "one", current));
        assert!(!state.can_present(&terminal, 0, "one", held));
        assert_eq!(state.matches.len(), 1);
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        assert!(state.matches.is_empty());
        terminal.process_batch(b"\rneedle");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        assert!(!state.can_present(&terminal, 0, "one", held));
        assert!(state.can_present(&terminal, 0, "one", terminal.get_grid_version()));
    }

    #[test]
    fn find_paint_requires_the_same_pane_and_query() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle");
        let version = terminal.get_grid_version();
        let mut state = SearchState::new();
        state.open();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 1, "one", 0);
        assert!(state.can_present(&terminal, 1, "one", version));
        assert!(!state.can_present(&terminal, 0, "one", version));
        assert!(!state.can_present(&terminal, 1, "other", version));
        state.case_sensitive = true;
        assert!(!state.can_present(&terminal, 1, "one", version));
        state.case_sensitive = false;
        state.close();
        assert!(!state.can_present(&terminal, 1, "one", version));
    }

    #[test]
    fn find_tracks_a_moved_wide_hit_and_rejects_its_replacement_at_the_same_columns() {
        let mut terminal = crate::terminal::TerminalState::new(24, 5);
        terminal.process_batch("甲界\r\n乙界\r\n丙界".as_bytes());
        let mut state = SearchState::new();
        state.set_query("界");
        state.refresh_for_terminal(&terminal, 0, "one", 4);
        state.navigate_in_terminal(&terminal, 0, "one", 4, false);
        let original = terminal.raw_row_id_at_absolute(1).unwrap();
        // Insert a blank row above 乙界, then delete 乙界. 丙界 now occupies
        // exactly the same cells; a stale reveal must not follow it.
        terminal.process_batch(b"\x1b[2;1H\x1b[L");
        assert_eq!(terminal.raw_row_id_at_absolute(2), Some(original));
        let moved = state.validated_match(&terminal, 0, "one", 4).unwrap();
        assert_eq!((moved.line_id, moved.col_start, moved.col_end), (2, 2, 4));
        state.hidden_projection_zone = Some(7);
        state.projection_policy_revision = Some(4);
        terminal.process_batch(b"\x1b[3;1H\x1b[M");
        assert_ne!(terminal.raw_row_id_at_absolute(2), Some(original));
        assert_eq!(state.validated_match(&terminal, 0, "one", 4), None);
        assert_eq!(state.hidden_projection_zone, None);
        assert_eq!(state.matches.len(), 2);
        state.navigate_in_terminal(&terminal, 0, "one", 4, false);
        assert_eq!(state.current_match_index, 0);
    }

    #[test]
    fn background_refresh_does_not_select_or_reveal_a_fallback_until_navigation() {
        for previous in [false, true] {
            let mut terminal = crate::terminal::TerminalState::new(24, 5);
            terminal.process_batch("甲界\r\n乙界\r\n丙界".as_bytes());
            let mut state = SearchState::new();
            state.set_query("界");
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            state.navigate_in_terminal(&terminal, 0, "one", 0, false);
            assert_eq!(state.match_count_label(), "2/3");
            terminal.process_batch(b"\x1b[2;1H\x1b[M");
            // A deferred refresh can run before a block fold asks to reveal
            // the selection. Further output must not promote index zero.
            for revision in [1, 2] {
                assert!(!state.refresh_for_terminal(&terminal, 0, "one", revision));
                assert_eq!(state.current_match(), None);
                assert_eq!(state.match_count_label(), "0/2");
                assert_eq!(
                    state.validated_match(&terminal, 0, "one", revision + 1),
                    None
                );
                terminal.process_batch(b"\x1b[4;1Hfiller");
            }
            state.navigate_in_terminal(&terminal, 0, "one", 3, previous);
            let expected = state.matches[usize::from(previous)];
            assert_eq!(state.current_match(), Some(expected));
            assert_eq!(
                state.validated_match(&terminal, 0, "one", 3),
                Some(expected)
            );
            assert_eq!(
                state.match_count_label(),
                if previous { "2/2" } else { "1/2" }
            );
        }
    }

    #[test]
    fn find_does_not_carry_a_hit_between_identical_primary_and_alternate_screens() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch("甲界\r\n乙界".as_bytes());
        let mut state = SearchState::new();
        state.set_query("界");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        terminal.process_batch("\x1b[?1049h\x1b[H甲界\r\n乙界".as_bytes());
        assert!(terminal.is_alt_buffer());
        assert_eq!(state.validated_match(&terminal, 0, "one", 0), None);
        state.navigate_in_terminal(&terminal, 0, "one", 0, true);
        assert_eq!(state.current_match_index, 1);
        terminal.process_batch(b"\x1b[?1049l");
        assert!(!terminal.is_alt_buffer());
        assert_eq!(state.validated_match(&terminal, 0, "one", 0), None);
        assert_eq!(state.matches.len(), 2);
    }

    #[test]
    fn reveal_revalidates_the_chosen_match_without_following_a_replacement() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle A\r\nneedle B");
        let mut state = SearchState::new();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "one", 4);
        let chosen = state.matches[0];
        state.projection_message = Some("hidden".into());
        state.hidden_projection_zone = Some(7);
        state.projection_policy_revision = Some(4);
        terminal.process_batch(b"\r\nneedle C");
        assert_eq!(state.validated_match(&terminal, 0, "one", 4), Some(chosen));
        assert_eq!(state.hidden_projection_zone, Some(7));
        terminal.process_batch(b"\x1b[1;1H\x1b[2Kgone");
        assert_eq!(state.validated_match(&terminal, 0, "one", 4), None);
        assert_eq!(state.matches.len(), 2);
        assert_eq!(state.hidden_projection_zone, None);
        state.navigate_in_terminal(&terminal, 0, "one", 4, false);
        assert_eq!(state.current_match_index, 0);
    }

    #[test]
    fn navigation_rechecks_the_query_even_when_grid_and_coordinates_are_unchanged() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle NEEDLE needle");
        let mut state = SearchState::new();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "one", 4);
        assert_eq!(state.matches.len(), 3);
        state.case_sensitive = true;
        state.navigate_in_terminal(&terminal, 0, "one", 4, false);
        assert_eq!(state.matches.len(), 2);
        assert_eq!(state.current_match_index, 0);
        state.set_query("not present");
        state.navigate_in_terminal(&terminal, 0, "one", 4, true);
        assert!(state.matches.is_empty());
    }

    #[test]
    fn live_navigation_refreshes_deleted_match_before_the_debounce_tick() {
        for previous in [false, true] {
            let mut terminal = crate::terminal::TerminalState::new(24, 4);
            terminal.process_batch(b"needle A\r\nneedle B\r\nneedle C");
            let mut state = SearchState::new();
            state.set_query("needle");
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            let old_matches = state.matches.clone();
            assert_eq!(old_matches.len(), 3);
            // The selected first match disappears while two matches survive.
            terminal.process_batch(b"\x1b[1;1H\x1b[2Kgone");
            assert_eq!(state.matches.len(), 3, "no timer/frame refreshed yet");
            state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
            assert_eq!(state.matches.len(), 2);
            assert_eq!(
                state.matches.get(state.current_match_index).copied(),
                Some(old_matches[if previous { 2 } else { 1 }]),
                "a missing cursor lands at the direction's edge without skipping it"
            );
            assert_eq!(state.query, "needle");
        }
    }

    #[test]
    fn navigation_enters_at_the_edge_after_a_live_refresh_evicts_the_current_hit() {
        for previous in [false, true] {
            let mut terminal = crate::terminal::TerminalState::new(24, 4);
            terminal.set_max_scrollback(3);
            terminal.process_batch(
                b"needle A\r\nneedle B\r\nneedle C\r\nfiller\r\nfiller\r\nfiller\r\n",
            );
            let mut state = SearchState::new();
            state.set_query("needle");
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            assert_eq!(state.matches.len(), 3);
            let survivors = state.matches[1..].to_vec();

            terminal.process_batch(b"new filler\r\n");
            assert!(!state.refresh_for_terminal(&terminal, 0, "one", 0));
            assert_eq!(state.matches, survivors);
            for expected in [usize::from(previous), usize::from(!previous)] {
                state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
                assert_eq!(
                    state.matches[state.current_match_index],
                    survivors[expected]
                );
            }
        }
    }

    #[test]
    fn live_navigation_preserves_surviving_match_and_rejects_other_session_coordinates() {
        for previous in [false, true] {
            let mut terminal = crate::terminal::TerminalState::new(24, 4);
            terminal.process_batch(b"needle A\r\nneedle B");
            let mut state = SearchState::new();
            state.set_query("needle");
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            terminal.process_batch(b"\r\nneedle C");
            state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
            assert_eq!(state.matches.len(), 3);
            assert_eq!(
                state.current_match_index,
                if previous { 2 } else { 1 },
                "a surviving cursor moves exactly once"
            );

            let mut other = crate::terminal::TerminalState::new(24, 4);
            other.process_batch(b"needle X\r\nneedle Y");
            // The other session deliberately reuses the same raw row/column IDs.
            state.navigate_in_terminal(&other, 0, "two", 0, previous);
            assert_eq!(state.matches.len(), 2);
            assert_eq!(state.current_match_index, usize::from(previous));
        }
    }

    #[test]
    fn live_navigation_drops_erased_matches_and_refreshes_after_resize() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle");
        let mut state = SearchState::new();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        terminal.process_batch(b"\r\x1b[2Kgone");
        let previous = false;
        state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
        assert!(state.matches.is_empty());
        assert_eq!(state.matches.get(state.current_match_index).copied(), None);

        terminal.process_batch(b"\r\x1b[2Kneedle");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        terminal.on_resize(16, 6);
        state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
        assert_eq!(state.matches.len(), 1);
        assert!(state
            .matches
            .get(state.current_match_index)
            .copied()
            .is_some());
    }

    #[test]
    fn first_navigation_keeps_an_unseen_hit_and_advances_from_a_visible_one() {
        use crate::terminal::{HistoryProjection, TerminalState};
        for padding in [0, 5, 384] {
            let mut terminal = TerminalState::new(40, 4);
            terminal.set_max_scrollback(512);
            terminal.process_batch(
                format!(
                    "第一命中\r\n第二命中\r\n{}第三命中",
                    "filler\r\n".repeat(padding)
                )
                .as_bytes(),
            );
            let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
            let offset = terminal.scroll_offset;
            for previous in [false, true] {
                let mut state = SearchState::new();
                state.open();
                state.set_query("命中");
                state.refresh_preview(&terminal, 0, "one", 0, Some(&viewport));
                assert_eq!(terminal.scroll_offset, offset);
                assert_eq!(state.matches.len(), 3);
                assert_eq!(state.current_match().is_some(), padding == 0);
                let first = if previous {
                    2
                } else {
                    usize::from(padding == 0)
                };
                state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
                assert_eq!(state.current_match(), Some(state.matches[first]));
                state.navigate_in_terminal(&terminal, 0, "one", 0, previous);
                let second = (first + if previous { 2 } else { 1 }) % 3;
                assert_eq!(state.current_match(), Some(state.matches[second]));
            }
        }
    }

    #[test]
    fn collapsed_output_is_not_previewed_and_an_explicit_hit_survives_refresh() {
        use crate::terminal::{
            HistoryProjection, ProjectionPolicy, ProjectionViewState, TerminalState,
        };
        let mut terminal = TerminalState::new(40, 8);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07needle A\r\n\x1b]133;D;0\x07needle B",
        );
        let zone = terminal.command_records().back().unwrap().sequence;
        let mut policy = ProjectionPolicy::new();
        assert!(policy.collapse(zone));
        let mut view = ProjectionViewState::new();
        let viewport = terminal.projected_viewport_with_state(
            HistoryProjection::identity(),
            true,
            &policy,
            &mut view,
        );
        assert!(viewport.is_transformed());
        let mut state = SearchState::new();
        state.open();
        state.set_query("needle");
        state.refresh_preview(&terminal, 0, "one", policy.revision(), Some(&viewport));
        assert_eq!(state.matches.len(), 2);
        let hidden = state.matches[0];
        assert!(hidden.viewport_row(&terminal).is_some());
        assert!(hidden.projected_span(&terminal, &viewport).is_none());
        assert_eq!(state.match_count_label(), "0/2");
        state.navigate_in_terminal(&terminal, 0, "one", policy.revision(), false);
        assert_eq!(state.current_match(), Some(hidden));
        state.refresh_preview(&terminal, 0, "one", policy.revision(), Some(&viewport));
        assert_eq!(state.current_match(), Some(hidden));
        state.navigate_in_terminal(&terminal, 0, "one", policy.revision(), false);
        assert_eq!(state.current_match(), Some(state.matches[1]));
    }

    #[test]
    fn missing_or_stale_frame_cannot_advance_past_the_first_hit() {
        use crate::terminal::{HistoryProjection, TerminalState};
        let mut terminal = TerminalState::new(40, 4);
        terminal.process_batch(b"unrelated\r\nneedle");
        let old = terminal.projected_viewport(HistoryProjection::identity(), false);
        terminal.process_batch(b"\x1b[Hneedle   ");
        for viewport in [None, Some(&old)] {
            let mut state = SearchState::new();
            state.open();
            state.set_query("needle");
            state.refresh_preview(&terminal, 0, "one", 0, viewport);
            assert_eq!(state.match_count_label(), "0/2");
            state.navigate_in_terminal(&terminal, 0, "one", 0, false);
            assert_eq!(state.current_match(), Some(state.matches[0]));
        }
    }

    #[test]
    fn a_scroll_without_new_output_does_not_preview_against_the_previous_frame() {
        use crate::terminal::{HistoryProjection, TerminalState};
        let mut terminal = TerminalState::new(40, 4);
        terminal.process_batch(b"needle A\r\nneedle B\r\n3\r\n4\r\n5\r\n6\r\n7\r\nneedle C");
        let old = terminal.projected_viewport(HistoryProjection::identity(), false);
        let top = terminal.absolute_to_buffer_anchor((0, 0)).unwrap();
        assert!(terminal.scroll_to_buffer_anchor(top));
        let current = terminal.projected_viewport(HistoryProjection::identity(), false);
        assert!(terminal.search_projection_source_is_current(&old));
        assert_ne!(old.scroll_offset(), current.scroll_offset());
        for (frame, expected) in [(&old, 0), (&current, 1)] {
            let mut state = SearchState::new();
            state.set_query("needle");
            state.refresh_preview(&terminal, 0, "one", 0, Some(frame));
            state.navigate_in_terminal(&terminal, 0, "one", 0, false);
            assert_eq!(state.current_match(), Some(state.matches[expected]));
        }
    }

    #[test]
    fn find_number_uses_the_presented_one_based_order_and_rechecks_live_results() {
        let mut terminal = TerminalState::new(20, 3);
        terminal.process_batch(b"aaa\r\naa\r\naa");
        let mut state = SearchState::new();
        state.set_query("aa");
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        let hits = state.matches.clone();
        assert_eq!(hits.len(), 4);
        for n in [4, 1, 3, 2] {
            state.number_draft = Some(n.to_string());
            assert_eq!(
                state.navigate_to(&terminal, 0, "one", 1, FindStep::Number(n)),
                Some(hits[n - 1])
            );
            assert_eq!(state.current_match_index, n - 1);
            assert!(state.number_draft.is_none());
        }
        for bad in [0, 5, usize::MAX] {
            assert_eq!(
                state.navigate_to(&terminal, 0, "one", 1, FindStep::Number(bad)),
                None
            );
            assert_eq!(state.current_match(), Some(hits[1]));
        }
        // Older matches survive a live rewrite. An out-of-range number must
        // not silently clamp to the last remaining match.
        terminal.process_batch(b"\rxx");
        assert_eq!(
            state.navigate_to(&terminal, 0, "one", 1, FindStep::Number(4)),
            None
        );
        assert_eq!(state.matches.len(), 3);
        assert_eq!(state.current_match(), Some(hits[1]));
        assert_eq!(
            state.navigate_to(&terminal, 0, "one", 1, FindStep::Number(3)),
            Some(hits[2])
        );
    }

    #[test]
    fn find_number_never_migrates_between_queries_screens_or_sessions() {
        let mut terminal = TerminalState::new(20, 3);
        terminal.process_batch(b"word word word");
        let mut state = SearchState::new();
        state.set_query("word");
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        let second = FindStep::Number(2);
        assert_eq!(state.navigate_to(&terminal, 0, "two", 1, second), None);
        terminal.process_batch(b"\x1b[?1049h\x1b[Hword word word");
        assert_eq!(state.navigate_to(&terminal, 0, "one", 1, second), None);
        let mut replacement = TerminalState::new(20, 3);
        replacement.process_batch(b"word word word");
        assert_eq!(state.navigate_to(&replacement, 0, "one", 1, second), None);
        state.number_draft = Some("2".into());
        state.refresh_for_terminal(&replacement, 0, "one", 1);
        assert!(state.number_draft.is_none());
        state.number_draft = Some("2".into());
        state.set_query("ord");
        assert!(state.number_draft.is_none());
        assert_eq!(state.navigate_to(&replacement, 0, "one", 1, second), None);
        state.refresh_for_terminal(&replacement, 0, "one", 1);
        state.number_draft = Some("2".into());
        state.close();
        assert!(state.number_draft.is_none());
    }

    #[test]
    fn find_row_jumps_skip_overlapping_hits_wrap_and_follow_live_replacements() {
        use FindStep::*;
        let mut terminal = TerminalState::new(32, 4);
        terminal.process_batch("界界界界\r\ngap\r\n界界\r\n界界界".as_bytes());
        let mut state = SearchState::new();
        state.set_query("界界");
        state.refresh_preview(&terminal, 0, "pane", 0, None);
        assert_eq!(state.matches.len(), 6);
        assert_eq!(state.match_in_row(), None);
        let refreshed = state.results_refreshed_at;
        for (step, index, row) in [
            (PreviousRow, 5, (2, 2)),
            (First, 0, (1, 3)),
            (Next, 1, (2, 3)),
            (NextRow, 3, (1, 1)),
            (NextRow, 4, (1, 2)),
            (NextRow, 0, (1, 3)),
            (PreviousRow, 5, (2, 2)),
            (PreviousRow, 3, (1, 1)),
            (PreviousRow, 2, (3, 3)),
            (Last, 5, (2, 2)),
        ] {
            let selected = state.navigate_to(&terminal, 0, "pane", 0, step);
            assert_eq!(selected, Some(state.matches[index]));
            assert_eq!(state.match_in_row(), Some(row));
            assert_eq!(state.results_refreshed_at, refreshed);
        }

        terminal.process_batch(b"\r\x1b[2Kgone");
        state.navigate_to(&terminal, 0, "pane", 0, PreviousRow);
        assert_eq!(state.match_count_label(), "4/4");
        // Erasing the screen archives the visible grid. Erasing saved lines
        // as well is what actually removes the remaining hits.
        terminal.process_batch(b"\x1b[2J");
        state.navigate_to(&terminal, 0, "pane", 0, First);
        assert_eq!(state.match_count_label(), "1/4");
        terminal.process_batch(b"\x1b[3J");
        assert_eq!(state.navigate_to(&terminal, 0, "pane", 0, Last), None);
        assert_eq!(state.match_in_row(), None);
        terminal.process_batch("界界界".as_bytes());
        state.navigate_to(&terminal, 0, "pane", 0, NextRow);
        assert_eq!(state.match_count_label(), "1/2");
        state.navigate_to(&terminal, 0, "pane", 0, PreviousRow);
        assert_eq!(state.match_count_label(), "2/2");
    }

    #[test]
    fn find_cached_history_agrees_with_fresh_search_across_output_and_query_changes() {
        fn check(state: &mut SearchState, terminal: &TerminalState) {
            state.refresh_for_terminal(terminal, 0, "pane", 0);
            let (hits, error, truncated) = SearchEngine::search_with_scan_budget(
                terminal,
                &state.query,
                state.mode(),
                &mut None,
                MAX_SEARCH_SCAN_BYTES,
                None,
            );
            assert_eq!(state.matches, hits);
            assert_eq!(state.error_message, error);
            assert_eq!(state.results_truncated, truncated);
        }
        for rich in [false, true] {
            let mut terminal = TerminalState::new(30, 3);
            if rich {
                assert!(terminal.enable_native_grapheme_model());
            }
            terminal.set_max_scrollback(HISTORY_GROUP * 4);
            let mut state = SearchState::new();
            state.set_query("NEEDLE");
            let filler = "e\u{301}界\r\n".repeat(HISTORY_GROUP);
            terminal
                .process_batch(format!("{filler}needle\r\n{filler}{filler}{filler}").as_bytes());
            check(&mut state, &terminal);
            assert_eq!(state.matches.len(), 1);
            assert!(state.history_cache.misses.contains_key(&0));
            assert!(!state
                .history_cache
                .misses
                .contains_key(&(HISTORY_GROUP as u64)));
            check(&mut state, &terminal);
            for output in ["needle", "\r\nneedle\r\nneedle\r\n", &filler, &filler] {
                terminal.process_batch(output.as_bytes());
                check(&mut state, &terminal);
            }
            assert!(!state.history_cache.misses.contains_key(&0));
            state.set_query("界");
            check(&mut state, &terminal);
            assert!(state.matches.len() >= HISTORY_GROUP * 2);
            state.set_query("E");
            state.case_sensitive = true;
            check(&mut state, &terminal);
            assert!(state.matches.is_empty());
            state.case_sensitive = false;
            check(&mut state, &terminal);
            assert!(!state.matches.is_empty());
            state.set_query("E|界");
            check(&mut state, &terminal);
            assert!(state.matches.is_empty());
            state.use_regex = true;
            check(&mut state, &terminal);
            assert!(!state.matches.is_empty());
            state.whole_word = true;
            check(&mut state, &terminal);
            assert!(state.history_cache.misses.is_empty());
            state.whole_word = false;
            state.set_query("new");
            check(&mut state, &terminal);
            assert!(!state.history_cache.misses.is_empty());
            let mut replacement = TerminalState::new(30, 3);
            replacement.process_batch("new\r\n".repeat(HISTORY_GROUP * 5).as_bytes());
            check(&mut state, &replacement);
            assert!(state.history_cache.misses.is_empty());
            state.close();
            assert!(state.history_cache.rows.is_empty());
        }
    }

    #[test]
    fn find_skips_only_complete_miss_groups_and_preserves_utf8_and_empty_row_budgets() {
        let mut terminal = TerminalState::new(16, 1);
        terminal.process_batch("界\r\n\r\n".repeat(HISTORY_GROUP).as_bytes());
        assert_eq!(terminal.scrollback.len(), HISTORY_GROUP * 2);
        let mut cache = HistoryCache::default();
        for expected in [HISTORY_GROUP * 2 + 1, 1] {
            let mut visits = 0;
            let truncated = SearchEngine::for_each_line(
                &terminal,
                MAX_SEARCH_SCAN_BYTES,
                Some(&mut cache),
                false,
                &mut Vec::new(),
                |_, _, _, _, _, _| {
                    visits += 1;
                    false
                },
            );
            assert!(!truncated);
            assert_eq!(visits, expected);
        }
        assert_eq!(cache.misses.len(), 2);
        for budget in [0, 1, 95, 96, 97, 191, 192, 193] {
            let scan = |history| {
                SearchEngine::search_with_scan_budget(
                    &terminal,
                    "missing",
                    SearchMode::default(),
                    &mut None,
                    budget,
                    history,
                )
            };
            assert_eq!(scan(Some(&mut cache)), scan(None), "budget {budget}");
        }
    }

    #[test]
    fn trimming_history_invalidates_hits_and_word_boundaries_without_live_output() {
        for regex in [false, true] {
            let mut terminal = TerminalState::new(4, 1);
            terminal.process_batch(b"airxport\r\nxxxx");
            let mut state = SearchState::new();
            state.open();
            state.set_query("port");
            state.whole_word = true;
            state.use_regex = regex;
            state.refresh_for_terminal(&terminal, 0, "pane", 0);
            assert!(state.matches.is_empty());
            let frame = terminal.get_grid_version();
            assert!(state.can_present(&terminal, 0, "pane", frame));

            // Removing "airx" makes "port" the first word in retained text.
            terminal.set_max_scrollback(1);
            assert!(!state.can_present(&terminal, 0, "pane", frame));
            let hit = state.navigate_to(&terminal, 0, "pane", 0, FindStep::First);
            assert_eq!(hit.map(|m| m.line_id), Some(1));
            terminal.process_batch(b"\x1b[3J");
            assert_eq!(state.validated_match(&terminal, 0, "pane", 0), None);
            assert!(state.matches.is_empty());
        }
    }

    #[test]
    fn navigation_checks_direct_parser_writes_before_the_next_grid_publish() {
        let mut terminal = TerminalState::new(12, 2);
        terminal.process_batch(b"needle");
        let mut state = SearchState::new();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "pane", 0);
        assert!(state.current_match().is_some());
        terminal.process_input(b"\rXXXXXX");
        assert_eq!(
            state.navigate_to(&terminal, 0, "pane", 0, FindStep::First),
            None
        );
    }

    #[test]
    fn replacing_a_terminal_with_identical_text_cannot_reuse_a_selection() {
        let make_terminal = || {
            let mut terminal = TerminalState::new(12, 2);
            terminal.process_batch(b"hit hit");
            terminal
        };
        let mut state = SearchState::new();
        state.set_query("hit");
        let original = make_terminal();
        state.navigate_to(&original, 0, "pane", 0, FindStep::Last);
        assert_eq!(state.current_match_index, 1);
        let replacement = make_terminal();
        assert_eq!(original.get_grid_version(), replacement.get_grid_version());
        assert!(!state.content_current(&replacement));
        assert_eq!(state.validated_match(&replacement, 0, "pane", 0), None);
        assert_eq!(state.current_match_index, 0);
    }

    #[test]
    fn live_navigation_without_grid_changes_keeps_the_existing_search_snapshot() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch(b"needle A\r\nneedle B");
        let mut state = SearchState::new();
        state.set_query("needle");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        let refreshed = state.results_refreshed_at;
        state.navigate_in_terminal(&terminal, 0, "one", 0, false);
        assert_eq!(state.current_match_index, 1);
        assert_eq!(state.results_refreshed_at, refreshed);
        assert_eq!(
            state.results_grid_version,
            Some(terminal.get_grid_version())
        );
    }

    use super::*;

    #[test]
    fn recalling_identical_history_and_draft_restarts_at_the_first_hit() {
        let mut terminal = crate::terminal::TerminalState::new(24, 4);
        terminal.process_batch("甲界\r\n乙界\r\n丙界".as_bytes());
        let mut state = SearchState::new();
        state.open();
        state.set_query("界");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        state.navigate_in_terminal(&terminal, 0, "one", 0, false);
        state.close();
        state.open();
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        assert_eq!(state.match_count_label(), "2/3");

        for recall in [SearchState::history_prev, SearchState::history_next] {
            recall(&mut state);
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            assert_eq!(state.match_count_label(), "1/3");
            assert_eq!(state.current_match(), Some(state.matches[0]));
            state.navigate_in_terminal(&terminal, 0, "one", 0, false);
            assert_eq!(state.match_count_label(), "2/3");
        }
    }

    #[test]
    fn history_navigation_restores_draft_and_modes() {
        let mut state = SearchState::new();
        state.set_query("older");
        state.close();
        state.set_query("newer");
        state.use_regex = true;
        state.close();
        state.set_query("unfinished");
        state.use_regex = false;
        state.case_sensitive = true;

        state.history_prev();
        assert_eq!(state.query, "newer");
        assert!(state.use_regex);
        assert!(!state.case_sensitive);
        state.history_prev();
        assert_eq!(state.query, "older");
        state.history_next();
        assert_eq!(state.query, "newer");
        state.history_next();
        assert_eq!(state.query, "unfinished");
        assert!(!state.use_regex);
        assert!(state.case_sensitive);
        assert!(state.history_nav_index.is_none());
        assert!(state.history_draft.is_none());
    }

    #[test]
    fn edited_history_becomes_the_new_draft() {
        let mut state = SearchState::new();
        state.set_query("saved");
        state.close();
        state.set_query("original draft");
        state.history_prev();
        state.set_query("edited history");
        state.history_prev();
        state.history_next();
        assert_eq!(state.query, "edited history");

        // The actual mode buttons change the public flags directly.
        state.history_prev();
        state.use_regex = true;
        state.case_sensitive = true;
        state.history_prev();
        assert!(!state.use_regex);
        assert!(!state.case_sensitive);
        state.history_next();
        assert_eq!(state.query, "saved");
        assert!(state.use_regex);
        assert!(state.case_sensitive);
    }

    #[test]
    fn noop_input_preserves_history_navigation() {
        let mut state = SearchState::new();
        state.set_query("saved");
        state.close();
        state.set_query("draft");
        state.history_prev();
        state.set_query("saved\n");
        assert_eq!(state.history_nav_index, Some(0));
        state.history_next();
        assert_eq!(state.query, "draft");
    }

    #[test]
    fn history_remembers_mode_changes_and_resets_navigation_on_close() {
        let mut state = SearchState::new();
        state.set_query("same query");
        state.close();
        state.close();
        assert_eq!(state.history.len(), 1);
        state.use_regex = true;
        state.close();
        state.case_sensitive = true;
        state.close();
        assert_eq!(state.history.len(), 3);
        state.history_prev();
        state.history_prev();
        assert!(!state.case_sensitive);
        state.close();
        assert!(state.history_nav_index.is_none());
        state.open();
        state.history_prev();
        assert_eq!(state.history_nav_index, Some(0));
        assert!(state.use_regex);
        assert!(!state.case_sensitive);
    }

    #[test]
    fn test_search_state_open_and_close() {
        let mut state = SearchState::new();
        assert!(!state.is_open);
        state.open();
        assert!(state.is_open);
        state.close();
        assert!(!state.is_open);
    }

    #[test]
    fn find_query_drops_controls_and_rewrites_visual_spoofing() {
        let mut state = SearchState::new();
        state.set_query("ok\n\u{1b}\u{202e}needle");
        assert_eq!(state.query, "ok\u{fffd}needle");
        assert!(!state.query.contains('\n'));
        let overflow = format!("{}z", "x".repeat(MAX_SEARCH_QUERY_BYTES));
        state.set_query(overflow);
        assert_eq!(state.query.len(), MAX_SEARCH_QUERY_BYTES);
        assert!(!state.query.contains('z'));
        assert!(state.query.is_char_boundary(state.query.len()));
    }

    #[test]
    fn find_does_not_search_a_rewritten_query() {
        let terminal = crate::terminal::TerminalState::new(8, 2);
        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "ok\u{fffd}needle", false, true, &mut None);
        assert!(matches.is_empty());
        assert!(!truncated);
        assert_eq!(
            error.as_deref(),
            Some("Query contains control or visual-spoofing characters")
        );
    }

    #[test]
    fn direct_find_rejects_controls_and_over_budget_queries_before_compiling() {
        let terminal = TerminalState::new(8, 1);
        let long = "界".repeat(MAX_SEARCH_QUERY_BYTES / 3 + 1);
        for query in ["ok\r", long.as_str()] {
            for (regex, sensitive) in [(false, true), (false, false), (true, true)] {
                let mut cache = None;
                let (hits, error, truncated) =
                    SearchEngine::search(&terminal, query, regex, sensitive, &mut cache);
                assert!(hits.is_empty());
                assert!(error.is_some());
                assert!(!truncated);
                assert!(cache.is_none());
            }
        }
    }

    #[test]
    fn whole_word_uses_unicode_neighbors_in_live_and_retained_rows() {
        for (text, query, expected) in [
            (
                "--help x--help --help2 --help",
                "--help",
                vec![(0, 6), (23, 29)],
            ),
            ("C++ C++v C++", "C++", vec![(0, 3), (9, 12)]),
            ("x---", "--", vec![(2, 4)]),
            ("cafe\u{301} cafe", "cafe", vec![(5, 9)]),
            ("界2 界٢ 界 界_ _界", "界", vec![(8, 10)]),
            ("a\u{203f} a \u{203f}a", "a", vec![(3, 4)]),
            ("🎉 🎉版 x🎉x", "🎉", vec![(0, 2)]),
        ] {
            let mut terminal = TerminalState::new(64, 1);
            assert!(terminal.enable_native_grapheme_model());
            terminal.process_batch(format!("{text}\r\n{text}").as_bytes());
            let mut state = SearchState::new();
            state.whole_word = true;
            for regex in [false, true] {
                state.use_regex = regex;
                state.set_query(if regex {
                    regex::escape(query)
                } else {
                    query.to_owned()
                });
                for sensitive in [false, true] {
                    state.case_sensitive = sensitive;
                    state.refresh_for_terminal(&terminal, 0, "one", 0);
                    assert_eq!(state.error_message, None);
                    let hits: Vec<_> = state
                        .matches
                        .iter()
                        .map(|hit| (hit.line_id, hit.col_start, hit.col_end))
                        .collect();
                    let spans: Vec<_> = (0..2)
                        .flat_map(|line| {
                            expected.iter().map(move |&(start, end)| (line, start, end))
                        })
                        .collect();
                    assert_eq!(hits, spans, "{text:?}, mode={:?}", state.mode());
                }
            }
        }
    }

    #[test]
    fn whole_word_checks_soft_wrap_neighbors_without_joining_hard_lines() {
        for (cols, text, query, count) in [
            (4, "port_id", "port", 0),
            (4, "airxport", "port", 0),
            (4, "port\r\n_id", "port", 1),
            (4, "airx\r\nport", "port", 1),
            (4, "abc port", "port", 1),
            (4, "abe\u{301} port", "port", 1),
            (4, "abce\u{301}port", "port", 0),
            (5, "port a", "port", 1),
            (4, "aa界port", "port", 0),
            (5, "port界", "port", 0),
            (5, "port界", "界", 0),
            (5, "port 界", "界", 1),
            (4, "air-port", "port", 1),
        ] {
            for rows in [1, 2] {
                let mut terminal = TerminalState::new(cols, rows);
                assert!(terminal.enable_native_grapheme_model());
                terminal.process_batch(text.as_bytes());
                let mut state = SearchState::new();
                state.set_query(query);
                for retained in [false, true] {
                    if retained {
                        terminal.process_batch(b"\r\n\r\n");
                    }
                    for regex in [false, true] {
                        state.use_regex = regex;
                        for whole in [false, true] {
                            state.whole_word = whole;
                            state.refresh_for_terminal(&terminal, 0, "one", 0);
                            assert_eq!(state.matches.len(), if whole {count} else {1},
                            "{text:?}, {query:?}, rows={rows} retained={retained} regex={regex} whole={whole}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn word_regex_can_retry_an_alternative_at_a_soft_wrap() {
        for (cols, text, pattern, expected) in [
            (5, "foo xyz", "foo x|foo", Some((0, 0, 3))),
            (5, "12345x foo", "x foo|foo", Some((1, 2, 5))),
            (6, "foo 界面", "foo 界|foo", Some((0, 0, 3))),
            (5, "foo xyz", "foo x|foo $", None),
            (5, "12345x foo", "x foo|^ foo", None),
            (5, "abcdefoo xy", "foo x|foo", None),
            (4, "abcd界面z", "界面|界|面", None),
        ] {
            let mut terminal = TerminalState::new(cols, 2);
            terminal.process_batch(text.as_bytes());
            let mut state = SearchState::new();
            state.whole_word = true;
            state.use_regex = true;
            state.set_query(pattern);
            for archived in [false, true] {
                if archived {
                    terminal.process_batch(b"\r\n\r\n");
                }
                state.refresh_for_terminal(&terminal, 0, "one", 0);
                assert_eq!(state.error_message, None);
                let hits: Vec<_> = state
                    .matches
                    .iter()
                    .map(|m| (m.line_id, m.col_start, m.col_end))
                    .collect();
                assert_eq!(
                    hits,
                    expected.into_iter().collect::<Vec<_>>(),
                    "{text:?} {pattern:?} archived={archived}"
                );
            }
        }
    }

    #[test]
    fn whole_word_literals_check_each_overlapping_and_folded_byte_range() {
        let mut terminal = TerminalState::new(48, 1);
        terminal.process_batch("----x kK K xK K".as_bytes());
        let mut state = SearchState::new();
        state.whole_word = true;
        for (query, expected) in [("--", vec![0, 1]), ("k", vec![9, 14]), ("K", vec![9, 14])] {
            state.set_query(query);
            state.refresh_for_terminal(&terminal, 0, "one", 0);
            let positions: Vec<_> = state.matches.iter().map(|hit| hit.col_start).collect();
            assert_eq!(positions, expected, "query={query}");
        }
    }

    #[test]
    fn whole_word_mode_invalidates_presentation_navigation_and_regex_cache() {
        let mut terminal = TerminalState::new(48, 1);
        terminal.process_batch(b"abc ab a a|ab");
        let mut state = SearchState::new();
        state.open();
        state.set_query("a|ab");
        state.use_regex = true;
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        let version = terminal.get_grid_version();
        assert!(state.can_present(&terminal, 0, "one", version));
        assert_eq!(state.current_match().unwrap().col_start, 0);
        state.projection_message = Some("hidden".to_owned());
        state.projection_policy_revision = Some(1);
        state.whole_word = true;
        assert!(!state.can_present(&terminal, 0, "one", version));
        assert!(!state.projection_diagnostic_is_current("one", 1));
        state.navigate_in_terminal(&terminal, 0, "one", 1, false);
        let hit = state.current_match().unwrap();
        // The first alternative fails the end boundary. The longer one wins.
        assert_eq!((hit.col_start, hit.col_end), (4, 6));
        assert_eq!(state.matches.len(), 4);
        state.use_regex = false;
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.current_match().unwrap().col_start, 9);
        assert_eq!(state.regex_cache.as_ref().unwrap().mode, state.mode());

        state.use_regex = true;
        state.set_query("a)|(?:z");
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        assert!(state.error_message.is_some() && state.matches.is_empty());
        let error = state.error_message.clone();
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        assert_eq!(state.error_message, error);
        state.set_query("^");
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        assert!(state.matches.is_empty());
        state.whole_word = false;
        state.refresh_for_terminal(&terminal, 0, "one", 1);
        let hit = state.current_match().unwrap();
        assert_eq!((hit.col_start, hit.col_end), (0, 0));
    }

    #[test]
    fn whole_word_history_preserves_legacy_documents_modes_and_edited_drafts() {
        let legacy = r#"{"query":"old","is_regex":false,"case_sensitive":false,"timestamp":"7"}"#;
        let entry: SearchHistoryEntry = serde_json::from_str(legacy).unwrap();
        assert!(!entry.whole_word);
        assert_eq!(serde_json::to_string(&entry).unwrap(), legacy);
        let mut state = SearchState::new();
        state.restore_history([entry]);
        state.set_query("old");
        state.close();
        assert_eq!(state.history.len(), 1);
        state.whole_word = true;
        state.close();
        state.close();
        assert_eq!(state.history.len(), 2);
        let saved = serde_json::to_string(&state.history).unwrap();
        state.restore_history(serde_json::from_str::<Vec<SearchHistoryEntry>>(&saved).unwrap());
        state.whole_word = false;
        state.set_query("draft");
        state.history_prev();
        assert!(state.whole_word);
        state.history_next();
        assert!(!state.whole_word);
        assert_eq!(state.query, "draft");
        state.history_prev();
        state.whole_word = false;
        state.history_prev();
        assert!(state.whole_word);
        state.history_next();
        assert!(!state.whole_word);
        assert_eq!(state.query, "old");
    }

    #[test]
    fn restored_find_history_drops_empty_and_rewrites_spoofing() {
        let mut state = SearchState::new();
        state.restore_history([
            SearchHistoryEntry {
                query: "\n\u{1b}".to_string(),
                is_regex: false,
                case_sensitive: false,
                whole_word: false,
                timestamp: "1".to_string(),
            },
            SearchHistoryEntry {
                query: "ok\u{202e}needle".to_string(),
                is_regex: true,
                case_sensitive: true,
                whole_word: false,
                timestamp: "2".to_string(),
            },
        ]);
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].query, "ok\u{fffd}needle");
        assert!(state.history[0].is_regex);
    }

    #[test]
    fn opening_search_is_idempotent() {
        let mut state = SearchState::new();
        state.open();
        state.open();
        assert!(state.is_open);
        assert!(state.search_focused);
    }

    #[test]
    fn test_match_navigation() {
        let mut state = SearchState::new();
        state.matches = vec![
            SearchMatch {
                line_id: 0,
                col_start: 0,
                col_end: 5,
            },
            SearchMatch {
                line_id: 1,
                col_start: 10,
                col_end: 15,
            },
        ];

        assert_eq!(state.current_match_index, 0);
        state.next_match();
        assert_eq!(state.current_match_index, 1);
        state.next_match();
        assert_eq!(state.current_match_index, 0); // 循环

        state.prev_match();
        assert_eq!(state.current_match_index, 1);
    }

    #[test]
    fn case_insensitive_search_keeps_columns_after_unicode_case_expansion() {
        let mut terminal = crate::terminal::TerminalState::new(3, 1);
        terminal.vt.screen.grid.get_mut(0, 0).character = 'İ';
        terminal.vt.screen.grid.get_mut(0, 1).character = 'x';

        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "x", false, false, &mut None);

        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(
            matches,
            vec![SearchMatch {
                line_id: 0,
                col_start: 1,
                col_end: 2,
            }]
        );
    }

    #[test]
    fn plaintext_search_still_finds_overlapping_matches() {
        let mut terminal = crate::terminal::TerminalState::new(3, 1);
        for col in 0..3 {
            terminal.vt.screen.grid.get_mut(0, col).character = 'a';
        }

        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "aa", false, true, &mut None);

        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].col_start, 0);
        assert_eq!(matches[1].col_start, 1);
    }

    #[test]
    fn search_text_borrows_plain_scrollback_rows_with_identity_columns() {
        let mut cells = vec![crate::terminal::TerminalCell::default(); 8];
        cells[0].character = 'h';
        cells[1].character = 'i';
        let line = crate::terminal::ScrollbackLine::compress(&cells, false);

        let (text, col_map, total_cols) = line.search_text();
        assert_eq!(text.as_ref(), "hi");
        assert!(col_map.is_none(), "plain rows use the identity column map");
        assert_eq!(total_cols, 2);

        let mut terminal = crate::terminal::TerminalState::new(8, 1);
        terminal.scrollback.push_back(line);
        terminal.total_lines_scrolled = 1;

        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "hi", false, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(
            matches,
            vec![SearchMatch {
                line_id: 0,
                col_start: 0,
                col_end: 2,
            }]
        );
    }

    #[test]
    fn streamed_history_rows_reuse_storage_and_match_decompressed_columns() {
        use crate::terminal::{searchable_line_text, ScrollbackContent, TerminalState};

        let mut terminal = TerminalState::new(120, 2);
        let dense = "宽".repeat(48);
        let rows = [
            "\x1b[31m中文命令输出\x1b[0m  结束",
            "\x1b[34mshort  \x1b[0m",
            "\x1b[41marea  \x1b[0m",
            "plain",
            dense.as_str(),
        ];
        terminal.process_batch(format!("{}\r\n\r\n", rows.join("\r\n")).as_bytes());
        assert_eq!(terminal.scrollback.len(), rows.len());
        let mut scratch = SearchRow::default();
        let longest = &terminal.scrollback[rows.len() - 1];
        scratch.load_history(longest, false);
        let storage = (scratch.text.as_ptr(), scratch.columns.as_ptr());
        let mut encoded = 0;
        for line in &terminal.scrollback {
            if matches!(line.content(), ScrollbackContent::Encoded(_)) {
                encoded += 1;
                let width = scratch.load_history(line, false);
                let expected = searchable_line_text(&line.decompress());
                assert_eq!(scratch.text, expected.0);
                assert_eq!(scratch.columns, expected.1);
                assert_eq!(width, expected.2);
                assert_eq!((scratch.text.as_ptr(), scratch.columns.as_ptr()), storage);
            }
        }
        assert_eq!(encoded, 4);
        let mut seen = 0;
        let truncated = SearchEngine::for_each_line(
            &terminal,
            MAX_SEARCH_SCAN_BYTES,
            None,
            false,
            &mut Vec::new(),
            |_, line, text, columns, width, _| {
                if let Some(row) = terminal.scrollback.get(line as usize) {
                    let expected = searchable_line_text(&row.decompress());
                    assert_eq!(text, expected.0);
                    assert_eq!(width, expected.2);
                    if text == "plain" {
                        assert_eq!(columns, None);
                    } else {
                        assert_eq!(columns, Some(expected.1.as_slice()));
                    }
                    seen += 1;
                }
                false
            },
        );
        assert!(!truncated);
        assert_eq!(seen, rows.len());
    }

    #[test]
    fn live_rows_reuse_storage_and_preserve_scalar_width_and_padding() {
        let mut terminal = TerminalState::new(64, 5);
        terminal.process_batch(
            "界界界界界界\r\n\x1b[41mab  \x1b[0m\r\n\x1b[34mfg  \x1b[0m\r\nx".as_bytes(),
        );
        let mut scratch = SearchRow::default();
        let mut storage = None;
        for (row, cells) in terminal.vt.screen.grid.iter().enumerate() {
            let width = scratch.load_live(&terminal, row, cells);
            let expected = crate::terminal::searchable_line_text(cells);
            assert_eq!(scratch.text, expected.0);
            assert_eq!(scratch.columns, expected.1);
            assert_eq!(width, expected.2);
            let pointers = (scratch.text.as_ptr(), scratch.columns.as_ptr());
            assert_eq!(*storage.get_or_insert(pointers), pointers);
        }
    }

    #[test]
    fn native_find_uses_original_clusters_and_physical_spans_in_grid_and_history() {
        let mut terminal = TerminalState::new(24, 2);
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_batch("e\u{301}👍🏽X\r\ne\u{301}👍🏽X".as_bytes());
        for archived in [false, true] {
            if archived {
                terminal.process_batch(b"\r\n\r\n");
                assert_eq!(terminal.scrollback.len(), 2);
            }
            for (query, regex, spans) in [
                ("e\u{301}👍🏽X", false, vec![(0, 4)]),
                ("\u{301}", false, vec![(0, 1)]),
                ("👍", false, vec![(1, 3)]),
                ("🏽X", false, vec![(1, 4)]),
                ("X", false, vec![(3, 4)]),
                ("e👍", false, vec![]),
                (r"\p{M}", true, vec![(0, 1)]),
                (".", true, vec![(0, 1), (1, 3), (3, 4)]),
            ] {
                for sensitive in [true, false] {
                    let (hits, error, truncated) =
                        SearchEngine::search(&terminal, query, regex, sensitive, &mut None);
                    assert_eq!(error, None);
                    assert!(!truncated);
                    let expected: Vec<_> = (0..2)
                        .flat_map(|line_id| {
                            spans.iter().map(move |&(col_start, col_end)| SearchMatch {
                                line_id,
                                col_start,
                                col_end,
                            })
                        })
                        .collect();
                    assert_eq!(hits, expected, "query={query:?} archived={archived}");
                }
            }
        }
    }

    #[test]
    fn native_find_keeps_original_columns_when_clear_screen_archives_a_row() {
        let mut terminal = TerminalState::new(32, 4);
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_batch("e\u{301}👍🏽".as_bytes());
        let mut find = SearchState::new();
        find.set_query("🏽");
        for input in ["", "\x1b[2J\rnew"] {
            terminal.process_batch(input.as_bytes());
            find.refresh_for_terminal(&terminal, 0, "same pane", 0);
            assert_eq!(
                find.matches,
                [SearchMatch {
                    line_id: 0,
                    col_start: 1,
                    col_end: 3
                }]
            );
        }
        assert_eq!(terminal.scrollback_len(), 1);
    }

    #[test]
    fn native_find_archive_fast_path_agrees_with_a_full_annotation_scan() {
        let mut terminal = TerminalState::new(128, 1);
        assert!(terminal.enable_native_grapheme_model());
        // Exercise inline, heap-backed and styled rows. Include spaces whose
        // base scalar may disappear when the archive trims right padding.
        for width in [0, 1, 24, 25, 72, 73, 119] {
            let prefix = "x".repeat(width);
            for (suffix, annotated) in [
                ("", false),
                ("界", false),
                ("e\u{301}", true),
                (" \u{301}", true),
                ("👍🏽", true),
                ("\x1b[31me\u{301}\x1b[0m", true),
                ("👩\u{200d}💻", true),
            ] {
                terminal.process_batch(format!("{prefix}{suffix}\r\n").as_bytes());
                let line = terminal.scrollback.back().unwrap();
                let full = (0..line.columns())
                    .any(|column| NativeRichRow::retained_cluster(line, column).is_some());
                assert_eq!(full, annotated, "{width} {suffix:?}");
                assert_eq!(
                    HistoryCache::contains_clusters(line),
                    full,
                    "{width} {suffix:?}"
                );
            }
        }
    }

    #[test]
    fn native_find_cache_tracks_appends_eviction_and_replacement_without_reusing_live_rows() {
        let mut terminal = TerminalState::new(12, 1);
        assert!(terminal.enable_native_grapheme_model());
        terminal.set_max_scrollback(2);
        terminal.process_batch("a\r\ne\u{301}\r\nz".as_bytes());
        let mut state = SearchState::new();
        state.open();
        state.set_query("\u{301}");
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.history_cache.rows, [Some(true), Some(false)]);
        let epoch = state.history_cache.epoch;

        terminal.process_batch(b"\r\n");
        assert!(state.history_cache.prepare(&terminal));
        assert_eq!(state.history_cache.epoch, epoch);
        assert_eq!(state.history_cache.rows, [None, Some(true)]);
        state.refresh_for_terminal(&terminal, 0, "one", 0);
        assert_eq!(state.history_cache.rows, [Some(false), Some(true)]);
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.matches[0].line_id, 1);

        // Identical session index, ID, line count and sequence, different PTY.
        let mut replacement = TerminalState::new(12, 1);
        assert!(replacement.enable_native_grapheme_model());
        replacement.set_max_scrollback(2);
        replacement.process_batch("z\r\na\r\ne\u{301}\r\n".as_bytes());
        state.refresh_for_terminal(&replacement, 0, "one", 0);
        assert_ne!(state.history_cache.epoch, epoch);
        assert_eq!(state.history_cache.rows, [Some(true), Some(false)]);
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.matches[0].line_id, 2);
        state.close();
        assert!(state.history_cache.rows.is_empty());
    }

    #[test]
    fn native_find_preserves_annotated_trailing_spaces_and_real_cursor_boundaries() {
        let mut terminal = TerminalState::new(12, 1);
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_batch("A  \u{301}\r\nA  \u{301}".as_bytes());
        let (hits, _, _) = SearchEngine::search(&terminal, "\u{301}", false, true, &mut None);
        assert_eq!(hits.len(), 2);
        assert!(hits
            .iter()
            .all(|hit| (hit.col_start, hit.col_end) == (2, 3)));
        let (hits, _, _) = SearchEngine::search(&terminal, "x?", true, true, &mut None);
        let positions: Vec<_> = hits.iter().map(|hit| hit.col_start).collect();
        assert_eq!(positions, [0, 1, 2, 3, 0, 1, 2, 3]);
        assert!(hits.iter().all(|hit| hit.col_start == hit.col_end));
    }

    #[test]
    fn native_find_reads_annotated_plain_history_and_charges_original_utf8_bytes() {
        let mut terminal = TerminalState::new(12, 1);
        assert!(terminal.enable_native_grapheme_model());
        terminal.process_batch("e\u{301}X\r\ne\u{301}X".as_bytes());
        assert!(matches!(
            terminal.scrollback[0].content(),
            crate::terminal::ScrollbackContent::Plain(..)
        ));
        let (hits, error, truncated) = SearchEngine::search_with_scan_budget(
            &terminal,
            "e\u{301}",
            SearchMode {
                case_sensitive: true,
                ..Default::default()
            },
            &mut None,
            "e\u{301}X".len(),
            None,
        );
        assert!(error.is_none());
        assert!(truncated);
        assert_eq!(
            hits,
            vec![SearchMatch {
                line_id: 1,
                col_start: 0,
                col_end: 1
            }]
        );
        let (hits, error, truncated) =
            SearchEngine::search(&terminal, "e\u{301}X", false, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0],
            SearchMatch {
                line_id: 0,
                col_start: 0,
                col_end: 2
            }
        );
    }

    #[test]
    fn search_text_maps_wide_char_columns_through_encoded_scrollback() {
        // Styled cells force the Encoded representation; the wide char at
        // column 2 occupies columns 2-3, so its continuation cell must not
        // shift the column of the following 'x'.
        let mut cells = vec![crate::terminal::TerminalCell::default(); 8];
        cells[0].character = 'a';
        cells[1].character = 'b';
        cells[2].character = '好';
        cells[2].flags.set_wide(true);
        cells[3].flags.set_wide_continuation(true);
        cells[4].character = 'x';
        for cell in cells.iter_mut().take(5) {
            cell.foreground = crate::terminal::Color::Red;
        }
        let line = crate::terminal::ScrollbackLine::compress(&cells, false);
        let (text, col_map, total_cols) = line.search_text();
        assert_eq!(text.as_ref(), "ab好x");
        assert_eq!(col_map.as_deref(), Some(&[0, 1, 2, 4][..]));
        assert_eq!(total_cols, 5);

        let mut terminal = crate::terminal::TerminalState::new(8, 1);
        terminal.scrollback.push_back(line);
        terminal.total_lines_scrolled = 1;

        for case_sensitive in [true, false] {
            let (matches, error, truncated) =
                SearchEngine::search(&terminal, "x", false, case_sensitive, &mut None);
            assert!(error.is_none());
            assert!(!truncated);
            assert_eq!(
                matches,
                vec![SearchMatch {
                    line_id: 0,
                    col_start: 4,
                    col_end: 5,
                }],
                "wide-char column mapping broke (case_sensitive={case_sensitive})"
            );
        }

        // The wide character itself is searchable and spans both columns.
        let (matches, error, _) = SearchEngine::search(&terminal, "好", false, true, &mut None);
        assert!(error.is_none());
        assert_eq!(
            matches,
            vec![SearchMatch {
                line_id: 0,
                col_start: 2,
                col_end: 4,
            }]
        );
    }

    #[test]
    fn regex_cache_invalidates_on_query_or_mode_change() {
        let mut terminal = crate::terminal::TerminalState::new(4, 1);
        terminal.vt.screen.grid.get_mut(0, 0).character = 'a';
        let mut cache = None;

        // Case-sensitive plaintext never compiles a regex at all.
        let (matches, error, _) = SearchEngine::search(&terminal, "a", false, true, &mut cache);
        assert!(error.is_none() && matches.len() == 1);
        assert!(cache.is_none());

        // Regex mode compiles once and keeps the slot while nothing changes.
        let (matches, error, _) = SearchEngine::search(&terminal, "a", true, true, &mut cache);
        assert!(error.is_none() && matches.len() == 1);
        assert_eq!(
            cache
                .as_ref()
                .map(|c| (c.query.as_str(), c.mode.case_sensitive)),
            Some(("a", true))
        );
        let (matches, error, _) = SearchEngine::search(&terminal, "a", true, true, &mut cache);
        assert!(error.is_none() && matches.len() == 1);
        assert_eq!(
            cache
                .as_ref()
                .map(|c| (c.query.as_str(), c.mode.case_sensitive)),
            Some(("a", true))
        );

        // A case-flag flip rebuilds; an invalid pattern caches its error so
        // live output does not repeatedly compile the same invalid draft.
        let (_, error, _) = SearchEngine::search(&terminal, "a", true, false, &mut cache);
        assert!(error.is_none());
        assert_eq!(
            cache
                .as_ref()
                .map(|c| (c.query.as_str(), c.mode.case_sensitive)),
            Some(("a", false))
        );
        let (matches, error, _) = SearchEngine::search(&terminal, "a(", true, true, &mut cache);
        assert!(matches.is_empty());
        assert!(error.is_some());
        assert!(cache.as_ref().unwrap().compiled.is_err());
        let (_, repeated_error, _) = SearchEngine::search(&terminal, "a(", true, true, &mut cache);
        assert_eq!(error, repeated_error);
        let (matches, error, _) = SearchEngine::search(&terminal, "a", true, true, &mut cache);
        assert!(error.is_none());
        assert_eq!(matches.len(), 1);
        assert!(cache.as_ref().unwrap().compiled.is_ok());
    }

    #[test]
    fn regex_errors_are_bounded_single_line_diagnostics() {
        let terminal = crate::terminal::TerminalState::new(8, 1);
        let query = format!("{}(", "a".repeat(MAX_SEARCH_QUERY_BYTES - 1));
        let (_, error, _) = SearchEngine::search(&terminal, &query, true, true, &mut None);
        let error = error.unwrap();
        assert!(error.starts_with("Invalid regex:"));
        assert!(error.len() <= 160);
        assert!(!error.chars().any(char::is_control));
        assert_eq!(find_error_summary(&error), "Invalid regex");
        let (_, error, _) = SearchEngine::search(&terminal, "[", true, true, &mut None);
        let detail = error.unwrap();
        assert_eq!(find_error_summary(&detail), "unclosed character class");
        assert!(!detail.contains('\u{fffd}'));
        let diagnostic = safe_regex_error("bad\n\u{1b}[31m\u{202e}pattern");
        assert!(!diagnostic.chars().any(char::is_control));
        assert!(!jterm_core::review_input::contains_visual_spoofing(
            &diagnostic
        ));
    }

    #[test]
    fn zero_width_regex_matches_keep_existing_navigation_semantics() {
        let terminal = crate::terminal::TerminalState::new(8, 2);
        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "^", true, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|found| found.col_start == found.col_end));
    }

    #[test]
    fn search_covers_scrollback_and_maps_matches_back_to_the_viewport() {
        let mut terminal = crate::terminal::TerminalState::new(12, 2);
        terminal.process_input(b"old-needle\r\nnew-one\r\nnew-two\r\n");
        assert!(!terminal.scrollback.is_empty());

        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "old-needle", false, true, &mut None);

        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].viewport_row(&terminal).is_none());
        let original_match = matches[0];

        terminal.process_input(b"later-a\r\nlater-b\r\n");
        let (refreshed, error, truncated) =
            SearchEngine::search(&terminal, "old-needle", false, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(refreshed, vec![original_match]);

        assert!(terminal.scroll_to_buffer_anchor(original_match.anchor()));
        assert_eq!(original_match.viewport_row(&terminal), Some(0));
    }

    #[test]
    fn broad_queries_are_bounded_and_ignore_default_padding() {
        let (cols, rows) = (64, crate::terminal::MAX_TERMINAL_ROWS);
        let mut terminal = crate::terminal::TerminalState::new(cols, rows);
        for row in 0..rows {
            for col in 0..cols {
                terminal.vt.screen.grid.get_mut(row, col).character = 'x';
            }
        }

        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "x", false, true, &mut None);
        assert!(error.is_none());
        assert!(truncated);
        assert_eq!(matches.len(), MAX_SEARCH_MATCHES);
        assert_eq!(matches.last().unwrap().line_id, (rows - 1) as u64);
        let state = SearchState {
            matches,
            results_truncated: truncated,
            ..SearchState::new()
        };
        assert_eq!(
            state.limit_message(),
            Some("Showing up to 20,000 matches in recent output.")
        );
        let complete = SearchState::new();
        assert_eq!(complete.empty_match_label(), "No matches");
        assert_eq!(complete.limit_message(), None);

        let blank_terminal = crate::terminal::TerminalState::new(64, 2);
        let (padding_matches, error, truncated) =
            SearchEngine::search(&blank_terminal, " ", false, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert!(padding_matches.is_empty());
    }

    #[test]
    fn find_budget_covers_live_and_recent_history_in_navigation_order() {
        let mut terminal = crate::terminal::TerminalState::new(8, 2);
        terminal.process_input(b"old123\r\nhit-hit\r\nhit-hit\r\nhit-hit");
        assert_eq!(terminal.scrollback.len(), 2);
        for (regex, case_sensitive) in [(false, true), (false, false), (true, true)] {
            let (matches, error, truncated) = SearchEngine::search_with_scan_budget(
                &terminal,
                "hit",
                SearchMode {
                    use_regex: regex,
                    case_sensitive,
                    whole_word: false,
                },
                &mut None,
                21,
                None,
            );
            assert!(error.is_none());
            assert!(truncated);
            assert_eq!(
                matches
                    .iter()
                    .map(|found| (found.line_id, found.col_start))
                    .collect::<Vec<_>>(),
                vec![(1, 0), (1, 4), (2, 0), (2, 4), (3, 0), (3, 4)],
            );
        }

        let (matches, error, truncated) = SearchEngine::search_with_scan_budget(
            &terminal,
            "old123",
            SearchMode {
                case_sensitive: true,
                ..Default::default()
            },
            &mut None,
            21,
            None,
        );
        assert!(error.is_none());
        assert!(truncated);
        assert!(matches.is_empty());
        let mut state = SearchState::new();
        state.matches = matches;
        state.results_truncated = truncated;
        assert_eq!(state.empty_match_label(), "0 matches (partial)");
        assert_eq!(
            state.limit_message(),
            Some("Search limited to 8 MiB of recent output.")
        );
        let (matches, error, truncated) =
            SearchEngine::search(&terminal, "old123", false, true, &mut None);
        assert!(error.is_none());
        assert!(!truncated);
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn resized_scrollback_never_reports_a_wrong_highlight_coordinate() {
        let mut terminal = crate::terminal::TerminalState::new(4, 2);
        let old_width_line = vec![crate::terminal::TerminalCell::default(); 8];
        terminal
            .scrollback
            .push_back(crate::terminal::ScrollbackLine::compress(
                &old_width_line,
                false,
            ));
        terminal.total_lines_scrolled = 1;
        terminal.scroll_offset = 1;

        let search_match = SearchMatch {
            line_id: 0,
            col_start: 5,
            col_end: 6,
        };
        assert!(!terminal.viewport_buffer_mapping_is_exact());
        assert_eq!(search_match.viewport_row(&terminal), None);
    }

    #[test]
    fn projection_diagnostic_is_scoped_to_stable_session_and_policy() {
        let mut state = SearchState::new();
        state.projection_message = Some("hidden".to_owned());
        state.hidden_projection_zone = Some(1);
        state.projection_policy_revision = Some(4);
        state.results_session_id = Some("session-a".to_owned());
        state.results_criteria = Some((state.query.clone(), state.mode()));

        assert!(state.projection_diagnostic_is_current("session-a", 4));
        assert!(!state.projection_diagnostic_is_current("session-b", 4));
        assert!(!state.projection_diagnostic_is_current("session-a", 5));

        state.clear_projection_diagnostic();
        assert!(!state.projection_diagnostic_is_current("session-a", 4));
        assert!(state.hidden_projection_zone.is_none());
    }
}
