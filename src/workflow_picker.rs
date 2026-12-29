//! 工作流选择器与参数填写对话框的纯状态层（Ctrl+Shift+M 打开）。
//!
//! 发现、读取、校验、渲染全部搬去了 `jterm_core::workflows`（迁移说明见
//! [`crate::workflows`]）；这里只剩 egui 真正需要的两样东西：浮层的
//! 查询/高亮/聚焦，以及参数对话框里 `TextEdit` 必须拿到的可变缓冲区。
//!
//! [`WorkflowPicker`] 负责普通搜索词的模糊排名。界面层保留完整单行查询，
//! 在共享排名上按标签、解释器和参数筛选。分页、高亮、导航与确认共用
//! 这一份筛选后的索引，不会在标签改变时选到被隐藏的工作流。
//!
//! 参数模型换成核心的 [`ArgsForm`]：它把“文件没声明默认值、用户也没填”与
//! “用户主动填了空串”分开保存。旧实现把每个已声明参数都用空串预填，
//! `render` 的 missing-values 守卫因此在 ember 里永远不会触发——
//! `kill -9 {pid}` 空着提交会渲染成 `kill -9 ` 并回填提示符。现在这种提交
//! 报 `missing values: pid`，对话框保持打开，缺值的行在按 Enter 之前就带
//! 星号标记。
//!
//! 展示文本仍然一律经过 `visible_bounded`，但理由要说清楚：加载期确实已经
//! 拒绝了名称/描述/标签/命令里的控制与双向字符，所以转义那一半是纵深防御；
//! 真正不可省的是字节封顶——命令模板可以有 64 KiB，`missing values:` 可以
//! 把 64 个参数名串起来，单行 egui label 不该拿到这种长度。加上错误串是这
//! 个面上唯一没经过加载期校验的字符串，这一层保留。

use crate::review_text::{
    bounded_picker_filter, canonical_text, contains_spoofing_or_replacement, lowercase_key,
};
use crate::workflows::{ArgsForm, Workflow, WorkflowArg};
use jterm_core::workflows::{PickerPolicy, WorkflowPicker, MAX_WORKFLOW_COMMAND_BYTES};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::sync::atomic::{AtomicU64, Ordering};

/// 一次渲染/导航的最大结果数。与历史选择器一致：键盘选择与绘制共用
/// `filtered()`，上限同时约束两者。
pub const MAX_RESULTS: usize = 15;
// Rank the entire bounded library once per query. Both navigation and the
// renderer use one page of that ranking.
const PICKER_POLICY: PickerPolicy = PickerPolicy::new(jterm_core::workflows::MAX_WORKFLOWS, false);
/// 展示用名称/描述/命令预览的字节预算（仅影响显示，不影响回填文本）。
const MAX_LABEL_BYTES: usize = 256;
const MAX_PREVIEW_BYTES: usize = 4 * 1024;

/// 单行展示的安全截断：控制/隐形/双向字符显式转义，绝不带格式效应进 UI。
pub fn display_label(text: &str) -> String {
    crate::review_text::visible_bounded(text, MAX_LABEL_BYTES)
}

/// 对话框里的命令模板预览（等宽、可选中）。
pub fn display_command_preview(command: &str) -> String {
    crate::review_text::visible_bounded(command, MAX_PREVIEW_BYTES)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ArgumentFilter {
    #[default]
    Unrestricted,
    Without,
    With,
    Required,
    Optional,
}

impl ArgumentFilter {
    fn parse(value: &str) -> Result<Self, &'static str> {
        if value.eq_ignore_ascii_case("yes") || value == "有" {
            Ok(Self::With)
        } else if value.eq_ignore_ascii_case("no") || value == "无" {
            Ok(Self::Without)
        } else if value.eq_ignore_ascii_case("required") || value == "必填" {
            Ok(Self::Required)
        } else if value.eq_ignore_ascii_case("optional") || value == "可选" {
            Ok(Self::Optional)
        } else {
            Err("Use args:yes, args:no, args:required or args:optional.")
        }
    }

    // A positive arg:name implies args:yes. Intersect restrictions in either
    // order so a broad token cannot undo a narrower one.
    fn restrict(&mut self, next: Self) -> Result<(), &'static str> {
        *self = match (*self, next) {
            (Self::Unrestricted, _) | (Self::With, Self::Optional | Self::Required) => next,
            (Self::Optional | Self::Required, Self::With) => *self,
            _ if *self == next => next,
            _ => return Err("Choose compatible argument filters."),
        };
        Ok(())
    }

    fn matches(self, args: &[WorkflowArg]) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::Without => args.is_empty(),
            Self::With => !args.is_empty(),
            Self::Required => args.iter().any(|arg| arg.default.is_none()),
            Self::Optional => !args.is_empty() && args.iter().all(|arg| arg.default.is_some()),
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum WorkflowField {
    Tag,
    Shell,
    Argument,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct FieldFilter<'a> {
    field: WorkflowField,
    exclude: bool,
    values: Vec<Cow<'a, str>>,
}

// Tags are display metadata. Do not fold argument identifiers, shell names
// or the free text that determines the core ranking.
fn tag_key(text: &str) -> Cow<'_, str> {
    let mut key = canonical_text(text);
    if let Cow::Owned(lower) = lowercase_key(&key) {
        key = Cow::Owned(lower);
    } else if key.bytes().any(|b| b.is_ascii_uppercase()) {
        key.to_mut().make_ascii_lowercase();
    } else {
        return key;
    }
    // Some uppercase sequences only compose after lowercasing, e.g.
    // J followed by a caron becomes the single lowercase letter ǰ.
    if let Cow::Owned(composed) = canonical_text(&key) {
        return Cow::Owned(composed);
    }
    key
}

impl WorkflowField {
    // Only a quote at the beginning of a tag value opens a phrase. Consume
    // separators inside quotes literally, including commas in translated tags.
    fn take_values<'a>(
        &self,
        input: &mut &'a str,
        invalid: &'static str,
    ) -> Result<Vec<Cow<'a, str>>, &'static str> {
        const SEPARATORS: [char; 3] = [',', '，', '、'];
        let mut values = Vec::new();
        loop {
            let (item, rest) = if let Some(quote @ ('“' | '‘' | '「' | '『' | '"' | '\'')) =
                input.chars().next().filter(|_| *self == Self::Tag)
            {
                let close = jterm_core::artifact_uri::closing_bracket(quote).unwrap_or(quote);
                input[quote.len_utf8()..]
                    .split_once(close)
                    .ok_or("Close the quoted tag.")?
            } else {
                let end = input
                    .find(|c: char| c.is_whitespace() || SEPARATORS.contains(&c))
                    .unwrap_or(input.len());
                input.split_at(end)
            };
            if item.trim().is_empty() {
                return Err(invalid);
            }
            values.push(match self {
                Self::Tag => tag_key(item),
                Self::Shell if item.bytes().any(|b| b.is_ascii_uppercase()) => {
                    Cow::Owned(item.to_ascii_lowercase())
                }
                _ => Cow::Borrowed(item),
            });
            if let Some(more) = rest.strip_prefix(SEPARATORS) {
                *input = more;
            } else if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                *input = rest.trim_start();
                return Ok(values);
            } else {
                return Err(invalid);
            }
        }
    }
}

// Each token must match. A negative token excludes the entire set of
// alternatives. The core's smart-case matcher gets the original free text.
#[derive(Default)]
struct WorkflowFilter<'a> {
    fields: Vec<FieldFilter<'a>>,
    args: ArgumentFilter,
}

impl<'a> WorkflowFilter<'a> {
    fn parse(query: &'a str) -> Result<(Self, String), &'static str> {
        if contains_spoofing_or_replacement(query) {
            return Err("Edit the shortened or invalid query before selecting a workflow.");
        }
        let mut filter = Self::default();
        if !query.contains([':', '：']) {
            return Ok((filter, query.to_owned()));
        }
        let mut words = Vec::new();
        let mut rest = query.trim_start();
        while let Some(word) = rest.split_whitespace().next() {
            let (key, value) = word.split_once([':', '：']).unwrap_or_default();
            let value_and_tail = &rest[word.len() - value.len()..];
            rest = rest[word.len()..].trim_start();
            if key.eq_ignore_ascii_case("args") || key == "参数" {
                filter.args.restrict(ArgumentFilter::parse(value)?)?;
                continue;
            }

            let exclude = key.starts_with('-');
            let key = key.strip_prefix('-').unwrap_or(key);
            let (field, invalid) = if key.eq_ignore_ascii_case("tag") || key == "标签" {
                (
                    WorkflowField::Tag,
                    "Supply a tag, e.g. tag:git,\"release notes\".",
                )
            } else if key.eq_ignore_ascii_case("shell") || key == "解释器" {
                (WorkflowField::Shell, "Supply a shell, e.g. shell:bash.")
            } else if key.eq_ignore_ascii_case("arg") || key == "参数名" {
                if !exclude {
                    filter.args.restrict(ArgumentFilter::With)?;
                }
                (
                    WorkflowField::Argument,
                    "Supply an argument name, e.g. arg:target.",
                )
            } else {
                words.push(word);
                continue;
            };
            rest = value_and_tail;
            let mut values = field.take_values(&mut rest, invalid)?;
            // Collapse repeated alternatives and clauses before scanning the library.
            values.sort_unstable();
            values.dedup();
            filter.fields.push(FieldFilter {
                field,
                values,
                exclude,
            });
        }
        filter.fields.sort_unstable();
        filter.fields.dedup();
        // Plain fuzzy searches retain their original whitespace.
        let fuzzy = if filter.fields.is_empty() && filter.args == ArgumentFilter::Unrestricted {
            query.to_owned()
        } else {
            words.join(" ")
        };
        Ok((filter, fuzzy))
    }

    fn matches(&self, workflow: &Workflow) -> bool {
        // Multiple clauses can inspect the same tag. Compute each key at most
        // once per workflow and only when this query actually uses tag filters.
        let tags = OnceCell::new();
        self.args.matches(&workflow.args)
            && self.fields.iter().all(|filter| {
                let found = match filter.field {
                    WorkflowField::Tag => tags
                        .get_or_init(|| {
                            workflow
                                .tags
                                .iter()
                                .map(|tag| tag_key(tag))
                                .collect::<smallvec::SmallVec<[_; 4]>>()
                        })
                        .iter()
                        .any(|tag| filter.values.binary_search(tag).is_ok()),
                    WorkflowField::Shell => workflow.shell.as_deref().is_some_and(|shell| {
                        filter.values.iter().any(|v| shell.eq_ignore_ascii_case(v))
                    }),
                    WorkflowField::Argument => workflow.args.iter().any(|arg| {
                        filter
                            .values
                            .binary_search_by(|name| name.as_ref().cmp(&arg.name))
                            .is_ok()
                    }),
                };
                found != filter.exclude
            })
    }
}

/// A batch of key events can request only one action. Copy wins in either
/// order so that Ctrl+Enter can never fall through to terminal insertion.
#[derive(PartialEq, Eq)]
enum WorkflowIntent {
    Confirm,
    Copy,
}

/// 工作流选择器状态。打开后异步接收一次库快照；重开和失败后的 Retry
/// 会重新扫描，加载期间保留查询但不允许确认旧结果。
pub struct WorkflowPickerState {
    opening_id: u64,
    target_session_id: Option<String>,
    /// 是否需要聚焦搜索框（egui 文本框在浮层打开后的第一帧取焦）。
    pub needs_focus: bool,
    intent: Option<WorkflowIntent>,
    picker: WorkflowPicker,
    // Positions in the core ranking, reused across edits. The highlighted
    // index is absolute within these rows, including pages off screen.
    rows: Vec<usize>,
    selected: usize,
    filter_error: Option<&'static str>,
    scroll_to_selected: bool,
    query: String,
    /// egui 的 `TextEdit` 所需可变缓冲，由 [`Self::sync_query`] 规范化并写回。
    query_buffer: String,
    library_revision: u64,
    loading: bool,
    load_error: Option<String>,
    library_value: Option<std::sync::Arc<crate::workflows::LibraryScan>>,
}

impl WorkflowPickerState {
    /// 条目按拿到的顺序原样持有。顺序是加载策略的事，只说一次
    /// （[`crate::workflows::LOAD_ORDER`]）；旧实现在这里又按名字排了一遍，等于把
    /// 加载顺序悄悄覆盖掉——两处口径一旦不同，用户看到的是这一处。
    pub fn new(entries: Vec<Workflow>) -> Self {
        Self {
            opening_id: allocate_args_opening(&NEXT_ARGS_OPENING),
            target_session_id: None,
            needs_focus: true,
            intent: None,
            rows: (0..entries.len().min(PICKER_POLICY.max_results())).collect(),
            selected: 0,
            filter_error: None,
            query: String::new(),
            picker: WorkflowPicker::new(entries, PICKER_POLICY),
            scroll_to_selected: true,
            query_buffer: String::new(),
            library_revision: 0,
            loading: false,
            load_error: None,
            library_value: None,
        }
    }

