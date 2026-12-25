//! Native local-project Codex app-server workspace.
use crate::preview_syntax::{
    parse_markdown_blocks, parse_markdown_inlines, tokenize_line_stateful, Language, LineLexState,
    MdBlock, MdInline,
};
use eframe::egui;
use jterm_core::codex_ide::{
    Approval, Attachment, Client, Entry, PastedImage, Permission, Snapshot, Thread,
};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[path = "codex_ide_files.rs"]
mod files;
#[path = "codex_ide_turn_find.rs"]
mod turn_find;
use turn_find::Turn;

#[derive(Debug, Default, PartialEq, Eq)]
struct Draft {
    input: String,
    image_draft: String,
    attached_images: Vec<Attachment>,
    pending: Option<Submission>,
    stashed: Vec<Message>,
}

#[derive(Debug, PartialEq, Eq)]
struct Message {
    text: String,
    images: Vec<Attachment>,
}

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Queued,
    Running,
    Unconfirmed,
}

#[derive(Debug, PartialEq, Eq)]
struct Submission {
    revision: u64,
    last_entry_id: u64,
    delivery: Delivery,
    message: Message,
}

/// Steering augments one active turn. Its acknowledgement is independent
/// of both the optimistic echo and the original submission's recovery.
#[derive(Debug, Default)]
enum Steering {
    #[default]
    Idle,
    Pending {
        token: u64,
        original: Option<String>,
    },
    Accepted,
    Unconfirmed,
}

impl Steering {
    fn available(&self, draft: &Draft, state: &Snapshot) -> Option<u64> {
        let token = state.steer_token?;
        (token != 0
            && state.ready
            && state.running
            && state.thread_id.is_some()
            && state.approval.is_none()
            && state.approvals_pending == 0
            && state.steer_accepted != Some(token)
            && !matches!(self, Self::Pending { .. })
            && draft.pending.is_none()
            && draft.attached_images.is_empty()
            && draft.image_draft.is_empty())
        .then_some(token)
    }

    fn token(&self, draft: &Draft, state: &Snapshot) -> Option<u64> {
        self.available(draft, state)
            .filter(|_| draft.input.len() <= 64 * 1024 && !draft.input.trim().is_empty())
    }

    fn button(
        &self,
        ui: &mut egui::Ui,
        editor: egui::Id,
        draft: &Draft,
        state: &Snapshot,
        available: bool,
    ) -> Option<String> {
        let token = self.token(draft, state).filter(|_| available);
        let text = token.map(|_| draft.input.as_str());
        // Bind the press and release to one turn and the exact text shown.
        let button = ui.push_id((editor, "steer", token, text), |ui| {
            let label = if matches!(self, Self::Pending { .. }) {
                "补充确认中…"
            } else {
                "补充本轮"
            };
            ui.add_enabled(token.is_some(), egui::Button::new(label))
                .on_hover_text("将当前文字发送到正在进行的回合，不开启新回合")
                .on_disabled_hover_text("请等待原消息确认或审批完成。仅支持不超过 64 KiB 的文字，请移除图片并清空图片路径。")
        }).inner;
        if button.clicked_by(egui::PointerButton::Primary)
            && !button.double_clicked()
            && !button.triple_clicked()
        {
            text.map(str::to_owned)
        } else {
            None
        }
    }

    fn submit(
        &mut self,
        text: String,
        draft: &Draft,
        shown: &Snapshot,
        latest: &Snapshot,
        send: impl FnOnce(u64, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        let stale = "本轮或草稿已变化，请核对后再补充。";
        let token = self.token(draft, shown).ok_or(stale)?;
        if draft.input != text
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || self.token(draft, latest) != Some(token)
        {
            return Err(stale.into());
        }
        send(token, &text)?;
        *self = Self::Pending {
            token,
            original: Some(text),
        };
        Ok(())
    }

    fn interrupt(&mut self) {
        if matches!(self, Self::Pending { .. }) {
            *self = Self::Unconfirmed;
        }
    }

    /// Return true only when the old text editor state should also be reset.
    fn observe(&mut self, draft: &mut Draft, state: &Snapshot, editing: bool) -> bool {
        let Self::Pending { token, original } = self else {
            return false;
        };
        // Invalidate the source permanently after an edit. Typing the same
        // characters later must not accidentally remove a new message.
        if editing
            || !draft.attached_images.is_empty()
            || !draft.image_draft.is_empty()
            || original.as_ref() != Some(&draft.input)
        {
            *original = None;
        }
        if !state.ready || matches!(state.status.as_str(), "Stopping…" | "Stopped" | "Failed") {
            *self = Self::Unconfirmed;
        } else if state.steer_accepted == Some(*token) {
            let unchanged = original.is_some();
            if unchanged {
                draft.input.clear();
            }
            *self = Self::Accepted;
            return unchanged;
        } else if !state.running || state.steer_token.is_some_and(|new| new != *token) {
            *self = Self::Unconfirmed;
        }
        false
    }
}

enum DraftAddition {
    ReviewQuestion(files::QuestionReview),
    Entry { id: u64, code: Option<usize> },
    Path(String),
    Batch { review: bool },
    Notes,
}

fn draft_action(entry: &Entry) -> Option<(&'static str, &'static str)> {
    if entry.id == 0 || entry.text.trim().is_empty() {
        return None;
    }
    match entry.kind.as_str() {
        "user" => Some(("复用", "把提问文字追加到草稿，不带入原有图片")),
        "assistant" => Some(("引用", "把这条回复作为引用追加到草稿，继续追问")),
        _ => None,
    }
}

fn language_tag(lang: &str) -> &str {
    if lang.len() <= 24
        && lang.starts_with(|c: char| c.is_ascii_alphanumeric())
        && lang
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+#_.-".contains(&c))
    {
        lang
    } else {
        ""
    }
}

fn quote_code(entry: &Entry, block: usize) -> Option<String> {
    if entry.kind != "assistant" {
        return None;
    }
    let MdBlock::Code { lang, code } = parse_markdown_blocks(&entry.text).into_iter().nth(block)?
    else {
        return None;
    };
    if code.trim().is_empty() {
        return None;
    }
    // A code sample can contain fences itself. Close only after the
    // selected block, including any blank lines at the end of the sample.
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    let tag = language_tag(&lang);
    Some(format!("{fence}{tag}\n{code}\n{fence}\n\n"))
}

impl Draft {
    fn is_empty(&self) -> bool {
        self.input.is_empty()
            && self.image_draft.is_empty()
            && self.attached_images.is_empty()
            && self.pending.is_none()
            && self.stashed.is_empty()
    }

    fn awaiting_send(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.delivery != Delivery::Unconfirmed)
    }

    fn can_recover(&self) -> bool {
        !self.stashed.is_empty()
            || self
                .pending
                .as_ref()
                .is_some_and(|p| p.delivery == Delivery::Unconfirmed)
    }

    fn stash_unconfirmed(&mut self) {
        if let Some(pending) = self
            .pending
            .take_if(|p| p.delivery == Delivery::Unconfirmed)
        {
            self.stashed.push(pending.message);
        }
    }

    fn swap_stashed(&mut self) {
        self.stash_unconfirmed();
        if let Some(mut message) = self.stashed.pop() {
            std::mem::swap(&mut self.input, &mut message.text);
            std::mem::swap(&mut self.attached_images, &mut message.images);
            if !message.text.is_empty() || !message.images.is_empty() {
                self.stashed.insert(0, message);
            }
        }
    }

    fn append_entry(
        &mut self,
        id: u64,
        code: Option<usize>,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<(), String> {
        // A live reply can grow between painting and the click. Quote only
        // the text seen by the reader, and reject replacements or switches.
        let changed = "对话或消息已变化，请核对后重试。";
        let entry = shown.entries.iter().find(|e| e.id == id).ok_or(changed)?;
        if !latest.ready
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || draft_action(entry).is_none()
            || !latest.entries.iter().any(|e| {
                e.id == entry.id
                    && e.kind == entry.kind
                    && (e.text == entry.text
                        || (shown.running
                            && e.kind == "assistant"
                            && e.text.starts_with(&entry.text)))
            })
        {
            return Err(changed.into());
        }
        if let Some(block) = code {
            return self.append_text(&quote_code(entry, block).ok_or(changed)?);
        }
        let mut addition = String::new();
        if entry.kind == "assistant" {
            let text = entry.text.replace("\r\n", "\n").replace('\r', "\n");
            for line in text.split('\n') {
                addition.push_str("> ");
                addition.push_str(line);
                addition.push('\n');
            }
            addition.push('\n');
        } else {
            addition.push_str(&entry.text);
        }
        self.append_text(&addition)
    }

    fn append_text(&mut self, addition: &str) -> Result<(), String> {
        // Quotes already end with a blank line. Reuse it and preserve any
        // extra whitespace the user typed, including CRLF in reused prompts.
        let separator = if self.input.is_empty()
            || self.input.ends_with("\n\n")
            || self.input.ends_with("\n\r\n")
        {
            ""
        } else if self.input.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        // Match the shared client's byte limit, including Markdown prefixes.
        if self.input.len() + separator.len() + addition.len() > 128 * 1024 {
            return Err("追加后消息会超过 128 KiB，草稿未更改。".into());
        }
        self.input.push_str(separator);
        self.input.push_str(addition);
        Ok(())
    }

    fn observe_send(&mut self, state: &Snapshot) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        if state.revision <= pending.revision {
            return;
        }
        pending.revision = state.revision;
        // Ignore the optimistic echo (id 0) and older history prepended
        // after submission, even when its new local ids are larger.
        let last = pending.last_entry_id;
        let mut appended = state
            .entries
            .iter()
            .rev()
            .take_while(|e| e.id == 0 || e.id > last);
        if appended.clone().any(|e| e.id != 0 && e.kind == "user") {
            self.pending = None;
            return;
        }
        if state.running {
            pending.delivery = Delivery::Running;
            return;
        }
        let interrupted = state.status == "Stopped" && state.thread_id.is_some();
        if state.ready
            && !interrupted
            && state.error.is_none()
            && (state.thread_id.is_some() || pending.delivery != Delivery::Running)
        {
            // A token-usage update can publish Ready before the worker
            // consumes the queued send. Retain the original and all images
            // for manual recovery, but allow a new draft. A later receipt
            // can still retire the untouched copy without duplicating it.
            if appended.any(|e| e.id != 0 && e.kind == "assistant") {
                self.pending = None;
            } else {
                pending.delivery = Delivery::Unconfirmed;
            }
            return;
        }
        // A cancelled thread/start has no thread and was never sent.
        if let Some(pending) = self.pending.take() {
            let restore = !interrupted && self.is_empty();
            self.stashed.push(pending.message);
            if restore {
                self.swap_stashed();
            }
        }
    }

    fn submit(
        &mut self,
        shown: &Snapshot,
        latest: &Snapshot,
        send: impl FnOnce(&str, Vec<Attachment>) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.awaiting_send()
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || shown.revision != latest.revision
            || !idle(latest)
        {
            return Err("对话状态已变化，请核对后重新发送。".into());
        }
        let root = Path::new(&latest.root);
        let images = self
            .attached_images
            .iter()
            .map(|item| match item {
                Attachment::File(path) => workspace_image(root, path).map(Attachment::File),
                Attachment::Pasted(_) => Ok(item.clone()),
            })
            .collect::<Result<_, _>>()?;
        send(&self.input, images)?;
        self.stash_unconfirmed();
        self.pending = Some(Submission {
            revision: shown.revision,
            delivery: Delivery::Queued,
            last_entry_id: shown
                .entries
                .iter()
                .map(|entry| entry.id)
                .max()
                .unwrap_or(0),
            message: Message {
                text: std::mem::take(&mut self.input),
                images: std::mem::take(&mut self.attached_images),
            },
        });
        Ok(())
    }
}

fn ime_owns_keys(composing: &mut bool, events: &[egui::Event]) -> bool {
    let mut busy = *composing;
    for event in events {
        match event {
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                *composing = !text.is_empty();
                busy = true;
            }
            egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                *composing = false;
                busy = true;
            }
            #[allow(deprecated)]
            egui::Event::Ime(egui::ImeEvent::Disabled) | egui::Event::WindowFocused(false) => {
                *composing = false;
            }
            _ => {}
        }
    }
    busy
}

fn take_command(events: &mut Vec<egui::Event>, target: egui::Key) -> bool {
    let mut pressed = false;
    events.retain(|event| {
        if let egui::Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = event
        {
            if *key == target
                && (modifiers.command || modifiers.ctrl)
                && !modifiers.alt
                && !modifiers.shift
            {
                pressed |= !repeat;
                return false;
            }
        }
        true
    });
    pressed
}

// egui forgets held keys on focus loss. An Escape or Ctrl+Enter held
// through a popup or a turn boundary must not interrupt or send on refocus.
fn fresh_key(ctx: &egui::Context, target: egui::Key) -> Option<egui::Modifiers> {
    let id = egui::Id::new(("codex-ide-key-held", target));
    let mut held = ctx.data(|data| data.get_temp::<bool>(id).unwrap_or_default());
    let mut fresh = None;
    ctx.input(|input| {
        for event in &input.events {
            if let egui::Event::Key {
                key,
                pressed,
                repeat,
                modifiers,
                ..
            } = event
            {
                if *key == target {
                    if *pressed && !*repeat && !held {
                        fresh = Some(*modifiers);
                    }
                    held = *pressed;
                }
            }
        }
    });
    ctx.data_mut(|data| data.insert_temp(id, held));
    fresh
}

fn panel_command(
    ctx: &egui::Context,
    editor: egui::Id,
    find: egui::Id,
    ime_busy: bool,
) -> Option<egui::Key> {
    let escape = fresh_key(ctx, egui::Key::Escape).is_some_and(|m| m.is_none());
    let enter = fresh_key(ctx, egui::Key::Enter);
    if ime_busy || egui::Popup::is_any_open(ctx) || !ctx.input(|i| i.focused) {
        return None;
    }
    if ctx.input_mut(|i| take_command(&mut i.events, egui::Key::F)) {
        ctx.memory_mut(|m| m.request_focus(find));
        return Some(egui::Key::F);
    }
    if ctx.memory(|m| m.has_focus(editor) && m.had_focus_last_frame(editor))
        && ctx.input_mut(|i| take_command(&mut i.events, egui::Key::Enter))
        && enter.is_some()
    {
        return Some(egui::Key::Enter);
    }
    escape.then_some(egui::Key::Escape)
}

fn idle(state: &Snapshot) -> bool {
    state.ready && !state.running && state.approval.is_none() && state.approvals_pending == 0
}

fn is_question(entry: &Entry) -> bool {
    entry.kind == "user" && entry.id != 0
}

// ComboBox uses a nested horizontal layout. Wrap before creating that layout
// so its minimum width cannot push the navigation row out of the workspace.
fn toolbar_combo(ui: &mut egui::Ui, id: impl egui::AsIdSalt, width: f32) -> egui::ComboBox {
    if ui.available_size_before_wrap().x < width {
        ui.end_row();
    }
    egui::ComboBox::from_id_salt(id)
        .width(width.min(ui.available_width()))
        .truncate()
}

fn question_preview(text: &str) -> String {
    const LIMIT: usize = 64;
    let mut chars = text
        .split_whitespace()
        .enumerate()
        .flat_map(|(i, word)| (i != 0).then_some(' ').into_iter().chain(word.chars()));
    let mut preview: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        preview.push('…');
    } else if preview.is_empty() {
        preview.push_str("（无文字提问）");
    }
    jterm_core::review_input::safe_inline_display(&preview, (LIMIT + 1) * 4)
}

fn progress_label(plan: Option<&str>, summary: Option<&str>) -> String {
    let mut label = String::new();
    if let Some(plan) = plan {
        let steps = plan
            .lines()
            .filter(|l| ["✓ ", "▸ ", "○ "].iter().any(|p| l.starts_with(p)))
            .count();
        let complete = plan.lines().filter(|l| l.starts_with("✓ ")).count();
        label.push_str("计划");
        if steps > 0 {
            label.push_str(&format!(" {complete}/{steps}"));
        }
        label.push_str(" · ");
    }
    let text = if let Some(summary) = summary {
        label.push_str("思考摘要 · ");
        summary
    } else {
        let plan = plan.unwrap_or_default();
        plan.lines()
            .find_map(|line| line.strip_prefix("▸ "))
            .unwrap_or(plan)
    };
    label.push_str(&question_preview(text));
    label
}

// Keep streamed updates in one line. The overlaid details scroll separately
// so expanding them never moves the conversation or the approval controls.
fn progress(ui: &mut egui::Ui, state: &Snapshot, editor: egui::Id) -> bool {
    let id = editor.with("progress");
    let plan = state
        .active_plan
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let summary = state
        .reasoning_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    if plan.is_none() && summary.is_none() {
        return false;
    }
    let label = progress_label(plan, summary);
    let response = ui
        .add(egui::Button::new(format!("▾ {label}")).truncate())
        .on_hover_text("展开或收起计划与思考摘要");
    let viewport = ui.ctx().content_rect();
    let width = (viewport.width() - 28.0).clamp(120.0, 460.0);
    let was_open = egui::Popup::is_id_open(ui.ctx(), id);
    if !was_open
        && (response.is_pointer_button_down_on()
            || response.clicked_by(egui::PointerButton::Primary))
        && ui.input(|i| i.pointer.any_pressed())
    {
        let resume = ui.memory(|m| m.had_focus_last_frame(editor));
        ui.data_mut(|d| d.insert_temp(id, resume));
    }
    egui::Popup::from_toggle_button_response(&response)
        .id(id)
        .width(width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(width);
            egui::ScrollArea::vertical()
                .id_salt(id)
                .max_height((viewport.height() * 0.42).min(320.0))
                .show(ui, |ui| {
                    for (title, text) in [("当前计划", plan), ("思考摘要", summary)] {
                        if let Some(text) = text {
                            ui.strong(title);
                            let safe =
                                jterm_core::review_input::safe_multiline_display(text, usize::MAX);
                            ui.add(egui::Label::new(safe).wrap().selectable(true));
                        }
                    }
                });
        });
    was_open
        && !egui::Popup::is_id_open(ui.ctx(), id)
        && (response.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)))
        && ui.data(|d| d.get_temp::<bool>(id)) == Some(true)
}

#[derive(Debug)]
struct SearchHit {
    index: usize,
    id: u64,
    // Bounded context also exposes matches inside collapsed tools and long output.
    before: String,
    found: String,
    after: String,
}

impl SearchHit {
    fn find(index: usize, entry: &Entry, pattern: &regex::Regex) -> Option<Self> {
        let (source, found) = [&entry.text, &entry.details]
            .into_iter()
            .chain(&entry.paths)
            .find_map(|text| pattern.find(text).map(|found| (text, found)))?;
        let start = source[..found.start()]
            .char_indices()
            .rev()
            .nth(39)
            .map_or(0, |(index, _)| index);
        let end = source[found.end()..]
            .char_indices()
            .nth(56)
            .map_or(source.len(), |(index, _)| found.end() + index);
        // Keep snippets on the matching line, without adjacent code fences.
        let before = source[start..found.start()]
            .rsplit(['\n', '\r'])
            .next()
            .unwrap_or_default();
        let after = source[found.end()..end]
            .split(['\n', '\r'])
            .next()
            .unwrap_or_default();
        let inline = |s: &str| s.replace(['\n', '\r', '\t'], " ");
        Some(Self {
            index,
            id: entry.id,
            before: inline(before),
            found: inline(found.as_str()),
            after: inline(after),
        })
    }

