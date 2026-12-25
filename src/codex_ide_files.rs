//! On-demand index of references already visible in a Codex conversation.
//! No path probing. Only a separate, explicitly confirmed preview reads a file.
use super::{confine_workspace_target, egui, is_question, Draft, Snapshot};
use crate::codex_conversation::{links, strip_line_col};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

#[path = "codex_ide_notes.rs"]
mod notes;
#[path = "codex_ide_timeline.rs"]
mod timeline;

const CAPACITY: usize = 128;
const TIMELINE_PAGE_SIZE: usize = 24;
const MAX_PICKS: usize = 32;
const REVIEW: &str = "请只读审查以下位置涉及的改动，重点检查正确性、回归风险和缺失的测试。按严重程度列出有依据的问题，注明文件、行号和触发条件。若未发现问题，请说明剩余风险。不要修改文件。";

fn local_target(root: &Path, raw: &str) -> Option<String> {
    let path = strip_line_col(raw).0;
    if !root.is_absolute()
        || root.parent().is_none()
        || raw.len() > 2048
        || raw.trim() != raw
        || path.ends_with('/')
        || path.ends_with("/.")
        || raw.contains(['\\', '?', '#', '%', '$', '|', '<', '>', '`', '\u{fffd}'])
        || raw.starts_with("//")
        || Path::new(path).components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_none_or(|name| name.trim() != name)
        })
    {
        return None;
    }
    let target = confine_workspace_target(root, raw)?;
    let candidate = crate::local_reference::parse_candidate(&target)?;
    let path = candidate
        .source_location
        .as_ref()
        .map_or(target.as_str(), |s| s.path.as_str());
    if path.contains(':') || path.starts_with(['-', '~']) || path.trim() != path {
        return None;
    }
    Some(target)
}

const INLINE_LIMIT: usize = 16;
const CHANGE_PATH_LIMIT: usize = 24;

pub(super) fn targets(root: &Path, paths: &[String], text: &str) -> Vec<(String, bool)> {
    collect_targets(root, paths, text, INLINE_LIMIT)
}