    /// Reopened pickers must not inherit query history or a held row gesture.
    pub fn opening_id(&self) -> u64 {
        self.opening_id
    }

    pub fn with_target(mut self, session_id: String) -> Self {
        self.target_session_id = Some(session_id);
        self
    }

    pub fn target_session_id(&self) -> Option<&str> {
        self.target_session_id.as_deref()
    }

    pub fn request_confirm(&mut self) {
        if !self.loading && self.filter_error.is_none() {
            self.intent.get_or_insert(WorkflowIntent::Confirm);
        }
    }

    pub fn take_confirm_request(&mut self) -> bool {
        self.take_intent(WorkflowIntent::Confirm)
    }

    pub fn request_copy(&mut self) {
        self.intent =
            (!self.loading && self.filter_error.is_none()).then_some(WorkflowIntent::Copy);
    }

    pub fn take_copy_request(&mut self) -> bool {
        self.take_intent(WorkflowIntent::Copy)
    }

    fn take_intent(&mut self, intent: WorkflowIntent) -> bool {
        self.intent.take_if(|pending| *pending == intent).is_some()
            && !self.loading
            && self.filter_error.is_none()
    }

    pub fn begin_loading(&mut self, revision: u64) {
        self.library_revision = revision;
        self.loading = true;
        self.load_error = None;
        self.intent = None;
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// A refreshed list must not inherit a pointer press on the previous list.
    pub fn library_revision(&self) -> u64 {
        self.library_revision
    }

    /// Update the current opening in place: user input and target ownership
    /// survive loading, while a dropped/reopened picker has its own identity.
    pub fn apply_library_snapshot(
        &mut self,
        snapshot: &jterm_core::workflows::RefreshSnapshot<crate::workflows::LibraryScan>,
    ) -> bool {
        if snapshot.revision < self.library_revision {
            return false;
        }
        self.loading = snapshot.loading;
        if snapshot.loading {
            self.intent = None;
            return false;
        }
        self.load_error.clone_from(&snapshot.error);
        if snapshot.revision == self.library_revision {
            return false;
        }
        self.library_revision = snapshot.revision;
        let unchanged = self
            .library_value
            .as_ref()
            .is_some_and(|previous| std::sync::Arc::ptr_eq(previous, &snapshot.value))
            || self.picker.entries() == snapshot.value.workflows.as_slice();
        self.library_value = Some(std::sync::Arc::clone(&snapshot.value));
        if unchanged {
            return true;
        }
        // A workflow can be edited in place. Restoring its highlight by
        // source path must not transfer a queued Enter to the new command.
        self.intent = None;
        let selected = self.selected_workflow().cloned();
        self.picker = WorkflowPicker::new(snapshot.value.workflows.clone(), PICKER_POLICY);
        self.rebuild_rows();
        if let Some(selected) = selected {
            // Edits can move the same source to another page in the ranking.
            let index = self.rows.iter().position(|&index| {
                self.picker
                    .workflow_at_filtered(index)
                    .is_some_and(|candidate| {
                        selected.source_path.as_ref().map_or_else(
                            || candidate == &selected,
                            |path| candidate.source_path.as_ref() == Some(path),
                        )
                    })
            });
            if let Some(index) = index {
                self.selected = index;
            }
        }
        self.scroll_to_selected = true;
        true
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn filter_error(&self) -> Option<&'static str> {
        self.filter_error
    }

    /// 给 egui 一帧的编辑权限；调用方随后必须调用 [`Self::sync_query`]。
    pub fn query_buffer_mut(&mut self) -> &mut String {
        &mut self.query_buffer
    }

    pub fn sync_query(&mut self) {
        if self.query_buffer == self.query {
            return;
        }
        let query = bounded_picker_filter(&self.query_buffer);
        // Drop any excess allocation from a large paste.
        self.query_buffer = query.clone();
        self.query = query;
        self.rebuild_rows();
        self.scroll_to_selected = true;
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        self.selected = 0;
        let (filter, fuzzy) = match WorkflowFilter::parse(&self.query) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.filter_error = Some(error);
                self.intent = None;
                return;
            }
        };
        self.filter_error = None;
        // The core reuses its score cache when only metadata changes.
        self.picker.set_query(fuzzy);
        for index in 0..PICKER_POLICY.max_results() {
            let Some(workflow) = self.picker.workflow_at_filtered(index) else {
                break;
            };
            if filter.matches(workflow) {
                self.rows.push(index);
            }
        }
    }

    pub fn match_count(&self) -> usize {
        self.rows.len()
    }

    pub fn visible_range(&self) -> std::ops::Range<usize> {
        let start = self.selected / MAX_RESULTS * MAX_RESULTS;
        start..(start + MAX_RESULTS).min(self.match_count())
    }

    pub fn selected(&self) -> usize {
        self.selected % MAX_RESULTS
    }

    pub fn select(&mut self, index: usize) -> bool {
        let range = self.visible_range();
        if self.loading || index >= range.len() {
            return false;
        }
        self.selected = range.start + index;
        true
    }

    /// Borrow the current page without allocating a Vec per frame.
    pub fn filtered(&self) -> smallvec::SmallVec<[&Workflow; MAX_RESULTS]> {
        self.rows[self.visible_range()]
            .iter()
            .map_while(|&i| self.picker.workflow_at_filtered(i))
            .collect()
    }

    fn navigate_to(&mut self, position: usize) {
        if self.loading || position >= self.match_count() {
            return;
        }
        self.selected = position;
        // Enter then Arrow in one batch cannot accept the replacement row.
        self.intent = None;
        self.needs_focus = true;
        self.scroll_to_selected = true;
    }

    pub fn change_page(&mut self, forward: bool) {
        let range = self.visible_range();
        if forward {
            self.navigate_to(range.end);
        } else if range.start > 0 {
            self.navigate_to(range.start - MAX_RESULTS);
        }
    }

    pub fn jump_to_boundary(&mut self, last: bool) {
        self.navigate_to(if last {
            self.match_count().saturating_sub(1)
        } else {
            0
        });
    }

    pub fn select_next(&mut self) {
        let range = self.visible_range();
        let next = self.selected + 1;
        self.navigate_to(if next < range.end { next } else { range.start });
    }

    pub fn select_prev(&mut self) {
        if self.selected() == 0 {
            self.select_last();
        } else {
            self.navigate_to(self.selected - 1);
        }
    }

    pub fn select_page(&mut self, delta: isize) {
        let range = self.visible_range();
        let index = self
            .selected()
            .saturating_add_signed(delta)
            .min(range.len().saturating_sub(1));
        self.navigate_to(range.start + index);
    }

    pub fn select_first(&mut self) {
        self.navigate_to(self.visible_range().start);
    }

    pub fn select_last(&mut self) {
        self.navigate_to(self.visible_range().end.saturating_sub(1));
    }

    /// Reveal only after query or keyboard navigation, not on idle repaint.
    pub fn take_scroll_to_selected(&mut self) -> bool {
        std::mem::take(&mut self.scroll_to_selected)
    }

    /// 当前高亮的工作流（按过滤结果中的位置）。
    pub fn selected_workflow(&self) -> Option<&Workflow> {
        self.picker
            .workflow_at_filtered(*self.rows.get(self.selected)?)
    }
}

/// A workflow never follows a replacement foreground terminal.
pub(crate) fn workflow_target_is_active(expected: &str, active: Option<&str>) -> bool {
    !expected.is_empty() && active == Some(expected)
}

static NEXT_ARGS_OPENING: AtomicU64 = AtomicU64::new(0);

fn allocate_args_opening(counter: &AtomicU64) -> u64 {
    // Identity allocation only; no shared form state is published here.
    let mut opening = counter.load(Ordering::Relaxed);
    loop {
        let next = opening
            .checked_add(1)
            .expect("workflow opening ID exhausted");
        match counter.compare_exchange_weak(opening, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return opening,
            Err(current) => opening = current,
        }
    }
}