    fn show(&self, ui: &mut egui::Ui, current: bool) -> egui::Response {
        let mut job = egui::text::LayoutJob::default();
        let font = egui::TextStyle::Body.resolve(ui.style());
        let normal = egui::TextFormat::simple(font, ui.visuals().text_color());
        if current {
            job.append("▶ ", 0.0, normal.clone());
        }
        job.append(&self.before, 0.0, normal.clone());
        let mut mark = normal.clone();
        mark.background = ui.visuals().selection.bg_fill;
        mark.color = ui.visuals().selection.stroke.color;
        job.append(&self.found, 0.0, mark);
        job.append(&self.after, 0.0, normal);
        ui.add(egui::Label::new(job).selectable(true).wrap())
    }
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
enum SearchScope {
    #[default]
    All,
    Questions,
    Replies,
    Activities,
    Changes,
}

impl SearchScope {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Questions => "提问",
            Self::Replies => "回复",
            Self::Activities => "操作",
            Self::Changes => "变更",
        }
    }

    fn includes(self, entry: &Entry) -> bool {
        match self {
            Self::All => true,
            Self::Questions => is_question(entry),
            Self::Replies => entry.kind == "assistant",
            Self::Activities => entry.kind == "activity",
            Self::Changes => entry.kind == "activity" && entry.item_type == "fileChange",
        }
    }
}

#[derive(Debug, Default)]
struct ConversationSearch {
    query: String,
    indexed_query: String,
    scope: SearchScope,
    indexed_scope: SearchScope,
    pattern: Option<regex::Regex>,
    revision: Option<u64>,
    hits: Vec<SearchHit>,
    current: usize,
    reveal: bool,
}

impl ConversationSearch {
    fn refresh(&mut self, state: &Snapshot) {
        let query = self.query.trim();
        if query.is_empty() {
            if !self.indexed_query.is_empty() {
                *self = Self {
                    query: std::mem::take(&mut self.query),
                    ..Self::default()
                };
            }
            return;
        }
        let changed = self.indexed_query != query;
        let scope_changed = self.scope != self.indexed_scope;
        if !changed && !scope_changed && self.revision == Some(state.revision) {
            return;
        }
        let (turn, term) = Turn::parse(query);
        if changed {
            self.indexed_query = query.to_owned();
            self.pattern = turn.pattern(term);
        }
        self.revision = Some(state.revision);
        self.indexed_scope = self.scope;
        let previous = self.hits.get(self.current).map(|hit| hit.id);
        self.hits.clear();
        if let Some(pattern) = &self.pattern {
            self.hits.extend(
                turn.bounds(&state.entries, is_question)
                    .map(|index| (index, &state.entries[index]))
                    .filter(|(_, entry)| turn == Turn::All || entry.id != 0)
                    .filter(|(_, entry)| self.scope.includes(entry))
                    .filter_map(|(index, entry)| SearchHit::find(index, entry, pattern)),
            );
        }
        // Prepending older turns changes positions. Live deltas can add or
        // remove a hit without changing the identity of the selected message.
        let next = if changed {
            0
        } else {
            self.hits
                .iter()
                .position(|hit| Some(hit.id) == previous)
                .unwrap_or_else(|| {
                    if scope_changed {
                        0
                    } else {
                        self.current.min(self.hits.len().saturating_sub(1))
                    }
                })
        };
        self.reveal |= changed
            || scope_changed
            || next != self.current
            || self.hits.get(next).map(|hit| hit.id) != previous;
        self.current = next;
    }

    fn locate(&mut self, shown: &Snapshot, latest: &Snapshot) -> Option<u64> {
        let hit = self.hits.get(self.current)?;
        let source = shown.entries.get(hit.index)?;
        if hit.id == 0
            || source.id != hit.id
            || self.indexed_query != self.query.trim()
            || self.indexed_scope != self.scope
            || self.revision != Some(shown.revision)
            || latest.root != shown.root
            || latest.thread_id != shown.thread_id
        {
            return None;
        }
        // A stream can replace a result or prepend a page between rendering
        // and activation. Recheck the identity and match, never the ordinal.
        let (turn, _) = Turn::parse(&self.indexed_query);
        let target = latest.entries[turn.bounds(&latest.entries, is_question)]
            .iter()
            .find(|entry| entry.id == hit.id)?;
        if target.kind != source.kind || !self.scope.includes(target) {
            return None;
        }
        SearchHit::find(hit.index, target, self.pattern.as_ref()?)?;
        *self = Self::default();
        Some(target.id)
    }

    fn step(&mut self, backwards: bool) {
        let len = self.hits.len();
        if len != 0 {
            self.current = (self.current + if backwards { len - 1 } else { 1 }) % len;
            self.reveal = true;
        }
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        state: &Snapshot,
        id: egui::Id,
        ime_busy: bool,
        reading: &mut ConversationReading,
    ) -> bool {
        let mut locate = false;
        ui.horizontal_wrapped(|ui| {
            let editor = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(id)
                    .return_key(None)
                    .char_limit(512)
                    .desired_width(220.0)
                    .hint_text("查找消息 · #3 或 #last 路径"),
            ).on_hover_text("用 #3 限定第 3 问，用 #last 限定最新一问，空格后可加关键词。Enter 下一条，Shift+Enter 上一条，Alt+Enter 定位原文。");
            let active = !self.query.trim().is_empty();
            if active {
                let before = self.hits.get(self.current).map(|h| h.id);
                let keyboard = editor.has_focus() && !ime_busy && !egui::Popup::is_any_open(ui.ctx());
                toolbar_combo(ui, id.with("scope"), 68.0)
                    .selected_text(self.scope.label())
                    .show_ui(ui, |ui| {
                        use SearchScope::*;
                        for scope in [All, Questions, Replies, Activities, Changes] {
                            if ui.selectable_value(&mut self.scope, scope, scope.label()).clicked() {
                                editor.request_focus();
                            }
                        }
                    })
                    .response.on_hover_text("搜索范围");
                self.refresh(state);
                let any = !self.hits.is_empty();
                let key = |shift: bool, alt: bool| keyboard && ui.input(|input| input.events.iter().any(|event| {
                    matches!(event, egui::Event::Key {
                        key: egui::Key::Enter, pressed: true, modifiers, repeat, ..
                    } if modifiers.shift == shift && modifiers.alt == alt && !modifiers.ctrl
                        && !modifiers.command && (!alt || !repeat))
                }));
                let prev = key(true, false);
                let next = key(false, false);
                let jump = key(false, true);
                if ui.add_enabled(any, egui::Button::new("上一条")).clicked() || prev {
                    self.step(true);
                }
                if ui.add_enabled(any, egui::Button::new("下一条")).clicked() || next {
                    self.step(false);
                }
                let ordinal = if any { self.current + 1 } else { 0 };
                ui.label(format!("{ordinal} / {}", self.hits.len())).on_hover_text("当前消息 / 匹配消息数");
                let target = self.hits.get(self.current).map(|h| h.id);
                let available = target.is_some_and(|id| id != 0);
                if ui.available_size_before_wrap().x < 5.0 * ui.text_style_height(&egui::TextStyle::Button) {
                    ui.end_row();
                }
                // A pointer press must not transfer to a different hit when
                // streaming removes the previous result before release.
                let pressed = ui.push_id((id, "locate", target), |ui| {
                    ui.add_enabled(available, egui::Button::new("定位原文"))
                        .on_hover_text("在完整对话中定位当前消息，暂停自动跟随 (Alt+Enter)")
                        .on_disabled_hover_text("仅可定位已确认的消息")
                        .clicked()
                }).inner;
                locate = available && before == target && (pressed || jump);
                if ui.button("清空").clicked() {
                    *self = Self::default();
                }
            } else {
                self.refresh(state);
                if ui.available_size_before_wrap().x < 18.0 * ui.text_style_height(&egui::TextStyle::Button) {
                    ui.end_row();
                }
                reading.question_menu(ui, &state.entries, id.with("questions"));
                let (prev, next) = reading.neighbors();
                for (label, target) in [("上一问", prev), ("下一问", next)] {
                    if ui.add_enabled(target.is_some(), egui::Button::new(label))
                        .on_hover_text("在已加载的提问之间跳转")
                        .clicked()
                    {
                        reading.jump(target);
                    }
                }
            }
            if !active || reading.unseen {
                let latest = if reading.unseen {
                    egui::Button::new("有新内容 ↓").selected(true)
                } else {
                    egui::Button::new("回到最新")
                };
                if ui.add_enabled(reading.paused() || reading.unseen, latest)
                    .on_hover_text("回到最新消息并自动跟随输出")
                    .clicked()
                {
                    *self = Self::default();
                    reading.jump(None);
                }
            }
        });
        locate
    }
}

#[derive(Debug, Default)]
struct ConversationReading {
    // Share the published snapshot so equal-length edits can be detected
    // without copying the entire streaming response on each revision.
    last: Option<Arc<Snapshot>>,
    unseen: bool,
    away: bool,
    offset: f32,
    selected: Option<u64>,
    reveal: bool,
    // Positions in the unfiltered transcript, measured during normal layout.
    questions: Vec<(u64, f32)>,
    first: Option<u64>,
    anchor: Option<(u64, f32)>,
    // Measured message bodies, excluding the optional search excerpt.
    // Keep only geometry. The immutable snapshot already owns the text.
    layout: Option<(f32, f32, Arc<egui::Style>)>,
    heights: HashMap<u64, f32>,
}

impl ConversationReading {
    fn paused(&self) -> bool {
        self.away || self.selected.is_some()
    }

    fn observe(&mut self, state: &Arc<Snapshot>, filtering: bool) {
        // The optimistic echo (id 0) can disappear on a rejected submission.
        fn confirmed_tail(snapshot: &Snapshot) -> Option<&Entry> {
            snapshot.entries.iter().rfind(|entry| entry.id != 0)
        }
        if let Some(old) = &self.last {
            if old.revision == state.revision {
                return;
            }
            // A stream can replace a message in place, even at the same
            // length. Keep measurements through prepends and evictions only
            // for entries whose complete projected content still matches.
            if !self.heights.is_empty() {
                let current: HashMap<_, _> = state.entries.iter().map(|e| (e.id, e)).collect();
                for entry in &old.entries {
                    if current.get(&entry.id).copied() != Some(entry) {
                        self.heights.remove(&entry.id);
                    }
                }
            }
            if (filtering || self.paused())
                && confirmed_tail(state).is_some_and(|tail| {
                    confirmed_tail(old).is_none_or(|prev| {
                        prev.id != tail.id
                            || prev.text != tail.text
                            || prev.details != tail.details
                            || prev.paths != tail.paths
                    })
                })
            {
                self.unseen = true;
            }
        }
        self.last = Some(Arc::clone(state));
    }

    fn neighbors(&self) -> (Option<u64>, Option<u64>) {
        // Locate may select a reply or tool near the bottom, where the
        // viewport is clamped. Use message order, not its scroll offset.
        if let (Some(id), Some(snapshot)) = (self.selected, &self.last) {
            let entries = &snapshot.entries;
            if let Some(i) = entries.iter().position(|entry| entry.id == id) {
                let prev = entries[..i].iter().rfind(|entry| is_question(entry));
                let next = entries[i + 1..].iter().find(|entry| is_question(entry));
                return (prev.map(|e| e.id), next.map(|e| e.id));
            }
        }
        let questions = &self.questions;
        if !self.away {
            return (questions.last().map(|q| q.0), None);
        }
        // A wheel scroll leaves the cursor between questions. Allow a pixel
        // for fractional font metrics when the header is exactly at the top.
        let prev = questions.iter().rfind(|q| q.1 < self.offset - 1.0);
        let next = questions.iter().find(|q| q.1 > self.offset + 1.0);
        (prev.map(|q| q.0), next.map(|q| q.0))
    }

    fn jump(&mut self, message: Option<u64>) {
        self.selected = message;
        self.reveal = true;
    }

    fn question_menu(&mut self, ui: &mut egui::Ui, entries: &[Entry], id: egui::Id) {
        // The layout offsets in self.questions can be a frame behind, or
        // older after a search. Derive the menu from the current snapshot.
        let questions = entries.iter().filter(|e| is_question(e));
        let count = questions.clone().count();
        let button = ui
            .add_enabled(count > 0, egui::Button::new(format!("提问目录 {count} ▾")))
            .on_hover_text("跳转到已加载的提问");
        let width = (ui.ctx().content_rect().width() - 24.0).clamp(100.0, 360.0);
        egui::Popup::menu(&button).id(id).width(width).show(|ui| {
            ui.set_width(width);
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for (i, entry) in questions.enumerate() {
                        let selected = self.selected == Some(entry.id);
                        let label = format!("{} · {}", i + 1, question_preview(&entry.text));
                        ui.push_id(entry.id, |ui| {
                            let row = ui.add(egui::Button::selectable(selected, label).truncate());
                            if button.clicked() && (selected || (!self.paused() && i + 1 == count))
                            {
                                row.scroll_to_me(Some(egui::Align::Center));
                            }
                            if row.clicked() {
                                self.jump(Some(entry.id));
                            }
                        });
                    }
                });
        });
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        epoch: u64,
        entries: &[Entry],
        search: &mut ConversationSearch,
        mut draw: impl FnMut(&mut egui::Ui, &Entry, bool, bool),
    ) {
        let filtering = !search.query.trim().is_empty();
        let reveal_hit = std::mem::take(&mut search.reveal);
        let jump = !filtering && std::mem::take(&mut self.reveal);
        let first = entries.first().map(|entry| entry.id);
        let restore = !filtering && !jump && self.paused() && first != self.first;
        let mut anchor = None;
        if !filtering {
            self.questions.clear();
        }
        // Search has its own scroll position and disclosure state. Disable
        // animation for transcript jumps so streaming cannot chase the target.
        let output = egui::ScrollArea::vertical()
            .id_salt(("codex-native-messages", epoch, filtering))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .stick_to_bottom(!filtering && !self.paused())
            .animated(filtering)
            .show_viewport(ui, |ui, viewport| {
                let layout = (
                    ui.available_width(),
                    ui.pixels_per_point(),
                    Arc::clone(ui.style()),
                );
                if self.layout.as_ref() != Some(&layout) {
                    self.layout = Some(layout);
                    self.heights.clear();
                }
                if filtering && search.hits.is_empty() {
                    ui.weak("已加载的消息中没有匹配内容。");
                }
                let count = if filtering {
                    search.hits.len()
                } else {
                    entries.len()
                };
                for row in 0..count {
                    let hit = search.hits.get(row);
                    let entry = &entries[hit.map_or(row, |h| h.index)];
                    let selected = !filtering && self.selected == Some(entry.id);
                    if !filtering {
                        let y = ui.next_widget_position().y - ui.max_rect().top();
                        if is_question(entry) {
                            self.questions.push((entry.id, y));
                        }
                        if y <= viewport.top() {
                            anchor = Some((entry.id, y));
                        }
                        if jump && selected {
                            ui.scroll_with_delta(egui::vec2(0.0, viewport.top() - y));
                        } else if restore {
                            if let Some((_, before)) = self.anchor.filter(|a| a.0 == entry.id) {
                                ui.scroll_with_delta(egui::vec2(0.0, before - y));
                            }
                        }
                    }
                    ui.push_id((epoch, filtering, entry.id), |ui| {
                        if let Some(hit) = hit {
                            let current = search.current == row;
                            let label = hit.show(ui, current);
                            if current && reveal_hit {
                                label.scroll_to_me(Some(egui::Align::Min));
                            }
                        }
                        // Preserve the row scope and its exact scroll extent.
                        // Activities animate, selection can wrap the header,
                        // and the optimistic echo has no stable identity.
                        let measure = entry.id != 0 && !selected && entry.kind != "activity";
                        let top = ui.next_widget_position();
                        if measure {
                            if let Some(&height) = self.heights.get(&entry.id) {
                                let rect = egui::Rect::from_min_size(
                                    top,
                                    egui::vec2(ui.available_width(), height),
                                );
                                if !ui.is_rect_visible(rect) {
                                    ui.advance_cursor_after_rect(rect);
                                    return;
                                }
                            }
                        }
                        draw(ui, entry, selected, filtering);
                        if measure {
                            self.heights
                                .insert(entry.id, ui.min_rect().bottom() - top.y);
                        }
                    });
                }
                if jump && self.selected.is_none() {
                    ui.scroll_to_cursor(Some(egui::Align::Max));
                }
            });
        if !filtering {
            let offset = output.state.offset.y;
            let end = (output.content_size.y - output.inner_rect.height()).max(0.0);
            let clamped = self.offset > end && offset >= end - 0.5;
            if (!jump && !restore && !clamped && (offset - self.offset).abs() > 0.5)
                || self
                    .selected
                    .is_some_and(|id| !entries.iter().any(|entry| entry.id == id))
            {
                self.selected = None;
            }
            self.first = first;
            self.anchor = anchor;
            self.offset = offset;
            self.away = offset < end;
            if !self.paused() {
                self.unseen = false;
            }
        }
    }
}

fn activity_header(
    ui: &egui::Ui,
    entry: &Entry,
    filtering: bool,
    selected: bool,
    locate: bool,
) -> egui::CollapsingHeader {
    if locate {
        // Measure the full body on the jump frame, even close to the tail.
        // The next frame gives disclosure control back to the reader.
        ui.ctx()
            .animate_bool_with_time(ui.make_persistent_id(entry.id), true, 0.0);
    }
    let title = if selected {
        egui::RichText::new(&entry.text).background_color(ui.visuals().selection.bg_fill)
    } else {
        egui::RichText::new(&entry.text)
    };
    egui::CollapsingHeader::new(title)
        .id_salt(entry.id)
        .default_open(filtering)
        .open(locate.then_some(true))
}

// The app-server publishes a canonical project root. None is the project's
// unsent new-thread slot, never a fallback for a missing historical thread.
type Conversation = (String, Option<String>);

// The active thread loses its parked markers on resume. A failed first
// page still needs a retry target when the history filter hides that row.
fn retryable_history(state: &Snapshot) -> Option<&str> {
    if !idle(state) || state.error.is_none() || !state.entries.is_empty() {
        return None;
    }
    state
        .thread_id
        .as_deref()
        .filter(|id| state.threads.iter().any(|t| t.id == *id))
}

fn retry_history_button<'a>(
    ui: &mut egui::Ui,
    state: &'a Snapshot,
    enabled: bool,
    ime_busy: bool,
) -> Option<&'a str> {
    let id = retryable_history(state)?;
    let button = ui
        .push_id(("retry-history", &state.root, id, state.revision), |ui| {
            ui.add_enabled(enabled, egui::Button::new("重试加载当前对话"))
                .on_hover_text("重新读取当前对话的历史记录，保留筛选条件和草稿。")
        })
        .inner;
    explicit_click(&button, ime_busy).then_some(id)
}

// Adjacent threads can have the same title. A press belongs to the
// original project and thread even if the menu reorders before release.
fn history_row(ui: &mut egui::Ui, key: &Conversation, active: bool, label: &str) -> egui::Response {
    ui.push_id(("history", key), |ui| ui.selectable_label(active, label))
        .inner
}

enum HistoryFilter {
    Any(String),
    Draft(String),
    Review(String),
    Work(String),
    Both(String),
}