// Keep inline chips and prose bounded separately from the core's full
// structured change list. A large edit must not lose its last eight paths.
fn collect_targets(
    root: &Path,
    paths: &[String],
    text: &str,
    path_limit: usize,
) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let add = |out: &mut Vec<(String, bool)>, raw: &str, structured| {
        if let Some(target) = local_target(root, raw) {
            if !out.iter().any(|(t, _)| t == &target) {
                out.push((target, structured));
            }
        }
    };
    for path in paths {
        if out.len() == path_limit {
            break;
        }
        add(&mut out, path, true);
    }
    // Once full, skip scanning the message body for links we cannot display.
    if out.len() < INLINE_LIMIT {
        for link in links(text) {
            add(&mut out, &link.target, false);
            if out.len() == INLINE_LIMIT {
                break;
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Mention {
    target: String,
    id: u64,
}

impl Mention {
    fn path(&self) -> &str {
        strip_line_col(&self.target).0
    }
}

// One identity per structured change message, shared by all of its paths.
// Fingerprint the displayed evidence once, without retaining a copy of the diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Change {
    id: u64,
    fingerprint: u64,
    restorable: bool,
}

impl Change {
    fn complete_details(entry: &jterm_core::codex_ide::Entry) -> bool {
        // Core prepends the caption to published activity details.
        let patch = entry
            .details
            .strip_prefix(&entry.text)
            .unwrap_or(&entry.details)
            .trim();
        // CRLF normalization can shorten a clipped patch enough for later
        // files to follow the truncation marker. Check the entire preview.
        if patch.is_empty() || patch.len() >= 24 * 1024 || patch.contains('…') {
            return false;
        }
        // Operation headers alone cannot establish a file version.
        !patch.starts_with("--- ")
            || patch.split("\n\n--- ").all(|section| {
                section
                    .split_once('\n')
                    .is_some_and(|(_, body)| !body.trim().is_empty())
            })
    }

    fn from_entry(entry: &jterm_core::codex_ide::Entry) -> Option<Self> {
        if entry.kind != "activity" || entry.item_type != "fileChange" {
            return None;
        }
        let mut hash = DefaultHasher::new();
        (&entry.status, &entry.text, &entry.details, &entry.paths).hash(&mut hash);
        Some(Self {
            id: entry.id,
            fingerprint: hash.finish(),
            // A truncated preview can be identical even if its hidden tail
            // changed while away. The core's local revision resets on replay.
            restorable: entry.status == "completed"
                && Self::complete_details(entry)
                && !entry.text.contains("差异预览已达上限")
                && !entry.text.contains("仅统计前 24 项")
                && !entry.text.contains("仅索引前 24 个路径"),
        })
    }

    // Only a fresh history load may exchange local ids. In a live thread
    // the normal exact identity checks still invalidate replacements.
    fn rebind(self, current: Option<Self>) -> Option<Self> {
        current.filter(|c| self.restorable && c.restorable && self.fingerprint == c.fingerprint)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeAction {
    View,
    Toggle,
    NextUnread,
    MarkAndAdvance,
    ToggleCurrent,
    EditCurrent(egui::Id),
}

#[derive(Debug)]
struct Reference {
    path: String,
    mentions: Vec<Mention>,
    // None follows the latest mention. A manual choice, even the last one,
    // stays on the same message when the next snapshot arrives.
    selection: Option<usize>,
    change: Option<Change>,
    turn_change: bool,
}

impl Reference {
    fn position(&self) -> usize {
        self.selection.unwrap_or(self.mentions.len() - 1)
    }

    fn current(&self) -> &Mention {
        &self.mentions[self.position()]
    }

    fn matches_snapshot(&self, fresh: &Self) -> bool {
        self.path == fresh.path
            && self.change.is_some() == fresh.change.is_some()
            && if self.selection.is_some() {
                fresh.mentions.contains(self.current())
            } else {
                fresh.current() == self.current()
            }
    }

    fn navigation(&self, ui: &mut egui::Ui) -> Option<usize> {
        let total = self.mentions.len();
        if total < 2 {
            return self.selection;
        }
        let i = self.position();
        let mut selection = self.selection;
        let label = format!("{} / {total}", i + 1);
        let width = ui
            .painter()
            .layout_no_wrap(
                label.clone(),
                egui::TextStyle::Small.resolve(ui.style()),
                ui.visuals().text_color(),
            )
            .size()
            .x;
        // Keep the arrows and count together if the action row wraps.
        ui.allocate_ui_with_layout(
            egui::vec2(width + 64.0, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if ui
                    .add_enabled(i > 0, egui::Button::new("←").small())
                    .on_hover_text("上一处提及（较早的消息）")
                    .clicked()
                {
                    selection = i.checked_sub(1);
                }
                ui.small(label)
                    .on_hover_text("按消息时间排序，1 为最早的提及");
                if ui
                    .add_enabled(i + 1 < total, egui::Button::new("→").small())
                    .on_hover_text("下一处提及（较新的消息）")
                    .clicked()
                {
                    selection = Some(i + 1);
                }
            },
        );
        selection
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Scope {
    #[default]
    All,
    Changes,
    Turn,
    Unread,
    Picked,
    Notes,
    Timeline,
}

#[derive(Debug)]
struct TimelineTarget {
    question: u64,
    path: Option<String>,
    entry: u64,
}

impl TimelineTarget {
    // While reading the transcript, observe only the selected question and
    // entry. Streaming deltas must not re-index every question's full text.
    fn source_number(&self, state: &Snapshot, files: &[Reference]) -> Option<usize> {
        let mut number = 0;
        let mut question = None;
        for entry in &state.entries {
            if is_question(entry) {
                number += 1;
                question = Some(entry.id);
            }
            if entry.id == self.entry {
                let present = self.path.as_ref().is_none_or(|path| {
                    entry.kind == "activity"
                        && entry.item_type == "fileChange"
                        && files.iter().any(|f| {
                            &f.path == path && f.mentions.iter().any(|m| m.id == self.entry)
                        })
                });
                return (question == Some(self.question) && present).then_some(number);
            }
        }
        None
    }

    fn number(&self, index: &Index) -> Option<usize> {
        index
            .timeline
            .as_ref()?
            .page(
                &index.timeline_filter,
                index.timeline_page,
                TIMELINE_PAGE_SIZE,
            )
            .groups
            .into_iter()
            .find(|group| {
                group.question_id == self.question
                    && match &self.path {
                        Some(path) => group.files.contains(&(path.as_str(), self.entry)),
                        None => self.entry == self.question,
                    }
            })
            .map(|group| group.number)
    }
}

#[derive(Debug, Default)]
pub(super) struct Index {
    revision: Option<u64>,
    files: Vec<Reference>,
    truncated: bool,
    filter: String,
    scope: Scope,
    timeline: Option<timeline::Timeline>,
    timeline_review_ids: HashMap<u64, u64>,
    timeline_filter: String,
    timeline_page: usize,
    // Historical changes can differ from the current version of a path.
    // Keep their return link separate from every read mark and annotation.
    timeline_target: Option<(TimelineTarget, usize)>,
    // Scoped to the panel's project and thread alongside the file index.
    reviewed: HashMap<String, Change>,
    // One change message can cover several paths. Follow the path as well
    // as its evidence, independently of the selected mention or filters.
    reviewing: Option<(String, Change)>,
    return_to_review: Option<egui::Id>,
    notes: notes::Notes,
    // Independent of the live mention cursor. Preserve insertion order even
    // when the transcript reorders files, or the filter hides picked paths.
    picks: Vec<Mention>,
    pruned: bool,
}

pub(super) enum QuestionReview {
    All(u64),
    Matches(u64),
}

enum TimelineAction {
    Locate(TimelineTarget),
    Review(QuestionReview),
}

pub(super) enum Action {
    ReviewQuestion(QuestionReview),
    Preview(String),
    Insert(String),
    Batch { review: bool },
    Locate(u64),
    Notes,
}

// Retain only saved work. Message bodies, dialogs, unsaved edits, selections,
// and command targets belong to the previous view and must never be replayed.
#[derive(Debug)]
struct SavedReview {
    reviewed: HashMap<String, Change>,
    notes: notes::Notes,
}

#[derive(Debug, Default)]
pub(super) struct ReviewMemory {
    recent: VecDeque<(String, SavedReview)>,
    // An assigned thread id may arrive one frame before its first history page.
    loading: Option<SavedReview>,
}

impl ReviewMemory {
    const LIMIT: usize = 8;

    pub(super) fn has_notes(&self) -> bool {
        self.loading
            .iter()
            .chain(self.recent.iter().map(|(_, r)| r))
            .any(|review| review.notes.count() != 0)
    }

    pub(super) fn contains(&self, thread: &str) -> bool {
        self.recent.iter().any(|(id, _)| id == thread)
    }

    pub(super) fn switch(
        &mut self,
        index: &mut Index,
        previous: Option<&super::Conversation>,
        next: Option<&super::Conversation>,
        archived: bool,
    ) {
        let old = std::mem::take(index);
        let (Some((root, from)), Some((new_root, to))) = (previous, next) else {
            *self = Self::default();
            return;
        };
        if root != new_root || root.is_empty() {
            *self = Self::default();
            return;
        }
        // Take the destination out first, even if it is the oldest entry
        // in a full cache. Missing from the 32-thread list is not archival.
        let leaving = self.loading.take();
        self.loading = self
            .recent
            .iter()
            .position(|(id, _)| Some(id) == to.as_ref())
            .and_then(|i| self.recent.remove(i))
            .map(|(_, review)| review);
        let Some(id) = from.as_deref().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        if archived {
            return;
        }
        let mut review = leaving.unwrap_or_else(|| SavedReview {
            reviewed: old.reviewed,
            notes: old.notes.saved_only(),
        });
        // A mark that cannot survive replay must not evict another thread.
        // Keep notes even when they will require confirmation on return.
        review.reviewed.retain(|_, change| change.restorable);
        if !review.reviewed.is_empty() || review.notes.count() > 0 {
            self.recent.push_back((id.to_owned(), review));
            if self.recent.len() > Self::LIMIT {
                self.recent.pop_front();
            }
        }
    }

    pub(super) fn resume(&mut self, index: &mut Index, state: &Snapshot) {
        if !state.ready && state.error.is_none() {
            return;
        }
        let Some(mut saved) = self.loading.take() else {
            return;
        };
        // The file popup might have indexed the interim empty page.
        *index = Index::default();
        index.refresh(state);
        let current = |path: &str| notes::current_change(&index.files, path);
        saved.reviewed.retain(|path, old| {
            let Some(change) = old.rebind(current(path)) else {
                return false;
            };
            *old = change;
            true
        });
        saved.notes.rebind(current);
        index.notes = saved.notes;
        index.reviewed = saved.reviewed;
    }
}

impl Index {
    fn refresh(&mut self, state: &Snapshot) {
        if self.revision == Some(state.revision) {
            return;
        }
        self.revision = Some(state.revision);
        let selected: HashMap<_, _> = self
            .files
            .drain(..)
            .filter_map(|file| file.selection.map(|i| (file.path, file.mentions[i].id)))
            .collect();
        self.truncated = false;
        let mut positions = HashMap::<String, usize>::new();
        let root = Path::new(&state.root);
        // The newest confirmed question can have no paths, or be older than
        // a prepended entry by numeric ID. Use loaded transcript order.
        let question = state.entries.iter().rposition(is_question);
        for (at, entry) in state
            .entries
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, e)| e.id != 0)
        {
            let in_turn = question.is_some_and(|start| at > start);
            let text = if entry.kind == "activity" {
                &entry.details
            } else {
                &entry.text
            };
            let evidence = Change::from_entry(entry);
            let path_limit = if evidence.is_some() {
                CHANGE_PATH_LIMIT
            } else {
                INLINE_LIMIT
            };
            for (target, structured) in collect_targets(root, &entry.paths, text, path_limit)
                .into_iter()
                .rev()
            {
                let path = strip_line_col(&target).0;
                // A merged activityGroup does not preserve per-path provenance.
                let change = evidence.filter(|_| structured);
                if let Some(&i) = positions.get(path) {
                    let file = &mut self.files[i];
                    // Newest first. A later mention or an earlier page
                    // must not move the direct jump away from the latest change.
                    file.change = file.change.or(change);
                    file.turn_change |= change.is_some() && in_turn;
                    // Multiple links and structured paths in one message share
                    // a destination. Prefer its last explicit line and column.
                    if let Some(last) = file.mentions.last_mut().filter(|m| m.id == entry.id) {
                        if last.target == file.path {
                            last.target = target;
                        }
                    } else {
                        file.mentions.push(Mention {
                            id: entry.id,
                            target,
                        });
                    }
                } else if self.files.len() < CAPACITY {
                    positions.insert(path.to_owned(), self.files.len());
                    self.files.push(Reference {
                        path: path.to_owned(),
                        mentions: vec![Mention {
                            id: entry.id,
                            target,
                        }],
                        selection: None,
                        change,
                        turn_change: change.is_some() && in_turn,
                    });
                } else {
                    self.truncated = true;
                }
            }
        }
        self.timeline = None;
        self.timeline_review_ids.clear();
        if let Some((target, _)) = self.timeline_target.take() {
            self.timeline_target = target
                .source_number(state, &self.files)
                .map(|number| (target, number));
        }
        for file in &mut self.files {
            // History pages are prepended and can have larger IDs than newer turns.
            file.mentions.reverse();
            if let Some(id) = selected.get(&file.path) {
                file.selection = file.mentions.iter().position(|m| m.id == *id);
            }
        }
        self.notes
            .observe(|path| positions.get(path).and_then(|&i| self.files[i].change));
        self.reviewed.retain(|path, change| {
            positions
                .get(path)
                .is_some_and(|&i| self.files[i].change == Some(*change))
        });
        if self.reviewing.as_ref().is_some_and(|(path, change)| {
            positions
                .get(path)
                .is_none_or(|&i| self.files[i].change != Some(*change))
        }) {
            self.reviewing = None;
        }
        let before = self.picks.len();
        self.picks.retain(|pick| {
            positions
                .get(pick.path())
                .is_some_and(|&i| self.files[i].mentions.contains(pick))
        });
        self.pruned |= self.picks.len() != before;
    }

    fn visible(&self) -> Vec<usize> {
        if self.scope == Scope::Picked {
            return self
                .picks
                .iter()
                .filter_map(|pick| self.files.iter().position(|f| f.path == pick.path()))
                .collect();
        }
        let query = self.filter.trim().to_lowercase();
        self.files
            .iter()
            .enumerate()
            .filter_map(|(i, file)| {
                let matches = match self.scope {
                    Scope::All => true,
                    Scope::Changes => file.change.is_some(),
                    Scope::Turn => file.turn_change,
                    Scope::Unread => {
                        file.change.is_some() && !self.reviewed.contains_key(&file.path)
                    }
                    Scope::Picked | Scope::Notes | Scope::Timeline => unreachable!(),
                };
                (matches && (query.is_empty() || file.path.to_lowercase().contains(&query)))
                    .then_some(i)
            })
            .collect()
    }

    fn ensure_timeline(&mut self, state: &Snapshot) {
        self.timeline.get_or_insert_with(|| {
            let root = Path::new(&state.root);
            let indexed: std::collections::HashSet<_> =
                self.files.iter().map(|f| f.path.as_str()).collect();
            let timeline = timeline::Timeline::collect(
                state.entries.iter().map(|e| timeline::Row {
                    id: e.id,
                    kind: &e.kind,
                    item_type: &e.item_type,
                    text: &e.text,
                    paths: &e.paths,
                }),
                |raw| {
                    let target = local_target(root, raw)?;
                    let path = strip_line_col(&target).0;
                    indexed.contains(path).then(|| path.to_owned())
                },
            );
            // A streaming delta elsewhere must not interrupt a press. Bind
            // each button to its own question and every indexed source in
            // that turn, including those hidden by filtering or pagination.
            // Hash a shared multi-file change only once per open revision.
            let sources: HashMap<_, _> = state
                .entries
                .iter()
                .filter(|e| is_question(e) || e.kind == "activity" && e.item_type == "fileChange")
                .map(|e| {
                    // Keep prompts and patches out of egui's debug id registry.
                    let mut hash = DefaultHasher::new();
                    (
                        &e.kind,
                        &e.item_type,
                        &e.text,
                        &e.status,
                        &e.details,
                        &e.paths,
                    )
                        .hash(&mut hash);
                    (e.id, hash.finish())
                })
                .collect();
            for group in timeline.filter("") {
                let mut key = DefaultHasher::new();
                (
                    &state.root,
                    &state.thread_id,
                    group.number,
                    group.question_id,
                    sources[&group.question_id],
                )
                    .hash(&mut key);
                for (path, source) in group.files {
                    (path, source, sources[&source]).hash(&mut key);
                }
                self.timeline_review_ids
                    .insert(group.question_id, key.finish());
            }
            timeline
        });
    }

    fn timeline_view(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        focus: bool,
        editable: bool,
    ) -> Option<TimelineAction> {
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.timeline_filter)
                .id(id.with("timeline-filter"))
                .desired_width(f32::INFINITY)
                .char_limit(256)
                .return_key(None)
                .hint_text("提问、路径或 #3 src/…"),
        );
        if focus {
            edit.request_focus();
        }
        if edit.changed() {
            self.timeline_page = 0;
        }
        let page = self.timeline.as_ref()?.page(
            &self.timeline_filter,
            self.timeline_page,
            TIMELINE_PAGE_SIZE,
        );
        self.timeline_page = page.index;
        let summary = if self.truncated {
            "最近 128 个路径"
        } else {
            "已加载的变更"
        };
        ui.weak(format!(
            "{} 问 · {} 项 · {summary}",
            page.questions, page.locations
        ));
        if page.pages > 1 {
            ui.push_id(("timeline-page", page.index), |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(page.index > 0, egui::Button::new("上一页").small())
                        .clicked()
                    {
                        self.timeline_page -= 1;
                    }
                    ui.label(format!("{} / {}", page.index + 1, page.pages));
                    if ui
                        .add_enabled(
                            page.index + 1 < page.pages,
                            egui::Button::new("下一页").small(),
                        )
                        .clicked()
                    {
                        self.timeline_page += 1;
                    }
                });
            });
        }
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(id.with(("timeline-list", page.index)))
            .max_height((ui.ctx().content_rect().height() - 192.0).clamp(64.0, 340.0));
        if edit.changed() {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let mut selected = None;
        scroll.show(ui, |ui| {
            if page.groups.is_empty() {
                ui.weak(if self.timeline_filter.trim().is_empty() {
                    "已加载的提问中暂无文件变更记录。"
                } else {
                    "没有匹配的提问或路径。"
                });
            }
            for group in page.groups {
                let count = if group.matches == group.total {
                    group.total.to_string()
                } else {
                    format!("{} / {}", group.matches, group.total)
                };
                ui.push_id(("question", group.question_id), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(format!("第 {} 问 · {count} 个文件", group.number));
                        if ui.small_button("看提问").clicked() {
                            selected = Some(TimelineAction::Locate(TimelineTarget {
                                question: group.question_id,
                                entry: group.question_id,
                                path: None,
                            }));
                        }
                        // A press spanning an index refresh must not silently
                        // collect a newly added path hidden by the filter.
                        let key = self.timeline_review_ids[&group.question_id];
                        ui.push_id(("review", key, &self.timeline_filter, page.index, editable), |ui| {
                            if ui.add_enabled(editable,
                                egui::Button::new(format!("整组审查 {}", group.total)).small())
                                .on_hover_text("把整组文件加入只读审查草稿，包含其他页和筛选隐藏的路径，不发送")
                                .clicked() {
                                selected = Some(TimelineAction::Review(QuestionReview::All(group.question_id)));
                            }
                            if group.matches < group.total && ui.add_enabled(editable,
                                egui::Button::new(format!("审查匹配 {}", group.matches)).small())
                                .on_hover_text("只把本问匹配的文件加入只读审查草稿，跨页汇总，不发送")
                                .clicked() {
                                selected = Some(TimelineAction::Review(QuestionReview::Matches(group.question_id)));
                            }
                        });
                    });
                });
                ui.add(egui::Label::new(group.preview).truncate())
                    .on_hover_text(group.preview);
                for (path, entry) in group.files {
                    ui.push_id((group.question_id, path, entry), |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .small_button("定位变更")
                                .on_hover_text("展开此文件在该提问下的最后一次变更，不改变已阅标记")
                                .clicked()
                            {
                                selected = Some(TimelineAction::Locate(TimelineTarget {
                                    question: group.question_id,
                                    path: Some(path.to_owned()),
                                    entry,
                                }));
                            }
                            ui.add(
                                egui::Label::new(egui::RichText::new(path).monospace()).truncate(),
                            )
                            .on_hover_text(path);
                        });
                    });
                }
                ui.separator();
            }
        });
        selected
    }

    fn locate_timeline(
        &mut self,
        target: TimelineTarget,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<Action, String> {
        let stale = "提问或变更已更新，请重新选择。";
        if self.scope != Scope::Timeline
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
        {
            return Err(stale.into());
        }
        let number = target.number(self).ok_or(stale)?;
        if shown.revision != latest.revision {
            let mut fresh = Self {
                timeline_filter: self.timeline_filter.clone(),
                timeline_page: self.timeline_page,
                ..Default::default()
            };
            fresh.refresh(latest);
            fresh.ensure_timeline(latest);
            if target.number(&fresh).is_none()
                || [target.question, target.entry].iter().any(|&id| {
                    shown.entries.iter().find(|e| e.id == id)
                        != latest.entries.iter().find(|e| e.id == id)
                })
            {
                return Err(stale.into());
            }
        }
        let entry = target.entry;
        self.reviewing = None;
        self.timeline_target = Some((target, number));
        Ok(Action::Locate(entry))
    }

    fn next_unread(&self) -> Option<usize> {
        let start = self
            .reviewing
            .as_ref()
            .and_then(|(path, _)| self.files.iter().position(|file| &file.path == path))
            .map_or(0, |at| at + 1);
        (start..self.files.len()).chain(0..start).find(|&i| {
            let file = &self.files[i];
            file.change.is_some() && !self.reviewed.contains_key(&file.path)
        })
    }

    // Compute the destination before changing any mark. The unread cycle
    // can otherwise wrap back to the last unread file being reviewed.
    fn next_after_mark(&self) -> Option<(&str, Change)> {
        let (path, _) = self.reviewing.as_ref()?;
        let next = &self.files[self.next_unread()?];
        (next.path != *path).then_some((next.path.as_str(), next.change?))
    }

    fn change_action(
        &mut self,
        index: usize,
        action: ChangeAction,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<Option<Action>, String> {
        let stale = "对话或变更记录已更新，请重新核对。";
        let file = &self.files[index];
        let change = file.change.ok_or(stale)?;
        if (action == ChangeAction::NextUnread && self.next_unread() != Some(index))
            || (matches!(
                action,
                ChangeAction::ToggleCurrent
                    | ChangeAction::EditCurrent(_)
                    | ChangeAction::MarkAndAdvance
            ) && !self
                .reviewing
                .as_ref()
                .is_some_and(|(path, seen)| path == &file.path && *seen == change))
        {
            return Err(stale.into());
        }
        if shown.root != latest.root || shown.thread_id != latest.thread_id {
            return Err(stale.into());
        }
        // Revalidate the change independently of the live mention and of
        // any older reference that was explicitly pinned for the draft.
        if shown.revision != latest.revision {
            let mut fresh = Self {
                reviewed: self.reviewed.clone(),
                reviewing: self.reviewing.clone(),
                ..Default::default()
            };
            fresh.refresh(latest);
            let valid = match action {
                ChangeAction::NextUnread => {
                    fresh.reviewing == self.reviewing
                        && fresh.next_unread().is_some_and(|i| {
                            let new = &fresh.files[i];
                            new.path == file.path && new.change == Some(change)
                        })
                }
                ChangeAction::ToggleCurrent | ChangeAction::EditCurrent(_) => {
                    fresh.reviewing == self.reviewing
                }
                ChangeAction::MarkAndAdvance => {
                    fresh.reviewing == self.reviewing
                        && fresh.next_after_mark() == self.next_after_mark()
                }
                _ => fresh.files.iter().any(|new| {
                    new.path == file.path
                        && new.change == Some(change)
                        && (self.scope != Scope::Turn || new.turn_change)
                }),
            };
            if !valid {
                return Err(stale.into());
            }
        }
        match action {
            ChangeAction::NextUnread | ChangeAction::View => {
                self.timeline_target = None;
                self.reviewing = Some((file.path.clone(), change));
                Ok(Some(Action::Locate(change.id)))
            }
            ChangeAction::MarkAndAdvance => {
                if self.reviewed.contains_key(&file.path) {
                    return Err(stale.into());
                }
                let next = self
                    .next_after_mark()
                    .map(|(path, change)| (path.to_owned(), change));
                self.reviewed.insert(file.path.clone(), change);
                if let Some((path, next)) = next {
                    self.reviewing = Some((path, next));
                    Ok(Some(Action::Locate(next.id)))
                } else {
                    Ok(None)
                }
            }
            ChangeAction::EditCurrent(button) => {
                self.notes.open(&file.path, file.change);
                if self.notes.editing() != Some(file.path.as_str()) {
                    return Err("请先在会话文件中核对批注。".into());
                }
                self.return_to_review = Some(button);
                Ok(None)
            }
            ChangeAction::ToggleCurrent | ChangeAction::Toggle => {
                if self.reviewed.remove(&file.path).is_none() {
                    self.reviewed.insert(file.path.clone(), change);
                }
                Ok(None)
            }
        }
    }

    fn pick(&self, path: &str) -> Option<usize> {
        self.picks.iter().position(|p| p.path() == path)
    }

    fn add_visible(&mut self, visible: &[usize]) {
        for &i in visible {
            if self.picks.len() == MAX_PICKS {
                break;
            }
            if self.pick(&self.files[i].path).is_none() {
                self.picks.push(self.files[i].current().clone());
            }
        }
    }

    fn batch_controls(
        &mut self,
        ui: &mut egui::Ui,
        visible: &[usize],
        editable: bool,
    ) -> Option<Action> {
        let mut batch = None;
        // Bind press and release to the same set of exact destinations.
        let id = ui.id().with(&self.picks);
        ui.push_id(id, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("已选 {} / {MAX_PICKS}", self.picks.len()))
                    .on_hover_text("包含筛选外的位置，每个文件只保留一处");
                if self.scope != Scope::Picked {
                    let additions: Vec<_> = visible
                        .iter()
                        .filter(|&&i| self.pick(&self.files[i].path).is_none())
                        .take(MAX_PICKS - self.picks.len())
                        .map(|&i| self.files[i].current())
                        .collect();
                    let add = ui
                        .push_id(&additions, |ui| {
                            ui.add_enabled(
                                !additions.is_empty(),
                                egui::Button::new(format!("选中匹配 +{}", additions.len())).small(),
                            )
                            .on_hover_text("按当前列表顺序补选，最多 32 个文件")
                            .clicked()
                        })
                        .inner;
                    if add {
                        self.add_visible(visible);
                    }
                }
                if ui
                    .add_enabled(!self.picks.is_empty(), egui::Button::new("清空").small())
                    .on_hover_text("清空所有已选位置，保留草稿")
                    .clicked()
                {
                    self.clear_picks();
                }
            });
            if self.pruned {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(ui.visuals().warn_fg_color, "已移除失效位置");
                    if ui.small_button("核对已选").clicked() {
                        self.scope = Scope::Picked;
                        self.pruned = false;
                    }
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    let enabled = editable && !self.picks.is_empty();
                    if ui
                        .add_enabled(enabled, egui::Button::new("插入已选"))
                        .on_hover_text("按选择顺序追加所有已选路径和行列号，不读取文件")
                        .clicked()
                    {
                        batch = Some(Action::Batch { review: false });
                    }
                    if ui
                        .add_enabled(enabled, egui::Button::new("审查草稿"))
                        .on_hover_text(format!("{REVIEW}\n\n将以上请求和所有已选位置追加到草稿，不会发送消息或调整权限。"))
                        .clicked()
                    {
                        batch = Some(Action::Batch { review: true });
                    }
                });
            }
        });
        batch
    }

    fn clear_picks(&mut self) {
        self.picks.clear();
        self.pruned = false;
        if self.scope == Scope::Picked {
            self.scope = Scope::All;
        }
    }

    fn visible_review_id(&self, question: u64) -> Option<(usize, u64)> {
        let page = self.timeline.as_ref()?.page(
            &self.timeline_filter,
            self.timeline_page,
            TIMELINE_PAGE_SIZE,
        );
        page.groups
            .iter()
            .any(|g| g.question_id == question)
            .then(|| (page.index, self.timeline_review_ids[&question]))
    }

    pub(super) fn append_question(
        &self,
        review: QuestionReview,
        draft: &mut Draft,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<(), String> {
        let stale = "提问或变更已更新，请重新选择。";
        if !latest.ready
            || self.scope != Scope::Timeline
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || self.revision != Some(shown.revision)
        {
            return Err(stale.into());
        }
        let (question, filter) = match review {
            QuestionReview::All(question) => (question, None),
            QuestionReview::Matches(question) => (question, Some(self.timeline_filter.as_str())),
        };
        let id = self.visible_review_id(question).ok_or(stale)?;
        if shown.revision != latest.revision {
            let mut fresh = Self {
                timeline_filter: self.timeline_filter.clone(),
                timeline_page: self.timeline_page,
                ..Default::default()
            };
            fresh.refresh(latest);
            fresh.ensure_timeline(latest);
            if fresh.visible_review_id(question) != Some(id) {
                return Err(stale.into());
            }
        }
        let timeline = self.timeline.as_ref().ok_or(stale)?;
        let body = timeline.review_draft(question, filter, REVIEW, &draft.input)?;
        draft.append_text(&body)
    }

    pub(super) fn append_batch(
        &mut self,
        review: bool,
        draft: &mut Draft,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<(), String> {
        // Validate the whole set immediately before editing the composer.
        // A stale action must never append a surviving subset.
        let changed = "对话或所选位置已变化，请重新核对会话文件。";
        if !latest.ready
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
            || self.picks.is_empty()
        {
            return Err(changed.into());
        }
        self.refresh(latest);
        if self.pruned {
            return Err(changed.into());
        }
        let mut addition = String::new();
        if review {
            addition.push_str(REVIEW);
            addition.push_str("\n\n");
        }
        for (i, pick) in self.picks.iter().enumerate() {
            if i != 0 {
                addition.push('\n');
            }
            addition.push_str("- ");
            addition.push_str(&pick.target);
        }
        draft.append_text(&addition)?;
        self.clear_picks();
        Ok(())
    }

    fn save_note(&mut self, shown: &Snapshot, latest: &Snapshot) -> Result<(), String> {
        let stale = "变更已更新，请重新核对批注。";
        if shown.root != latest.root || shown.thread_id != latest.thread_id {
            return Err(stale.into());
        }
        let path = self.notes.editing().ok_or(stale)?;
        let before = notes::current_change(&self.files, path).ok_or(stale)?;
        self.refresh(latest);
        let path = self.notes.editing().ok_or(stale)?;
        if notes::current_change(&self.files, path) != Some(before) {
            return Err(stale.into());
        }
        self.notes.save(&self.files)
    }

    pub(super) fn append_notes(
        &mut self,
        draft: &mut Draft,
        shown: &Snapshot,
        latest: &Snapshot,
    ) -> Result<(), String> {
        let stale = "批注对应的变更已更新，请重新核对。";
        let count = self.notes.valid_count();
        if count == 0
            || !latest.ready
            || shown.root != latest.root
            || shown.thread_id != latest.thread_id
        {
            return Err(stale.into());
        }
        self.refresh(latest);
        // Refresh can only retire notes. Do not append a smaller set than
        // the user saw on the button, even if a single patch just changed.
        if count != self.notes.valid_count() {
            return Err(stale.into());
        }
        draft.append_text(&self.notes.compose())
    }

    fn changes(&self) -> impl Iterator<Item = (&str, Change)> {
        self.files
            .iter()
            .filter_map(|file| Some((file.path.as_str(), file.change?)))
    }

    fn checklist(&self, shown: &Snapshot, latest: &Snapshot) -> Result<String, String> {
        let stale = "变更列表已更新，请重新核对后复制。";
        if shown.root != latest.root || shown.thread_id != latest.thread_id {
            return Err(stale.into());
        }
        if shown.revision != latest.revision {
            let mut fresh = Self::default();
            fresh.refresh(latest);
            if !self.changes().eq(fresh.changes()) {
                return Err(stale.into());
            }
        }
        let total = self.changes().count();
        if total == 0 {
            return Err("当前没有可复制的变更记录。".into());
        }
        let mut out = format!("## 审查清单\n\n已阅 {} / {total}\n\n", self.reviewed.len());
        let mut skipped = self.notes.count();
        for (path, change) in self.changes() {
            // local_target already rejects backticks, newlines and controls.
            let mark = if self.reviewed.get(path) == Some(&change) {
                'x'
            } else {
                ' '
            };
            writeln!(out, "- [{mark}] `{path}`").unwrap();
            if let Some(note) = self.notes.current(path, change) {
                skipped -= 1;
                // Two spaces for the list and four for literal code. Normalize
                // line separators first so no line can escape the code block.
                out.push('\n');
                let note = note
                    .replace("\r\n", "\n")
                    .replace(['\r', '\u{85}', '\u{2028}', '\u{2029}'], "\n");
                for line in note.lines() {
                    out.push_str("      ");
                    out.extend(line.chars().map(|c| {
                        if c.is_control() && c != '\t' {
                            '\u{fffd}'
                        } else {
                            c
                        }
                    }));
                    out.push('\n');
                }
                out.push('\n');
            }
        }
        if skipped > 0 {
            writeln!(out, "\n已跳过 {skipped} 条待核对批注。").unwrap();
        }
        Ok(out)
    }

    fn next_button(&self, ui: &mut egui::Ui, action: &mut Option<(usize, ChangeAction)>) {
        ui.weak("全索引");
        let next = self.next_unread();
        let target = next.map(|i| (&self.files[i].path, self.files[i].change));
        ui.push_id(("next-unread", &self.reviewing, target), |ui| {
            if ui
                .add_enabled(next.is_some(), egui::Button::new("下一未阅").small())
                .on_hover_text("按全部已索引文件顺序循环查看未阅变更，不受筛选影响，不自动标为已阅")
                .on_disabled_hover_text("已阅完全部已索引变更")
                .clicked()
            {
                *action = next.map(|i| (i, ChangeAction::NextUnread));
            }
        });
    }

    fn review_bar(&mut self, ui: &mut egui::Ui, id: egui::Id) -> Option<(usize, ChangeAction)> {
        let (path, change) = self.reviewing.as_ref()?;
        let i = self.files.iter().position(|file| &file.path == path)?;
        let read = self.reviewed.contains_key(path);
        let mut action = None;
        let mut close = false;
        ui.push_id((id, "review", path, change, read), |ui| {
            ui.add(egui::Label::new(egui::RichText::new(path).monospace()).truncate())
                .on_hover_text(path);
            ui.horizontal_wrapped(|ui| {
                if !read {
                    if let Some(target) = self.next_after_mark() {
                        ui.push_id(("mark-and-advance", target), |ui| {
                            if ui
                                .small_button("已阅并下一项")
                                .on_hover_text("将当前文件标为已阅，展开全索引中下一个未阅变更")
                                .clicked()
                            {
                                action = Some((i, ChangeAction::MarkAndAdvance));
                            }
                        });
                    }
                }
                if ui
                    .small_button(if read { "撤销已阅" } else { "标为已阅" })
                    .on_hover_text("仅切换当前文件最新变更的已阅标记，不会批准操作")
                    .clicked()
                {
                    action = Some((i, ChangeAction::ToggleCurrent));
                }
                let note = self.notes.shortcut(ui, &self.files[i]);
                if note.clicked() {
                    action = Some((i, ChangeAction::EditCurrent(note.id)));
                }
                self.next_button(ui, &mut action);
                close = ui
                    .small_button("退出审查")
                    .on_hover_text("保留已阅标记和批注")
                    .clicked();
            });
        });
        if close {
            self.stop_review();
        }
        action
    }

    pub(super) fn stop_review(&mut self) {
        self.reviewing = None;
        self.timeline_target = None;
    }

    pub(super) fn showing_history_target(&self) -> bool {
        self.timeline_target.is_some()
    }

    pub(super) fn return_to_timeline(&mut self, ctx: &egui::Context, popup_id: egui::Id) {
        self.scope = Scope::Timeline;
        self.timeline_target = None;
        egui::Popup::open_id(ctx, popup_id);
        ctx.request_repaint();
    }

    fn review_controls(
        &self,
        ui: &mut egui::Ui,
        total: usize,
        action: &mut Option<(usize, ChangeAction)>,
    ) -> bool {
        if total == 0 {
            return false;
        }
        ui.label(format!("已阅 {} / {total}", self.reviewed.len()))
            .on_hover_text("统计索引中的全部变更文件，不受筛选影响。新变更会恢复未阅。");
        self.next_button(ui, action);
        // A press spanning a stream update must not copy a different list.
        ui.push_id(self.changes().collect::<Vec<_>>(), |ui| {
            ui.small_button("复制审查清单")
                .on_hover_text("复制全部已索引变更路径、已阅标记和有效批注为 Markdown，不受筛选影响，不含差异正文")
                .clicked()
        }).inner
    }

    pub(super) fn has_notes(&self) -> bool {
        self.notes.has_content()
    }

    pub(super) fn observe_tracked(&mut self, state: &Snapshot) {
        // An A → B → A revision while the popup is closed must still
        // invalidate notes and read marks. Keep indexing on demand until
        // there is evidence to protect, then refresh once per revision.
        if self.reviewing.is_some()
            || self.timeline_target.is_some()
            || !self.reviewed.is_empty()
            || self.notes.count() > 0
            || self.notes.editing().is_some()
        {
            self.refresh(state);
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        button: &egui::Response,
        popup_id: egui::Id,
        state: &Snapshot,
        editable: bool,
        latest: impl FnOnce() -> std::sync::Arc<Snapshot>,
    ) -> Result<Option<Action>, String> {
        self.observe_tracked(state);
        let width = (button.ctx.content_rect().width() - 28.0).clamp(120.0, 440.0);
        let mut selected = None;
        let mut change_action = None;
        let mut timeline_selection = None;
        let mut return_to_timeline = false;
        if let Some((target, number)) = &self.timeline_target {
            let label = target.path.as_deref().unwrap_or("提问原文");
            ui.horizontal(|ui| {
                return_to_timeline = ui
                    .add_enabled(
                        !egui::Popup::is_any_open(ui.ctx()) && !button.clicked(),
                        egui::Button::new("返回时间线").small(),
                    )
                    .clicked();
                ui.add(egui::Label::new(format!("第 {number} 问 · {label}")).truncate())
                    .on_hover_text(label);
            });
        }
        if self.reviewing.is_some() {
            let enabled = !egui::Popup::is_any_open(ui.ctx()) && !button.clicked();
            change_action = ui
                .add_enabled_ui(enabled, |ui| self.review_bar(ui, popup_id))
                .inner;
        }
        let mut save_note = false;
        let mut copy_checklist = false;
        let mut batch = None;
        egui::Popup::from_toggle_button_response(button)
            .id(popup_id)
            .width(width)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                self.refresh(state);
                ui.set_width(width);
                if self.notes.editing().is_some() {
                    save_note = self
                        .notes
                        .editor(ui, popup_id, &self.files, button.clicked());
                    return;
                }
                let old_scope = self.scope;
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.scope, Scope::All, "全部");
                    ui.selectable_value(&mut self.scope, Scope::Changes, "仅变更")
                        .on_hover_text("仅显示有 Codex 文件变更记录的路径");
                    ui.selectable_value(&mut self.scope, Scope::Turn, "本轮变更")
                        .on_hover_text(
                            "仅筛选最后一次已确认提问后有变更记录的路径，仍可查看历史提及",
                        );
                    ui.selectable_value(&mut self.scope, Scope::Unread, "待审查")
                        .on_hover_text("所有已加载提问中，最新变更仍未标为已阅的文件");
                    ui.selectable_value(&mut self.scope, Scope::Picked, "仅已选")
                        .on_hover_text("按选择顺序核对固定位置，不受路径筛选影响");
                    ui.selectable_value(
                        &mut self.scope,
                        Scope::Notes,
                        format!("有批注 {}", self.notes.count()),
                    )
                    .on_hover_text("查看全部批注，包括需要重新核对的变更");
                    ui.selectable_value(&mut self.scope, Scope::Timeline, "按提问")
                        .on_hover_text("按提问回看各文件当时的变更");
                });
                if self.scope == Scope::Timeline {
                    self.ensure_timeline(state);
                    timeline_selection = self.timeline_view(
                        ui,
                        popup_id,
                        button.clicked() || old_scope != self.scope,
                        editable,
                    );
                    if timeline_selection.is_some() {
                        ui.close();
                    }
                    return;
                }
                let total_changes = self.changes().count();
                if self.scope == Scope::Notes {
                    if let Some(index) = self.notes.list(
                        ui,
                        &self.files,
                        popup_id,
                        button.clicked() || old_scope != self.scope,
                    ) {
                        change_action = Some((index, ChangeAction::View));
                    }
                    ui.horizontal_wrapped(|ui| {
                        copy_checklist =
                            self.review_controls(ui, total_changes, &mut change_action);
                    });
                    batch = self.notes.append_button(ui, editable);
                    if batch.is_some() || change_action.is_some() {
                        ui.close();
                    }
                    return;
                }
                let picked_only = self.scope == Scope::Picked;
                let edit = ui.add_enabled(
                    !picked_only,
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(f32::INFINITY)
                        .char_limit(256)
                        .return_key(None)
                        .hint_text("筛选项目相对路径"),
                );
                if button.clicked() && !picked_only {
                    edit.request_focus();
                }
                let visible = self.visible();
                let count = visible.len();
                let footer = if self.notes.count() > 0 { 280.0 } else { 238.0 };
                let height = (ui.ctx().content_rect().height() - footer).clamp(60.0, 300.0);
                let mut scroll = egui::ScrollArea::vertical().max_height(height);
                if edit.changed() || old_scope != self.scope {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    for &index in &visible {
                        let file = &self.files[index];
                        let picked = self.pick(&file.path);
                        let frozen = picked.map(|i| &self.picks[i]);
                        let mention = if picked_only {
                            let Some(pick) = frozen else { continue };
                            pick
                        } else {
                            file.current()
                        };
                        let mut selection = file.selection;
                        let mut toggle = false;
                        let reviewed = self.reviewed.contains_key(&file.path);
                        ui.push_id((mention, frozen, file.change, reviewed), |ui| {
                            let name =
                                egui::Label::new(egui::RichText::new(&mention.target).monospace());
                            ui.add(if picked_only {
                                name.wrap()
                            } else {
                                name.truncate()
                            })
                            .on_hover_text(&mention.target);
                            ui.horizontal_wrapped(|ui| {
                                if let Some(pick) = frozen {
                                    toggle = ui
                                        .small_button("移除")
                                        .on_hover_text(format!("移除已选位置 {}", pick.target))
                                        .clicked();
                                } else {
                                    toggle = ui
                                        .add_enabled(
                                            self.picks.len() < MAX_PICKS,
                                            egui::Button::new("选择").small(),
                                        )
                                        .on_hover_text("固定当前消息的位置，加入已选列表")
                                        .on_disabled_hover_text("最多选择 32 个文件")
                                        .clicked();
                                }
                                if ui.small_button("预览").clicked() {
                                    selected =
                                        Some((index, Action::Preview(mention.target.clone())));
                                }
                                if ui
                                    .add_enabled(editable, egui::Button::new("插入路径").small())
                                    .on_hover_text("仅追加相对路径文字，不附加或发送文件")
                                    .clicked()
                                {
                                    selected = Some((index, Action::Insert(file.path.clone())));
                                }
                                if ui
                                    .small_button("定位原文")
                                    .on_hover_text("跳到当前选中的提及")
                                    .clicked()
                                {
                                    selected = Some((index, Action::Locate(mention.id)));
                                }
                                if !picked_only {
                                    selection = file.navigation(ui);
                                }
                                if file.change.is_some() {
                                    if ui
                                        .small_button("看变更")
                                        .on_hover_text(
                                            "展开该文件最新的变更记录，不读取磁盘或标记已阅",
                                        )
                                        .clicked()
                                    {
                                        change_action = Some((index, ChangeAction::View));
                                    }
                                    if ui
                                        .selectable_label(
                                            reviewed,
                                            if reviewed { "已阅" } else { "未阅" },
                                        )
                                        .on_hover_text(if reviewed {
                                            "恢复待审查，不影响其他文件"
                                        } else {
                                            "将该文件最新变更标为已阅，不代表批准操作"
                                        })
                                        .clicked()
                                    {
                                        change_action = Some((index, ChangeAction::Toggle));
                                    }
                                    self.notes.button(ui, file);
                                }
                            });
                            if let Some(pick) = frozen.filter(|pick| *pick != mention) {
                                ui.add(
                                    egui::Label::new(format!("已选：{}", pick.target)).truncate(),
                                )
                                .on_hover_text("已选位置保持不变。要更新位置，请先移除再选择。");
                            }
                            ui.separator();
                        });
                        self.files[index].selection = selection;
                        if toggle {
                            if let Some(i) = picked {
                                self.picks.remove(i);
                            } else {
                                self.add_visible(&[index]);
                            }
                        }
                    }
                    if count == 0 {
                        ui.weak(if picked_only {
                            "请切换到其他范围选择文件。"
                        } else if self.scope == Scope::Unread && self.filter.trim().is_empty() {
                            if total_changes == 0 {
                                "已加载的消息中暂无变更记录。"
                            } else {
                                "已阅完当前列表中的所有变更。"
                            }
                        } else if self.scope == Scope::Turn && self.filter.trim().is_empty() {
                            "已加载的消息中，最近一次已确认提问后暂无文件变更记录。"
                        } else if self.files.is_empty() {
                            "已加载的消息中暂无可用的项目文件引用。"
                        } else {
                            "没有匹配的路径，请修改筛选条件。"
                        });
                    }
                });
                let limit = if picked_only {
                    "按选择顺序"
                } else if self.truncated {
                    "最近 128 个路径"
                } else {
                    "仅来自已加载的消息"
                };
                ui.horizontal_wrapped(|ui| {
                    copy_checklist = self.review_controls(ui, total_changes, &mut change_action);
                    ui.weak(format!("{count} / {} 个路径 · {limit}", self.files.len()));
                });
                batch = self
                    .batch_controls(ui, &visible, editable)
                    .or(self.notes.append_button(ui, editable));
                if selected.is_some()
                    || batch.is_some()
                    || matches!(
                        change_action,
                        Some((_, ChangeAction::View | ChangeAction::NextUnread))
                    )
                {
                    ui.close();
                }
            });
        if return_to_timeline {
            self.return_to_timeline(ui.ctx(), popup_id);
            return Ok(None);
        }
        if let Some(action) = timeline_selection {
            return match action {
                TimelineAction::Locate(target) => {
                    self.locate_timeline(target, state, &latest()).map(Some)
                }
                TimelineAction::Review(question) => Ok(Some(Action::ReviewQuestion(question))),
            };
        }
        if copy_checklist {
            button.ctx.copy_text(self.checklist(state, &latest())?);
            return Ok(None);
        }
        if save_note || self.return_to_review.is_some() {
            if save_note {
                button.ctx.request_repaint();
                self.save_note(state, &latest())?;
            }
            if self.notes.editing().is_none() {
                // Save, cancel and clear return to the invoking review control.
                // A changed patch retires that control while preserving the editor.
                if let Some(origin) = self.return_to_review.take() {
                    egui::Popup::close_id(ui.ctx(), popup_id);
                    if self.reviewing.is_some() {
                        ui.memory_mut(|m| m.request_focus(origin));
                    }
                }
            } else if !egui::Popup::is_id_open(ui.ctx(), popup_id) {
                self.return_to_review = None;
            }
            return Ok(None);
        }
        if let Some((index, action)) = change_action {
            button.ctx.request_repaint();
            let result = self.change_action(index, action, state, &latest())?;
            if matches!(action, ChangeAction::EditCurrent(_)) {
                egui::Popup::open_id(ui.ctx(), popup_id);
            }
            return Ok(result);
        }
        let Some((index, action)) = selected else {
            return Ok(batch);
        };
        let file = &self.files[index];
        let latest = latest();
        let changed = "对话或文件引用已变化，请重新选择。";
        if state.root != latest.root || state.thread_id != latest.thread_id {
            return Err(changed.into());
        }
        if state.revision != latest.revision {
            let mut fresh = Self::default();
            fresh.refresh(&latest);
            let valid = if self.scope == Scope::Picked {
                self.pick(&file.path).is_some_and(|i| {
                    fresh
                        .files
                        .iter()
                        .any(|new| new.mentions.contains(&self.picks[i]))
                })
            } else {
                fresh.files.iter().any(|new| {
                    (self.scope != Scope::Turn || new.turn_change)
                        && (self.scope != Scope::Unread || new.change == file.change)
                        && file.matches_snapshot(new)
                })
            };
            if !valid {
                return Err(changed.into());
            }
        }
        // A selected mention can be a different file or an older
        // revision. Never leave a mark button for the previous change.
        if matches!(action, Action::Locate(_)) {
            self.stop_review();
        }
        Ok(Some(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jterm_core::codex_ide::{Attachment, Entry};

    fn reference(id: u64, raw: &str) -> Entry {
        Entry {
            id,
            item_type: "fileChange".into(),
            kind: "activity".into(),
            status: "failed".into(),
            text: String::new(),
            details: String::new(),
            paths: vec![raw.into()],
        }
    }

    #[test]
    fn a_caption_or_empty_file_section_never_establishes_the_same_version() {
        let mut entry = reference(1, "src/a.rs");
        entry.status = "completed".into();
        entry.text = "文件 1 · completed".into();
        for body in [
            "",
            "--- src/a.rs [update]",
            "--- src/a.rs\n+x\n\n--- b.rs [add]",
            "--- src/a.rs\n\n--- b.rs\n+y",
        ] {
            entry.details = format!("{}\n{body}", entry.text);
            assert!(!Change::from_entry(&entry).unwrap().restorable);
        }
        entry.details = format!("{}\n--- src/a.rs\n+x\n\n--- b.rs\n+y", entry.text);
        assert!(Change::from_entry(&entry).unwrap().restorable);
    }

    #[test]
    fn index_uses_recent_message_order_and_normalizes_each_file_location() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                reference(98, "/work/src/demo.rs:10"),
                Entry {
                    item_type: "activityGroup".into(),
                    ..reference(1, "other.rs")
                },
                Entry {
                    id: 2,
                    kind: "assistant".into(),
                    item_type: "agentMessage".into(),
                    text: "[Demo](./src/demo.rs:7:2) [outside](https://example.com/hidden.md)"
                        .into(),
                    paths: vec![],
                    ..reference(2, "")
                },
                reference(0, "pending.png"),
            ],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        assert_eq!(index.files.len(), 2);
        let first = &index.files[0];
        assert_eq!(first.path, "src/demo.rs");
        assert_eq!(first.current().target, "src/demo.rs:7:2");
        assert_eq!(first.current().id, 2);
        assert_eq!(first.change.unwrap().id, 98);
        assert!(index.files[1].change.is_none());
        state.entries[2].text = "[Demo](src/demo.rs)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].current().target, "src/demo.rs");
        assert_eq!(index.files[0].current().id, 2);
        state.entries[2].text = "[Doc](docs/说明.md)".into();
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].path, "docs/说明.md");
        assert_eq!(index.files[2].current().id, 98);
    }

    #[test]
    fn mentions_use_message_order_and_keep_an_explicit_choice_until_evicted() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                Entry {
                    details: "[a](src/demo.rs:2:1) [b](src/demo.rs:9:3)".into(),
                    ..reference(98, "/work/src/demo.rs")
                },
                reference(7, "./src/demo.rs"),
                reference(0, "src/demo.rs:50"),
            ],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        let file = &index.files[0];
        assert_eq!(file.mentions.len(), 2);
        assert_eq!(file.mentions[0].target, "src/demo.rs:9:3");
        assert_eq!(file.current().target, "src/demo.rs");
        assert_eq!(file.current().id, 7);

        // Follow by default, then pin the middle mention while filtered out.
        state.entries.push(reference(9, "src/demo.rs:3"));
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[0].current().id, 9);
        index.files[0].selection = Some(1);
        index.filter = "other".into();
        state.entries.insert(0, reference(104, "src/demo.rs:1"));
        state.entries.push(reference(10, "src/demo.rs:6"));
        state.entries.push(reference(11, "other.rs"));
        state.revision += 1;
        index.refresh(&state);
        index.filter.clear();
        let file = &index.files[1];
        assert_eq!(file.position(), 2);
        assert_eq!(file.current().id, 7);
        assert_eq!(file.current().target, "src/demo.rs");
        state.entries.retain(|e| e.id != 7);
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.files[1].current().id, 10);
        assert_eq!(index.files[1].selection, None);
    }

    #[test]
    fn stale_click_requires_the_same_message_and_preview_location() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![reference(4, "demo.rs:2"), reference(5, "demo.rs:3")],
            ..Default::default()
        };
        let mut visible = Index::default();
        visible.refresh(&state);
        let file = &mut visible.files[0];
        let mut fresh = Index::default();
        state.entries.push(reference(6, "demo.rs:4"));
        state.revision += 1;
        fresh.refresh(&state);
        assert!(!file.matches_snapshot(&fresh.files[0]));
        file.selection = Some(0);
        assert!(file.matches_snapshot(&fresh.files[0]));
        state.entries[0] = reference(4, "demo.rs:5");
        state.revision += 1;
        fresh.refresh(&state);
        assert!(!file.matches_snapshot(&fresh.files[0]));
    }

    #[test]
    fn turn_scope_tracks_confirmed_questions_but_keeps_older_mentions_and_picks() {
        let question = |id| Entry {
            kind: "user".into(),
            item_type: "userMessage".into(),
            paths: Vec::new(),
            ..reference(id, "")
        };
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                Entry {
                    details: "[example](prose.rs:7)".into(),
                    ..reference(2, "src/changed.rs:9")
                },
                Entry {
                    item_type: "activityGroup".into(),
                    ..reference(3, "grouped.rs")
                },
                question(0),
            ],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Turn,
            ..Default::default()
        };
        index.refresh(&state);
        assert!(index.visible().is_empty());
        // An earlier page introduces the missing question. Only the structured
        // path after that question counts, including when the operation failed.
        state.entries.splice(
            0..0,
            [
                question(120),
                reference(121, "older.rs"),
                reference(122, "src/changed.rs:5:4"),
                question(123),
            ],
        );
        state.revision += 1;
        index.refresh(&state);
        let visible = index.visible();
        assert_eq!(visible.len(), 1);
        let file = &mut index.files[visible[0]];
        assert_eq!(file.path, "src/changed.rs");
        assert_eq!(file.current().id, 2);
        file.selection = Some(0);
        index.add_visible(&visible);
        assert_eq!(index.picks[0].target, "src/changed.rs:5:4");
        index.filter = "other".into();
        assert!(index.visible().is_empty());
        index.filter.clear();

        *state.entries.last_mut().unwrap() = question(4);
        state.revision += 1;
        index.refresh(&state);
        assert!(index.visible().is_empty());
        assert_eq!(index.picks[0].id, 122);
        index.scope = Scope::Changes;
        assert_eq!(index.visible().len(), 2);
        index.scope = Scope::Turn;
        state.entries.push(reference(5, "src/changed.rs:24"));
        state.revision += 1;
        index.refresh(&state);
        let file = &index.files[index.visible()[0]];
        assert_eq!(file.mentions.len(), 3);
        assert_eq!(file.current().id, 122);
        assert_eq!(&index.picks[0], file.current());
    }

    #[test]
    fn review_keeps_chosen_locations_and_order_across_filters_and_streaming() {
        let mut state = Snapshot {
            root: "/work".into(),
            thread_id: Some("t".into()),
            ready: true,
            entries: vec![
                reference(99, "/work/src/main.rs:6:4"),
                reference(1, "src/other.rs"),
                Entry {
                    item_type: "activityGroup".into(),
                    ..reference(2, "src/group.rs")
                },
                reference(3, "./src/main.rs:8"),
            ],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        index.files[0].selection = Some(0);
        index.filter = "MAIN".into();
        index.add_visible(&index.visible());
        index.files[0].selection = Some(1);
        index.filter.clear();
        index.scope = Scope::Changes;
        index.add_visible(&index.visible());
        assert_eq!(index.picks.len(), 2);
        assert_eq!(index.picks[0].id, 99);
        assert_eq!(index.picks[1].id, 1);

        state.entries.insert(0, reference(110, "src/main.rs:1"));
        state.entries.push(reference(4, "src/other.rs:12"));
        state.revision += 1;
        index.refresh(&state);
        index.filter = "hidden".into();
        index.scope = Scope::Picked;
        assert_eq!(index.visible(), [1, 0]);
        let mut draft = Draft {
            input: "已有草稿\n".into(),
            attached_images: vec!["/work/img.png".into()],
            ..Default::default()
        };
        index
            .append_batch(true, &mut draft, &state, &state)
            .unwrap();
        assert_eq!(
            draft.input,
            format!("已有草稿\n\n{REVIEW}\n\n- src/main.rs:6:4\n- src/other.rs")
        );
        assert_eq!(draft.attached_images, [Attachment::from("/work/img.png")]);
        assert!(draft.pending.is_none());
        assert!(index.picks.is_empty());
        assert_eq!(index.scope, Scope::All);
    }

    #[test]
    fn batch_caps_selection_and_appends_only_when_the_whole_list_fits() {
        let state = Snapshot {
            root: "/work".into(),
            ready: true,
            entries: (1..=40)
                .map(|id| reference(id, &format!("文件{id}.rs:{id}")))
                .collect(),
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&state);
        index.add_visible(&[39]);
        index.add_visible(&index.visible());
        index.add_visible(&index.visible());
        assert_eq!(index.picks.len(), MAX_PICKS);
        assert_eq!(index.picks.first().unwrap().id, 1);
        assert_eq!(index.picks.last().unwrap().id, 10);
        let text = std::iter::once(1)
            .chain((10..=40).rev())
            .map(|id| format!("- 文件{id}.rs:{id}"))
            .collect::<Vec<_>>()
            .join("\n");
        let existing = "a".repeat(128 * 1024 - text.len() - 1);
        let mut draft = Draft {
            input: existing.clone(),
            ..Default::default()
        };
        assert!(index
            .append_batch(false, &mut draft, &state, &state)
            .is_err());
        assert_eq!(draft.input, existing);
        assert_eq!(index.picks.len(), MAX_PICKS);
        draft.input.pop();
        index
            .append_batch(false, &mut draft, &state, &state)
            .unwrap();
        assert!(draft.input.ends_with(&format!("\n\n{text}")));
        assert_eq!(draft.input.len(), 128 * 1024);
    }

    #[test]
    fn stale_batches_never_retarget_a_path_or_insert_an_unchecked_subset() {
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("t".into()),
            ready: true,
            entries: vec![reference(1, "a.rs:2"), reference(2, "b.rs:4")],
            ..Default::default()
        };
        for replacement in [reference(1, "a.rs:3"), reference(3, "a.rs:2")] {
            let mut index = Index::default();
            index.refresh(&shown);
            index.add_visible(&index.visible());
            let mut draft = Draft::default();
            let mut latest = shown.clone();
            latest.root = "/elsewhere".into();
            assert!(index
                .append_batch(true, &mut draft, &shown, &latest)
                .is_err());
            latest.root = shown.root.clone();
            latest.thread_id = Some("other".into());
            assert!(index
                .append_batch(true, &mut draft, &shown, &latest)
                .is_err());
            latest.thread_id = shown.thread_id.clone();
            latest.entries[0] = replacement;
            latest.revision += 1;
            assert!(index
                .append_batch(true, &mut draft, &shown, &latest)
                .is_err());
            assert!(draft.is_empty());
            assert_eq!(index.picks.len(), 1);
            assert!(index.pruned);
            assert!(index
                .append_batch(false, &mut draft, &latest, &latest)
                .is_err());
            index.clear_picks();
            assert!(index.picks.is_empty());
            assert!(!index.pruned);
        }
    }

    #[test]
    fn review_retains_all_structured_changes_beyond_the_inline_limit() {
        let state = Snapshot {
            root: "/work".into(),
            entries: vec![Entry {
                paths: (1..=24).map(|i| format!("src/{i}.rs")).collect(),
                ..reference(1, "")
            }],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Unread,
            ..Default::default()
        };
        index.refresh(&state);
        assert_eq!(index.visible().len(), 24);
        assert_eq!(
            targets(Path::new("/work"), &state.entries[0].paths, "").len(),
            16
        );
    }

    #[test]
    fn review_follows_the_latest_change_per_file_without_moving_pins() {
        let mut state = Snapshot {
            root: "/work".into(),
            entries: vec![
                reference(99, "a.rs:1"),
                Entry {
                    paths: vec!["a.rs:2".into(), "b.rs".into()],
                    details: "[doc](guide.md)".into(),
                    ..reference(3, "")
                },
                Entry {
                    item_type: "agentMessage".into(),
                    kind: "assistant".into(),
                    ..reference(8, "a.rs:9")
                },
            ],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Unread,
            ..Default::default()
        };
        index.refresh(&state);
        assert_eq!(index.visible().len(), 2);
        assert_eq!(index.files[0].current().id, 8);
        index.files[0].selection = Some(0);
        index.add_visible(&[0]);
        assert!(matches!(
            index.change_action(0, ChangeAction::View, &state, &state),
            Ok(Some(Action::Locate(3)))
        ));
        assert!(index.reviewed.is_empty());
        assert!(index
            .change_action(0, ChangeAction::Toggle, &state, &state)
            .is_ok());
        assert_eq!(index.visible().len(), 1);
        assert_eq!(index.files[index.visible()[0]].path, "b.rs");
        index.add_visible(&index.visible());
        assert_eq!(index.picks[0].target, "a.rs:1");
        assert_eq!(index.picks[1].target, "b.rs");

        index.filter = "b".into();
        state.entries.insert(0, reference(150, "a.rs:40"));
        state.entries.push(reference(9, "b.rs"));
        state.entries.push(reference(0, "a.rs"));
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.reviewed["a.rs"].id, 3);
        index.filter.clear();
        assert_eq!(index.visible(), [0]);
        assert!(index
            .change_action(0, ChangeAction::Toggle, &state, &state)
            .is_ok());
        assert!(index.visible().is_empty());
        // A new change resets only that path, even with older references selected.
        state.entries.push(reference(10, "a.rs:10"));
        state.revision += 1;
        index.refresh(&state);
        assert_eq!(index.visible(), [0]);
        assert_eq!(index.files[0].current().id, 99);
        assert_eq!(index.picks[0].id, 99);
        assert_eq!(index.reviewed.len(), 1);
        assert_eq!(index.reviewed["b.rs"].id, 9);
        // Evict the reviewed message. Its predecessor needs independent review.
        state.entries.retain(|e| e.id != 9);
        state.revision += 1;
        index.refresh(&state);
        assert!(index.reviewed.is_empty());
        assert_eq!(index.visible().len(), 2);
    }

    #[test]
    fn review_rejects_stale_actions_and_resets_on_changed_evidence_or_owner() {
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            entries: vec![reference(1, "a.rs:2")],
            ..Default::default()
        };
        for replacement in [
            Entry {
                status: "completed".into(),
                ..shown.entries[0].clone()
            },
            Entry {
                details: "+ new output".into(),
                ..shown.entries[0].clone()
            },
            reference(1, "a.rs:3"),
            reference(2, "a.rs:2"),
        ] {
            let mut index = Index::default();
            index.refresh(&shown);
            let mut latest = shown.clone();
            latest.revision += 1;
            latest.entries[0] = replacement;
            for action in [ChangeAction::Toggle, ChangeAction::View] {
                assert!(index.change_action(0, action, &shown, &latest).is_err());
            }
            assert!(index.reviewed.is_empty());
            assert!(index
                .change_action(0, ChangeAction::Toggle, &shown, &shown)
                .is_ok());
            index.refresh(&latest);
            assert!(index.reviewed.is_empty());
        }

        for (root, thread) in [("/work", "two"), ("/other", "one")] {
            let mut panel = super::super::Panel::default();
            panel.sync_snapshot(&shown);
            panel.files.refresh(&shown);
            assert!(panel
                .files
                .change_action(0, ChangeAction::Toggle, &shown, &shown)
                .is_ok());
            let latest = Snapshot {
                root: root.into(),
                thread_id: Some(thread.into()),
                ..shown.clone()
            };
            assert!(panel
                .files
                .change_action(0, ChangeAction::View, &shown, &latest)
                .is_err());
            panel.sync_snapshot(&latest);
            assert!(panel.files.reviewed.is_empty());
        }
    }

    #[test]
    fn next_unread_cycles_by_path_across_all_filters_without_touching_pins() {
        let state = Snapshot {
            root: "/work".into(),
            entries: vec![
                reference(81, "a.rs:1:2"),
                reference(79, "c.rs"),
                Entry {
                    paths: vec!["a.rs:2".into(), "b.rs".into()],
                    ..reference(3, "")
                },
                Entry {
                    item_type: "agentMessage".into(),
                    kind: "assistant".into(),
                    ..reference(9, "a.rs:9")
                },
                Entry {
                    item_type: "activityGroup".into(),
                    ..reference(20, "mention-only.rs")
                },
            ],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Turn,
            filter: "not found".into(),
            ..Default::default()
        };
        index.refresh(&state);
        assert!(index.visible().is_empty());
        index.files[1].selection = Some(0);
        index.add_visible(&[1]);
        let mut advance = |path: &str, id, read| {
            let i = index.next_unread().unwrap();
            assert_eq!(index.files[i].path, path);
            let old = index.reviewed.clone();
            let result = index.change_action(i, ChangeAction::NextUnread, &state, &state);
            assert!(matches!(result, Ok(Some(Action::Locate(actual))) if actual == id));
            assert_eq!(index.reviewing.as_ref().unwrap().0, path);
            assert_eq!(index.reviewed, old);
            if read {
                index
                    .change_action(i, ChangeAction::ToggleCurrent, &state, &state)
                    .unwrap();
            }
        };
        advance("a.rs", 3, false);
        advance("b.rs", 3, true);
        advance("c.rs", 79, false);
        advance("a.rs", 3, true);
        advance("c.rs", 79, true);
        assert_eq!(index.next_unread(), None);
        assert_eq!(index.files[1].current().target, "a.rs:1:2");
        assert_eq!(index.picks, [index.files[1].current().clone()]);
        assert_eq!(index.filter, "not found");
        assert_eq!(index.scope, Scope::Turn);
    }

    #[test]
    fn unread_navigation_rechecks_revisions_and_discards_a_replaced_cursor() {
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            entries: vec![reference(1, "a.rs"), reference(2, "b.rs")],
            ..Default::default()
        };
        let mut panel = super::super::Panel::default();
        panel.sync_snapshot(&shown);
        let index = &mut panel.files;
        index.refresh(&shown);
        let mut fresh = shown.clone();
        fresh.revision += 1;
        fresh.entries.insert(0, reference(34, "earlier.rs"));
        index
            .change_action(0, ChangeAction::NextUnread, &shown, &fresh)
            .unwrap();
        let mut replacement = fresh.clone();
        replacement.entries[2].details = "+ changed".into();
        let mut removed = fresh.clone();
        removed.entries.pop();
        for latest in [&replacement, &removed] {
            assert!(index
                .change_action(0, ChangeAction::ToggleCurrent, &shown, latest)
                .is_err());
            assert!(index
                .change_action(1, ChangeAction::NextUnread, &shown, latest)
                .is_err());
            assert!(index.reviewed.is_empty());
        }
        fresh.entries[1].details = "+ new target".into();
        assert!(index
            .change_action(1, ChangeAction::NextUnread, &shown, &fresh)
            .is_err());
        index.observe_tracked(&replacement);
        assert!(index.reviewing.is_none());
        assert_eq!(index.next_unread(), Some(0));
        index
            .change_action(0, ChangeAction::NextUnread, &replacement, &replacement)
            .unwrap();
        removed.revision += 1;
        index.observe_tracked(&removed);
        assert!(index.reviewing.is_none());
        index
            .change_action(0, ChangeAction::NextUnread, &removed, &removed)
            .unwrap();
        let other = Snapshot {
            thread_id: Some("two".into()),
            ..removed.clone()
        };
        assert!(index
            .change_action(1, ChangeAction::NextUnread, &removed, &other)
            .is_err());
        panel.sync_snapshot(&other);
        assert!(panel.files.reviewing.is_none());
    }

    #[test]
    fn question_review_preserves_picks_images_and_skips_stale_or_duplicate_drafts() {
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            ready: true,
            entries: vec![
                Entry {
                    kind: "user".into(),
                    item_type: "userMessage".into(),
                    text: "private prompt".into(),
                    paths: vec![],
                    ..reference(56, "")
                },
                reference(91, "src/a.rs:1"),
                reference(92, "src/b.rs:2"),
            ],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Timeline,
            timeline_filter: "a.rs".into(),
            ..Default::default()
        };
        index.refresh(&shown);
        index.ensure_timeline(&shown);
        index.add_visible(&[0]);
        let mut draft = Draft {
            input: "保留".into(),
            attached_images: vec!["/work/img.png".into()],
            ..Default::default()
        };
        // Even an off-screen change with the same path and source id must
        // invalidate this request. A later answer streaming into the same
        // snapshot, however, never changes the draft's review sources.
        for case in 0..8 {
            let mut updated = shown.clone();
            updated.revision += 1;
            match case {
                0 => updated.entries[2].paths = vec!["src/replaced.rs".into()],
                1 => updated.entries[2]
                    .details
                    .push_str("+ changed hidden patch"),
                2 => updated.entries.push(reference(93, "src/b.rs:2")),
                3 => updated.entries[0].text.push_str(" revised"),
                4 => updated.entries.push(reference(93, "src/hidden.rs")),
                5 => updated.thread_id = Some("two".into()),
                6 => updated.root = "/other".into(),
                _ => updated.ready = false,
            }
            assert!(index
                .append_question(QuestionReview::All(56), &mut draft, &shown, &updated)
                .is_err());
            assert!(index
                .append_question(QuestionReview::Matches(56), &mut draft, &shown, &updated)
                .is_err());
            assert_eq!(draft.input, "保留");
        }
        let mut streamed = shown.clone();
        streamed.revision += 1;
        streamed.running = true;
        streamed.entries.push(Entry {
            kind: "assistant".into(),
            item_type: "agentMessage".into(),
            text: "streaming".into(),
            paths: vec![],
            ..reference(93, "")
        });
        index
            .append_question(QuestionReview::Matches(56), &mut draft, &shown, &streamed)
            .unwrap();
        assert_eq!(
            draft.input,
            format!("保留\n\n第 1 问 · 1 个变更文件\n\n{REVIEW}\n\n- `src/a.rs`")
        );
        draft.input = "保留".into();
        index
            .append_question(QuestionReview::All(56), &mut draft, &shown, &streamed)
            .unwrap();
        assert_eq!(
            draft.input,
            format!("保留\n\n第 1 问 · 2 个变更文件\n\n{REVIEW}\n\n- `src/b.rs`\n- `src/a.rs`")
        );
        let saved = draft.input.clone();
        assert!(index
            .append_question(QuestionReview::All(56), &mut draft, &shown, &shown)
            .is_err());
        assert_eq!(draft.input, saved);
        draft.input = "x".repeat(128 * 1024);
        assert!(index
            .append_question(QuestionReview::All(56), &mut draft, &shown, &shown)
            .is_err());
        assert_eq!(draft.input.len(), 128 * 1024);
        assert_eq!(draft.attached_images, [Attachment::from("/work/img.png")]);
        assert!(draft.pending.is_none() && index.reviewed.is_empty());
        assert_eq!(index.picks.len(), 1);
    }

    #[test]
    fn question_review_rejects_a_group_pushed_to_another_page() {
        let question = |id| Entry {
            kind: "user".into(),
            item_type: "userMessage".into(),
            paths: vec![],
            ..reference(id, "")
        };
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            ready: true,
            entries: vec![question(1), reference(2, "first.rs"), question(3)],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Timeline,
            ..Default::default()
        };
        index.refresh(&shown);
        index.ensure_timeline(&shown);
        let mut latest = shown.clone();
        latest.revision += 1;
        latest.entries.extend(
            (0..TIMELINE_PAGE_SIZE).map(|n| reference(n as u64 + 4, &format!("later-{n}.rs"))),
        );
        let mut draft = Draft::default();
        assert!(index
            .append_question(QuestionReview::All(1), &mut draft, &shown, &latest)
            .is_err());
        assert!(draft.input.is_empty());
    }

    #[test]
    fn timeline_locates_the_historical_change_and_rejects_retargeting() {
        let question = |id, text: &str| Entry {
            kind: "user".into(),
            item_type: "userMessage".into(),
            text: text.into(),
            paths: vec![],
            ..reference(id, "")
        };
        let shown = Snapshot {
            root: "/work".into(),
            thread_id: Some("one".into()),
            entries: vec![
                question(91, "Early Fix"),
                reference(92, "./src/a.rs:3"),
                reference(93, "../other.rs"),
                reference(94, "/work/src/a.rs:8"),
                question(2, "Later Fix"),
                reference(3, "src/a.rs:22"),
                question(0, "pending"),
            ],
            ..Default::default()
        };
        let mut index = Index {
            scope: Scope::Timeline,
            timeline_filter: "EARLY".into(),
            filter: "preserved".into(),
            ..Default::default()
        };
        index.refresh(&shown);
        assert!(index.timeline.is_none());
        index.ensure_timeline(&shown);
        assert_eq!(
            index.timeline.as_ref().unwrap().filter("early")[0].files,
            [("src/a.rs", 94)]
        );
        index.add_visible(&[0]);
        index
            .change_action(0, ChangeAction::View, &shown, &shown)
            .unwrap();
        index
            .change_action(0, ChangeAction::ToggleCurrent, &shown, &shown)
            .unwrap();
        let target = || TimelineTarget {
            question: 91,
            path: Some("src/a.rs".into()),
            entry: 94,
        };
        let mut latest = shown.clone();
        latest.revision += 1;
        latest.entries.insert(4, reference(95, "src/a.rs"));
        assert!(index.locate_timeline(target(), &shown, &latest).is_err());
        latest.entries.remove(4);
        latest.thread_id = Some("other".into());
        assert!(index.locate_timeline(target(), &shown, &latest).is_err());
        latest.thread_id = shown.thread_id.clone();
        latest.entries.insert(0, question(100, "Prepended"));
        assert!(matches!(
            index.locate_timeline(target(), &shown, &latest),
            Ok(Action::Locate(94))
        ));
        assert!(index.reviewing.is_none());
        index.observe_tracked(&latest);
        assert!(index.timeline.is_none());
        assert_eq!(index.timeline_target.as_ref().unwrap().1, 2);
        latest.entries.remove(4);
        latest.revision += 1;
        index.observe_tracked(&latest);
        assert!(index.timeline_target.is_none());
        assert_eq!(index.reviewed["src/a.rs"].id, 3);
        assert_eq!(index.picks[0].target, "src/a.rs:22");
        assert_eq!(index.filter, "preserved");
    }

    #[test]
    fn mark_and_advance_keeps_the_current_and_next_evidence_together() {
        let shown = Snapshot {
            root: "/work".into(),
            entries: vec![reference(4, "a.rs"), reference(2, "b.rs")],
            ..Default::default()
        };
        let mut index = Index::default();
        index.refresh(&shown);
        index
            .change_action(0, ChangeAction::NextUnread, &shown, &shown)
            .unwrap();
        for i in 0..2 {
            let mut latest = shown.clone();
            latest.revision += 1;
            latest.entries[i].details.push('+');
            assert!(index
                .change_action(0, ChangeAction::MarkAndAdvance, &shown, &latest)
                .is_err());
            assert!(index.reviewed.is_empty());
        }
        assert!(matches!(
            index.change_action(0, ChangeAction::MarkAndAdvance, &shown, &shown),
            Ok(Some(Action::Locate(4)))
        ));
        assert!(index
            .change_action(0, ChangeAction::MarkAndAdvance, &shown, &shown)
            .is_err());
        assert_eq!(index.reviewed.len(), 1);
        assert_eq!(index.reviewed["b.rs"].id, 2);
        assert!(index.next_after_mark().is_none());
        assert!(index
            .change_action(1, ChangeAction::MarkAndAdvance, &shown, &shown)
            .unwrap()
            .is_none());
        assert_eq!(index.next_unread(), None);
        assert_eq!(index.reviewing.as_ref().unwrap().0, "a.rs");
    }

    #[test]
    fn narrow_popup_navigates_without_closing_and_routes_the_selected_message() {
        let state = Snapshot {
            root: "/work".into(),
            entries: vec![
                Entry {
                    kind: "user".into(),
                    item_type: "userMessage".into(),
                    text: "修复".into(),
                    paths: vec![],
                    ..reference(56, "")
                },
                reference(41, "/work/src/demo.rs:18:4"),
                reference(2, "./src/demo.rs:6"),
                Entry {
                    kind: "user".into(),
                    item_type: "userMessage".into(),
                    text: "本轮无变更".into(),
                    paths: vec![],
                    ..reference(3, "")
                },
            ],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let id = egui::Id::new("files-test");
        let mut index = Index::default();
        let mut frame = |events, current: &Snapshot| {
            let mut action = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(260.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let button = ui.button("会话文件");
                    action = index
                        .show(ui, &button, id, current, true, || current.clone().into())
                        .unwrap();
                },
            );
            output.textures_delta.clear();
            (action, output)
        };
        let mut click_after = |label, count, paste: Option<&str>| {
            if !matches!(label, "标为已阅" | "撤销已阅" | "退出审查" | "返回时间线")
                && !egui::Popup::is_id_open(&ctx, id)
            {
                egui::Popup::open_id(&ctx, id);
                frame(vec![], &state);
            }
            if let Some(text) = paste {
                frame(vec![], &state);
                assert!(frame(vec![egui::Event::Paste(text.into())], &state)
                    .0
                    .is_none());
            }
            let (_, out) = frame(vec![], &state);
            let position = |name| {
                out.shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == name => {
                            let center = t.pos + t.galley.size() * 0.5;
                            assert!(s.clip_rect.contains(center) && center.x <= 260.0);
                            Some(center)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {name}"))
            };
            position(count);
            let pos = position(label);
            let event = |pressed| {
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
            frame(event(true), &state);
            let mut release = state.clone();
            if label == "整组审查 1" {
                // First change the selected patch mid-press, then issue a
                // new click while only an unrelated response streams in.
                release.revision += 1;
                release.entries[2].details.push_str("+ changed patch");
                assert!(frame(event(false), &release).0.is_none());
                assert!(egui::Popup::is_id_open(&ctx, id));
                frame(vec![], &release);
                frame(event(true), &release);
                release.revision += 1;
                release.entries.push(Entry {
                    kind: "assistant".into(),
                    item_type: "agentMessage".into(),
                    text: "streaming".into(),
                    paths: vec![],
                    ..reference(99, "")
                });
            }
            let (action, output) = frame(event(false), &release);
            if label == "返回时间线" {
                // The return link reopens the popup after this frame's popup
                // pass. Allow the same initial sizing pass as open_id above.
                assert!(egui::Popup::is_id_open(&ctx, id));
                frame(vec![], &state);
            }
            if label == "复制审查清单" {
                assert!(output.platform_output.commands.iter().any(|command| matches!(
                    command, egui::OutputCommand::CopyText(text)
                    if text.contains("- [ ] `src/demo.rs`") && text.contains("      验证\n      分页")
                )));
            }
            action
        };
        assert!(click_after("批注", "有批注 0", None).is_none());
        assert!(click_after("保存批注", "5 / 2000", Some("验证\n分页")).is_none());
        assert!(click_after("有批注 1", "追加批注 · 1", None).is_none());
        assert!(click_after("复制审查清单", "编辑批注", Some("分页")).is_none());
        assert!(egui::Popup::is_id_open(&ctx, id));
        assert!(matches!(
            click_after("下一未阅", "全索引", None),
            Some(Action::Locate(2))
        ));
        assert!(!egui::Popup::is_id_open(&ctx, id));
        assert!(click_after("标为已阅", "src/demo.rs", None).is_none());
        assert!(click_after("撤销已阅", "下一未阅", None).is_none());
        assert!(click_after("退出审查", "标为已阅", None).is_none());
        let mut click = |label, count| click_after(label, count, None);
        assert!(matches!(
            click("追加批注 · 1", "编辑批注"),
            Some(Action::Notes)
        ));
        assert!(click("编辑批注", "看变更").is_none());
        assert!(click("取消", "5 / 2000").is_none());
        assert!(click("编辑批注", "有批注 1").is_none());
        assert!(click("清除批注", "保存批注").is_none());
        assert!(click("全部", "有批注 0").is_none());
        assert!(click("→", "2 / 2").is_none());
        assert!(click("←", "2 / 2").is_none());
        assert!(egui::Popup::is_id_open(&ctx, id));
        assert!(click("←", "1 / 2").is_none());
        assert!(click("选择", "1 / 2").is_none());
        assert!(click("→", "1 / 2").is_none());
        assert!(click("仅已选", "2 / 2").is_none());
        assert!(matches!(
            click("看变更", "已阅 0 / 1"),
            Some(Action::Locate(2))
        ));
        assert!(click("未阅", "src/demo.rs:18:4").is_none());
        assert!(egui::Popup::is_id_open(&ctx, id));
        assert!(click("待审查", "已阅 1 / 1").is_none());
        assert!(click("仅变更", "选中匹配 +0").is_none());
        assert!(click("已阅", "已阅 1 / 1").is_none());
        assert!(click("待审查", "已阅 0 / 1").is_none());
        assert!(click("仅已选", "2 / 2").is_none());
        assert!(matches!(
            click("定位原文", "src/demo.rs:18:4"),
            Some(Action::Locate(41))
        ));
        assert!(matches!(
            click("审查草稿", "src/demo.rs:18:4"),
            Some(Action::Batch { review: true })
        ));
        assert!(click("移除", "src/demo.rs:18:4").is_none());
        assert!(click("仅变更", "仅已选").is_none());
        assert!(click("选中匹配 +1", "2 / 2").is_none());
        assert!(matches!(
            click("插入已选", "已选 1 / 32"),
            Some(Action::Batch { review: false })
        ));
        assert!(click("清空", "已选 1 / 32").is_none());
        assert!(click("插入已选", "已选 0 / 32").is_none());
        assert!(click("本轮变更", "仅变更").is_none());
        assert!(click("全部", "选中匹配 +0").is_none());
        assert!(click("←", "2 / 2").is_none());
        assert!(matches!(
            click("定位原文", "1 / 2"),
            Some(Action::Locate(41))
        ));
        assert!(
            matches!(click("预览", "1 / 2"), Some(Action::Preview(target)) if target == "src/demo.rs:18:4")
        );
        assert!(
            matches!(click("插入路径", "1 / 2"), Some(Action::Insert(path)) if path == "src/demo.rs")
        );
        assert!(click("→", "1 / 2").is_none());
        assert!(matches!(
            click("定位原文", "2 / 2"),
            Some(Action::Locate(2))
        ));
        assert!(click("按提问", "仅变更").is_none());
        assert!(matches!(
            click("定位变更", "第 1 问 · 1 个文件"),
            Some(Action::Locate(2))
        ));
        assert!(!egui::Popup::is_id_open(&ctx, id));
        assert!(click("返回时间线", "第 1 问 · src/demo.rs").is_none());
        assert!(egui::Popup::is_id_open(&ctx, id));
        assert!(matches!(click("看提问", "修复"), Some(Action::Locate(56))));
        assert!(click("返回时间线", "第 1 问 · 提问原文").is_none());
        assert!(matches!(
            click("整组审查 1", "修复"),
            Some(Action::ReviewQuestion(QuestionReview::All(56)))
        ));
        assert!(index.reviewing.is_none());
    }

    #[test]
    fn index_is_bounded_and_never_uses_unsafe_or_ambiguous_destinations() {
        let root = Path::new("/work");
        for raw in [
            "/other/file.rs",
            "../secret.rs",
            "dir/../secret.rs",
            ".git/config",
            "/work/.git/HEAD",
            "https://example.com/remote.rs",
            "src/%2e%2e/example.rs",
            "src/ file.rs",
            "src/.:2",
            "src/:2",
            "s\u{fffd}rc/file.rs",
            "file:///work/src/demo.rs",
            "//work/src/demo.rs",
            "./~/other.rs",
            "/work/~/other.rs",
            "bad\0name.rs",
            "x\rname.rs",
            "x\u{202e}name.rs",
            "x\u{200b}name.rs",
            "x\u{fff9}name.rs",
            "x\u{fffb}name.rs",
            "bad\\name.rs",
            " bad.rs",
            "bad.rs:0",
            "bad.rs:9999999999999",
            "bad.rs?",
            "src/a.rs:1:2:3",
        ] {
            assert!(local_target(root, raw).is_none(), "{raw:?}");
        }
        assert_eq!(
            local_target(root, "/work/docs/Read Me.md:4").as_deref(),
            Some("docs/Read Me.md:4")
        );
        let mut index = Index::default();
        let state = Snapshot {
            root: "/work".into(),
            entries: (1..=140)
                .map(|id| reference(id, &format!("src/{id}.rs")))
                .collect(),
            ..Default::default()
        };
        index.refresh(&state);
        assert_eq!(index.files.len(), CAPACITY);
        assert!(index.truncated);
        assert_eq!(index.files.first().unwrap().current().id, 140);
    }
}