/// 参数填写对话框状态：核心 [`ArgsForm`] 的 egui 外壳。
pub struct WorkflowArgsState {
    target_session_id: Option<String>,
    opening_id: u64,
    form: ArgsForm,
    preview: OnceCell<WorkflowPreview>,
    /// 每行的编辑缓冲。egui 的 `TextEdit` 要 `&mut String`，而 [`ArgsForm`]
    /// 刻意不外借内部值——Unset 与 Supplied("") 一旦被同一个 `&mut String`
    /// 抹平，缺值守卫就又没了。缓冲只是显示侧，[`Self::sync`] 是唯一写回
    /// 模型的入口。
    buffers: Vec<String>,
    // Oversized edits stay only in the widget. The form's previous value is
    // never eligible for preview or submission while a row is blocked.
    oversized: Vec<bool>,
    /// 提交失败的错误信息（anvil 在同一对话框内显示错误并保持打开）。
    pub error: Option<String>,
    /// 是否需要聚焦第一个参数输入框。
    pub needs_focus: bool,
    intent: Option<WorkflowIntent>,
}

impl WorkflowArgsState {
    pub fn new(workflow: Workflow) -> Self {
        let form = ArgsForm::new(workflow);
        // 有默认值的行预填默认值，没有的行是空的——空在这里表示“还没填”，
        // 不表示“填了空串”。
        let buffers = (0..form.len())
            .map(|index| form.value(index).to_string())
            .collect();
        Self {
            target_session_id: None,
            opening_id: allocate_args_opening(&NEXT_ARGS_OPENING),
            oversized: vec![false; form.len()],
            form,
            preview: OnceCell::new(),
            buffers,
            error: None,
            needs_focus: true,
            intent: None,
        }
    }

    pub fn with_target(mut self, session_id: String) -> Self {
        self.target_session_id = Some(session_id);
        self
    }

    pub fn target_session_id(&self) -> Option<&str> {
        self.target_session_id.as_deref()
    }

    /// Return true only after whole-message queue admission. A refusal keeps
    /// this exact opening and its raw buffers available for explicit retry.
    pub fn submit_with(&mut self, admit: impl FnOnce(&str, &str) -> Result<(), String>) -> bool {
        self.sync();
        let result = self
            .target_session_id
            .as_deref()
            .ok_or_else(|| "The workflow's original terminal is unavailable".to_owned())
            .and_then(|target| self.render().and_then(|command| admit(target, &command)));
        self.finish_action(result)
    }

    /// Copy the validated full command, independent of any terminal. The
    /// display preview may be clipped, escaped or still contain placeholders.
    pub fn copy_with(&mut self, copy: impl FnOnce(&str) -> Result<(), String>) -> bool {
        self.sync();
        let result = self.render().and_then(|command| copy(&command));
        self.finish_action(result)
    }

    fn finish_action(&mut self, result: Result<(), String>) -> bool {
        self.error = result.err();
        self.error.is_none()
    }

    /// Stable while editing/retrying this form, fresh even when the same
    /// workflow is reopened. Retained egui memory must not cross openings.
    pub fn opening_id(&self) -> u64 {
        self.opening_id
    }

    pub fn request_confirm(&mut self) {
        self.intent.get_or_insert(WorkflowIntent::Confirm);
    }

    pub fn take_confirm_request(&mut self) -> bool {
        self.intent
            .take_if(|intent| *intent == WorkflowIntent::Confirm)
            .is_some()
    }

    pub fn request_copy(&mut self) {
        self.intent = Some(WorkflowIntent::Copy);
    }

    pub fn take_copy_request(&mut self) -> bool {
        self.intent
            .take_if(|intent| *intent == WorkflowIntent::Copy)
            .is_some()
    }

    pub fn workflow(&self) -> &Workflow {
        self.form.workflow()
    }

    /// 参数行数（= 声明的参数个数）。
    pub fn arg_count(&self) -> usize {
        self.form.len()
    }

    /// 一行的参数声明与它的编辑缓冲。一次取出两半，渲染循环就不必同时借
    /// `form` 和 `buffers`。
    pub fn row_mut(&mut self, index: usize) -> Option<(&WorkflowArg, &mut String)> {
        let arg = self.form.args().get(index)?;
        let buffer = self.buffers.get_mut(index)?;
        Some((arg, buffer))
    }

    /// 把缓冲写回模型：绘制完一帧后调用一次。
    ///
    /// 判据是内容而不是 egui 的 `changed()` 事件——模型与用户眼前的输入框
    /// 之间不能有第二个真相，一个漏掉的事件会让回填的命令和屏幕上的字不一
    /// 样。内容相同就不写：这样“从没动过、文件也没给默认值”的行保持 Unset，
    /// 缺值守卫才有东西可依据；一旦用户敲了字（哪怕后来又删空），这一行就
    /// 变成“用户提供的值”，空串能不能用由核心的 `render` 判定。
    pub fn sync(&mut self) {
        let mut changed = false;
        for index in 0..self.buffers.len() {
            let oversized = self.buffers[index].len() > MAX_WORKFLOW_COMMAND_BYTES;
            if oversized != self.oversized[index] {
                self.oversized[index] = oversized;
                changed = true;
            }
            if !oversized && self.form.value(index) != self.buffers[index] {
                self.form.set(index, self.buffers[index].clone());
                changed = true;
            }
        }
        if changed {
            self.invalidate_preview();
        }
    }

    fn size_error(&self) -> Option<String> {
        let index = self.oversized.iter().position(|&blocked| blocked)?;
        let name = &self.form.args()[index].name;
        let kib = MAX_WORKFLOW_COMMAND_BYTES / 1024;
        Some(format!("Argument exceeds {kib} KiB · {name}"))
    }

    fn invalidate_preview(&mut self) {
        self.preview.take();
        self.error = self.size_error();
    }

    // The preview and every required-field marker describe the same form
    // revision. A batch of edits or resets only needs one rebuild.
    fn preview(&self) -> &WorkflowPreview {
        self.preview.get_or_init(|| WorkflowPreview::new(self))
    }

    pub fn preview_text(&self) -> &str {
        &self.preview().text
    }

    pub fn is_missing(&self, index: usize) -> bool {
        self.preview().missing.get(index).copied().unwrap_or(false)
    }

    pub fn missing_summary(&self) -> Option<&str> {
        self.preview().summary.as_deref()
    }

    /// 恢复单个参数到默认状态（有默认值回填默认值，否则清空并回到未填写状态）。
    pub fn reset_arg(&mut self, index: usize) {
        if index < self.buffers.len() {
            self.form.clear(index);
            self.buffers[index] = self.form.value(index).to_string();
            self.oversized[index] = false;
            self.invalidate_preview();
        }
    }

    /// 用已同步的输入渲染命令模板。先拒绝只留在编辑缓冲区的超长值，
    /// 其余校验（控制/隐形字符、缺失占位符、review-input 边界）交给核心。
    pub fn render(&self) -> Result<String, String> {
        if let Some(error) = self.size_error() {
            return Err(error);
        }
        self.form.render()
    }
}

/// UI-only state. The submission path always validates and renders the full
/// form independently, even after a successful preview.
struct WorkflowPreview {
    text: String,
    missing: Vec<bool>,
    summary: Option<String>,
}

impl WorkflowPreview {
    fn new(state: &WorkflowArgsState) -> Self {
        let form = &state.form;
        let missing_names: std::collections::HashSet<_> = form.missing().into_iter().collect();
        let mut names = Vec::new();
        let mut missing = Vec::with_capacity(form.len());
        for (index, arg) in form.args().iter().enumerate() {
            let required = !state.oversized[index] && missing_names.contains(arg.name.as_str());
            if required {
                names.push(arg.name.as_str());
            }
            missing.push(required);
        }
        let summary = (!names.is_empty()).then(|| display_label(&names.join(", ")));
        let text = Self::expand(state, &missing)
            .map(|command| display_command_preview(&command))
            .unwrap_or_else(|error| display_label(&format!("Preview unavailable: {error}")));
        Self {
            text,
            missing,
            summary,
        }
    }