impl HistoryFilter {
    fn parse(input: &str) -> Self {
        let query = input.trim().to_lowercase();
        let (first, rest) = query
            .split_once(char::is_whitespace)
            .unwrap_or((&query, ""));
        match first {
            "@draft" => Self::Draft(rest.trim_start().to_owned()),
            "@review" => Self::Review(rest.trim_start().to_owned()),
            "@work" => Self::Work(rest.trim_start().to_owned()),
            "@both" => Self::Both(rest.trim_start().to_owned()),
            "@@draft" | "@@review" | "@@work" | "@@both" => Self::Any(query[1..].to_owned()),
            _ => Self::Any(query),
        }
    }

    // Only visible markers and public thread metadata participate.
    fn label(&self, thread: &Thread, draft: bool, review: bool) -> Option<String> {
        let query = match self {
            Self::Draft(_) if !draft => return None,
            Self::Review(_) if !review => return None,
            Self::Work(_) if !draft && !review => return None,
            Self::Both(_) if !draft || !review => return None,
            Self::Any(q) | Self::Review(q) | Self::Draft(q) | Self::Work(q) | Self::Both(q) => q,
        };
        if !query.is_empty()
            && !thread.title.to_lowercase().contains(query)
            && !thread.id.to_lowercase().contains(query)
        {
            return None;
        }
        let prefix = match (draft, review) {
            (true, true) => "[草稿][审查] ",
            (true, false) => "[草稿] ",
            (false, true) => "[审查] ",
            _ => "",
        };
        Some(format!("{prefix}{}", thread.title))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PanelExit {
    Close,
    Disconnect,
    Reconnect,
}

#[derive(Debug, Default)]
pub(crate) struct Panel {
    pub(crate) open: bool,
    root: String,
    thread_filter: String,
    owner: Option<Conversation>,
    draft: Draft,
    steering: Steering,
    parked: HashMap<Conversation, Draft>,
    files: files::Index,
    reviews: files::ReviewMemory,
    archiving: bool,
    search: ConversationSearch,
    reading: ConversationReading,
    editor_epoch: u64,
    reveal_input: bool,
    focus_initial: bool,
    composing: bool,
    pending_revision: Option<u64>,
    confirm_full: Option<u64>,
    confirm_exit: Option<PanelExit>,
    paste: Option<std::sync::mpsc::Receiver<Result<Option<PastedImage>, String>>>,
    idle_last_frame: bool,
    client: Option<Client>,
    error: Option<String>,
}

impl Panel {
    pub(crate) fn open(&mut self, root: Option<String>) {
        if let Some(root) = root {
            self.root = root;
        }
        self.focus_initial = true;
        self.open = true;
    }

    pub(crate) fn close_panel(&mut self) -> bool {
        self.request_exit(PanelExit::Close)
    }

    fn request_exit(&mut self, target: PanelExit) -> bool {
        if self.files.has_notes() || self.reviews.has_notes() {
            self.confirm_exit = Some(target);
            return false;
        }
        self.finish_exit(target);
        true
    }

    fn finish_exit(&mut self, target: PanelExit) {
        self.confirm_exit = None;
        match target {
            PanelExit::Close => self.close(),
            PanelExit::Disconnect => self.disconnect(),
            PanelExit::Reconnect => {
                self.disconnect();
                self.launch();
            }
        }
    }

    fn confirm_note_loss(&mut self, ui: &mut egui::Ui) {
        if let Some(state) = self.client.as_ref().map(Client::snapshot) {
            self.sync_snapshot(&state);
            self.files.observe_tracked(&state);
        }
        let Some(target) = self.confirm_exit else {
            return;
        };
        let label = match target {
            PanelExit::Close => "放弃批注并关闭",
            PanelExit::Disconnect => "放弃批注并断开",
            PanelExit::Reconnect => "放弃批注并重连",
        };
        let ime_busy = ui.input(|input| ime_owns_keys(&mut self.composing, &input.events));
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "本窗口所有对话的批注和已阅记录会被清空。消息草稿仍会按对话保留。",
        );
        let escape = fresh_key(ui.ctx(), egui::Key::Escape).is_some_and(|m| m.is_none());
        ui.push_id(("note-loss", self.editor_epoch, target), |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("返回并保留批注").clicked() || (!ime_busy && escape) {
                    self.confirm_exit = None;
                } else if explicit_click(&ui.button(label), ime_busy) {
                    self.finish_exit(target);
                }
            });
        });
    }

    pub(crate) fn preview_owner(&self) -> Option<String> {
        if !self.open {
            return None;
        }
        self.client
            .as_ref()
            .map(|client| format!("codex-ide:{}", client.snapshot().root))
    }

    fn close(&mut self) {
        self.disconnect();
        self.open = false;
    }

    fn disconnect(&mut self) {
        self.client = None;
        self.pending_revision = None;
        self.switch_owner(None);
        self.thread_filter.clear();
        self.error = None;
    }

    fn switch_owner(&mut self, next: Option<Conversation>) {
        self.reviews.switch(
            &mut self.files,
            self.owner.as_ref(),
            next.as_ref(),
            std::mem::take(&mut self.archiving),
        );
        if let Some(previous) = self.owner.take() {
            // A disconnect before confirmation leaves delivery uncertain.
            // Make recovery explicit and never retry the request automatically.
            if let Some(pending) = self.draft.pending.take() {
                self.draft.stashed.push(pending.message);
            }
            if !self.draft.is_empty() {
                self.parked
                    .insert(previous, std::mem::take(&mut self.draft));
            }
        }
        self.draft = next
            .as_ref()
            .and_then(|key| self.parked.remove(key))
            .unwrap_or_default();
        self.owner = next;
        self.steering = Steering::Idle;
        self.confirm_full = None;
        self.confirm_exit = None;
        self.paste = None;
        self.search = ConversationSearch::default();
        self.reading = ConversationReading::default();
        self.error = None;
        self.composing = false;
        self.idle_last_frame = false;
        self.reveal_input = false;
        // TextEdit caches focus, undo and cursor state independently of its buffer.
        self.editor_epoch = self.editor_epoch.wrapping_add(1);
    }

    /// Switch only on an observed app-server identity, never on the click
    /// that requested it. A refused resume leaves the old draft in place.
    fn sync_snapshot(&mut self, state: &Snapshot) -> bool {
        if self.pending_revision != Some(state.revision) {
            self.pending_revision = None;
            if state.error.is_some() {
                self.archiving = false;
            }
        }
        let changed = !self
            .owner
            .as_ref()
            .is_some_and(|(root, id)| root == &state.root && id == &state.thread_id);
        if changed {
            // thread/start assigns a real id before turn/start can fail.
            let created = self.owner.as_ref().is_some_and(|(root, id)| {
                root == &state.root && id.is_none() && state.thread_id.is_some()
            });
            let next = (state.root.clone(), state.thread_id.clone());
            if created && self.draft.pending.is_some() && !self.parked.contains_key(&next) {
                self.files = files::Index::default();
                // This is the same editor receiving its server identity. Keep
                // the follow-up, cursor and IME intact. Earlier recoveries from
                // the empty slot still belong there, not to the new thread.
                if let Some(previous) = self.owner.replace(next) {
                    if !self.draft.stashed.is_empty() {
                        self.parked.insert(
                            previous,
                            Draft {
                                stashed: std::mem::take(&mut self.draft.stashed),
                                ..Default::default()
                            },
                        );
                    }
                }
                self.draft.observe_send(state);
                return false;
            }
            let pending = created.then(|| self.draft.pending.take()).flatten();
            self.switch_owner(Some(next));
            self.draft.pending = pending;
        }
        self.reviews.resume(&mut self.files, state);
        self.draft.observe_send(state);
        changed
    }

    fn can_edit(&self, state: &Snapshot, changed_owner: bool, requesting: bool) -> bool {
        // Local edits never replace the in-flight Submission. Keep focus
        // even while an approval decision or interrupt is being processed.
        !changed_owner
            && state.ready
            && (self.draft.pending.is_some()
                || (state.running && state.thread_id.is_some())
                || (!state.running && self.pending_revision.is_none() && !requesting))
    }

    fn accept(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }

    fn launch(&mut self) {
        let trimmed = self.root.trim().to_owned();
        self.root = trimmed;
        match Client::launch(Path::new(&self.root)) {
            Ok(client) => {
                self.root = client.snapshot().root.clone();
                self.client = Some(client);
                self.focus_initial = true;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) -> Option<(String, String, PathBuf)> {
        if self.confirm_exit.is_some() {
            self.confirm_note_loss(ui);
            return None;
        }
        let mut close = false;
        let mut reconnect = false;
        ui.horizontal_wrapped(|ui| {
            ui.heading("Codex IDE");
            ui.label("本地项目");
            close = ui.button("关闭并返回终端").clicked();
        });
        if close {
            self.close_panel();
            return None;
        }
        if self.client.is_none() {
            ui.label("启动后，Codex 可在所选本机项目中修改文件（workspace-write）；需要批准的操作将先询问（on-request）。");
        }
        let mut trigger_launch = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("项目目录");
            // A fixed-width project row can widen all later rows beyond the
            // clipped workspace and hide the last navigation controls.
            let reserve = ui.text_style_height(&egui::TextStyle::Button) * 6.0;
            let width = (ui.available_size_before_wrap().x - reserve).clamp(90.0, 360.0);
            let root_edit = ui.add_enabled(
                self.client.is_none(),
                egui::TextEdit::singleline(&mut self.root)
                    .id_salt(("codex-ide-project", self.editor_epoch))
                    .desired_width(width)
                    .hint_text("/绝对路径/项目"),
            );
            if self.client.is_none() {
                let busy = ui.input(|i| ime_owns_keys(&mut self.composing, &i.events));
                let enter = fresh_key(ui.ctx(), egui::Key::Enter).is_some_and(|m| m.is_none());
                if std::mem::take(&mut self.focus_initial) {
                    // Give the next frame's text to the project field without
                    // treating the gesture that opened the panel as a launch.
                    root_edit.request_focus();
                } else if root_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if !busy && enter {
                        trigger_launch = true;
                    } else {
                        root_edit.request_focus();
                    }
                }
                let launch = ui.add_enabled(!busy, egui::Button::new("启动 Codex"));
                trigger_launch |= explicit_click(&launch, busy);
            } else if ui.button("断开").clicked() {
                self.request_exit(PanelExit::Disconnect);
            }
        });
        if self.confirm_exit.is_some() {
            return None;
        }
        if trigger_launch {
            self.launch();
        }
        let Some(state) = self.client.as_ref().map(Client::snapshot) else {
            ui.label("选择本地项目目录并启动 Codex。项目会话使用独立 app-server。");
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            return None;
        };
        let changed_owner = self.sync_snapshot(&state);
        let client = self.client.as_ref().expect("snapshot from this client");
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(if state.running {
                80
            } else {
                250
            }));

        let mut request = None;
        let mut archive_requested = false;
        let idle = idle(&state) && self.pending_revision.is_none() && !changed_owner;
        let disconnected = !state.ready && !state.running && state.error.is_some();

        let find_id = ui.make_persistent_id(("codex-native-find", self.editor_epoch));
        let ime_busy = ui.input(|input| ime_owns_keys(&mut self.composing, &input.events));
        let editor_id = ui.make_persistent_id(("codex-native-compose", self.editor_epoch));
        let mut editing = ime_busy || self.paste.is_some();
        let compact = state.running && ui.available_height() < 510.0;
        let files_button = ui
            .horizontal_wrapped(|ui| {
                ui.label(&state.status);
                if compact {
                    if let Some(model) = &state.selected_model {
                        let effort = state.selected_effort.as_deref().unwrap_or_default();
                        let model = format!("{model} {effort}");
                        let width = (ui.available_size_before_wrap().x - 146.0).max(0.0);
                        ui.add_sized(
                            [width, 18.0],
                            egui::Label::new(egui::RichText::new(&model).weak()).truncate(),
                        )
                        .on_hover_text(model);
                    }
                } else {
                    if let Some(summary) = &state.token_summary {
                        ui.weak(format!("· {summary}"));
                    }
                    if ui
                        .add_enabled(idle, egui::Button::new("刷新"))
                        .on_hover_text("刷新项目历史对话")
                        .clicked()
                    {
                        request = Some(client.refresh_threads());
                    }
                    if ui.add_enabled(idle, egui::Button::new("新对话")).clicked() {
                        request = Some(client.new_thread());
                    }
                    if let Some(id) = retry_history_button(ui, &state, idle, ime_busy) {
                        if Arc::ptr_eq(&state, &client.snapshot()) {
                            request = Some(client.resume(id));
                        }
                    }
                    if let Some(active_id) = state.thread_id.as_deref() {
                        let archive = ui
                            .push_id((editor_id, "archive", active_id), |ui| {
                                ui.add_enabled(
                                    idle && self.draft.is_empty(),
                                    egui::Button::new("归档"),
                                )
                                .on_hover_text("归档当前历史对话并清除该对话的批注和已阅记录")
                                .on_disabled_hover_text(
                                    "请等待操作结束，并先处理此对话的草稿、暂存消息和附件。",
                                )
                            })
                            .inner;
                        if explicit_click(&archive, ime_busy) {
                            archive_requested = true;
                            request = Some(client.archive_thread(active_id));
                        }
                    }
                }
                let interrupt = ui
                    .push_id(
                        (editor_id, "interrupt", &state.thread_id, state.running),
                        |ui| {
                            ui.add_enabled(state.running, egui::Button::new("中断"))
                                .on_hover_text("中断当前回合（Esc）")
                        },
                    )
                    .inner;
                if explicit_click(&interrupt, ime_busy) {
                    self.steering.interrupt();
                    request = Some(client.interrupt());
                }
                if disconnected && ui.button("重连").clicked() {
                    reconnect = true;
                }
                if !compact
                    && state.has_more_turns
                    && ui
                        .add_enabled(idle, egui::Button::new("加载更早记录"))
                        .clicked()
                {
                    request = Some(client.load_older_turns());
                }
                ui.button("会话文件 ▾")
                    .on_hover_text("查看已加载消息中的项目文件引用")
            })
            .inner;

        let command = panel_command(ui.ctx(), editor_id, find_id, ime_busy);
        if command == Some(egui::Key::Escape) {
            if !self.search.query.is_empty() || ui.memory(|m| m.had_focus_last_frame(find_id)) {
                self.search = ConversationSearch::default();
            } else if self.files.showing_history_target() {
                // The same key must not close the newly reopened popup or
                // interrupt a turn that is still streaming in the background.
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                self.files
                    .return_to_timeline(ui.ctx(), editor_id.with("files-popup"));
            } else if state.running {
                self.steering.interrupt();
                request = Some(client.interrupt());
            }
        }

        let mut resume_editor = progress(ui, &state, editor_id);
        for error in [&state.error, &self.error].into_iter().flatten() {
            ui.add(
                egui::Label::new(egui::RichText::new(error).color(ui.visuals().error_fg_color))
                    .truncate(),
            )
            .on_hover_text(error);
        }
        if !compact {
            ui.add_enabled_ui(idle, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.thread_filter)
                            .desired_width(140.0)
                            .hint_text("筛选历史…"),
                    ).on_hover_text(
                        "按标题或 ID 筛选。@draft 找草稿，@review 找审查记录，@work 找任一标记，@both 找同时带两种标记的会话。\n可加空格和关键词。用双 @ 搜索字面内容。不会搜索批注或草稿正文。",
                    );
                    let selected = state
                        .threads
                        .iter()
                        .find(|thread| state.thread_id.as_deref() == Some(thread.id.as_str()))
                        .map_or("新对话 / 最近对话", |thread| thread.title.as_str());
                    let width = ui.available_size_before_wrap().x.clamp(120.0, 260.0);
                    toolbar_combo(ui, "codex-native-thread-list", width)
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            let new_key = (state.root.clone(), None);
                            let new_label = if self.parked.contains_key(&new_key) {
                                "[草稿] 新对话"
                            } else {
                                "新对话"
                            };
                            if history_row(ui, &new_key, state.thread_id.is_none(), new_label).clicked() {
                                request = Some(client.new_thread());
                            }
                            let filter = HistoryFilter::parse(&self.thread_filter);
                            for thread in &state.threads {
                                let key = (state.root.clone(), Some(thread.id.clone()));
                                let draft = self.parked.contains_key(&key);
                                let review = self.reviews.contains(&thread.id);
                                let Some(title) = filter.label(thread, draft, review) else {
                                    continue;
                                };
                                let active = state.thread_id.as_ref() == Some(&thread.id);
                                if history_row(ui, &key, active, &title)
                                    .on_hover_text(&thread.id)
                                    .clicked()
                                    && (!active || retryable_history(&state).is_some())
                                    && Arc::ptr_eq(&state, &client.snapshot())
                                {
                                    request = Some(client.resume(&thread.id));
                                }
                            }
                        });

                    toolbar_combo(ui, "codex-native-permission", 156.0)
                        .selected_text(format!("权限：{}", state.permission.label()))
                        .show_ui(ui, |ui| {
                            for mode in Permission::ALL {
                                if ui
                                    .selectable_label(state.permission == mode, mode.label())
                                    .clicked()
                                {
                                    self.confirm_full = None;
                                    if mode != state.permission {
                                        if mode == Permission::Full {
                                            self.confirm_full = Some(state.revision);
                                        } else {
                                            request = Some(client.set_permission(mode));
                                        }
                                    }
                                }
                            }
                        });
                    if !state.models.is_empty() {
                        let active_model = state
                            .selected_model
                            .as_deref()
                            .and_then(|id| state.models.iter().find(|m| m.id == id))
                            .unwrap_or(&state.models[0]);
                        toolbar_combo(ui, "codex-native-model", 150.0)
                            .selected_text(&active_model.label)
                            .show_ui(ui, |ui| {
                                for model in &state.models {
                                    if ui
                                        .selectable_label(model.id == active_model.id, &model.label)
                                        .clicked()
                                    {
                                        let effort = model
                                            .default_effort
                                            .clone()
                                            .or_else(|| model.efforts.first().cloned());
                                        request =
                                            Some(client.set_model(Some(model.id.clone()), effort));
                                    }
                                }
                            });
                        if !active_model.efforts.is_empty() {
                            let active_effort = state
                                .selected_effort
                                .as_deref()
                                .filter(|e| active_model.efforts.iter().any(|c| c == e))
                                .or(active_model.default_effort.as_deref())
                                .unwrap_or(&active_model.efforts[0]);
                            toolbar_combo(ui, "codex-native-effort", 110.0)
                                .selected_text(format!("推理：{active_effort}"))
                                .show_ui(ui, |ui| {
                                    for effort in &active_model.efforts {
                                        if ui
                                            .selectable_label(effort == active_effort, effort)
                                            .clicked()
                                        {
                                            request = Some(client.set_model(
                                                Some(active_model.id.clone()),
                                                Some(effort.clone()),
                                            ));
                                        }
                                    }
                                });
                        }
                    }
                });
            });
            ui.separator();
        }

        if self.confirm_full.is_some() {
            if !idle
                || self.confirm_full != Some(state.revision)
                || request.is_some()
                || command == Some(egui::Key::Escape)
            {
                self.confirm_full = None;
            } else {
                ui.colored_label(ui.visuals().warn_fg_color,"完全访问允许读写项目外的文件、联网并执行命令，无需逐次批准。切换对话后恢复工作区权限。");
                ui.horizontal_wrapped(|ui| {
                    if ui.button("取消").clicked() {
                        self.confirm_full = None;
                    }
                    if explicit_click(&ui.button("允许本对话完全访问"), ime_busy) {
                        self.confirm_full = None;
                        if Arc::ptr_eq(&state, &client.snapshot()) {
                            request = Some(client.set_permission(Permission::Full));
                        }
                    }
                });
            }
        }
        let mut preview = None;
        let mut append = None;
        let root_path = PathBuf::from(&state.root);
        let owner = format!("codex-ide:{}", state.root);
        self.reading
            .observe(&state, !self.search.query.trim().is_empty());
        let locate = self
            .search
            .controls(ui, &state, find_id, ime_busy, &mut self.reading);
        let mut located = if locate {
            self.search.locate(&state, &client.snapshot())
        } else {
            None
        };
        if self.reading.reveal || located.is_some() || !self.search.query.trim().is_empty() {
            self.files.stop_review();
        }
        let editable = self.can_edit(&state, changed_owner, request.is_some());
        if editable
            && std::mem::take(&mut self.focus_initial)
            && !ime_busy
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.memory(|m| m.focused().is_none())
        {
            ui.memory_mut(|m| m.request_focus(editor_id));
        }
        match self.files.show(
            ui,
            &files_button,
            editor_id.with("files-popup"),
            &state,
            editable && !ime_busy,
            || client.snapshot(),
        ) {
            Ok(Some(files::Action::Preview(target))) => preview = Some(target),
            Ok(Some(files::Action::Locate(id))) => {
                self.search = ConversationSearch::default();
                located = Some(id);
            }
            Ok(Some(files::Action::ReviewQuestion(question))) => {
                append = Some(DraftAddition::ReviewQuestion(question))
            }
            Ok(Some(files::Action::Notes)) => append = Some(DraftAddition::Notes),
            Ok(Some(files::Action::Insert(path))) => append = Some(DraftAddition::Path(path)),
            Ok(Some(files::Action::Batch { review })) => {
                append = Some(DraftAddition::Batch { review });
            }
            Err(error) => self.error = Some(error),
            Ok(None) => {}
        }
        if let Some(id) = located {
            self.reading.jump(Some(id));
            ui.memory_mut(|m| m.surrender_focus(find_id));
            ui.request_repaint();
        }
        #[cfg(target_os = "linux")]
        if editable
            && self.paste.is_none()
            && !ime_busy
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.memory(|m| m.has_focus(editor_id) && m.had_focus_last_frame(editor_id))
            && ui.input_mut(|i| i.focused && take_command(&mut i.events, egui::Key::V))
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = ui.ctx().clone();
            match std::thread::Builder::new()
                .name("codex-paste".into())
                .spawn(move || {
                    let _ = tx.send(PastedImage::read_clipboard());
                    ctx.request_repaint();
                }) {
                Ok(_) => self.paste = Some(rx),
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        let mut pasted = false;
        if let Some(rx) = self.paste.take() {
            match rx.try_recv() {
                Ok(Ok(Some(image))) if editable => {
                    self.error =
                        Attachment::paste_into(&mut self.draft.attached_images, image).err();
                    pasted = true;
                }
                Ok(Err(e)) => self.error = Some(e),
                Err(std::sync::mpsc::TryRecvError::Empty) => self.paste = Some(rx),
                _ => {}
            }
        }
        let followup = state.running || self.draft.awaiting_send();
        // An input event arriving with the first idle snapshot still belongs
        // to the disabled send control. Require a fresh gesture after repaint.
        let ready =
            idle && editable && !followup && !matches!(self.steering, Steering::Pending { .. });
        let was_ready = std::mem::replace(&mut self.idle_last_frame, ready);
        if ready && !was_ready {
            ui.request_repaint();
        }
        let can_submit = ready
            && was_ready
            && append.is_none()
            && self.paste.is_none()
            && !pasted
            && self.confirm_full.is_none()
            && !egui::Popup::is_any_open(ui.ctx())
            && (!self.draft.input.trim().is_empty() || !self.draft.attached_images.is_empty())
            && !ime_busy
            && command != Some(egui::Key::F);

        let can_steer = editable
            && request.is_none()
            && self.pending_revision.is_none()
            && append.is_none()
            && self.paste.is_none()
            && !pasted
            && !ime_busy
            && command.is_none()
            && !egui::Popup::is_any_open(ui.ctx());
        let can_add_text = can_steer && self.steering.available(&self.draft, &state).is_some();
        // Bottom-up layout reserves exact space for composer & approval card, giving all
        // remaining vertical height to the scrollable conversation with zero clipping.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            let mut trigger_send = can_submit && command == Some(egui::Key::Enter);
            let mut supplement = None;
            ui.horizontal_wrapped(|ui| {
                let send = ui.push_id((editor_id, "send", can_submit), |ui| {
                    ui.add_enabled(can_submit, egui::Button::new("发送"))
                        .on_hover_text("Ctrl+Enter 发送")
                        .on_disabled_hover_text(if followup {
                            "本轮尚未结束，可先编辑下一条。草稿不会自动发送。"
                        } else {
                            "连接就绪后输入消息即可发送。"
                        })
                }).inner;
                trigger_send |= explicit_click(&send, ime_busy);
                if state.running {
                    supplement = self.steering.button(ui, editor_id, &self.draft, &state, can_steer);
                }
                if self.draft.can_recover() {
                    let swap = ui.add_enabled(editable && !ime_busy && !trigger_send, egui::Button::new("切换暂存草稿"))
                        .on_hover_text(
                            "切换会保留当前文本和附件，不会自动发送。未确认的消息可能已送达，重发前请核对对话。",
                        );
                    if explicit_click(&swap, ime_busy) {
                        editing = true;
                        self.paste = None;
                        self.draft.swap_stashed();
                        // Selection and undo history belong only to the
                        // outgoing draft, even within the same conversation.
                        egui::text_edit::TextEditState::default().store(ui.ctx(), editor_id);
                        focus_composer(ui.ctx(), editor_id, &self.draft.input);
                        self.reveal_input = true;
                        resume_editor = true;
                    }
                }
                let path_width = (ui.available_size_before_wrap().x - 86.0).clamp(58.0, 180.0);
                editing |= ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.draft.image_draft)
                        .id_salt(("codex-native-image", self.editor_epoch))
                        .desired_width(path_width)
                        .hint_text(if path_width < 138.0 { "附图相对路径" } else { "附图相对路径 (如 ui.png)" }),
                ).changed();
                if ui
                    .add_enabled(
                        editable
                            && !self.draft.image_draft.trim().is_empty()
                            && self.draft.attached_images.len() < 8,
                        egui::Button::new("附图 · Ctrl+V"),
                    )
                    .clicked()
                {
                    match workspace_image(&root_path, &self.draft.image_draft) {
                        Ok(full) => {
                            let full = Attachment::File(full);
                            if !self.draft.attached_images.contains(&full) {
                                self.draft.attached_images.push(full);
                            }
                            self.draft.image_draft.clear();
                            self.error = None;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                if ui.available_size_before_wrap().x >= 12.0 * ui.text_style_height(&egui::TextStyle::Body) {
                    ui.weak(match self.steering {
                        Steering::Accepted if followup => "本轮已收到补充",
                        Steering::Unconfirmed => "补充未确认，请核对对话",
                        _ if followup => "可写下一条 · 不自动发送",
                        _ => "Ctrl+Enter 发送 · Esc 中断",
                    });
                }
            });
            if !self.draft.attached_images.is_empty() {
                let mut remove_idx = None;
                ui.horizontal_wrapped(|ui| {
                    for (idx, image) in self.draft.attached_images.iter().enumerate() {
                        let path = image.label();
                        let name = path.rsplit('/').next().unwrap_or(path);
                        if ui
                            .add_enabled(editable, egui::Button::new(format!("▧ {name} ×")).small())
                            .on_hover_text(path)
                            .clicked()
                        {
                            remove_idx = Some(idx);
                        }
                    }
                });
                if let Some(idx) = remove_idx {
                    self.draft.attached_images.remove(idx);
                }
            }
            // A long follow-up must leave room for the approval card.
            let rows = if compact && state.approval.is_some() {
                3
            } else {
                self.draft.input.lines().take(5).count().max(3)
            };
            let height = (ui.text_style_height(&egui::TextStyle::Body) * rows as f32 + 10.0)
                .clamp(64.0, 110.0);
            bottom_scroll(
                ui,
                ("codex-native-compose-scroll", self.editor_epoch),
                height,
                |ui| {
                    let hint = if can_add_text {
                        "点击「补充本轮」发送文字，或等本轮结束后另发一条"
                    } else if followup {
                        "可先编辑下一条，稍后手动发送"
                    } else {
                        "向 Codex 发送任务 · Ctrl+V 附图 · Ctrl+Enter 发送"
                    };
                    editing |= composer(ui, editor_id, &mut self.draft.input, hint, editable, supplement.is_some());
                    if std::mem::take(&mut self.reveal_input) {
                        ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                    }
                },
            );
            if let Some(text) = supplement {
                request = Some(self.steering.submit(text, &self.draft, &state, &client.snapshot(), |token, text| {
                    client.steer(token, text)
                }));
            } else if trigger_send {
                let result = self
                    .draft
                    .submit(&state, &client.snapshot(), |text, images| {
                        client.send_with_attachments(text, images)
                    });
                if result.is_ok() {
                    self.steering = Steering::Idle;
                    // The old text is now recoverable from pending. Give the
                    // next draft its own undo history and keep keyboard focus.
                    egui::text_edit::TextEditState::default().store(ui.ctx(), editor_id);
                    ui.memory_mut(|m| m.request_focus(editor_id));
                }
                request = Some(result);
            }
            ui.separator();

            if let Some(approval) = &state.approval {
                if let Some(allow) = approval_card(ui, approval, state.approvals_pending, ime_busy) {
                    request = Some(client.decide(approval.token, allow));
                }
            }

            let available = ui.available_rect_before_wrap();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(available)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    // A tiny transcript must not paint through a review card.
                    ui.shrink_clip_rect(available);
                    self.reading.show(
                        ui,
                        self.editor_epoch,
                        &state.entries,
                        &mut self.search,
                        |ui, entry, selected, filtering| {
                            if entry.kind == "activity" {
                                activity_header(ui, entry, filtering, selected, located == Some(entry.id))
                                    .show(ui, |ui| {
                                        render_diff_or_mono(ui, &entry.details);
                                        file_buttons(
                                            ui,
                                            &root_path,
                                            &entry.paths,
                                            &entry.details,
                                            &mut preview,
                                        );
                                    });
                            } else {
                                let enabled = editable && !ime_busy && request.is_none();
                                if entry_heading(ui, entry, selected, enabled, ime_busy) {
                                    append = Some(DraftAddition::Entry { id: entry.id, code: None });
                                }
                                if entry.kind == "assistant" {
                                    if let Some(block) = render_markdown(ui, entry, enabled) {
                                        append = Some(DraftAddition::Entry { id: entry.id, code: Some(block) });
                                    }
                                } else {
                                    ui.add(egui::Label::new(&entry.text).selectable(true).wrap());
                                }
                                file_buttons(
                                    ui,
                                    &root_path,
                                    &entry.paths,
                                    &entry.text,
                                    &mut preview,
                                );
                                ui.add_space(10.0);
                            }
                        },
                    );
                },
            );
        });

        if resume_editor && editable {
            ui.memory_mut(|m| m.request_focus(editor_id));
        }
        if let Some(addition) = append {
            self.error = match addition {
                DraftAddition::Entry { id, code } => {
                    self.draft
                        .append_entry(id, code, &state, &client.snapshot())
                }
                DraftAddition::Path(path) => self.draft.append_text(&path),
                DraftAddition::ReviewQuestion(question) => self.files.append_question(
                    question,
                    &mut self.draft,
                    &state,
                    &client.snapshot(),
                ),
                DraftAddition::Notes => {
                    self.files
                        .append_notes(&mut self.draft, &state, &client.snapshot())
                }
                DraftAddition::Batch { review } => {
                    self.files
                        .append_batch(review, &mut self.draft, &state, &client.snapshot())
                }
            }
            .err();
            if self.error.is_none() {
                focus_composer(ui.ctx(), editor_id, &self.draft.input);
                self.reveal_input = true;
            }
            ui.ctx().request_repaint();
        }
        // Process the acknowledgement after all local edits, including
        // keystrokes and paste actions that arrived in this same frame.
        if self.steering.observe(
            &mut self.draft,
            &state,
            editing || pasted || self.paste.is_some(),
        ) {
            egui::text_edit::TextEditState::default().store(ui.ctx(), editor_id);
            ui.ctx().request_repaint();
        }
        if let Some(result) = request {
            if result.is_ok() {
                self.archiving = archive_requested;
                self.pending_revision = Some(state.revision);
                self.idle_last_frame = false;
                ui.ctx().request_repaint();
            }
            self.accept(result);
        }
        if reconnect {
            self.request_exit(PanelExit::Reconnect);
        }
        preview.map(|target| (owner, target, root_path))
    }
}

fn entry_heading(
    ui: &mut egui::Ui,
    entry: &Entry,
    selected: bool,
    editable: bool,
    ime_busy: bool,
) -> bool {
    let unconfirmed = entry.kind == "status" && entry.item_type == "unconfirmedInput";
    let append = ui
        .horizontal_wrapped(|ui| {
            if selected {
                ui.strong("▶");
            }
            if unconfirmed {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    egui::RichText::new("发送未确认").strong(),
                );
                // Bind press and release to the text shown. Never reconstruct
                // input from the warning, attachment paths or display labels.
                let copy = ui
                    .push_id((entry.id, &entry.text), |ui| {
                        ui.add_enabled(
                            !entry.text.trim().is_empty(),
                            egui::Button::new("复制原文").small(),
                        )
                        .on_hover_text("仅复制消息文字，不含附件，不会重新发送")
                        .on_disabled_hover_text("没有可复制的文字")
                    })
                    .inner;
                if explicit_click(&copy, ime_busy) {
                    ui.ctx().copy_text(entry.text.clone());
                }
                return false;
            }
            ui.strong(match entry.kind.as_str() {
                "user" => "你",
                "assistant" if entry.item_type == "plan" => "Codex · 计划",
                "assistant" => "Codex",
                _ => "状态",
            });
            if entry.kind == "assistant" && ui.small_button("复制").clicked() {
                ui.ctx().copy_text(entry.text.clone());
            }
            draft_action(entry).is_some_and(|(label, hint)| {
                ui.add_enabled(editable, egui::Button::new(label).small())
                    .on_hover_text(hint)
                    .clicked()
            })
        })
        .inner;
    if unconfirmed && !entry.details.is_empty() {
        ui.add(egui::Label::new(&entry.details).wrap());
    }
    append
}

fn typing_after_press(events: &[egui::Event]) -> bool {
    use egui::{Event, ImeEvent, PointerButton};
    let mut typed = false;
    for event in events.iter().rev() {
        match event {
            Event::PointerButton {
                button: PointerButton::Primary,
                pressed: true,
                ..
            } => return typed,
            Event::Text(text)
            | Event::Paste(text)
            | Event::Ime(ImeEvent::Commit(text) | ImeEvent::Preedit { text, .. }) => {
                typed |= !text.is_empty();
            }
            _ => {}
        }
    }
    false
}

fn composer(
    ui: &mut egui::Ui,
    id: egui::Id,
    input: &mut String,
    hint: &str,
    editable: bool,
    steering: bool,
) -> bool {
    // egui 0.36 handles keyboard input before pointer presses. In an empty
    // editor a press has exactly one destination. Honor it before same-frame
    // typing, so the stale empty layout cannot put the cursor back at zero.
    let early_press = editable
        && ui.is_enabled()
        && input.is_empty()
        && ui.input(|i| i.pointer.primary_pressed() && typing_after_press(&i.events))
        && ui
            .ctx()
            .read_response(id)
            .is_some_and(|r| r.hovered() && !r.dragged() && r.interact_pointer_pos().is_some())
        && ui.memory(|m| m.focused().is_none() || m.has_focus(id));
    // Mask this already-handled press for the editor only. Let TextEdit
    // apply the original key, selection, paste and IME events in order.
    let handled_press = early_press.then(|| {
        ui.memory_mut(|m| m.request_focus(id));
        ui.input_mut(|i| std::mem::take(&mut i.pointer))
    });
    let edit = ui.add_enabled(
        editable,
        egui::TextEdit::multiline(input)
            .id(id)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text(hint),
    );
    if let Some(pointer) = handled_press {
        ui.input_mut(|i| i.pointer = pointer);
    }
    if steering {
        // TextEdit gives up focus for the outside click. Reclaim it after
        // layout without resetting the selection, cursor or undo history.
        edit.request_focus();
    }
    edit.changed()
}

// The editor is laid out before the transcript. Update its saved cursor now
// and reveal the new end once the expanded text has been laid out.
fn focus_composer(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(
            egui::text::CCursor::new(text.chars().count()),
        )));
    state.store(ctx, id);
    ctx.memory_mut(|m| m.request_focus(id));
}

/// ScrollArea starts at the top-left of its parent even in a bottom-up
/// layout. Reserve a strip at the bottom before laying out scrollable content.
fn bottom_scroll(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    height: f32,
    body: impl FnOnce(&mut egui::Ui),
) {
    let size = egui::vec2(
        ui.available_width(),
        height.min(ui.available_height()).max(0.0),
    );
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
        egui::ScrollArea::vertical()
            .id_salt(id)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .show(ui, body);
    });
}

fn inline_layout_job(ui: &egui::Ui, text: &str, prefix: Option<&str>) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let body_font = egui::TextStyle::Body.resolve(ui.style());
    let mono_font = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    let strong_color = ui.visuals().strong_text_color();
    let light = !ui.visuals().dark_mode;
    let code_bg = if light {
        egui::Color32::from_rgb(226, 232, 240)
    } else {
        egui::Color32::from_rgb(30, 41, 59)
    };
    let code_fg = if light {
        egui::Color32::from_rgb(15, 118, 110)
    } else {
        egui::Color32::from_rgb(125, 207, 255)
    };
    if let Some(p) = prefix {
        job.append(
            p,
            0.0,
            egui::TextFormat::simple(body_font.clone(), strong_color),
        );
    }
    for span in parse_markdown_inlines(text) {
        match span {
            MdInline::Plain(s) => {
                job.append(
                    &s,
                    0.0,
                    egui::TextFormat::simple(body_font.clone(), base_color),
                );
            }
            MdInline::Bold(s) => {
                job.append(
                    &s,
                    0.0,
                    egui::TextFormat::simple(body_font.clone(), strong_color),
                );
            }
            MdInline::Italic(s) => {
                let mut fmt = egui::TextFormat::simple(body_font.clone(), base_color);
                fmt.italics = true;
                job.append(&s, 0.0, fmt);
            }
            MdInline::Code(s) => {
                let mut fmt = egui::TextFormat::simple(mono_font.clone(), code_fg);
                fmt.background = code_bg;
                job.append(&format!(" {s} "), 0.0, fmt);
            }
            MdInline::Strike(s) => {
                let mut fmt =
                    egui::TextFormat::simple(body_font.clone(), ui.visuals().weak_text_color());
                fmt.strikethrough = egui::Stroke::new(1.0, ui.visuals().weak_text_color());
                job.append(&s, 0.0, fmt);
            }
        }
    }
    job
}