    fn expand(state: &WorkflowArgsState, missing: &[bool]) -> Result<String, String> {
        use jterm_core::workflows::substitute;

        if let Some(error) = state.size_error() {
            return Err(error);
        }
        let form = &state.form;
        let mut bindings = Vec::with_capacity(form.len());
        for (index, arg) in form.args().iter().enumerate() {
            // Leave required placeholders visible even after clearing a field.
            // Explicitly empty defaults are valid bindings.
            if missing[index] {
                continue;
            }
            let value = form.value(index);
            if value.len() > MAX_WORKFLOW_COMMAND_BYTES {
                return Err(format!(
                    "argument exceeds {MAX_WORKFLOW_COMMAND_BYTES} bytes"
                ));
            }
            bindings.push((arg.name.clone(), value.to_owned()));
        }
        // Core matches nested and unterminated braces in linear time, checking
        // the byte budget before each expansion, including incomplete forms.
        substitute(&form.workflow().command, &bindings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow(name: &str, description: &str, tags: &[&str]) -> Workflow {
        Workflow {
            name: name.to_string(),
            description: description.to_string(),
            command: "echo ok".to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            shell: None,
            args: Vec::new(),
            source_path: None,
        }
    }

    fn arg(name: &str, default: Option<&str>) -> WorkflowArg {
        WorkflowArg {
            name: name.to_string(),
            description: String::new(),
            default: default.map(str::to_string),
        }
    }

    fn library_snapshot(
        name: &str,
        revision: u64,
        loading: bool,
        error: Option<&str>,
    ) -> jterm_core::workflows::RefreshSnapshot<crate::workflows::LibraryScan> {
        jterm_core::workflows::RefreshSnapshot {
            value: std::sync::Arc::new(crate::workflows::LibraryScan {
                workflows: vec![workflow(name, "", &[])],
                refused: Vec::new(),
            }),
            revision,
            loading,
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn loading_keeps_query_and_target_but_never_confirms_stale_entries() {
        let mut picker =
            WorkflowPickerState::new(vec![workflow("old", "", &[])]).with_target("original".into());
        let opening = picker.opening_id();
        picker.begin_loading(4);
        *picker.query_buffer_mut() = "new".into();
        picker.sync_query();
        picker.request_confirm();
        assert!(!picker.take_confirm_request());
        assert!(!picker.apply_library_snapshot(&library_snapshot("old", 5, true, None)));
        assert!(picker.is_loading());
        assert!(picker.filtered().is_empty());
        assert!(picker.apply_library_snapshot(&library_snapshot("new", 6, false, None)));
        assert!(!picker.is_loading());
        assert_eq!(picker.opening_id(), opening);
        assert_eq!(picker.target_session_id(), Some("original"));
        assert_eq!(picker.query(), "new");
        assert_eq!(picker.selected_workflow().unwrap().name, "new");
        assert!(
            !picker.take_confirm_request(),
            "loading Enter must not be replayed"
        );
        assert!(!picker.apply_library_snapshot(&library_snapshot("old", 5, false, None)));
        assert_eq!(picker.selected_workflow().unwrap().name, "new");
        picker.request_confirm();
        assert!(picker.take_confirm_request());
    }

    #[test]
    fn loading_freezes_disabled_workflow_rows() {
        let mut picker = WorkflowPickerState::new(vec![
            workflow("one", "", &[]),
            workflow("two", "", &[]),
            workflow("three", "", &[]),
        ]);
        assert!(picker.select(1));
        picker.begin_loading(1);
        assert!(!picker.select(2));
        picker.select_next();
        assert_eq!(picker.selected(), 1);
        picker.select_first();
        assert_eq!(picker.selected(), 1);
        picker.select_last();
        assert_eq!(picker.selected(), 1);
    }

    #[test]
    fn failed_refresh_keeps_last_good_entries_and_retry_clears_its_error() {
        let mut picker = WorkflowPickerState::new(Vec::new()).with_target("A".into());
        picker.begin_loading(4);
        assert!(picker.apply_library_snapshot(&library_snapshot(
            "last good",
            6,
            false,
            Some("worker stopped")
        )));
        assert_eq!(picker.load_error(), Some("worker stopped"));
        assert_eq!(picker.selected_workflow().unwrap().name, "last good");
        let previous_row = egui::Id::new((picker.opening_id(), picker.library_revision(), 0));
        picker.begin_loading(6);
        assert!(picker.is_loading());
        assert_eq!(picker.load_error(), None);
        assert!(picker.apply_library_snapshot(&library_snapshot("new", 8, false, None)));
        assert_ne!(
            previous_row,
            egui::Id::new((picker.opening_id(), picker.library_revision(), 0))
        );
        assert_eq!(picker.load_error(), None);
    }

    #[test]
    fn refresh_keeps_selection_for_unchanged_or_reordered_workflows() {
        let mut alpha = workflow("alpha", "", &[]);
        alpha.source_path = Some("/workflows/alpha.toml".into());
        let mut beta = workflow("beta", "", &[]);
        beta.source_path = Some("/workflows/beta.toml".into());
        let mut snapshot = jterm_core::workflows::RefreshSnapshot {
            value: std::sync::Arc::new(crate::workflows::LibraryScan {
                workflows: vec![alpha.clone(), beta.clone()],
                refused: Vec::new(),
            }),
            revision: 2,
            loading: false,
            error: None,
        };
        let mut picker = WorkflowPickerState::new(Vec::new());
        assert!(picker.apply_library_snapshot(&snapshot));
        assert!(picker.select(1));
        picker.take_scroll_to_selected();
        let unchanged_entries = picker.picker.entries().as_ptr();

        snapshot.revision = 4;
        snapshot.error = Some("worker failed".into());
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.selected(), 1);
        assert_eq!(picker.picker.entries().as_ptr(), unchanged_entries);
        assert!(!picker.take_scroll_to_selected());

        snapshot.revision = 6;
        snapshot.error = None;
        snapshot.value = std::sync::Arc::new((*snapshot.value).clone());
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.selected(), 1);
        assert_eq!(picker.picker.entries().as_ptr(), unchanged_entries);

        picker.request_confirm();
        beta.command = "echo edited".into();
        snapshot.revision = 8;
        snapshot.value = std::sync::Arc::new(crate::workflows::LibraryScan {
            workflows: vec![beta, alpha.clone()],
            refused: Vec::new(),
        });
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.selected(), 0);
        assert_eq!(picker.selected_workflow().unwrap().command, "echo edited");
        assert!(
            !picker.take_confirm_request(),
            "the edited command needs a new Enter"
        );

        snapshot.revision = 10;
        snapshot.value = std::sync::Arc::new(crate::workflows::LibraryScan {
            workflows: vec![alpha],
            refused: Vec::new(),
        });
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.selected_workflow().unwrap().name, "alpha");
    }