fn highlight_code_job(ui: &egui::Ui, code: &str, lang: Language) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mono_font = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    let light = !ui.visuals().dark_mode;
    if lang == Language::Plain || code.len() > 64 * 1024 {
        job.append(code, 0.0, egui::TextFormat::simple(mono_font, base_color));
        return job;
    }
    let mut state = LineLexState::default();
    for (idx, line) in code.lines().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat::simple(mono_font.clone(), base_color),
            );
        }
        let spans = tokenize_line_stateful(line, lang, &mut state);
        let mut cursor = 0usize;
        for span in spans {
            if span.range.start > cursor {
                job.append(
                    &line[cursor..span.range.start],
                    0.0,
                    egui::TextFormat::simple(mono_font.clone(), base_color),
                );
            }
            let [r, g, b] = span.kind.rgb_for_theme(light);
            job.append(
                &line[span.range.clone()],
                0.0,
                egui::TextFormat::simple(mono_font.clone(), egui::Color32::from_rgb(r, g, b)),
            );
            cursor = span.range.end;
        }
        if cursor < line.len() {
            job.append(
                &line[cursor..],
                0.0,
                egui::TextFormat::simple(mono_font.clone(), base_color),
            );
        }
    }
    job
}

fn render_markdown(ui: &mut egui::Ui, entry: &Entry, enabled: bool) -> Option<usize> {
    let blocks = parse_markdown_blocks(&entry.text);
    if blocks.is_empty() {
        ui.add(egui::Label::new(&entry.text).selectable(true).wrap());
        return None;
    }
    let mut quote = None;
    for (index, block) in blocks.into_iter().enumerate() {
        match block {
            MdBlock::Heading { level, text } => {
                let size = match level {
                    1 => 18.0,
                    2 => 16.0,
                    _ => 14.5,
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(text).strong().size(size))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Paragraph(text) => {
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, None))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Bullet(text) => {
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some("• ")))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Task { checked, text } => {
                let prefix = if checked { "☑ " } else { "☐ " };
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some(prefix)))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Ordered { marker, text } => {
                let prefix = format!("{marker} ");
                ui.add(
                    egui::Label::new(inline_layout_job(ui, &text, Some(&prefix)))
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Quote(text) => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.add(
                        egui::Label::new(inline_layout_job(ui, &text, None))
                            .selectable(true)
                            .wrap(),
                    );
                });
            }
            MdBlock::Code { lang, code } => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    let lang = language_tag(&lang);
                    ui.horizontal_wrapped(|ui| {
                        ui.weak(if lang.is_empty() { "code" } else { lang });
                        // A press on an old block must not apply to a new one
                        // when a stream rewrites or extends the rendered sample.
                        ui.push_id((index, lang, &code), |ui| {
                            if ui.small_button("复制代码").clicked() {
                                ui.ctx().copy_text(code.clone());
                            }
                            if entry.id != 0
                                && !code.trim().is_empty()
                                && ui
                                    .add_enabled(enabled, egui::Button::new("引用代码").small())
                                    .on_hover_text("仅将这段代码加上 Markdown 围栏后追加到草稿")
                                    .clicked()
                            {
                                quote = Some(index);
                            }
                        });
                    });
                    let detected = Language::from_fence_tag(lang).unwrap_or(Language::Plain);
                    ui.add(
                        egui::Label::new(highlight_code_job(ui, &code, detected))
                            .selectable(true)
                            .wrap(),
                    );
                });
            }
            MdBlock::Table { headers, rows } => {
                let mut lines = Vec::with_capacity(rows.len() + 2);
                lines.push(headers.join(" | "));
                lines.push(
                    headers
                        .iter()
                        .map(|_| "---")
                        .collect::<Vec<_>>()
                        .join(" | "),
                );
                for row in rows {
                    lines.push(row.join(" | "));
                }
                ui.add(
                    egui::Label::new(egui::RichText::new(lines.join("\n")).monospace())
                        .selectable(true)
                        .wrap(),
                );
            }
            MdBlock::Rule => {
                ui.separator();
            }
        }
    }
    quote
}

// egui synthesizes a click for *any* Space/Enter press on a focused
// button. A held key, IME commit or composer shortcut must never trigger
// an unrelated action, even when focus moves to an enabled button.
fn explicit_click(response: &egui::Response, ime_busy: bool) -> bool {
    if !response.clicked() || response.double_clicked() || response.triple_clicked() {
        return false;
    }
    if response.clicked_by(egui::PointerButton::Primary) {
        return true;
    }
    let ctx = &response.ctx;
    !ime_busy && !egui::Popup::is_any_open(ctx) && {
        let focused = ctx.memory(|m| m.had_focus_last_frame(response.id));
        ctx.input(|i| {
            // A direct accessibility action has no corresponding key.
            i.focused
                && !i.events.iter().any(|event| {
                    matches!(event,
                        egui::Event::Key { key: egui::Key::Enter | egui::Key::Space,
                            modifiers, pressed: true, repeat, .. }
                            if !focused || *repeat || !modifiers.is_none()
                    )
                })
        })
    }
}

fn approval_card(
    ui: &mut egui::Ui,
    approval: &Approval,
    pending: usize,
    ime_busy: bool,
) -> Option<bool> {
    let mut decision = None;
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(
            1.2,
            egui::Color32::from_rgb(203, 155, 66),
        ))
        .show(ui, |ui| {
            // Decisions, scroll offsets and the optional short preview belong
            // only to this request. A new token starts with the full evidence.
            let id = ui.make_persistent_id(("codex-native-approval", approval.token));
            let mut summary = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
            ui.push_id(id, |ui| {
                ui.horizontal(|ui| {
                    for (allow, label, color) in [
                        (true, "仅允许这一次", egui::Color32::from_rgb(74, 222, 128)),
                        (false, "拒绝", egui::Color32::from_rgb(248, 113, 113)),
                    ] {
                        let button = ui.button(egui::RichText::new(label).strong().color(color));
                        if explicit_click(&button, ime_busy) {
                            button.surrender_focus();
                            decision = Some(allow);
                        }
                    }
                    if ui
                        .small_button(if summary {
                            "查看完整原文"
                        } else {
                            "查看摘要"
                        })
                        .clicked()
                    {
                        summary = !summary;
                        ui.data_mut(|d| d.insert_temp(id, summary));
                    }
                })
            });
            let height = (ui.available_height() * 0.45).clamp(36.0, 130.0);
            bottom_scroll(ui, (id, summary), height, |ui| {
                if summary {
                    render_diff_or_mono(ui, &format_approval(approval));
                } else {
                    // Individual command, cwd and diff fields can be truncated.
                    // Only text holds the exact frozen review request.
                    ui.add(
                        egui::Label::new(egui::RichText::new(&approval.text).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                }
            });
            let kind = if approval.kind == "command" {
                "命令"
            } else {
                "文件"
            };
            let view = if summary {
                "摘要（可能截断）"
            } else {
                "完整原文"
            };
            let queue = if pending > 1 {
                format!(" 1 / {pending}")
            } else {
                String::new()
            };
            ui.strong(format!("需要批准{queue} · {kind} · {view}"));
        });
    decision
}

fn format_approval(approval: &Approval) -> String {
    let mut parts = Vec::new();
    if !approval.summary.is_empty() {
        parts.push(approval.summary.clone());
    }
    if !approval.cwd.is_empty() {
        parts.push(format!("目录：{}", approval.cwd));
    }
    if !approval.command.is_empty() {
        parts.push(format!("$ {}", approval.command));
    }
    if !approval.diff.is_empty() {
        parts.push(approval.diff.clone());
    }
    if parts.is_empty() {
        approval.text.clone()
    } else {
        parts.join("\n\n")
    }
}

fn render_diff_or_mono(ui: &mut egui::Ui, text: &str) {
    let looks_diff = text.lines().any(|l| {
        l.starts_with("--- ")
            || l.starts_with("@@")
            || (l.starts_with('+') && !l.starts_with("+++"))
    });
    if !looks_diff {
        ui.add(
            egui::Label::new(egui::RichText::new(text).monospace())
                .selectable(true)
                .wrap(),
        );
        return;
    }
    let mut job = egui::text::LayoutJob::default();
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let base_color = ui.visuals().text_color();
    for (idx, line) in text.lines().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat::simple(font_id.clone(), base_color),
            );
        }
        let color = if line.starts_with("+++ ") || line.starts_with("--- ") {
            ui.visuals().strong_text_color()
        } else if line.starts_with("@@") {
            egui::Color32::from_rgb(96, 165, 250)
        } else if line.starts_with('+') && !line.starts_with("+++") {
            egui::Color32::from_rgb(74, 222, 128)
        } else if line.starts_with('-') && !line.starts_with("---") {
            egui::Color32::from_rgb(248, 113, 113)
        } else {
            base_color
        };
        job.append(line, 0.0, egui::TextFormat::simple(font_id.clone(), color));
    }
    ui.add(egui::Label::new(job).selectable(true).wrap());
}

fn confine_workspace_target(root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('~')
        || raw.chars().any(|c| {
            c.is_control() || jterm_core::review_input::is_terminal_visual_spoofing_character(c)
        })
    {
        return None;
    }
    let (clean, line, col) = crate::codex_conversation::strip_line_col(trimmed);
    let candidate = Path::new(clean);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(root).ok()?
    } else {
        candidate
    };
    let mut normalized = PathBuf::new();
    for comp in relative.components() {
        match comp {
            Component::Normal(part) if part != ".git" => normalized.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    let mut out = normalized.to_string_lossy().into_owned();
    if let Some(line) = line {
        out.push_str(&format!(":{line}"));
        if let Some(col) = col {
            out.push_str(&format!(":{col}"));
        }
    }
    Some(out)
}

// Resolve again on submission. A parked image can disappear or be
// replaced by a symlink while another thread or project is active.
fn workspace_image(root: &Path, raw: &str) -> Result<String, String> {
    let outside = || "图片必须位于当前项目目录内。".to_string();
    // The protocol trims attachment paths. Refuse ambiguous input instead
    // of silently attaching a different file with the trimmed name.
    if raw.trim() != raw {
        return Err("图片路径首尾不能包含空白字符。".into());
    }
    let relative = confine_workspace_target(root, raw).ok_or_else(outside)?;
    let file = root
        .join(relative)
        .canonicalize()
        .map_err(|_| "无法读取图片，请检查路径。")?;
    let path = file.to_str().ok_or_else(outside)?;
    if !file.is_file() || confine_workspace_target(root, path).is_none() {
        return Err(outside());
    }
    let ext = file
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if !matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif"
    ) {
        return Err("仅支持附加 PNG/JPEG/WebP/GIF 图片。".into());
    }
    Ok(path.to_owned())
}

fn is_image_path(path: &str) -> bool {
    let (clean, _, _) = crate::codex_conversation::strip_line_col(path);
    clean
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tiff"
            )
        })
}

fn file_buttons(
    ui: &mut egui::Ui,
    root: &Path,
    paths: &[String],
    text: &str,
    preview: &mut Option<String>,
) {
    let chips = files::targets(root, paths, text);
    if chips.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for (safe, _) in chips {
            let short = safe.rsplit('/').next().unwrap_or(&safe);
            let prefix = if is_image_path(&safe) { "▧" } else { "↗" };
            if ui
                .small_button(format!("{prefix} {short}"))
                .on_hover_text(&safe)
                .clicked()
            {
                *preview = Some(safe);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(root: &str, thread: Option<&str>) -> Snapshot {
        Snapshot {
            root: root.into(),
            thread_id: thread.map(str::to_owned),
            ready: true,
            ..Snapshot::default()
        }
    }

    fn steer_case() -> (Draft, Snapshot) {
        let draft = Draft {
            input: "先保留兼容性\n再跑测试".into(),
            ..Default::default()
        };
        let shown = Snapshot {
            running: true,
            steer_token: Some(17),
            ..snapshot("/work", Some("thread"))
        };
        (draft, shown)
    }

    #[test]
    fn steering_revalidates_owner_token_and_plain_utf8_text_after_render() {
        let (mut draft, shown) = steer_case();
        let mut steering = Steering::Idle;
        for latest in [
            Snapshot {
                root: "/other".into(),
                ..shown.clone()
            },
            Snapshot {
                thread_id: Some("other".into()),
                ..shown.clone()
            },
            Snapshot {
                steer_token: Some(18),
                ..shown.clone()
            },
            Snapshot {
                running: false,
                ..shown.clone()
            },
            Snapshot {
                approvals_pending: 1,
                ..shown.clone()
            },
            Snapshot {
                steer_token: None,
                ..shown.clone()
            },
        ] {
            assert!(steering
                .submit(draft.input.clone(), &draft, &shown, &latest, |_, _| panic!(
                    "stale request"
                ))
                .is_err());
        }
        assert!(steering
            .submit("previous".into(), &draft, &shown, &shown, |_, _| panic!(
                "stale text"
            ))
            .is_err());
        draft.input = " \n ".into();
        assert_eq!(steering.available(&draft, &shown), Some(17));
        assert!(steering.token(&draft, &shown).is_none());
        draft.input = "🌿".repeat(16 * 1024);
        assert_eq!(steering.token(&draft, &shown), Some(17));
        draft.input.push('a');
        assert!(steering.token(&draft, &shown).is_none());
        draft.input.pop();
        draft.image_draft = "photo.png".into();
        assert!(steering.token(&draft, &shown).is_none());
        draft.image_draft.clear();
        draft
            .attached_images
            .push(Attachment::File("photo.png".into()));
        assert!(steering.token(&draft, &shown).is_none());
    }

    #[test]
    fn steering_waits_until_the_initial_user_message_is_confirmed() {
        let (mut draft, mut state) = steer_case();
        let idle = snapshot("/work", Some("thread"));
        draft.submit(&idle, &idle, |_, _| Ok(())).unwrap();
        draft.input = "新的要求".into();
        state.revision += 1;
        draft.observe_send(&state);
        assert!(Steering::Idle.available(&draft, &state).is_none());
        assert!(Steering::Idle.token(&draft, &state).is_none());
        state.revision += 1;
        state.entries.push(Entry {
            kind: "user".into(),
            ..message(1, "原消息")
        });
        draft.observe_send(&state);
        assert_eq!(Steering::Idle.token(&draft, &state), Some(17));
    }

    #[test]
    fn steering_waits_for_the_specific_ack_without_overwriting_later_edits() {
        for mode in ["same", "edit", "undo", "image", "paste", "same-frame"] {
            let (mut draft, shown) = steer_case();
            let mut steering = Steering::Idle;
            let mut next = shown.clone();
            next.revision += 1;
            let original = draft.input.clone();
            steering
                .submit(original.clone(), &draft, &shown, &next, |token, text| {
                    assert_eq!((token, text), (17, original.as_str()));
                    Ok(())
                })
                .unwrap();
            assert!(steering
                .submit(original.clone(), &draft, &shown, &shown, |_, _| panic!(
                    "duplicate"
                ))
                .is_err());
            assert_eq!(draft.input, original);
            next.steer_token = None;
            next.steer_accepted = Some(16);
            match mode {
                "edit" | "undo" => draft.input.push('!'),
                "image" => draft
                    .attached_images
                    .push(Attachment::File("new.png".into())),
                _ => {}
            }
            assert!(!steering.observe(&mut draft, &next, mode == "paste"));
            if mode == "undo" {
                draft.input.pop();
            }
            let before = draft.input.clone();
            next.steer_accepted = Some(17);
            next.steer_token = Some(18);
            assert_eq!(
                steering.observe(&mut draft, &next, mode == "same-frame"),
                mode == "same"
            );
            assert_eq!(draft.input, if mode == "same" { "" } else { &before });
            assert_eq!(draft.attached_images.len(), usize::from(mode == "image"));
            draft.input = "later".into();
            assert!(!steering.observe(&mut draft, &next, false));
            assert_eq!(draft.input, "later");
            assert!(draft.pending.is_none());
        }
    }

    #[test]
    fn unconfirmed_steering_survives_rejection_stop_disconnect_and_late_replies() {
        for mode in [
            "reject",
            "queue",
            "interrupt",
            "stop",
            "finished",
            "disconnect",
        ] {
            let (draft, shown) = steer_case();
            let mut panel = Panel::default();
            panel.sync_snapshot(&shown);
            panel.draft = draft;
            let original = panel.draft.input.clone();
            let result =
                panel
                    .steering
                    .submit(original.clone(), &panel.draft, &shown, &shown, |_, _| {
                        if mode == "queue" {
                            Err("full".into())
                        } else {
                            Ok(())
                        }
                    });
            assert_eq!(result.is_err(), mode == "queue");
            let mut next = shown.clone();
            next.steer_token = None;
            match mode {
                "reject" => next.steer_token = Some(19),
                "interrupt" => panel.steering.interrupt(),
                "stop" => next.status = "Stopped".into(),
                "finished" => next.running = false,
                "disconnect" => {
                    panel.disconnect();
                    panel.sync_snapshot(&shown);
                }
                _ => {}
            }
            assert!(!panel.steering.observe(&mut panel.draft, &next, false));
            next.steer_accepted = Some(17);
            assert!(!panel.steering.observe(&mut panel.draft, &next, false));
            assert_eq!(panel.draft.input, original);
        }
    }

    fn composer_input_frame(
        ctx: &egui::Context,
        editor: egui::Id,
        text: &mut String,
        events: Vec<egui::Event>,
    ) -> egui::Rect {
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                let pressed = ui.input(|i| i.pointer.primary_pressed());
                composer(ui, editor, text, "Enter a question", true, false);
                assert_eq!(ui.input(|i| i.pointer.primary_pressed()), pressed);
            },
        );
        output.textures_delta.clear();
        ctx.read_response(editor).unwrap().rect
    }

    #[test]
    fn composer_honors_a_click_before_same_frame_text_paste_or_ime() {
        use egui::{Event, ImeEvent, Key, Modifiers, PointerButton};
        let arrow = Event::Key {
            key: Key::ArrowLeft,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::SHIFT,
        };
        for (focused, x, release_later) in [
            (true, 1.0, false),
            (true, 100.0, true),
            (false, 1.0, true),
            (false, 100.0, false),
        ] {
            for (initial, next, expected) in [
                (
                    vec![Event::Text("a".into())],
                    Event::Text("bc".into()),
                    "abc",
                ),
                (
                    vec![Event::Paste("ab".into()), arrow.clone()],
                    Event::Text("c".into()),
                    "ac",
                ),
                (
                    vec![Event::Ime(ImeEvent::Preedit {
                        text: "ni".into(),
                        active_range_chars: None,
                    })],
                    Event::Ime(ImeEvent::Commit("你".into())),
                    "你",
                ),
            ] {
                let ctx = egui::Context::default();
                let editor = egui::Id::new("composer");
                let mut text = String::new();
                let mut frame = |events| composer_input_frame(&ctx, editor, &mut text, events);
                frame(vec![]);
                if focused {
                    ctx.memory_mut(|m| m.request_focus(editor));
                }
                let pos = frame(vec![]).left_top() + egui::vec2(x, 10.0);
                let button = |pressed| Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                };
                let mut events = vec![Event::PointerMoved(pos), button(true)];
                if !release_later {
                    events.push(button(false));
                }
                events.extend(initial);
                frame(events);
                if release_later {
                    frame(vec![button(false), next]);
                } else {
                    frame(vec![next]);
                }
                assert_eq!(text, expected, "focused={focused}, x={x}");
            }
        }
    }

    #[test]
    fn composer_still_applies_a_click_after_typing_or_in_an_existing_draft() {
        use egui::{Event, Modifiers, PointerButton};
        for initial in ["", "bc"] {
            let ctx = egui::Context::default();
            let editor = egui::Id::new("composer");
            let mut text = initial.to_owned();
            let mut frame = |events| composer_input_frame(&ctx, editor, &mut text, events);
            frame(vec![]);
            ctx.memory_mut(|m| m.request_focus(editor));
            let pos = frame(vec![]).left_top() + egui::vec2(1.0, 10.0);
            let mut events = vec![Event::PointerMoved(pos)];
            if initial.is_empty() {
                events.push(Event::Text("bc".into()));
            }
            for pressed in [true, false] {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            frame(events);
            frame(vec![Event::Text("a".into())]);
            assert_eq!(text, "abc");
        }
    }

    #[test]
    fn composer_keeps_the_cursor_and_immediate_text_during_steering() {
        for status in ["Ready", "Delayed", "Stopped", "Failed", "Rejected"] {
            let (mut draft, mut state) = steer_case();
            draft.input = "左右".into();
            let ctx = egui::Context::default();
            let editor = egui::Id::new("composer");
            let mut saved = egui::text_edit::TextEditState::default();
            saved
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(1),
                )));
            saved.store(&ctx, editor);
            let mut steering = Steering::Idle;
            let mut frame = |state: &Snapshot, events, clicked| {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let editing = composer(ui, editor, &mut draft.input, "", true, clicked);
                        if clicked {
                            steering
                                .submit(draft.input.clone(), &draft, state, state, |_, _| Ok(()))
                                .unwrap();
                        }
                        steering.observe(&mut draft, state, editing);
                    },
                );
                output.textures_delta.clear();
            };
            frame(&state, vec![], true);
            assert!(ctx.memory(|m| m.has_focus(editor)));
            state.status = status.into();
            state.steer_token = None;
            state.running = status == "Delayed";
            state.steer_accepted = (!state.running && status != "Rejected").then_some(17);
            frame(&state, vec![egui::Event::Text("新".into())], false);
            state.steer_accepted = Some(17);
            state.status = "Ready".into();
            state.running = false;
            frame(&state, vec![], false);
            assert_eq!(draft.input, "左新右", "{status}");
        }
    }

    #[test]
    fn held_ctrl_enter_after_refocus_needs_a_release_before_another_send() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let editor = egui::Id::new("editor");
        let mut draft = String::new();
        let mut frame = |events| {
            let mut command = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.memory_mut(|m| m.request_focus(editor));
                    command = panel_command(ui.ctx(), editor, ui.id(), false);
                    composer(ui, editor, &mut draft, "", true, false);
                },
            );
            output.textures_delta.clear();
            command
        };
        let enter = |pressed, repeat, modifiers| Event::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed,
            repeat,
            modifiers,
        };
        let press = enter(true, false, Modifiers::CTRL);
        let release = enter(false, false, Modifiers::CTRL);
        frame(vec![]);
        assert_eq!(frame(vec![press.clone()]), Some(Key::Enter));
        frame(vec![Event::WindowFocused(false)]);
        assert_eq!(
            frame(vec![
                Event::WindowFocused(true),
                enter(true, true, Modifiers::CTRL)
            ]),
            None
        );
        frame(vec![release.clone()]);
        assert_eq!(frame(vec![press, release.clone()]), Some(Key::Enter));
        for modifiers in [Modifiers::CTRL | Modifiers::SHIFT, Modifiers::SHIFT] {
            assert_eq!(
                frame(vec![enter(true, false, modifiers), release.clone()]),
                None
            );
        }
        assert_eq!(draft, "\n");
    }

    #[test]
    fn project_field_accepts_typing_after_open_without_launching_codex() {
        let mut panel = Panel::default();
        panel.open(Some("/work".into()));
        let ctx = egui::Context::default();
        for events in [vec![], vec![egui::Event::Text("/新项目".into())]] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    panel.show(ui);
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(panel.root, "/work/新项目");
        assert!(panel.client.is_none());
    }

    #[test]
    fn pressing_a_history_row_cannot_switch_to_a_reordered_namesake() {
        let ctx = egui::Context::default();
        let frame = |ids: [&str; 2], events| {
            let mut selected = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    for id in ids {
                        let key = ("/work".into(), Some(id.into()));
                        if history_row(ui, &key, false, "同名对话").clicked() {
                            selected = Some(id.to_owned());
                        }
                    }
                },
            );
            output.textures_delta.clear();
            (selected, painted_position(&output, "同名对话"))
        };
        let (_, pos) = frame(["one", "two"], vec![]);
        assert!(frame(["one", "two"], pointer(pos, true)).0.is_none());
        assert!(frame(["two", "one"], pointer(pos, false)).0.is_none());
        assert!(frame(["two", "one"], pointer(pos, true)).0.is_none());
        assert_eq!(
            frame(["two", "one"], pointer(pos, false)).0.as_deref(),
            Some("two")
        );
    }

    #[test]
    fn failed_first_page_can_retry_outside_filtered_history_without_retargeting() {
        let mut state = snapshot("/work", Some("one"));
        let row = Thread {
            id: "one".into(),
            title: "搜索结果".into(),
        };
        for query in ["@review 搜索", "@draft 搜索"] {
            let filter = HistoryFilter::parse(query);
            assert!(filter.label(&row, true, true).is_some());
            assert!(filter.label(&row, false, false).is_none());
        }
        state.threads.push(row);
        assert!(retryable_history(&state).is_none());
        state.error = Some("first page failed".into());
        let ctx = egui::Context::default();
        let frame = |state: &Snapshot, events| {
            let mut retry = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    // Allow the second click to be distinct from the stale press.
                    predicted_dt: 0.3,
                    events,
                    ..Default::default()
                },
                |ui| {
                    retry = retry_history_button(ui, state, true, false).map(str::to_owned);
                },
            );
            output.textures_delta.clear();
            (retry, painted_position(&output, "重试加载当前对话"))
        };
        let (_, pos) = frame(&state, vec![]);
        assert!(frame(&state, pointer(pos, true)).0.is_none());
        state.revision += 1;
        assert!(frame(&state, pointer(pos, false)).0.is_none());
        assert!(frame(&state, pointer(pos, true)).0.is_none());
        assert_eq!(frame(&state, pointer(pos, false)).0.as_deref(), Some("one"));
        state.ready = false;
        assert!(retryable_history(&state).is_none());
        state.ready = true;
        state.entries.push(message(1, "existing history"));
        assert!(retryable_history(&state).is_none());
        state.entries.clear();
        state.threads.clear();
        assert!(retryable_history(&state).is_none());
    }

    #[test]
    fn steer_button_requires_a_fresh_pointer_click_on_the_same_turn() {
        let (draft, mut shown) = steer_case();
        let ctx = egui::Context::default();
        let frame = |events, state: &Snapshot| {
            let mut result = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    result = Steering::Idle.button(ui, ui.id(), &draft, state, true);
                },
            );
            output.textures_delta.clear();
            let center = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) if t.galley.text() == "补充本轮" => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            (result, center)
        };
        let (_, pos) = frame(vec![], &shown);
        let pointer = |pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        assert!(frame(pointer(true), &shown).0.is_none());
        assert_eq!(
            frame(pointer(false), &shown).0.as_deref(),
            Some(draft.input.as_str())
        );
        let key = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        assert!(frame(vec![key], &shown).0.is_none());
        assert!(frame(pointer(true), &shown).0.is_none());
        shown.steer_token = Some(18);
        assert!(frame(pointer(false), &shown).0.is_none());
    }

    #[test]
    fn unconfirmed_notice_copies_only_the_displayed_original_on_explicit_request() {
        let raw = "  只读检查 \n中文与 [Image]  ";
        let entry = Entry {
            kind: "status".into(),
            item_type: "unconfirmedInput".into(),
            details: "请先核对会话再决定是否重发。复制原文不包含附件。".into(),
            paths: vec!["private.png".into()],
            ..message(71, raw)
        };
        assert!(!is_question(&entry));
        assert!(draft_action(&entry).is_none());
        let ctx = egui::Context::default();
        let frame = |entry: &Entry, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    assert!(!entry_heading(ui, entry, false, false, false));
                },
            );
            output.textures_delta.clear();
            let labels: HashMap<_, _> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5))
                    }
                    _ => None,
                })
                .collect();
            let copied = output
                .platform_output
                .commands
                .into_iter()
                .filter_map(|cmd| match cmd {
                    egui::OutputCommand::CopyText(value) => Some(value),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (labels, copied)
        };
        let (labels, copied) = frame(&entry, vec![]);
        assert!(copied.is_empty());
        assert!(labels.contains_key("发送未确认"));
        assert!(labels.contains_key(&entry.details));
        let pos = labels["复制原文"];
        let pointer = |pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        assert!(frame(&entry, pointer(true)).1.is_empty());
        assert_eq!(frame(&entry, pointer(false)).1, [raw]);
        let empty = Entry {
            text: String::new(),
            ..entry.clone()
        };
        frame(&empty, vec![]);
        frame(&empty, pointer(true));
        assert!(frame(&empty, pointer(false)).1.is_empty());
        frame(&entry, vec![]);
        frame(&entry, pointer(true));
        let replaced = Entry {
            text: "替换后的文字".into(),
            ..entry.clone()
        };
        assert!(frame(&replaced, pointer(false)).1.is_empty());
        let other = Entry {
            item_type: "other".into(),
            ..entry
        };
        let (labels, copied) = frame(&other, vec![]);
        assert!(copied.is_empty() && labels.contains_key("状态"));
        assert!(!labels.contains_key("复制原文"));
    }

    fn message(id: u64, text: &str) -> Entry {
        Entry {
            id,
            kind: "assistant".into(),
            item_type: "agentMessage".into(),
            text: text.into(),
            details: String::new(),
            status: String::new(),
            paths: vec![],
        }
    }

    fn prompt(id: u64, text: &str) -> Entry {
        Entry {
            kind: "user".into(),
            item_type: "userMessage".into(),
            ..message(id, text)
        }
    }

    #[test]
    fn question_directory_jumps_by_identity_on_a_narrow_screen() {
        assert_eq!(
            question_preview("  第一句\r\n\t  第二句  "),
            "第一句 第二句"
        );
        assert_eq!(
            question_preview(&"问".repeat(80)),
            format!("{}…", "问".repeat(64))
        );
        assert_eq!(question_preview("  "), "（无文字提问）");
        assert_eq!(
            question_preview("hi\u{202e}\0\u{200b}!"),
            "hi\u{fffd}\u{fffd}\u{fffd}!"
        );
        let entries = [
            prompt(14, "earlier"),
            message(15, "reply"),
            prompt(3, &"问".repeat(100)),
            prompt(6, "latest"),
            prompt(0, "unconfirmed"),
        ];
        let ctx = egui::Context::default();
        let id = egui::Id::new("questions");
        let mut reading = ConversationReading::default();
        let mut frame = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(290.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    reading.question_menu(ui, &entries, id);
                },
            )
            .textures_delta
            .clear();
        };
        egui::Popup::open_id(&ctx, id);
        frame(vec![]);
        frame(vec![]);
        let menu = ctx.read_response(id).unwrap().rect;
        assert!(menu.width() <= 290.0);
        let pos = menu.center();
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert_eq!(reading.selected, Some(3));
        assert!(reading.reveal && reading.paused());
        assert!(!egui::Popup::is_id_open(&ctx, id));
    }

    #[test]
    fn consecutive_quotes_and_paths_only_fill_missing_blank_lines() {
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![message(1, "答"), message(2, "~~~rust\nfn f() {}\n~~~")];
        let mut draft = Draft::default();
        draft.append_entry(1, None, &state, &state).unwrap();
        draft.append_entry(2, Some(0), &state, &state).unwrap();
        draft.append_text("src/demo.rs").unwrap();
        assert_eq!(
            draft.input,
            "> 答\n\n```rust\nfn f() {}\n```\n\nsrc/demo.rs"
        );
        for (tail, missing) in [
            ("", "\n\n"),
            ("\n", "\n"),
            ("\r\n", "\n"),
            ("\n\n", ""),
            ("\r\n\r\n", ""),
            ("\n\n\n", ""),
            ("\n  ", "\n\n"),
        ] {
            let limit = 128 * 1024;
            let suffix = format!("{tail}{missing}问");
            let original = format!("{}{tail}", "x".repeat(limit - suffix.len()));
            draft.input = original.clone();
            assert!(draft.append_text("问!").is_err());
            assert_eq!(draft.input, original);
            draft.append_text("问").unwrap();
            assert!(draft.input.ends_with(&suffix));
            assert_eq!(draft.input.len(), limit);
        }
    }

    #[test]
    fn code_quote_targets_one_displayed_block_and_protects_the_draft() {
        let mut shown = snapshot("/project", Some("one"));
        shown.running = true;
        let reply = "Intro\n~~~rust\nother\n~~~\n~~~c++\n\x60\x60\x60\x60\n正文\n\n~~~";
        shown.entries = vec![
            message(3, reply),
            prompt(5, reply),
            message(0, reply),
            message(6, "~~~rs\n \n~~~"),
        ];
        let mut live = shown.clone();
        live.entries[0].text.push_str("\nmore stream");
        let mut draft = Draft {
            input: "  existing  ".into(),
            attached_images: vec!["/project/pic.png".into()],
            ..Default::default()
        };
        draft.append_entry(3, Some(2), &shown, &live).unwrap();
        assert_eq!(
            draft.input,
            "  existing  \n\n`````c++\n````\n正文\n\n`````\n\n"
        );
        assert_eq!(
            draft.attached_images,
            [Attachment::from("/project/pic.png")]
        );
        let saved = draft.input.clone();
        for (id, index) in [(0, 2), (3, 0), (3, 3), (5, 2), (6, 0)] {
            assert!(draft.append_entry(id, Some(index), &shown, &live).is_err());
        }
        live.entries[0].text = "~~~rust\nnew\n~~~".into();
        assert!(draft.append_entry(3, Some(2), &shown, &live).is_err());
        assert_eq!(draft.input, saved);
        draft.input = "问".repeat(43_690);
        assert!(draft.append_entry(3, Some(2), &shown, &shown).is_err());
        assert_eq!(draft.input, "问".repeat(43_690));
        let unsafe_tag = message(7, "~~~x\u{202e}foo\nline\n~~~");
        assert_eq!(quote_code(&unsafe_tag, 0).unwrap(), "```\nline\n```\n\n");
    }

    fn painted_position(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing label {label}"))
    }

    fn pointer(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn pointer_cannot_quote_a_replaced_block() {
        let ctx = egui::Context::default();
        let frame = |sample: &str, events| {
            let mut action = None;
            let mut response = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let entry = message(3, &format!("~~~rust\n{sample}\n~~~"));
                    action = render_markdown(ui, &entry, true);
                },
            );
            response.textures_delta.clear();
            (action, response)
        };
        let pos = painted_position(&frame("old", vec![]).1, "引用代码");
        assert_eq!(frame("old", pointer(pos, true)).0, None);
        assert_eq!(frame("new", pointer(pos, false)).0, None);
        assert_eq!(frame("new", pointer(pos, true)).0, None);
        assert_eq!(frame("new", pointer(pos, false)).0, Some(0));
    }

    #[test]
    fn progress_preview_is_one_line_and_popup_does_not_move_the_transcript() {
        let mut state = snapshot("/project", None);
        state.active_plan = Some("✓ done\n▸ current\n○ more".into());
        state.reasoning_summary = Some("reason\u{202e}\n".repeat(300));
        assert_eq!(
            progress_label(state.active_plan.as_deref(), None),
            "计划 1/3 · current"
        );
        let label = progress_label(
            state.active_plan.as_deref(),
            state.reasoning_summary.as_deref(),
        );
        assert!(label.starts_with("计划 1/3 · 思考摘要 · "));
        assert!(!label.contains(['\n', '\u{202e}']));
        assert!(label.chars().count() < 90);
        let ctx = egui::Context::default();
        let editor = egui::Id::new("editor");
        let frame = || {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(382.0, 458.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    progress(ui, &state, editor);
                    ui.label("transcript");
                },
            );
            output.textures_delta.clear();
            output
        };
        let y = painted_position(&frame(), "transcript").y;
        assert!(y < 62.0);
        egui::Popup::open_id(&ctx, editor.with("progress"));
        frame();
        let full = frame();
        assert_eq!(painted_position(&full, "transcript").y, y);
        painted_position(&full, "当前计划");
    }

    #[test]
    fn focused_buttons_require_a_fresh_unmodified_key() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let frame = |key, modifiers, hold: bool, ime_busy| {
            let mut fired = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: [true, false]
                        .into_iter()
                        .take(if hold { 1 } else { 2 })
                        .map(|pressed| Event::Key {
                            key,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers,
                        })
                        .collect(),
                    ..Default::default()
                },
                |ui| {
                    let button = ui.button("发送");
                    button.request_focus();
                    fired = explicit_click(&button, ime_busy);
                },
            );
            output.textures_delta.clear();
            fired
        };
        assert!(!frame(Key::Enter, Modifiers::NONE, false, false));
        assert!(!frame(Key::Enter, Modifiers::CTRL, false, false));
        assert!(!frame(Key::Enter, Modifiers::NONE, false, true));
        // egui computes repeats from physical key state. Hold Space across
        // the frame boundary as the IME releases keyboard ownership.
        assert!(!frame(Key::Space, Modifiers::NONE, true, true));
        assert!(!frame(Key::Space, Modifiers::NONE, false, false));
        assert!(frame(Key::Space, Modifiers::NONE, false, false));
        assert!(frame(Key::Enter, Modifiers::NONE, false, false));
    }

    #[test]
    fn review_uses_full_evidence_and_resets_buttons_and_summary_for_next_token() {
        let ctx = egui::Context::default();
        let evidence = format!("{}tail beyond preview", "full command ".repeat(480));
        let frame = |token, events| {
            let mut decision = None;
            let approval = Approval {
                token,
                kind: "command".into(),
                text: evidence.clone(),
                summary: "preview".into(),
                command: "limited".into(),
                cwd: "/project".into(),
                diff: String::new(),
                paths: vec![],
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(382.0, 190.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                        decision = approval_card(ui, &approval, 2, false);
                    });
                },
            );
            output.textures_delta.clear();
            assert_eq!(decision, None);
            output
        };
        let first = frame(17, vec![]);
        painted_position(&first, &evidence);
        let switch = painted_position(&first, "查看摘要");
        frame(17, pointer(switch, true));
        let summary = frame(17, pointer(switch, false));
        painted_position(&summary, "preview\n\n目录：/project\n\n$ limited");
        let yes = painted_position(&summary, "仅允许这一次");
        frame(17, pointer(yes, true));
        let next = frame(19, pointer(yes, false));
        painted_position(&next, &evidence);
        painted_position(&next, "查看摘要");
    }

    #[test]
    fn history_actions_append_only_visible_text_and_focus_the_end() {
        let mut shown = snapshot("/project", Some("one"));
        shown.entries = vec![
            Entry {
                paths: vec!["/project/old.png".into()],
                ..prompt(3, "  第一行\n第\u{200b}二行 ")
            },
            message(4, "回复\r\n\r代码\n"),
        ];
        let mut latest = shown.clone();
        latest.revision += 1;
        latest.running = true;
        latest.entries.push(message(5, "streaming"));
        let mut draft = Draft {
            image_draft: "next.png".into(),
            attached_images: vec!["/project/current.png".into()],
            ..Default::default()
        };
        draft.append_entry(3, None, &shown, &latest).unwrap();
        assert_eq!(draft.input, "  第一行\n第\u{200b}二行 ");
        draft.append_entry(4, None, &shown, &latest).unwrap();
        assert_eq!(
            draft.input,
            "  第一行\n第\u{200b}二行 \n\n> 回复\n> \n> 代码\n> \n\n"
        );
        assert_eq!(draft.image_draft, "next.png");
        assert_eq!(
            draft.attached_images,
            [Attachment::from("/project/current.png")]
        );
        assert!(draft.pending.is_none());

        let ctx = egui::Context::default();
        let editor = egui::Id::new("history-append");
        let mut input = egui::RawInput::default();
        let expected = format!("{}追问", draft.input);
        for first in [true, false] {
            if !first {
                input.events.push(egui::Event::Text("追问".into()));
            }
            ctx.run_ui(input.take(), |ui| {
                ui.add(egui::TextEdit::multiline(&mut draft.input).id(editor));
                if first {
                    focus_composer(ui.ctx(), editor, &draft.input);
                }
            })
            .textures_delta
            .clear();
        }
        assert_eq!(draft.input, expected);
    }

    #[test]
    fn history_actions_refuse_non_messages_stale_clicks_and_oversize_utf8() {
        let mut shown = snapshot("/project", Some("one"));
        shown.entries = vec![
            prompt(0, "pending"),
            message(1, " \n "),
            Entry {
                kind: "activity".into(),
                ..message(2, "tool")
            },
            message(3, "好"),
        ];
        let mut draft = Draft {
            input: "原草稿".into(),
            ..Default::default()
        };
        for id in [0, 1, 2, 99] {
            assert!(draft.append_entry(id, None, &shown, &shown).is_err());
        }
        for latest in [
            Snapshot {
                root: "/other".into(),
                ..shown.clone()
            },
            Snapshot {
                thread_id: Some("two".into()),
                ..shown.clone()
            },
            Snapshot {
                entries: vec![message(3, "好吗")],
                ..shown.clone()
            },
            Snapshot {
                entries: vec![],
                ..shown.clone()
            },
        ] {
            assert!(draft.append_entry(3, None, &shown, &latest).is_err());
        }
        assert_eq!(draft.input, "原草稿");
        let limit = 128 * 1024;
        let extra = "\n\n> 好\n\n".len();
        draft.input = "a".repeat(limit - extra + 1);
        let before = draft.input.clone();
        assert!(draft
            .append_entry(3, None, &shown, &shown)
            .unwrap_err()
            .contains("128 KiB"));
        assert_eq!(draft.input, before);
        draft.input.pop();
        draft.append_entry(3, None, &shown, &shown).unwrap();
        assert_eq!(draft.input.len(), limit);
    }

    #[test]
    fn turn_search_rechecks_the_question_after_history_changes() {
        let mut state = snapshot("/project", Some("thread"));
        state.entries = vec![
            message(70, "src/a.rs"),
            prompt(19, "first"),
            message(20, "src/a.rs"),
            prompt(2, "second"),
            message(5, "src/a.rs"),
            prompt(0, "src/a.rs"),
        ];
        let mut search = ConversationSearch {
            query: "#2 SRC/A.RS".into(),
            ..Default::default()
        };
        search.refresh(&state);
        assert_eq!(search.hits.len(), 1);
        assert_eq!(search.hits[0].id, 5);
        assert_eq!(search.hits[0].found, "src/a.rs");
        let mut next = state.clone();
        next.revision += 1;
        next.entries.insert(0, prompt(90, "older"));
        assert_eq!(search.locate(&state, &next), None);
        search.refresh(&next);
        assert_eq!(search.hits[0].id, 20);
        search.query = "#last".into();
        search.refresh(&next);
        assert_eq!(search.hits.len(), 2);
        search.scope = SearchScope::Replies;
        search.refresh(&next);
        assert_eq!(search.locate(&next, &next), Some(5));
    }

    #[test]
    fn scopes_reindex_without_a_revision_and_keep_the_same_message_when_possible() {
        use SearchScope::*;
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![
            prompt(7, "tag"),
            message(8, "tag"),
            Entry {
                kind: "activity".into(),
                details: "Tag TAG".into(),
                item_type: "fileChange".into(),
                ..message(2, "tool")
            },
            prompt(3, "tag"),
            Entry {
                item_type: "plan".into(),
                ..message(4, "tag")
            },
            Entry {
                kind: "activity".into(),
                paths: vec!["tag.txt".into()],
                ..message(5, "tool")
            },
            prompt(0, "tag"),
        ];
        let mut search = ConversationSearch {
            query: "tag".into(),
            ..Default::default()
        };
        search.refresh(&state);
        assert_eq!(search.hits.len(), 7);
        search.current = 4;
        for (scope, ids, current) in [
            (Replies, &[8, 4][..], 1),
            (All, &[7, 8, 2, 3, 4, 5, 0], 4),
            (Activities, &[2, 5], 0),
            (Changes, &[2], 0),
            (Questions, &[7, 3], 0),
        ] {
            search.scope = scope;
            search.refresh(&state);
            assert_eq!(search.hits.iter().map(|h| h.id).collect::<Vec<_>>(), ids);
            assert_eq!(search.current, current);
        }
        search.query.clear();
        search.refresh(&state);
        assert_eq!(search.scope, All);
        assert!(search.hits.is_empty());
    }

    #[test]
    fn locate_refuses_unconfirmed_and_stale_results_but_accepts_a_prepended_page() {
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![prompt(0, "tag"), message(9, "tag")];
        let mut search = ConversationSearch {
            query: "tag".into(),
            ..Default::default()
        };
        search.refresh(&state);
        assert_eq!(search.locate(&state, &state), None);
        search.step(false);
        let mut next = state.clone();
        next.revision += 1;
        next.entries[1] = message(10, "tag");
        assert_eq!(search.locate(&state, &next), None);
        next.entries[1] = message(9, "gone");
        assert_eq!(search.locate(&state, &next), None);
        next.entries[1] = message(9, "tag grew");
        next.thread_id = Some("two".into());
        assert_eq!(search.locate(&state, &next), None);
        assert_eq!(search.query, "tag");
        next.thread_id = state.thread_id.clone();
        next.entries.insert(0, prompt(15, "older tag"));
        assert_eq!(search.locate(&state, &next), Some(9));
        assert!(search.query.is_empty());
    }

    #[test]
    fn alt_enter_locates_in_context_and_only_expands_the_target_activity() {
        let tool = |id| Entry {
            kind: "activity".into(),
            details: "tag".into(),
            ..message(id, "tool")
        };
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![
            prompt(8, "tag"),
            tool(9),
            message(10, "tag"),
            tool(11),
            prompt(12, "tag"),
        ];
        let state = Arc::new(state);
        let ctx = egui::Context::default();
        let find = egui::Id::new("locate-test");
        let mut panel = Panel::default();
        panel.draft.input = "unchanged".into();
        let frame = |panel: &mut Panel, alt_enter, ime_busy| {
            let mut input = egui::RawInput::default();
            if alt_enter {
                for pressed in [true, false] {
                    input.events.push(egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::ALT,
                    });
                }
            }
            let mut open = Vec::new();
            ctx.run_ui(input, |ui| {
                open.clear();
                ui.memory_mut(|m| m.request_focus(find));
                panel
                    .reading
                    .observe(&state, !panel.search.query.is_empty());
                let locate = panel
                    .search
                    .controls(ui, &state, find, ime_busy, &mut panel.reading);
                let located = if locate {
                    panel.search.locate(&state, &state)
                } else {
                    None
                };
                if located.is_some() {
                    panel.reading.jump(located);
                }
                panel.reading.show(
                    ui,
                    0,
                    &state.entries,
                    &mut panel.search,
                    |ui, entry, selected, filtering| {
                        if entry.kind == "activity" {
                            let header = activity_header(
                                ui,
                                entry,
                                filtering,
                                selected,
                                located == Some(entry.id),
                            );
                            if header
                                .show(ui, |ui| ui.label(&entry.details))
                                .body_response
                                .is_some()
                            {
                                open.push(entry.id);
                            }
                        } else {
                            ui.label(&entry.text);
                        }
                    },
                );
            })
            .textures_delta
            .clear();
            open
        };
        assert!(frame(&mut panel, false, false).is_empty());
        panel.search.query = "tag".into();
        panel.search.scope = SearchScope::Activities;
        assert_eq!(frame(&mut panel, false, false), [9, 11]);
        panel.search.step(false);
        assert_eq!(frame(&mut panel, true, true), [9, 11]);
        assert_eq!(frame(&mut panel, true, false), [11]);
        assert_eq!(frame(&mut panel, false, false), [11]);
        assert_eq!(panel.reading.selected, Some(11));
        assert!(panel.reading.paused());
        assert_eq!(panel.reading.neighbors(), (Some(8), Some(12)));
        assert_eq!(panel.search.scope, SearchScope::All);
        assert!(panel.search.query.is_empty());
        // A subsequent jump leaves the explicitly expanded tool open.
        panel.search.query = "tag".into();
        panel.search.scope = SearchScope::Questions;
        frame(&mut panel, false, false);
        assert_eq!(frame(&mut panel, true, false), [11]);
        assert_eq!(panel.reading.selected, Some(8));
        assert_eq!(panel.reading.neighbors(), (None, Some(12)));
        assert_eq!(panel.draft.input, "unchanged");
    }

    #[test]
    fn content_search_counts_messages_not_occurrences_or_approvals() {
        let mut state = snapshot("/project", Some("one"));
        let mut tool = message(9, "操作");
        tool.kind = "activity".into();
        tool.details = "运行 中文.Ä 并检查结果".into();
        tool.paths.push("中文.ä.txt".into());
        state.entries = vec![
            message(4, "中文.ä 中文.Ä"),
            message(5, "中文xä"),
            tool,
            Entry {
                paths: vec!["src/中文.Ä.txt".into()],
                ..message(12, "路径")
            },
        ];
        state.status = "中文.Ä".into();
        state.approval = Some(Approval {
            token: 5,
            kind: "command".into(),
            text: "中文.Ä".into(),
            summary: String::new(),
            cwd: state.root.clone(),
            command: String::new(),
            diff: String::new(),
            paths: vec![],
        });
        let mut search = ConversationSearch {
            query: " 中文.ä ".into(),
            ..Default::default()
        };
        search.refresh(&state);
        assert_eq!(
            search.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [4, 9, 12]
        );
        assert_eq!(search.hits[1].found, "中文.Ä");
        assert_eq!(search.hits[2].before, "src/");
        assert!(!idle(&state));
        search.step(true);
        assert_eq!(search.current, 2);
        search.step(false);
        assert_eq!(search.current, 0);
        search.query = "missing".into();
        search.refresh(&state);
        search.step(true);
        assert!(search.hits.is_empty());
        search.query.clear();
        search.refresh(&state);
        assert!(search.pattern.is_none());
        assert_eq!(state.entries.len(), 4);
        assert_eq!(state.approval.unwrap().token, 5);
    }

    #[test]
    fn compose_and_approval_scrollers_reserve_room_above_the_bottom_toolbar() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(620.0, 520.0),
                )),
                ..Default::default()
            },
            |ui| {
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label("发送");
                    for height in [64.0, 130.0] {
                        let bottom = ui.available_rect_before_wrap().bottom();
                        bottom_scroll(ui, height as u32, height, |ui| {
                            let viewport = ui.max_rect();
                            assert!((viewport.top() - (bottom - height)).abs() < 2.0);
                            ui.label("Long text\n".repeat(60));
                        });
                        assert!(ui.available_rect_before_wrap().bottom() <= bottom - height + 1.0);
                    }
                    assert!(ui.available_height() > 200.0);
                });
            },
        );
        output.textures_delta.clear();
    }

    #[test]
    fn code_snippet_stays_on_the_matching_line() {
        let entry = message(1, "```rust\r\nfn cache_key() {}\r\n```");
        let pattern = regex::Regex::new("cache_key").unwrap();
        let hit = SearchHit::find(0, &entry, &pattern).unwrap();
        assert_eq!(hit.before, "fn ");
        assert_eq!(hit.after, "() {}");
    }

    #[test]
    fn content_search_follows_the_same_message_during_streaming_and_pagination() {
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![message(1, "tag a"), message(2, "tag b")];
        let mut search = ConversationSearch {
            query: "TAG".into(),
            ..Default::default()
        };
        search.refresh(&state);
        search.step(false);
        state.entries.insert(0, message(3, "older tag"));
        state.revision += 1;
        search.refresh(&state);
        assert_eq!(search.current, 2);
        assert_eq!(search.hits[search.current].id, 2);
        search.reveal = false;
        state.running = true;
        state.entries.push(message(4, "tag c"));
        state.revision += 1;
        search.refresh(&state);
        assert!(!search.reveal, "no forced scroll on a new matching message");
        assert_eq!(search.hits[search.current].id, 2);
        state.entries[2].text = "replaced".into();
        state.revision += 1;
        search.refresh(&state);
        assert_eq!(search.hits[search.current].id, 4);
        assert!(search.reveal);
    }

    #[test]
    fn long_history_reuses_only_unchanged_offscreen_message_heights() {
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        let mut history = snapshot("/project", Some("one"));
        history.entries = (1..=120)
            .map(|id| {
                if id % 2 == 1 {
                    prompt(id, "question")
                } else {
                    message(id, "reply\n~~~rust\nfn example() {}\n~~~")
                }
            })
            .collect();
        let mut state = Arc::new(history);
        let frame = |panel: &mut Panel, state: &Arc<Snapshot>, width| {
            let mut drawn = Vec::new();
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 165.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    drawn.clear();
                    panel.search.refresh(state);
                    panel.reading.observe(state, !panel.search.query.is_empty());
                    panel.reading.show(
                        ui,
                        0,
                        &state.entries,
                        &mut panel.search,
                        |ui, entry, _, _| {
                            drawn.push(entry.id);
                            if entry.kind == "assistant" {
                                render_markdown(ui, entry, true);
                            } else {
                                ui.label(&entry.text);
                            }
                            ui.add_space(10.0);
                        },
                    );
                },
            )
            .textures_delta
            .clear();
            drawn
        };
        frame(&mut panel, &state, 382.);
        let tail = panel.reading.offset;
        let drawn = frame(&mut panel, &state, 382.);
        assert!(drawn.len() < 10 && drawn.contains(&120));
        assert_eq!(panel.reading.offset, tail);
        assert_eq!(panel.reading.questions.len(), 60);
        // A same-size edit, an eviction and a stream delta must not force
        // re-parsing the rest of the history or leave stale measurements.
        let next = Arc::make_mut(&mut state);
        next.revision += 1;
        next.entries[1].text.replace_range(..5, "a\nb\nc");
        next.entries[119].text.push_str("\nmore stream");
        next.entries.remove(0);
        let changed = frame(&mut panel, &state, 382.);
        assert!(changed.len() < 10 && changed.contains(&2) && changed.contains(&120));
        assert!(!panel.reading.heights.contains_key(&1));
        assert!(!panel.reading.paused());
        panel.reading.jump(Some(51));
        frame(&mut panel, &state, 382.);
        let middle = frame(&mut panel, &state, 382.);
        assert!(middle.contains(&51) && middle.contains(&52));
        let anchor = panel.reading.offset;
        panel.search.query = "reply".into();
        let matches = frame(&mut panel, &state, 382.);
        assert_eq!(panel.search.hits.len(), 59);
        assert!(matches.len() < 10 && matches.contains(&4));
        panel.search.query.clear();
        frame(&mut panel, &state, 382.);
        assert_eq!(panel.reading.offset, anchor);
        assert_eq!(frame(&mut panel, &state, 620.).len(), 119);
    }

    #[test]
    fn reading_history_tracks_questions_and_restores_the_live_tail() {
        let mut panel = Panel::default();
        let mut state = Arc::new(snapshot("/project", Some("one")));
        let question = |id| Entry {
            kind: "user".into(),
            ..message(id, "question")
        };
        Arc::make_mut(&mut state).entries = vec![
            question(11),
            message(12, "first"),
            question(2),
            message(3, "second"),
            question(4),
            message(5, "third"),
        ];
        let ctx = egui::Context::default();
        let frame = |panel: &mut Panel, state: &Arc<Snapshot>, wheel: f32| {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(500.0, 170.0),
                )),
                ..Default::default()
            };
            if wheel != 0.0 {
                input
                    .events
                    .push(egui::Event::PointerMoved(egui::pos2(30.0, 30.0)));
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, wheel),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            ctx.run_ui(input, |ui| {
                panel.search.refresh(state);
                panel.reading.observe(state, !panel.search.query.is_empty());
                panel
                    .reading
                    .show(ui, 0, &state.entries, &mut panel.search, |ui, _, _, _| {
                        ui.allocate_space(egui::vec2(90.0, 64.0));
                    });
            })
            .textures_delta
            .clear();
        };
        frame(&mut panel, &state, 0.0);
        let latest = panel.reading.offset;
        assert!(latest > 0.0 && !panel.reading.paused());
        assert_eq!(panel.reading.neighbors(), (Some(4), None));
        // Even the last question can be selected when it already fits onscreen.
        panel.reading.jump(Some(4));
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.neighbors(), (Some(2), None));
        panel.reading.jump(Some(2));
        frame(&mut panel, &state, 0.0);
        frame(&mut panel, &state, 0.0);
        let middle = panel.reading.offset;
        assert!(middle > 0.0 && middle < latest);
        assert_eq!(panel.reading.neighbors(), (Some(11), Some(4)));

        panel.search.query = "first".into();
        let page = Arc::make_mut(&mut state);
        page.entries.insert(0, question(15));
        page.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.unseen);
        panel.search.query.clear();
        frame(&mut panel, &state, 0.0);
        let restored = panel.reading.offset;
        assert!(restored > middle);
        assert_eq!(restored, panel.reading.questions[2].1);
        assert_eq!(panel.reading.neighbors(), (Some(11), Some(4)));

        let stream = Arc::make_mut(&mut state);
        stream.entries.last_mut().unwrap().text = "delta".into();
        stream.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(panel.reading.unseen);
        assert_eq!(panel.reading.offset, restored);
        panel.reading.jump(None);
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        frame(&mut panel, &state, 4.0);
        assert!(panel.reading.away);
        let before = panel.reading.offset;
        let stream = Arc::make_mut(&mut state);
        stream.entries.push(message(6, "more"));
        stream.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.offset, before);
        assert!(panel.reading.unseen);
        panel.reading.jump(None);
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        assert!(panel.reading.offset > latest);

        // Pending echoes cannot be jumped to or announce new output.
        let pending = Arc::make_mut(&mut state);
        pending.entries.push(question(0));
        pending.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert_eq!(panel.reading.neighbors(), (Some(4), None));
        let before_search = panel.reading.offset;
        panel.search.query = "first".into();
        frame(&mut panel, &state, 0.0);
        let reject = Arc::make_mut(&mut state);
        reject.entries.pop();
        reject.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.unseen);
        let reply = Arc::make_mut(&mut state);
        reply.entries.extend([question(7), message(8, "answer")]);
        reply.revision += 1;
        frame(&mut panel, &state, 0.0);
        assert!(panel.reading.unseen);
        assert_eq!(panel.reading.offset, before_search);
        panel.search.query.clear();
        frame(&mut panel, &state, 0.0);
        assert!(!panel.reading.paused() && !panel.reading.unseen);
        assert!(panel.reading.offset > before_search);
        assert_eq!(panel.reading.neighbors(), (Some(7), None));
    }

    #[test]
    fn changing_thread_or_root_restores_only_its_own_draft_and_attachments() {
        let mut panel = Panel::default();
        let mut first = snapshot("/alpha", Some("same-id"));
        panel.sync_snapshot(&first);
        panel.draft.input = "draft alpha".into();
        panel.draft.image_draft = "next.png".into();
        panel.draft.attached_images.push("/alpha/a.png".into());
        panel.search.query = "private search".into();
        panel.reading.jump(Some(42));
        panel.reading.unseen = true;
        let epoch = panel.editor_epoch;
        panel.pending_revision = Some(first.revision);
        assert!(!panel.sync_snapshot(&first));
        assert!(panel.pending_revision.is_some());
        first.revision += 1;
        first.error = Some("resume failed".into());
        assert!(!panel.sync_snapshot(&first));
        assert!(panel.pending_revision.is_none());
        assert_eq!(panel.editor_epoch, epoch);
        assert_eq!(panel.search.query, "private search");
        assert_eq!(panel.reading.selected, Some(42));
        let other = snapshot("/alpha", Some("other"));
        let new = snapshot("/alpha", None);
        let beta = snapshot("/beta", Some("same-id"));
        for (state, text) in [(&other, "other"), (&new, "new"), (&beta, "beta")] {
            assert!(panel.sync_snapshot(state));
            assert!(panel.draft.is_empty());
            assert!(panel.search.query.is_empty());
            assert!(!panel.reading.paused() && !panel.reading.unseen);
            panel.draft.input = text.into();
        }
        panel.disconnect();
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&first);
        assert_ne!(panel.editor_epoch, epoch);
        assert_eq!(panel.draft.input, "draft alpha");
        assert_eq!(panel.draft.image_draft, "next.png");
        assert_eq!(
            panel.draft.attached_images,
            [Attachment::from("/alpha/a.png")]
        );
        for (state, text) in [(&other, "other"), (&new, "new"), (&beta, "beta")] {
            panel.sync_snapshot(state);
            assert_eq!(panel.draft.input, text);
            assert!(panel.draft.attached_images.is_empty());
        }
    }

    #[test]
    fn failed_or_stale_submission_keeps_the_text_and_cannot_send_to_another_owner() {
        let shown = snapshot("/alpha", Some("one"));
        let mut draft = Draft {
            input: "hello".into(),
            ..Default::default()
        };
        for latest in [
            snapshot("/alpha", Some("two")),
            snapshot("/beta", Some("one")),
            Snapshot {
                running: true,
                ..shown.clone()
            },
            Snapshot {
                approvals_pending: 1,
                ..shown.clone()
            },
            Snapshot {
                revision: 3,
                ..shown.clone()
            },
        ] {
            assert!(draft
                .submit(&shown, &latest, |_, _| panic!("stale send"))
                .is_err());
            assert_eq!(draft.input, "hello");
        }
        assert!(draft
            .submit(&shown, &shown, |_, _| Err("busy".into()))
            .is_err());
        assert_eq!(draft.input, "hello");
        draft
            .submit(&shown, &shown, |text, images| {
                assert_eq!(text, "hello");
                assert!(images.is_empty());
                Ok(())
            })
            .unwrap();
        assert!(draft.input.is_empty());
        assert!(
            !draft.is_empty(),
            "unconfirmed submissions prevent archiving"
        );
    }

    #[test]
    fn pending_first_turn_keeps_the_followup_across_assignment_and_multiple_failures() {
        let mut panel = Panel::default();
        let mut state = snapshot("/project", None);
        panel.sync_snapshot(&state);
        panel.draft.input = "original".into();
        panel.draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        panel.pending_revision = Some(state.revision);
        assert!(panel.can_edit(&state, false, false));
        panel.draft.input = "follow-up".into();
        panel.draft.image_draft = "later.png".into();
        panel.composing = true;
        let epoch = panel.editor_epoch;
        state.running = true;
        state.revision += 1;
        state.thread_id = Some("assigned".into());
        state.entries.push(message(3, "partial"));
        assert!(!panel.sync_snapshot(&state));
        assert_eq!(panel.editor_epoch, epoch);
        assert!(panel.composing && panel.can_edit(&state, false, true));
        let mut latest = state.clone();
        latest.revision += 1;
        latest.entries[0].text.push_str(" delta");
        panel.draft.append_entry(3, None, &state, &latest).unwrap();
        assert_eq!(panel.draft.input, "follow-up\n\n> partial\n\n");
        assert_eq!(panel.draft.image_draft, "later.png");
        assert_eq!(
            panel.draft.pending.as_ref().unwrap().message.text,
            "original"
        );
        assert!(panel
            .draft
            .submit(&state, &latest, |_, _| panic!("overlap"))
            .is_err());
        state.revision += 2;
        state.running = false;
        state.error = Some("rejected".into());
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.stashed.len(), 1);
        panel.draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        panel.draft.input = "third".into();
        state.revision += 1;
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.stashed.len(), 2);
        panel.sync_snapshot(&snapshot("/project", None));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&state);
        for expected in ["follow-up\n\n> partial\n\n", "original", "third"] {
            panel.draft.swap_stashed();
            assert_eq!(panel.draft.input, expected);
        }
    }

    #[test]
    fn cancelled_thread_start_restores_the_unsent_draft_without_an_error() {
        let mut state = snapshot("/project", None);
        let mut draft = Draft {
            input: "未发出的首条消息".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.running = true;
        state.revision += 1;
        draft.observe_send(&state);
        assert!(draft.input.is_empty());
        state.running = false;
        state.revision += 1;
        draft.observe_send(&state);
        assert_eq!(draft.input, "未发出的首条消息");
        assert!(draft.pending.is_none());
    }

    #[test]
    fn interrupted_turn_without_confirmation_keeps_text_and_images_for_manual_review() {
        for followup in [false, true] {
            let mut state = snapshot("/project", Some("one"));
            let mut draft = Draft {
                pending: Some(Submission {
                    revision: state.revision,
                    last_entry_id: 4,
                    delivery: Delivery::Queued,
                    message: Message {
                        text: "original".into(),
                        images: vec!["/project/original.png".into()],
                    },
                }),
                ..Default::default()
            };
            state.running = true;
            state.revision += 1;
            for id in [4, 0] {
                state.entries.push(Entry {
                    kind: "user".into(),
                    ..message(id, "original")
                });
            }
            draft.observe_send(&state);
            assert!(draft.pending.is_some());
            if followup {
                draft.input = "new draft".into();
                draft.attached_images.push("/project/new.png".into());
            }
            state.running = false;
            state.status = "Stopped".into();
            state.entries.pop();
            state.revision += 1;
            draft.observe_send(&state);
            draft.observe_send(&state);
            assert!(draft.pending.is_none());
            assert_eq!(draft.stashed.len(), 1);
            assert!(!draft.is_empty(), "unconfirmed messages block archiving");
            if followup {
                assert_eq!(draft.input, "new draft");
                assert_eq!(
                    draft.attached_images,
                    [Attachment::from("/project/new.png")]
                );
            } else {
                assert!(draft.input.is_empty() && draft.attached_images.is_empty());
            }
            draft.swap_stashed();
            assert_eq!(draft.input, "original");
            assert_eq!(
                draft.attached_images,
                [Attachment::from("/project/original.png")]
            );
            if followup {
                draft.swap_stashed();
                assert_eq!(draft.input, "new draft");
                assert_eq!(
                    draft.attached_images,
                    [Attachment::from("/project/new.png")]
                );
            }
        }
    }

    #[test]
    fn interrupted_turn_with_confirmed_user_never_offers_a_duplicate() {
        let mut state = snapshot("/project", Some("one"));
        let mut draft = Draft {
            input: "sent".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.status = "Stopped".into();
        state.entries.push(Entry {
            kind: "user".into(),
            ..message(5, "sent")
        });
        draft.observe_send(&state);
        assert!(draft.is_empty());
    }

    fn queued_image() -> (Draft, Snapshot, Attachment) {
        let url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let image = Attachment::Pasted(PastedImage::from_data_url(url).unwrap());
        let mut draft = Draft {
            input: "原文\n第二行".into(),
            attached_images: vec![image.clone()],
            ..Default::default()
        };
        let mut state = snapshot("/project", Some("one"));
        state.entries = vec![prompt(1, &draft.input), message(2, "previous reply")];
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.token_summary = Some("24k".into());
        draft.observe_send(&state);
        assert!(draft.can_recover());
        assert!(!draft.awaiting_send());
        (draft, state, image)
    }

    #[test]
    fn intervening_idle_before_rejection_keeps_exactly_one_copy_of_every_attachment() {
        for followup in [true, false] {
            let (mut draft, mut state, image) = queued_image();
            if followup {
                draft.input = "next".into();
                draft.image_draft = "more.png".into();
                draft.attached_images.push("/project/new.png".into());
            }
            state.revision += 1;
            state.error = Some("turn/start rejected".into());
            state.entries.push(Entry {
                kind: "status".into(),
                item_type: "unconfirmedInput".into(),
                ..message(3, "原文\n第二行")
            });
            draft.observe_send(&state);
            draft.observe_send(&state);
            assert!(draft.pending.is_none());
            if followup {
                assert_eq!(draft.input, "next");
                assert_eq!(draft.image_draft, "more.png");
                assert_eq!(
                    draft.attached_images,
                    [Attachment::from("/project/new.png")]
                );
                assert_eq!(draft.stashed.len(), 1);
                draft.swap_stashed();
            }
            assert_eq!(draft.input, "原文\n第二行");
            assert_eq!(draft.attached_images, [image]);
            assert_eq!(draft.stashed.len(), usize::from(followup));
        }
    }

    #[test]
    fn delayed_user_receipt_retires_only_the_unclaimed_recovery_copy() {
        for recovered in [false, true] {
            let (mut draft, mut state, image) = queued_image();
            if recovered {
                draft.swap_stashed();
                draft.input.push('!');
            }
            state.revision += 1;
            state.entries.insert(0, prompt(3, "older history"));
            state.entries.push(prompt(0, "optimistic"));
            draft.observe_send(&state);
            assert_eq!(draft.can_recover(), !recovered);
            let mut late = state.clone();
            late.error = Some("stale error".into());
            state.running = true;
            state.revision += 1;
            draft.observe_send(&state);
            draft.observe_send(&late);
            assert_eq!(draft.awaiting_send(), !recovered);
            state.entries.push(prompt(4, "原文\n第二行[Image]"));
            state.revision += 1;
            draft.observe_send(&state);
            state.running = false;
            state.error = Some("later tool failed".into());
            state.revision += 1;
            draft.observe_send(&state);
            assert!(!draft.can_recover() && draft.pending.is_none());
            if recovered {
                assert_eq!(draft.input, "原文\n第二行!");
                assert_eq!(draft.attached_images, [image]);
            } else {
                assert!(draft.is_empty());
            }
        }
    }

    #[test]
    fn an_ambiguous_receipt_neither_blocks_a_new_send_nor_crosses_threads() {
        let (draft, mut state, image) = queued_image();
        let mut panel = Panel::default();
        panel.sync_snapshot(&state);
        panel.draft = draft;
        panel.draft.input = "next".into();
        assert!(panel
            .draft
            .submit(&state, &state, |_, _| Err("busy".into()))
            .is_err());
        assert!(panel.draft.can_recover());
        assert_eq!(panel.draft.input, "next");
        panel.draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        assert!(panel.draft.awaiting_send());
        state.entries.push(prompt(4, "next"));
        state.revision += 1;
        panel.sync_snapshot(&state);
        assert!(!panel.draft.awaiting_send());
        panel.sync_snapshot(&snapshot("/project", Some("other")));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&state);
        panel.draft.swap_stashed();
        assert_eq!(panel.draft.input, "原文\n第二行");
        assert_eq!(panel.draft.attached_images, [image]);
        assert!(!panel.draft.can_recover());
    }

    #[test]
    fn successful_turn_without_user_echo_does_not_create_a_recovery_draft() {
        let mut state = snapshot("/project", Some("one"));
        let mut draft = Draft {
            input: "sent".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.status = "Ready".into();
        state.entries.push(message(5, "reply"));
        draft.observe_send(&state);
        assert!(draft.is_empty());
    }

    #[test]
    fn ime_and_find_focus_take_priority_over_submit() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let ctx = egui::Context::default();
        let editor = egui::Id::new("editor");
        let find = egui::Id::new("find");
        let ctrl = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        };
        let mut composing = false;
        let mut search = ConversationSearch::default();
        let state = snapshot("/project", Some("one"));
        let mut draft = String::new();
        let mut frame = |mut events: Vec<Event>, focus| {
            for key in [Key::Enter, Key::F] {
                events.push(Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::CTRL,
                });
            }
            let mut command = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(id) = focus {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    let busy = ui.input(|i| ime_owns_keys(&mut composing, &i.events));
                    command = panel_command(ui.ctx(), editor, find, busy);
                    search.controls(ui, &state, find, busy, &mut ConversationReading::default());
                    ui.add(egui::TextEdit::multiline(&mut draft).id(editor));
                },
            );
            output.textures_delta.clear();
            command
        };
        assert_eq!(frame(vec![ctrl(Key::Enter)], Some(editor)), None);
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), Some(Key::Enter));
        // A note popup can open before its text editor takes focus.
        let notes = egui::Id::new("review-note");
        egui::Popup::open_id(&ctx, notes);
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), None);
        egui::Popup::close_id(&ctx, notes);
        let preedit = ImeEvent::Preedit {
            text: "ni".into(),
            active_range_chars: None,
        };
        assert_eq!(frame(vec![Event::Ime(preedit), ctrl(Key::F)], None), None);
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), None);
        assert_eq!(
            frame(
                vec![Event::Ime(ImeEvent::Commit("你".into())), ctrl(Key::Enter)],
                None
            ),
            None
        );
        assert_eq!(
            frame(vec![ctrl(Key::Enter), ctrl(Key::F)], None),
            Some(Key::F)
        );
        assert_eq!(frame(vec![ctrl(Key::Enter)], None), None);
    }

    #[test]
    fn rejected_first_turn_restores_original_message_after_thread_assignment() {
        let mut panel = Panel::default();
        let mut state = snapshot("/project", None);
        panel.sync_snapshot(&state);
        panel.draft.pending = Some(Submission {
            revision: state.revision,
            last_entry_id: 0,
            delivery: Delivery::Queued,
            message: Message {
                text: "original".into(),
                images: vec!["/project/sample.png".into()],
            },
        });
        state.thread_id = Some("assigned".into());
        state.running = true;
        state.revision += 1;
        state.entries.push(Entry {
            kind: "user".into(),
            ..message(0, "original")
        });
        panel.sync_snapshot(&state);
        assert!(panel.draft.pending.is_some());
        state.running = false;
        state.revision += 1;
        state.error = Some("turn/start rejected".into());
        state.entries.clear();
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.input, "original");
        assert_eq!(
            panel.draft.attached_images,
            [Attachment::from("/project/sample.png")]
        );
        panel.sync_snapshot(&snapshot("/project", None));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&state);
        assert_eq!(panel.draft.input, "original");
    }

    #[test]
    fn late_rejection_never_overwrites_a_followup_or_replays_an_accepted_message() {
        let mut state = snapshot("/project", Some("one"));
        let user = |id| Entry {
            kind: "user".into(),
            ..message(id, "repeated prompt")
        };
        state.entries.push(user(4));
        let mut draft = Draft {
            input: "repeated prompt".into(),
            ..Default::default()
        };
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        draft.input = "new draft".into();
        draft.attached_images.push("/project/new.png".into());
        state.revision += 1;
        state.error = Some("rejected".into());
        draft.observe_send(&state);
        assert_eq!(draft.input, "new draft");
        draft.swap_stashed();
        assert_eq!(draft.input, "repeated prompt");
        assert!(draft.attached_images.is_empty());
        draft.submit(&state, &state, |_, _| Ok(())).unwrap();
        state.revision += 1;
        state.entries.push(user(5));
        draft.observe_send(&state);
        assert!(draft.pending.is_none());
        draft.swap_stashed();
        assert_eq!(draft.input, "new draft");
        assert_eq!(
            draft.attached_images,
            [Attachment::from("/project/new.png")]
        );
        assert!(draft.stashed.is_empty());
    }

    #[test]
    fn restored_image_is_rechecked_if_it_becomes_an_external_symlink() {
        use std::fs;
        let base = std::env::temp_dir().join(format!("ember-ide-{}", uuid::Uuid::new_v4()));
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let image = root.join("image.png");
        fs::write(&image, b"test").unwrap();
        for ambiguous in ["image.png ", " image.png", "image.png\u{3000}"] {
            assert!(workspace_image(&root, ambiguous).is_err());
        }
        let mut draft = Draft {
            input: "task".into(),
            attached_images: vec![workspace_image(&root, "image.png").unwrap().into()],
            ..Default::default()
        };
        fs::remove_file(&image).unwrap();
        let external = base.join("other.png");
        fs::write(&external, b"other").unwrap();
        std::os::unix::fs::symlink(&external, &image).unwrap();
        let state = snapshot(root.to_str().unwrap(), None);
        let result = draft.submit(&state, &state, |_, _| panic!("external image sent"));
        fs::remove_dir_all(base).unwrap();
        assert!(result.is_err());
        assert_eq!(draft.input, "task");
        assert_eq!(draft.attached_images.len(), 1);
    }

    #[test]
    fn opening_a_project_requires_an_explicit_launch_and_close_retains_the_draft() {
        let mut panel = Panel::default();
        panel.open(Some("/tmp/project".into()));
        assert!(panel.open);
        assert!(panel.client.is_none());
        assert_eq!(panel.root, "/tmp/project");
        let a = snapshot("/tmp/project", None);
        panel.sync_snapshot(&a);
        panel.draft.input = "中文任务\n保留第二行".into();
        panel.close();
        assert!(!panel.open);
        assert!(panel.client.is_none());
        panel.open(Some("/tmp/other".into()));
        assert_eq!(panel.root, "/tmp/other");
        panel.sync_snapshot(&snapshot("/tmp/other", None));
        assert!(panel.draft.is_empty());
        panel.sync_snapshot(&a);
        assert_eq!(panel.draft.input, "中文任务\n保留第二行");
    }

    #[test]
    fn failed_actions_remain_visible_until_a_successful_action() {
        let mut panel = Panel::default();
        panel.accept(Err("Codex unavailable".into()));
        assert_eq!(panel.error.as_deref(), Some("Codex unavailable"));
        panel.accept(Ok(()));
        assert!(panel.error.is_none());
    }

    #[test]
    fn preview_targets_stay_confined_to_the_project_root() {
        let root = Path::new("/work/project");
        assert_eq!(
            confine_workspace_target(root, "src/main.rs:12:4").as_deref(),
            Some("src/main.rs:12:4")
        );
        assert_eq!(
            confine_workspace_target(root, "/work/project/images/a.png").as_deref(),
            Some("images/a.png")
        );
        for bad in [
            "../secret.txt",
            "/etc/passwd",
            "~/.ssh/id_rsa",
            ".git/config",
            "/work/other/a.rs",
        ] {
            assert!(confine_workspace_target(root, bad).is_none(), "{bad}");
        }
    }
}