    #[test]
    fn blocked_background_scan_can_finish_into_reopened_picker_without_retargeting_it() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let library =
            jterm_core::workflows::BackgroundRefresh::new(crate::workflows::LibraryScan::default());
        let mut previous = WorkflowPickerState::new(Vec::new()).with_target("old terminal".into());
        previous.begin_loading(library.snapshot().revision);
        let previous_opening = previous.opening_id();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        assert!(library.refresh(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            crate::workflows::LibraryScan {
                workflows: vec![workflow("arrived", "", &[])],
                refused: Vec::new(),
            }
        }));
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(library.snapshot().loading);
        drop(previous);
        let mut current = WorkflowPickerState::new(Vec::new()).with_target("new terminal".into());
        current.begin_loading(library.snapshot().revision);
        assert!(!library.refresh(|| panic!("a second worker must not run")));
        *current.query_buffer_mut() = "arrived".into();
        current.sync_query();
        current.request_confirm();
        assert!(!current.take_confirm_request());
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let ready = loop {
            let snapshot = library.snapshot();
            if !snapshot.loading {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "background scan did not finish");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(current.apply_library_snapshot(&ready));
        assert_ne!(current.opening_id(), previous_opening);
        assert_eq!(current.target_session_id(), Some("new terminal"));
        assert_eq!(current.query(), "arrived");
        assert_eq!(current.selected_workflow().unwrap().name, "arrived");
        assert!(!current.take_confirm_request());
    }

    #[test]
    fn picker_opening_survives_query_navigation_but_not_reopening() {
        let entries = vec![workflow("alpha", "", &[]), workflow("beta", "", &[])];
        let mut picker = WorkflowPickerState::new(entries.clone()).with_target("A".to_owned());
        let opening = picker.opening_id();
        *picker.query_buffer_mut() = "beta".to_owned();
        picker.sync_query();
        picker.select(0);
        picker.request_confirm();
        assert!(picker.take_confirm_request());
        assert_eq!(picker.opening_id(), opening);
        assert_eq!(picker.query(), "beta");
        assert_eq!(picker.target_session_id(), Some("A"));
        let old_root = eframe::egui::Id::new(("Workflows", opening));
        drop(picker);
        let reopened = WorkflowPickerState::new(entries).with_target("A".to_owned());
        assert_ne!(reopened.opening_id(), opening);
        let new_root = eframe::egui::Id::new(("Workflows", reopened.opening_id()));
        assert_ne!(
            old_root.with(("workflow-row", "", 0)),
            new_root.with(("workflow-row", "", 0))
        );
        assert_eq!(reopened.query(), "");
        assert_eq!(reopened.target_session_id(), Some("A"));
    }

    #[test]
    fn picker_window_namespace_contains_query_scroll_and_row_gestures() {
        let source = include_str!("app/rendering.rs");
        let body = source
            .split_once("fn draw_workflow_picker(")
            .unwrap()
            .1
            .split_once("fn workflow_row_label(")
            .unwrap()
            .0;
        assert!(body.contains("egui::Id::new((\"Workflows\", state.opening_id()))"));
        assert!(body.contains("egui::Order::Foreground, window_id"));
        assert!(body.contains(".id(window_id)"));
        assert!(body.contains("TextEdit::singleline(state.query_buffer_mut())"));
        assert!(body.contains(".id_salt(\"workflow-results\")"));
        assert!(body.contains("state.library_revision()"));
        assert!(body.contains("\"workflow-row\""));
    }

    #[test]
    fn empty_query_keeps_the_order_the_loader_chose() {
        // 加载顺序是 `crate::workflows::LOAD_ORDER` 的事：选择器不再重排，所以这里
        // 给的顺序原样出来（真实调用路径上，那个顺序已经是名称序）。
        let state = WorkflowPickerState::new(vec![
            workflow("zeta", "", &[]),
            workflow("alpha", "", &[]),
            workflow("mid", "", &[]),
        ]);
        let names: Vec<&str> = state.filtered().iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["zeta", "alpha", "mid"]);
    }

    #[test]
    fn fuzzy_query_matches_description_and_tags() {
        let mut state = WorkflowPickerState::new(vec![
            workflow("deploy", "Ship the service", &["ops"]),
            workflow("rebase", "Rewrite history", &["git"]),
        ]);
        *state.query_buffer_mut() = "ship".to_string();
        state.sync_query();
        let names: Vec<&str> = state.filtered().iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["deploy"]);

        *state.query_buffer_mut() = "git".to_string();
        state.sync_query();
        let names: Vec<&str> = state.filtered().iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["rebase"]);
    }

    fn search<'a>(state: &'a mut WorkflowPickerState, query: &str) -> Vec<&'a str> {
        *state.query_buffer_mut() = query.to_owned();
        state.sync_query();
        state
            .filtered()
            .into_iter()
            .map(|wf| wf.name.as_str())
            .collect()
    }

    #[test]
    fn workflow_filters_combine_exact_lists_declared_arguments_and_fuzzy_text() {
        let mut deploy = workflow("publish", "ship the service", &["Ops", "上线"]);
        deploy.shell = Some("Bash".into());
        deploy.args = vec![arg("tag", Some("latest"))];
        let mut debug = workflow("inspect", "ship logs", &["ops"]);
        debug.shell = Some("zsh".into());
        let mut state = WorkflowPickerState::new(vec![
            deploy,
            debug,
            workflow("cleanup", "", &["devops"]),
            workflow("update", "", &["git"]),
        ]);
        assert_eq!(
            search(&mut state, "TAG:ops,git"),
            ["publish", "inspect", "update"]
        );
        assert_eq!(search(&mut state, "标签：git、上线"), ["publish", "update"]);
        assert_eq!(
            search(
                &mut state,
                "ship tag:ops TAG:上线 解释器：bash，zsh 参数：有"
            ),
            ["publish"]
        );
        assert_eq!(state.picker.query(), "ship");
        assert_eq!(
            state.query(),
            "ship tag:ops TAG:上线 解释器：bash，zsh 参数：有"
        );
        assert_eq!(
            search(&mut state, "args:NO shell:BASH,zsh tag:ops"),
            ["inspect"]
        );
        assert_eq!(search(&mut state, "shell:zsh 参数：无 logs"), ["inspect"]);
        assert_eq!(search(&mut state, "args:yes"), ["publish"]);
        for query in [
            "shell:sh",
            "tag:op",
            "tag:ship",
            "shell:fish",
            "tag:ops echo ok",
        ] {
            assert!(search(&mut state, query).is_empty(), "{query}");
            assert_eq!(state.filter_error(), None);
            assert!(state.selected_workflow().is_none());
        }
        search(&mut state, "  topic:git  name ");
        assert_eq!(state.picker.query(), "  topic:git  name ");
    }

    #[test]
    fn quoted_workflow_tags_keep_separators_and_filter_before_selection() {
        let mut state = WorkflowPickerState::new(vec![
            workflow(
                "release",
                "ship",
                &["Release Notes", "QA, EU", "部署、上线"],
            ),
            workflow("local", "ship", &["QA", "Release"]),
            workflow("both", "ship", &["ops", "Release notes"]),
        ]);
        assert_eq!(
            search(&mut state, r#"tag:"release notes" -tag:ops ship"#),
            ["release"]
        );
        assert_eq!(state.picker.query(), "ship");
        assert_eq!(
            search(&mut state, "标签：『部署、上线』、ops"),
            ["release", "both"]
        );
        assert_eq!(
            search(&mut state, "tag:QA,'QA, EU' -tag:ops"),
            ["release", "local"]
        );
        assert_eq!(search(&mut state, r#"-tag:"release notes""#), ["local"]);
        assert_eq!(search(&mut state, r#"tag:"qa, eu""#), ["release"]);
        assert_eq!(state.selected_workflow().unwrap().tags[1], "QA, EU");
    }

    #[test]
    fn workflow_tags_compose_again_after_case_conversion() {
        for (upper, lower) in [("J\u{30c}", "ǰ"), ("Ϊ\u{301}", "ΐ")] {
            assert_eq!(tag_key(upper), tag_key(lower));
            let mut state = WorkflowPickerState::new(vec![
                workflow("upper", "", &[upper]),
                workflow("lower", "", &[lower]),
            ]);
            for spelling in [upper, lower] {
                assert_eq!(
                    search(&mut state, &format!("tag:{spelling}")),
                    ["upper", "lower"]
                );
            }
        }
    }

    #[test]
    fn workflow_tag_keys_preserve_accents_identifiers_and_original_commands() {
        let mut entry = workflow("report", "", &["CAFE\u{301}", "ΣΟΣ", "한글"]);
        entry.shell = Some("Écho".into());
        entry.command = "echo Cafe\u{301}".into();
        entry.args = vec![arg("Branch", None)];
        let mut state = WorkflowPickerState::new(vec![entry]);
        assert_eq!(
            search(&mut state, "tag:café tag:σος 标签：한글 arg:Branch"),
            ["report"]
        );
        let selected = state.selected_workflow().unwrap();
        assert_eq!(selected.tags[0], "CAFE\u{301}");
        assert_eq!(selected.command, "echo Cafe\u{301}");
        for miss in [
            "tag:cafe",
            "tag:cafè",
            "-tag:café",
            "arg:branch",
            "shell:écho",
        ] {
            assert!(search(&mut state, miss).is_empty(), "{miss}");
        }
        let (filter, _) = WorkflowFilter::parse("tag:café,CAFE\u{301} 标签：Café").unwrap();
        assert_eq!(filter.fields.len(), 1);
        assert_eq!(filter.fields[0].values.len(), 1);
    }

    #[test]
    fn workflow_repeated_filters_collapse_without_changing_names_or_fuzzy_words() {
        let (filter, fuzzy) = WorkflowFilter::parse(
            "ship -tag:Ops,git,OPS -标签：GIT、ops ship shell:BASH,bash 解释器：bash arg:Branch,branch,Branch 参数名：branch，Branch"
        ).unwrap();
        assert_eq!(fuzzy, "ship ship");
        assert_eq!(filter.fields.len(), 3);
        let mut wf = workflow("ship ship", "", &[]);
        wf.shell = Some("Bash".into());
        for name in ["Branch", "branch"] {
            wf.args = vec![arg(name, None)];
            assert!(filter.matches(&wf));
        }
        wf.args = vec![arg("BRANCH", None)];
        assert!(!filter.matches(&wf));
        wf.args = vec![arg("Branch", None)];
        wf.tags = vec!["OPS".into()];
        assert!(!filter.matches(&wf));
        assert!(WorkflowFilter::parse("arg:x,x arg:x,x,").is_err());

        let limit = jterm_core::workflows::MAX_PICKER_QUERY_BYTES;
        let repeated = "-tag:zz ".repeat(limit / "-tag:zz ".len());
        let list = format!(
            "-arg:{}",
            "xyz,".repeat((limit - 5) / 4).trim_end_matches(',')
        );
        for query in [&repeated, &list] {
            let (filter, _) = WorkflowFilter::parse(query).unwrap();
            assert_eq!(filter.fields.len(), 1);
            assert_eq!(filter.fields[0].values.len(), 1);
        }
    }

    #[test]
    fn workflow_argument_filters_distinguish_required_optional_and_no_fields() {
        let mut required = workflow("rebase", "", &[]);
        required.args = vec![arg("base", None)];
        let mut mixed = workflow("push", "", &[]);
        mixed.args = vec![arg("remote", Some("origin")), arg("branch", None)];
        let mut optional = workflow("pull", "", &[]);
        optional.args = vec![arg("remote", Some("origin")), arg("branch", Some(""))];
        let mut state =
            WorkflowPickerState::new(vec![workflow("status", "", &[]), required, mixed, optional]);
        assert_eq!(search(&mut state, "参数：无 -arg:branch"), ["status"]);
        assert_eq!(search(&mut state, "args:yes"), ["rebase", "push", "pull"]);
        assert_eq!(search(&mut state, "args:REQUIRED"), ["rebase", "push"]);
        assert_eq!(
            search(&mut state, "args:yes 参数：必填 args:yes"),
            ["rebase", "push"]
        );
        assert_eq!(search(&mut state, "参数：可选 args:optional"), ["pull"]);
        assert_eq!(search(&mut state, "args:optional arg:branch"), ["pull"]);
        assert_eq!(search(&mut state, "arg:remote 参数：必填"), ["push"]);
    }

    #[test]
    fn workflow_field_exclusions_reject_any_alternative_and_allow_absent_metadata() {
        let mut publish = workflow("publish", "ship", &["Ops", "上线"]);
        publish.shell = Some("Bash".into());
        publish.args = vec![arg("branch", None), arg("远端", Some("origin"))];
        let mut debug = workflow("inspect", "ship", &["ops"]);
        debug.shell = Some("zsh".into());
        debug.args = vec![arg("Branch", None)];
        let mut state =
            WorkflowPickerState::new(vec![publish, debug, workflow("cleanup", "branch", &[])]);

        assert_eq!(search(&mut state, "arg:branch"), ["publish"]);
        assert_eq!(search(&mut state, "ARG:Branch"), ["inspect"]);
        assert!(search(&mut state, "arg:bran").is_empty());
        assert_eq!(
            search(&mut state, "参数名：branch、Branch arg:远端"),
            ["publish"]
        );
        assert_eq!(search(&mut state, "-arg:远端,Branch"), ["cleanup"]);
        assert_eq!(
            search(&mut state, "-参数名：branch"),
            ["inspect", "cleanup"]
        );
        assert_eq!(search(&mut state, "-标签：git，OPS"), ["cleanup"]);
        assert_eq!(
            search(&mut state, "-SHELL:BASH,fish"),
            ["inspect", "cleanup"]
        );
        assert_eq!(
            search(&mut state, "tag:ops ship -tag:上线 -解释器：BASH"),
            ["inspect"]
        );
        assert_eq!(state.picker.query(), "ship");
        assert!(search(&mut state, "arg:branch -arg:branch").is_empty());
        assert!(state.selected_workflow().is_none());
        assert!(state.filter_error().is_none());
    }

    #[test]
    fn workflow_argument_filters_page_before_selection_and_expire_copy_on_refresh() {
        let mut entries = (0..64)
            .map(|i| {
                let mut wf = workflow(&format!("wf-{i}"), "", &[]);
                wf.source_path = Some(format!("{i}.toml").into());
                wf.args = vec![arg("branch", (i % 2 == 1).then_some("main"))];
                wf
            })
            .collect::<Vec<_>>();
        let mut state = WorkflowPickerState::new(entries.clone());
        search(&mut state, "arg:branch args:required wf");
        assert_eq!(state.match_count(), 32);
        state.change_page(true);
        let selected = state.selected_workflow().unwrap().clone();
        assert_eq!(state.visible_range(), 15..30);
        assert!(selected.args[0].default.is_none());
        state.request_copy();
        entries.iter_mut().find(|wf| **wf == selected).unwrap().args[0].default = Some("".into());
        let mut snapshot = library_snapshot("", 1, false, None);
        std::sync::Arc::make_mut(&mut snapshot.value).workflows = entries;
        assert!(state.apply_library_snapshot(&snapshot));
        assert!(!state.take_copy_request());
        assert_eq!(state.match_count(), 31);
        assert_eq!(state.visible_range(), 0..15);
        assert_ne!(state.selected_workflow().unwrap().name, selected.name);
        assert_eq!(state.picker.query(), "wf");
    }

    #[test]
    fn invalid_workflow_filters_cannot_confirm_stale_or_truncated_matches() {
        let mut state = WorkflowPickerState::new(vec![workflow("push", "", &["git"])]);
        for query in [
            "tag:",
            "标签：",
            "tag:,git",
            r#"tag:"git"#,
            r#"-tag:"git"suffix"#,
            "tag:git,''",
            "tag:' '",
            "tag:'git',",
            "tag:git,'ops",
            "-标签：『git」",
            "tag:git,",
            "tag:git、、ops",
            "shell:",
            "解释器：bash、",
            "args:",
            "args:1",
            "args:yes 参数：无",
            "args:no arg:branch",
            "参数名：branch 参数：无",
            "args:optional args:required",
            "参数：必填 args:no",
            "arg:",
            "参数名：远端、、分支",
            "-arg:branch,",
            "-参数名：",
            "-tag:",
            "-解释器：bash、",
            "参数：任意",
            "tag:gi\nt",
            "tag:g\u{202e}it",
            "tag:git \u{fffd}",
            &format!(
                "tag:git {}args:yes",
                " ".repeat(jterm_core::workflows::MAX_PICKER_QUERY_BYTES)
            ),
        ] {
            assert_eq!(search(&mut state, "tag:git"), ["push"]);
            state.request_confirm();
            assert!(search(&mut state, query).is_empty(), "{query:?}");
            assert!(state.filter_error().is_some(), "{query:?}");
            assert!(!state.take_confirm_request());
            state.request_confirm();
            assert!(!state.take_confirm_request());
            state.request_copy();
            assert!(!state.take_copy_request());
            state.jump_to_boundary(true);
            assert!(!state.select(0));
            assert_eq!(state.selected_workflow(), None);
        }
        let mut snapshot = library_snapshot("", 1, false, None);
        std::sync::Arc::make_mut(&mut snapshot.value).workflows =
            vec![workflow("new", "", &["git"])];
        assert!(state.apply_library_snapshot(&snapshot));
        assert_eq!(state.match_count(), 0);
        assert!(state.filter_error().is_some());
        assert_eq!(search(&mut state, "tag:git"), ["new"]);
        assert_eq!(state.filter_error(), None);
        state.request_confirm();
        assert!(state.take_confirm_request());
    }

    #[test]
    fn workflow_metadata_edits_preserve_fuzzy_ranking_and_filter_before_paging() {
        let workflows = (0..120)
            .map(|i| {
                let tag = if i % 3 == 0 { "git" } else { "ops" };
                let name = if i % 2 == 0 {
                    format!("go-{i}")
                } else {
                    format!("g-{i}-o")
                };
                workflow(&name, "", &[tag])
            })
            .collect();
        let mut state = WorkflowPickerState::new(workflows);
        search(&mut state, "go");
        let expected = state
            .picker
            .filtered()
            .into_iter()
            .filter(|wf| wf.tags[0] == "git")
            .map(|wf| wf.name.clone())
            .collect::<Vec<_>>();
        search(&mut state, "go tag:git");
        assert_eq!(state.match_count(), 40);
        let mut seen = Vec::new();
        for page in 0..3 {
            assert_eq!(state.visible_range().start, page * MAX_RESULTS);
            assert_eq!(state.filtered().first().copied(), state.selected_workflow());
            seen.extend(state.filtered().into_iter().map(|wf| wf.name.clone()));
            state.change_page(true);
        }
        assert_eq!(seen, expected);
        state.jump_to_boundary(true);
        assert_eq!(state.selected_workflow().unwrap().name, expected[39]);
        search(&mut state, "go tag:ops");
        assert_eq!(state.match_count(), 80);
        assert_eq!(state.visible_range(), 0..MAX_RESULTS);
        assert_eq!(state.selected_workflow().unwrap().tags[0], "ops");
        assert_eq!(state.picker.query(), "go");
    }

    #[test]
    fn workflow_filter_refresh_preserves_only_visible_sources_and_retires_enter() {
        let mut workflows: Vec<_> = (0..64)
            .map(|i| {
                let mut wf = workflow(
                    &format!("wf-{i}"),
                    "",
                    &[if i % 2 == 0 { "git" } else { "ops" }],
                );
                wf.source_path = Some(format!("{i}.toml").into());
                wf
            })
            .collect();
        let mut state = WorkflowPickerState::new(workflows.clone());
        search(&mut state, "tag:git");
        state.change_page(true);
        assert!(state.select(1));
        assert_eq!(state.selected_workflow().unwrap().name, "wf-32");
        workflows.swap(32, 62);
        state.request_confirm();
        let mut snapshot = library_snapshot("", 1, false, None);
        std::sync::Arc::make_mut(&mut snapshot.value).workflows = workflows;
        assert!(state.apply_library_snapshot(&snapshot));
        assert_eq!(state.visible_range(), 30..32);
        assert_eq!(state.selected(), 1);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-32");
        assert!(!state.take_confirm_request());
        std::sync::Arc::make_mut(&mut snapshot.value).workflows[62]
            .tags
            .clear();
        snapshot.revision += 1;
        state.request_confirm();
        assert!(state.apply_library_snapshot(&snapshot));
        assert_eq!(state.query(), "tag:git");
        assert_eq!(state.match_count(), 31);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-0");
        assert!(!state.take_confirm_request());
    }

    #[test]
    fn results_are_capped_so_navigation_matches_the_drawn_list() {
        let entries = (0..MAX_RESULTS + 5)
            .map(|i| workflow(&format!("wf-{i:02}"), "", &[]))
            .collect();
        let mut state = WorkflowPickerState::new(entries);
        assert_eq!(state.filtered().len(), MAX_RESULTS);
        assert!(!state.filtered().spilled());
        assert_eq!(
            state.filtered().as_slice(),
            &state.picker.filtered()[..MAX_RESULTS]
        );
        assert_eq!(state.picker.policy(), PICKER_POLICY);
        assert!(!state.picker.policy().search_command());

        state.select_prev();
        assert_eq!(state.selected(), MAX_RESULTS - 1);
        state.select_next();
        assert_eq!(state.selected(), 0);
        assert_eq!(
            state.selected_workflow().map(|w| w.name.as_str()),
            Some("wf-00")
        );
    }

    #[test]
    fn paging_keeps_navigation_and_confirmation_inside_the_drawn_page() {
        let entries = (0..32)
            .map(|i| workflow(&format!("wf-{i:02}"), "", &[]))
            .collect();
        let mut state = WorkflowPickerState::new(entries);
        assert_eq!(state.match_count(), 32);
        state.needs_focus = false;
        state.take_scroll_to_selected();
        state.request_confirm();
        state.change_page(true);
        assert!(state.needs_focus && state.take_scroll_to_selected());
        assert!(!state.take_confirm_request());
        assert_eq!(state.visible_range(), 15..30);
        assert!(!state.select(15));
        assert_eq!(state.selected(), 0);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-15");
        state.select_prev();
        assert_eq!(state.selected(), 14);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-29");
        state.select_next();
        assert_eq!(state.selected(), 0);
        state.request_confirm();
        state.jump_to_boundary(true);
        assert!(!state.take_confirm_request());
        assert_eq!(state.visible_range(), 30..32);
        assert_eq!(state.selected(), 1);
        assert!(!state.select(usize::MAX));
        state.change_page(true);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-31");
        state.select_page(isize::MIN);
        assert_eq!(state.selected(), 0);
        state.select_page(isize::MAX);
        assert_eq!(state.selected(), 1);
        state.change_page(false);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-15");
        state.jump_to_boundary(false);
        assert_eq!(state.visible_range(), 0..15);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-00");
    }

    #[test]
    fn every_page_follows_core_ranking_and_a_new_query_resets_the_page() {
        let entries = (0..jterm_core::workflows::MAX_WORKFLOWS)
            .map(|i| {
                workflow(
                    &format!("wf-{i}"),
                    if i % 2 == 0 { "测试" } else { "" },
                    &[],
                )
            })
            .collect();
        let mut state = WorkflowPickerState::new(entries);
        for query in ["", "测试", "wf-10", "absent"] {
            *state.query_buffer_mut() = query.into();
            state.sync_query();
            let expected = state
                .picker
                .filtered()
                .into_iter()
                .map(|w| w.name.clone())
                .collect::<Vec<_>>();
            assert_eq!(state.match_count(), expected.len());
            assert_eq!(state.visible_range().start, 0);
            let mut seen = Vec::new();
            loop {
                let rows = state.filtered();
                assert!(!rows.spilled());
                assert_eq!(rows.len(), state.visible_range().len());
                assert_eq!(rows.first().copied(), state.selected_workflow());
                seen.extend(rows.into_iter().map(|w| w.name.clone()));
                if state.visible_range().end == state.match_count() {
                    break;
                }
                state.change_page(true);
            }
            assert_eq!(seen, expected);
        }
        state.jump_to_boundary(true);
        state.change_page(false);
        assert_eq!(state.visible_range(), 0..0);
        assert!(state.selected_workflow().is_none());
    }

    #[test]
    fn refresh_tracks_a_moved_source_beyond_page_one_without_transferring_enter() {
        let mut entries: Vec<_> = (0..32)
            .map(|i| workflow(&format!("wf-{i:02}"), "", &[]))
            .collect();
        entries[17].source_path = Some("target.toml".into());
        let mut state = WorkflowPickerState::new(entries.clone());
        *state.query_buffer_mut() = "wf".into();
        state.sync_query();
        state.change_page(true);
        assert!(state.select(2));
        state.begin_loading(1);
        state.change_page(false);
        state.jump_to_boundary(true);
        assert_eq!(state.selected_workflow().unwrap().name, "wf-17");
        let mut snapshot = library_snapshot("", 2, false, None);
        std::sync::Arc::make_mut(&mut snapshot.value).workflows = entries;
        assert!(state.apply_library_snapshot(&snapshot));
        assert_eq!(state.visible_range(), 15..30);
        assert_eq!(state.selected(), 2);

        state.request_confirm();
        let entries = &mut std::sync::Arc::make_mut(&mut snapshot.value).workflows;
        entries.swap(17, 31);
        entries[31].command = "echo edited".into();
        snapshot.revision += 1;
        assert!(state.apply_library_snapshot(&snapshot));
        assert_eq!(state.visible_range(), 30..32);
        assert_eq!(state.selected(), 1);
        assert_eq!(state.selected_workflow().unwrap().command, "echo edited");
        assert!(!state.take_confirm_request());
    }

    #[test]
    fn egui_query_buffer_crosses_the_shared_query_boundary() {
        let mut state = WorkflowPickerState::new(vec![workflow("alpha", "", &[])]);
        *state.query_buffer_mut() = format!(
            "{}\nignored",
            "x".repeat(jterm_core::workflows::MAX_PICKER_QUERY_BYTES + 16)
        );
        state.sync_query();
        assert!(state.query().len() <= jterm_core::workflows::MAX_PICKER_QUERY_BYTES);
        assert!(!state.query().contains('\n'));
        assert_eq!(state.query_buffer, state.query());
        assert_eq!(state.selected(), 0);
    }

    #[test]
    fn workflow_copy_wins_in_either_order_and_only_once() {
        let wf = workflow("alpha", "", &[]);
        let mut picker = WorkflowPickerState::new(vec![wf.clone(), workflow("beta", "", &[])]);
        let mut args = WorkflowArgsState::new(wf);
        for copy_first in [true, false] {
            search(&mut picker, "alpha");
            if copy_first {
                picker.request_copy();
                args.request_copy();
            }
            picker.request_confirm();
            args.request_confirm();
            if !copy_first {
                picker.request_copy();
                args.request_copy();
            }
            // TextEdit still applies the final query after the key prepass.
            search(&mut picker, "beta");
            assert_eq!(picker.selected_workflow().unwrap().name, "beta");
            assert!(!picker.take_confirm_request());
            assert!(!args.take_confirm_request());
            assert!(picker.take_copy_request());
            assert!(args.take_copy_request());
            assert!(!picker.take_copy_request());
            assert!(!args.take_copy_request());
            assert!(!picker.take_confirm_request());
            assert!(!args.take_confirm_request());
        }
        picker.request_confirm();
        args.request_confirm();
        assert!(!picker.take_copy_request());
        assert!(!args.take_copy_request());
        assert!(picker.take_confirm_request());
        assert!(args.take_confirm_request());
    }

    #[test]
    fn workflow_copy_expires_on_navigation_invalid_filters_loading_and_replacement() {
        let entries = (0..=MAX_RESULTS)
            .map(|i| workflow(&format!("wf-{i}"), "", &[]))
            .collect();
        let mut picker = WorkflowPickerState::new(entries);
        picker.request_copy();
        picker.select_next();
        assert!(!picker.take_copy_request());
        picker.request_copy();
        picker.change_page(true);
        assert_eq!(picker.visible_range().start, MAX_RESULTS);
        assert!(!picker.take_copy_request());

        picker.request_copy();
        search(&mut picker, "args:unknown");
        assert!(picker.filter_error().is_some());
        search(&mut picker, "");
        assert!(!picker.take_copy_request());
        search(&mut picker, "tag:");
        picker.request_copy();
        search(&mut picker, "");
        assert!(!picker.take_copy_request());

        picker.request_copy();
        picker.begin_loading(1);
        assert!(!picker.take_copy_request());
        picker.request_copy();
        assert!(!picker.take_copy_request());
        assert!(picker.apply_library_snapshot(&library_snapshot("old", 2, false, None)));
        picker.request_copy();
        assert!(picker.apply_library_snapshot(&library_snapshot("old", 3, false, None)));
        assert!(
            picker.take_copy_request(),
            "identical snapshot keeps selection"
        );
        picker.request_copy();
        assert!(picker.apply_library_snapshot(&library_snapshot("new", 4, false, None)));
        assert!(!picker.take_copy_request());
        assert!(!picker.take_confirm_request());
    }

    #[test]
    fn workflow_copy_syncs_latest_edits_and_never_copies_the_clipped_preview() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {{ value }}".into();
        wf.args = vec![arg("value", Some("old"))];
        let mut state = WorkflowArgsState::new(wf);
        assert_eq!(state.preview_text(), "echo old");
        let text = "界".repeat(MAX_PREVIEW_BYTES);
        *state.row_mut(0).unwrap().1 = text.clone();
        assert!(state.copy_with(|command| {
            assert_eq!(command, format!("echo {text}"));
            Ok(())
        }));
        assert!(state.preview_text().ends_with('…'));
        assert!(state.target_session_id().is_none());
    }

    #[test]
    fn workflow_copy_rejects_missing_unsafe_oversized_and_overexpanded_arguments() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {value} {value}".into();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf);
        assert!(!state.copy_with(|_| panic!("missing value copied")));
        assert!(state.error.as_deref().unwrap().contains("missing values"));
        for invalid in [
            "x\nsecond line".to_owned(),
            "x\u{202e}y".to_owned(),
            "x".repeat(MAX_WORKFLOW_COMMAND_BYTES / 2),
            "界".repeat(MAX_WORKFLOW_COMMAND_BYTES / 3 + 1),
        ] {
            *state.row_mut(0).unwrap().1 = "valid".into();
            state.sync();
            assert_eq!(state.render().unwrap(), "echo valid valid");
            *state.row_mut(0).unwrap().1 = invalid.clone();
            assert!(!state.copy_with(|_| panic!("unsafe or stale command copied")));
            assert_eq!(state.error, state.render().err());
            assert!(state.error.is_some());
            assert_eq!(state.buffers[0], invalid);
        }
        *state.row_mut(0).unwrap().1 = "valid".into();
        assert!(state.copy_with(|command| {
            assert_eq!(command, "echo valid valid");
            Ok(())
        }));
        assert!(state.error.is_none());
    }

    #[test]
    fn workflow_copy_failure_preserves_form_for_unchanged_or_edited_retry() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {value}".into();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf).with_target("original".into());
        let opening = state.opening_id();
        for retry in ["first", "edited"] {
            *state.row_mut(0).unwrap().1 = "first".into();
            assert!(!state.copy_with(|command| {
                assert_eq!(command, "echo first");
                Err("clipboard busy".into())
            }));
            state.sync();
            assert_eq!(state.error.as_deref(), Some("clipboard busy"));
            assert_eq!(state.target_session_id(), Some("original"));
            assert_eq!(state.opening_id(), opening);
            assert_eq!(state.buffers[0], "first");
            assert!(!state.take_confirm_request());
            assert!(!state.take_copy_request());
            *state.row_mut(0).unwrap().1 = retry.into();
            assert!(state.copy_with(|command| {
                assert_eq!(command, format!("echo {retry}"));
                Ok(())
            }));
            assert!(state.error.is_none());
        }
    }

    #[test]
    fn parameterless_workflow_copy_needs_no_terminal_and_still_checks_the_command() {
        let mut wf = workflow("no-args", "", &[]);
        let mut state = WorkflowArgsState::new(wf.clone());
        assert!(!state.copy_with(|_| Err("clipboard unavailable".into())));
        assert_eq!(state.error.as_deref(), Some("clipboard unavailable"));
        assert!(state.copy_with(|command| {
            assert_eq!(command, "echo ok");
            Ok(())
        }));
        wf.command = "echo first\necho second".into();
        let mut invalid = WorkflowArgsState::new(wf);
        assert!(!invalid.copy_with(|_| panic!("unsafe template copied")));
        assert!(invalid.error.is_some());
    }

    #[test]
    fn workflow_admission_refusal_retains_exact_form_for_explicit_retry() {
        let mut wf = workflow("review", "", &[]);
        wf.command = "echo {{value}}".to_owned();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf).with_target("original".to_owned());
        let opening = state.opening_id();
        *state.row_mut(0).unwrap().1 = "  synthetic  ".to_owned();
        state.sync();
        let mut attempts = 0;
        assert!(!state.submit_with(|target, _command| {
            attempts += 1;
            assert_eq!(target, "original");
            Err("queue full; zero bytes admitted".to_owned())
        }));
        assert_eq!(attempts, 1);
        assert_eq!(state.opening_id(), opening);
        assert_eq!(state.row_mut(0).unwrap().1.as_str(), "  synthetic  ");
        assert_eq!(
            state.error.as_deref(),
            Some("queue full; zero bytes admitted")
        );
        state.sync();
        assert_eq!(attempts, 1, "idle synchronization must not retry admission");
        assert!(state.submit_with(|target, _command| {
            attempts += 1;
            assert_eq!(target, "original");
            Ok(())
        }));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn parameterless_workflow_refusal_keeps_snapshot_and_target() {
        let mut wf = workflow("no-args", "", &[]);
        wf.command = "echo synthetic".to_owned();
        let mut state = WorkflowArgsState::new(wf).with_target("original".to_owned());
        let opening = state.opening_id();
        assert!(!state.submit_with(|target, command| {
            assert_eq!(target, "original");
            assert_eq!(command, "echo synthetic");
            Err("original terminal is not active".to_owned())
        }));
        assert_eq!(state.arg_count(), 0);
        assert_eq!(state.opening_id(), opening);
        assert_eq!(state.workflow().name, "no-args");
        assert!(state.error.is_some());
    }

    #[test]
    fn workflow_target_refuses_missing_or_replacement_foreground() {
        assert!(super::workflow_target_is_active("A", Some("A")));
        assert!(!super::workflow_target_is_active("A", Some("B")));
        assert!(!super::workflow_target_is_active("A", None));
        assert!(!super::workflow_target_is_active("", Some("")));
        let mut unbound = WorkflowArgsState::new(workflow("unbound", "", &[]));
        assert!(!unbound.submit_with(|_, _| panic!("unbound form must not admit input")));
        assert!(unbound.error.is_some());
    }

    #[test]
    fn workflow_production_carries_opening_target_and_restores_only_refused_form() {
        let source = include_str!("app/commands.rs");
        let opening = source
            .split_once("pub(crate) fn workflow_picker_toggle")
            .unwrap()
            .1
            .split_once("fn report_refused_workflows")
            .unwrap()
            .0;
        assert!(opening.contains("session.metadata.session_id.clone()"));
        assert!(opening.contains(".with_target(target)"));
        let accept = source
            .split_once("pub(crate) fn workflow_picker_accept")
            .unwrap()
            .1
            .split_once("pub(crate) fn submit_workflow_args")
            .unwrap()
            .0;
        assert!(
            accept.find("picker.target_session_id()").unwrap()
                < accept.find("self.workflow_picker = None").unwrap()
        );
        assert!(!accept.contains("active_index"));
        assert!(accept.contains("if parameterless"));
        let submit = source
            .split_once("pub(crate) fn submit_workflow_args")
            .unwrap()
            .1
            .split_once("/// Apply an accepted command-correction")
            .unwrap()
            .0;
        assert!(submit.contains("if !state.submit_with"));
        assert!(submit.contains("Some(target)"));
        assert!(submit.contains("self.workflow_args = Some(state)"));
        let fill = source
            .split_once("fn try_fill_prompt_with_history_command")
            .unwrap()
            .1
            .split_once("pub(crate) fn workflow_picker_toggle")
            .unwrap()
            .0;
        assert!(
            fill.find("workflow_target_is_active").unwrap()
                < fill.find("session.shell.write(&payload)").unwrap()
        );
        assert!(fill.contains("ReplayOutcome::WriteFailed(error)"));
    }

    #[test]
    fn args_opening_is_fresh_but_survives_edits_and_validation_retry() {
        let mut wf = workflow("opening", "", &[]);
        wf.command = "echo {{value}}".to_owned();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf.clone());
        let first = state.opening_id();
        state.error = Some(state.render().unwrap_err());
        state.request_confirm();
        assert!(state.take_confirm_request());
        assert_eq!(state.opening_id(), first);
        *state.row_mut(0).unwrap().1 = "synthetic".to_owned();
        state.sync();
        assert_eq!(state.opening_id(), first);
        assert!(state.error.is_none());
        drop(state);
        assert_ne!(WorkflowArgsState::new(wf).opening_id(), first);
    }

    #[test]
    fn args_opening_allocator_does_not_wrap() {
        let counter = std::sync::atomic::AtomicU64::new(u64::MAX - 1);
        assert_eq!(super::allocate_args_opening(&counter), u64::MAX - 1);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), u64::MAX);
        assert!(std::panic::catch_unwind(|| super::allocate_args_opening(&counter)).is_err());
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn args_window_namespace_owns_the_entire_form_subtree() {
        let first = WorkflowArgsState::new(workflow("same", "", &[]));
        let second = WorkflowArgsState::new(workflow("same", "", &[]));
        let a = eframe::egui::Id::new(("Workflow Parameters", first.opening_id()));
        let b = eframe::egui::Id::new(("Workflow Parameters", second.opening_id()));
        assert_ne!(a, b);
        assert_ne!(
            a.with(("workflow-argument", 0)),
            b.with(("workflow-argument", 0))
        );
        let source = include_str!("app/rendering.rs");
        let body = source
            .split_once("fn draw_workflow_args(")
            .unwrap()
            .1
            .split_once("const MIN_FRAME_BUDGET")
            .unwrap()
            .0;
        assert!(body.contains("egui::Id::new((\"Workflow Parameters\", state.opening_id()))"));
        assert!(body.contains(".id(window_id)"));
        assert!(body.contains("egui::Order::Foreground, window_id"));
        assert!(!body.contains(".id(egui::Id::new("));
    }

    #[test]
    fn args_state_seeds_declared_defaults_and_renders_edits() {
        let mut wf = workflow("greet", "", &[]);
        wf.command = "echo hello {{who}} {{punct}}".to_string();
        wf.args = vec![arg("who", Some("world")), arg("punct", None)];
        let mut state = WorkflowArgsState::new(wf);

        // 声明了默认值的行预填；没声明的行是空的，而且是“还没填”。
        assert_eq!(state.row_mut(0).unwrap().1.as_str(), "world");
        assert_eq!(state.row_mut(1).unwrap().1.as_str(), "");
        assert!(!state.is_missing(0));
        assert!(state.is_missing(1));

        // 旧行为在这里返回 Ok("echo hello world ")——空串预填让守卫失效，
        // 一条半截命令直接回填到提示符。
        let error = state.render().unwrap_err();
        assert!(error.contains("missing values: punct"), "got {error}");

        *state.row_mut(1).unwrap().1 = "!".to_string();
        state.sync();
        assert!(!state.is_missing(1));
        assert_eq!(state.render().unwrap(), "echo hello world !");
    }

    #[test]
    fn emptying_a_defaulted_row_stays_a_deliberate_empty_value() {
        // 与上一条对称：文件声明了默认值，就等于声明了“空值在这里有意义”，
        // 所以清空这一行渲染成空，而不是回落到默认值、也不是缺值。
        let mut wf = workflow("deploy", "", &[]);
        wf.command = "deploy api --env={{env}}".to_string();
        wf.args = vec![arg("env", Some("staging"))];
        let mut state = WorkflowArgsState::new(wf);

        state.row_mut(0).unwrap().1.clear();
        state.sync();
        assert!(!state.is_missing(0));
        assert_eq!(state.render().unwrap(), "deploy api --env=");
    }

    #[test]
    fn args_state_rejects_unsafe_input() {
        let mut wf = workflow("unsafe", "", &[]);
        wf.command = "echo {value}".to_string();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf);
        *state.row_mut(0).unwrap().1 = "ok\nrm -rf /".to_string();
        state.sync();
        assert!(state
            .render()
            .unwrap_err()
            .contains("unsafe for review-only insertion"));
    }

    #[test]
    fn display_helpers_escape_spoofing_and_stay_bounded() {
        assert_eq!(display_label("safe\u{202e}txt"), "safe\\u{202E}txt");
        assert!(display_label(&"界".repeat(500)).len() <= MAX_LABEL_BYTES);
        assert_eq!(display_command_preview("echo\tx"), "echo\\tx");
        assert!(
            display_command_preview(&"x".repeat(MAX_PREVIEW_BYTES + 10)).len() <= MAX_PREVIEW_BYTES
        );
    }

    #[test]
    fn preview_and_missing_flags_share_one_cache_until_an_edit_or_reset() {
        let mut wf = workflow("copy", "", &[]);
        wf.command = "cp {src} {dst}".into();
        wf.args = vec![arg("src", None), arg("dst", None)];
        let mut state = WorkflowArgsState::new(wf);
        assert!(state.preview.get().is_none());
        assert_eq!(state.missing_summary(), Some("src, dst"));
        assert!(state.is_missing(0) && state.is_missing(1));
        assert!(!state.is_missing(2));
        state.sync();
        assert!(state.preview.get().is_some());

        *state.row_mut(0).unwrap().1 = "a".into();
        *state.row_mut(1).unwrap().1 = "  ".into();
        state.sync();
        assert!(state.preview.get().is_none());
        assert_eq!(state.preview_text(), "cp a {dst}");
        assert_eq!(state.missing_summary(), Some("dst"));
        assert!(!state.is_missing(0) && state.is_missing(1));
        assert!(state.render().is_err());

        *state.row_mut(1).unwrap().1 = "b".into();
        state.sync();
        assert_eq!(state.preview_text(), "cp a b");
        assert_eq!(state.missing_summary(), None);
        state.reset_arg(0);
        assert!(state.preview.get().is_none());
        assert_eq!(state.preview_text(), "cp {src} b");
        assert_eq!(state.missing_summary(), Some("src"));
    }

    #[test]
    fn partial_previews_follow_core_braces_and_never_admit_unsafe_input() {
        let mut wf = workflow("logs", "", &[]);
        wf.command = "awk '{{print $1}' {{file}} {target}".into();
        wf.args = vec![arg("file", Some("access.log")), arg("target", None)];
        let mut state = WorkflowArgsState::new(wf).with_target("pane".into());
        assert_eq!(
            state.preview_text(),
            "awk '{{print $1}' access.log {target}"
        );
        *state.row_mut(1).unwrap().1 = "x\n\u{202e}y".into();
        state.sync();
        assert!(state.preview_text().ends_with("x\\n\\u{202E}y"));
        assert!(!state.submit_with(|_, _| panic!("unsafe preview reached the terminal")));
    }

    #[test]
    fn incomplete_templates_bound_repeated_values_and_unmatched_braces() {
        use jterm_core::workflows::MAX_WORKFLOW_COMMAND_BYTES;
        let mut wf = workflow("expanded", "", &[]);
        wf.command = format!("{{missing}} {}", "{x}".repeat(1024));
        wf.args = vec![arg("x", None), arg("missing", None)];
        let mut state = WorkflowArgsState::new(wf);
        *state.row_mut(0).unwrap().1 = "a".repeat(MAX_WORKFLOW_COMMAND_BYTES);
        state.sync();
        assert!(state.preview_text().starts_with("Preview unavailable"));
        assert!(state.preview_text().len() <= MAX_PREVIEW_BYTES);
        state.row_mut(0).unwrap().1.push('x');
        state.sync();
        assert!(state.preview_text().contains("Argument exceeds 64 KiB"));
        state.reset_arg(0);
        assert!(state.preview_text().starts_with("{missing} {x}"));

        let mut wf = workflow("braces", "", &[]);
        wf.command = "{".repeat(MAX_WORKFLOW_COMMAND_BYTES);
        wf.args = vec![arg("missing", None)];
        let state = WorkflowArgsState::new(wf);
        assert_eq!(
            state.preview_text(),
            display_command_preview(&state.workflow().command)
        );
    }

    #[test]
    fn oversized_paste_keeps_only_the_edit_buffer_and_blocks_stale_submission() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {value}".into();
        wf.args = vec![arg("value", Some("old"))];
        let mut state = WorkflowArgsState::new(wf).with_target("pane".into());
        assert_eq!(state.preview_text(), "echo old");
        let text = "界".repeat(MAX_WORKFLOW_COMMAND_BYTES / 3 + 1);
        *state.row_mut(0).unwrap().1 = text.clone();
        // Submission itself must synchronize a last-moment paste.
        assert!(!state.submit_with(|_, _| panic!("previous command admitted")));
        assert_eq!(state.form.value(0), "old");
        assert_eq!(state.buffers[0], text);
        assert!(state.error.as_deref().unwrap().contains("64 KiB"));
        assert!(state.preview_text().starts_with("Preview unavailable"));
        state.sync();
        assert!(state.preview.get().is_some());
        assert!(state.render().is_err());

        // Even restoring exactly the previous value must invalidate the error.
        *state.row_mut(0).unwrap().1 = "old".into();
        state.sync();
        assert!(state.error.is_none());
        assert_eq!(state.preview_text(), "echo old");
        *state.row_mut(0).unwrap().1 = "new".into();
        assert!(state.submit_with(|_, command| {
            assert_eq!(command, "echo new");
            Ok(())
        }));
    }

    #[test]
    fn resetting_one_oversized_argument_keeps_the_others_blocked() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {a} {b}".into();
        wf.args = vec![arg("a", Some("default")), arg("b", None)];
        let mut state = WorkflowArgsState::new(wf).with_target("pane".into());
        for index in 0..2 {
            *state.row_mut(index).unwrap().1 = " ".repeat(MAX_WORKFLOW_COMMAND_BYTES + 1);
        }
        state.sync();
        assert_eq!(state.missing_summary(), None);
        state.reset_arg(0);
        assert_eq!(state.buffers[0], "default");
        assert_eq!(state.error.as_deref(), Some("Argument exceeds 64 KiB · b"));
        assert!(!state.submit_with(|_, _| panic!("oversized whitespace admitted")));
        state.reset_arg(1);
        assert!(state.error.is_none());
        assert_eq!(state.missing_summary(), Some("b"));
        assert_eq!(state.preview_text(), "echo default {b}");
        assert!(state.render().unwrap_err().contains("missing values"));
        *state.row_mut(1).unwrap().1 = "valid".into();
        state.sync();
        assert_eq!(state.render().unwrap(), "echo default valid");
    }

    #[test]
    fn clipped_unicode_preview_never_truncates_the_submitted_command() {
        let mut wf = workflow("print", "", &[]);
        wf.command = "echo {value}".into();
        wf.args = vec![arg("value", None)];
        let mut state = WorkflowArgsState::new(wf).with_target("pane".into());
        let text = "界".repeat(MAX_PREVIEW_BYTES);
        *state.row_mut(0).unwrap().1 = text.clone();
        state.sync();
        assert!(state.preview_text().ends_with('…'));
        assert!(state.preview_text().len() <= MAX_PREVIEW_BYTES);
        assert!(state.submit_with(|target, command| {
            assert_eq!(target, "pane");
            assert_eq!(command, format!("echo {text}"));
            Ok(())
        }));
    }

    #[test]
    fn live_command_preview_handles_trimmed_double_braces_and_explicit_empty_defaults() {
        let mut wf = workflow("deploy", "", &[]);
        wf.command = "deploy {{ service }} --env {env} --tag {tag}".to_string();
        wf.args = vec![
            arg("service", Some("api")),
            arg("env", None),
            arg("tag", Some("")),
        ];
        let mut state = WorkflowArgsState::new(wf);
        assert_eq!(state.preview_text(), "deploy api --env {env} --tag ");
        *state.row_mut(1).unwrap().1 = "prod".to_string();
        state.sync();
        assert_eq!(state.preview_text(), "deploy api --env prod --tag ");
    }
}
