//! 历史命令选择器：跨重启持久化命令的模糊搜索浮层（Ctrl+Shift+H 打开）。
//!
//! 记录与检索都建立在家族共享的 `jterm_core::command_history` JSONL 索引上
//! （与 anvil/forge/frost 同名配置键、同文件格式），因此几个兄弟终端可以
//! 指向同一份历史文件。Enter 只把选中的命令回填到活动 pane 的提示符，
//! 从不执行。
use crate::review_text::{
    bound_input_line, canonical_text, contains_spoofing_or_replacement, lowercase_key,
};
#[path = "../vendor/history_age.rs"]
#[allow(
    dead_code,
    reason = "The common history helper also serves other terminal hosts"
)]
pub(crate) mod history_age;
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use jterm_core::command_history::{self, CommandHistoryRecord};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static NEXT_HISTORY_OPENING: AtomicU64 = AtomicU64::new(0);

fn next_history_opening() -> u64 {
    NEXT_HISTORY_OPENING
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("history picker opening identity exhausted")
}

/// 最近有效的执行记录数上限，包含在不同目录或时间重复运行的命令。
pub const PICKER_MAX_ENTRIES: usize = 2_000;
// Match the private framing limits in jterm_core::command_history. The
// physical line length includes its terminating LF (and CR for CRLF).
const HISTORY_TAIL_BYTES: u64 = 4 * 1024 * 1024;
const HISTORY_LINE_BYTES: usize = 1024 * 1024;

// Bound dynamic-programming work rather than only the source byte count.
// Skim's linear fallback preserves full-input membership and smart case; only
// expensive long-input ranking changes. Bytes conservatively bound scalars.
const MAX_HISTORY_FUZZY_WORK: usize = 64 * 1024;
// A single short scoring window per edit, separate from the snapshot keys.
const MAX_HISTORY_WINDOW_BYTES: usize = 256;

fn use_linear_history_match(haystack: &str, query: &str) -> bool {
    haystack.len().saturating_mul(query.len()) > MAX_HISTORY_FUZZY_WORK
}

// Skim 0.3.7 resets row 0 of its two-row scratch matrix. A stale
// consecutive bonus in row 1 can survive the first pass only in a
// column matching the first pattern character. It can affect a later
// score only when we read that column in row 1 after a match in row 0:
// an even-numbered pattern character followed by another character.
// E.g. scoring "_aab" before "aab" for "aab" can raise 71 to 74.
fn history_can_share_scores(pattern: &str, sensitive: bool) -> bool {
    let mut chars = pattern.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let _ = chars.next_back(); // The final match cannot feed a later score.
    !chars.step_by(2).any(|c| {
        if sensitive {
            c == first
        } else {
            c.eq_ignore_ascii_case(&first)
        }
    })
}

/// 每页最多展示的条数。键盘选择、鼠标点击和回填使用同一页的索引。
pub const MAX_RESULTS: usize = 15;
/// 与共享历史文件的写入方保持一致：`jterm_core::command_history` 的
/// `MAX_CWD_BYTES`（jterm_core/src/command_history.rs:31）是 16 KiB，forge 的
/// 读取侧用的也是同一个数。核心没有导出这个常量，所以这里照抄并注明出处。
///
/// 之前这里是 4 KiB：ember 在写入前用 `sanitized_cwd` 过滤，于是深层目录里
/// 完成的命令被静默地写成 `cwd: None`（永久丢失，没有任何提示），读取时又把
/// 兄弟终端写进来的 4–16 KiB cwd 抹掉，连按目录模糊召回都找不到。
const MAX_HISTORY_CWD_BYTES: usize = 16 * 1024;

/// 共享历史文件里一条命令的上限，取自核心自己的写入契约：
/// `jterm_core::command_history` 的 `MAX_COMMAND_BYTES` 就是
/// `review_input::MAX_REVIEW_INPUT_BYTES`（256 KiB），这个常量是导出的，
/// 所以这里直接引用而不是再抄一份数字。
///
/// 之前这里用的是 ember 自己的 64 KiB（`review_text::MAX_HISTORY_COMMAND_BYTES`，
/// 那是 OSC 133 重放通道的预算，不是共享文件的）：兄弟终端写进来的
/// 64 KiB–256 KiB 命令是合法记录，读取侧却把它们整条丢掉——既不显示也不
/// 参与模糊匹配，用户只会看到历史里少了几条，没有任何提示。
pub(crate) const MAX_SHARED_HISTORY_COMMAND_BYTES: usize =
    jterm_core::review_input::MAX_REVIEW_INPUT_BYTES;
pub(crate) const MAX_HISTORY_QUERY_BYTES: usize = jterm_core::workflows::MAX_PICKER_QUERY_BYTES;

/// 把一条 OSC 133 重建的命令行修剪并校验为可持久化文本。返回 `None` 表示
/// 不应写入历史：空白命令，或含换行/控制字符的重建文本（例如 heredoc 的
/// 多行命令）——家族的 review-only 历史格式拒绝控制字符，这类文本也无法
/// 安全地回填到提示符。
pub fn sanitized_command(command: &str) -> Option<&str> {
    let trimmed = command.trim_matches(' ');
    crate::review_text::validate_single_line(trimmed, MAX_SHARED_HISTORY_COMMAND_BYTES).ok()
}

fn valid_recorded_cwd(cwd: &str) -> bool {
    cwd.len() <= MAX_HISTORY_CWD_BYTES
        && !cwd.chars().any(char::is_control)
        && !jterm_core::review_input::contains_visual_spoofing(cwd)
}

pub fn sanitized_cwd(cwd: &str) -> Option<&str> {
    (valid_recorded_cwd(cwd) && !cwd.contains('\u{fffd}')).then_some(cwd)
}

/// 行展示的单行截断（按字符计，避免超长命令把浮层撑成多行）。只影响显示；
/// 回填到提示符的始终是完整命令文本。
pub fn display_command(command: &str) -> String {
    const MAX_DISPLAY_CHARS: usize = 120;
    if command.len() > MAX_SHARED_HISTORY_COMMAND_BYTES {
        return "(command omitted: exceeds review limit)".to_string();
    }
    crate::review_text::visible_bounded_chars(command, 4 * 1024, MAX_DISPLAY_CHARS)
}

/// Background result, including source identity so a changed configuration
/// cannot publish the previous file into a newly opened picker.
#[derive(Default)]
pub struct HistoryLibrary {
    pub path: Option<PathBuf>,
    pub records: Vec<CommandHistoryRecord>,
    pub error: Option<String>,
    pub tail_truncated: bool,
}

impl HistoryLibrary {
    pub fn load(path: PathBuf) -> Self {
        let result = command_history::prepare_path(&path, false)
            .and_then(|()| crate::persistence_file::open_owned_regular(&path))
            .and_then(|mut file| {
                let len = file.metadata()?.len();
                read_history_runs(&mut file, len)
            });
        let mut loaded = Self {
            path: Some(path),
            ..Self::default()
        };
        match result {
            Ok(recent) => {
                loaded.records = recent.records;
                loaded.tail_truncated = recent.tail_truncated;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => loaded.error = Some(error.to_string()),
        }
        loaded
    }
}

fn decode_history_run(line: &[u8]) -> Option<CommandHistoryRecord> {
    if line.len() > HISTORY_LINE_BYTES || !line.ends_with(b"\n") {
        return None;
    }
    let mut row: CommandHistoryRecord =
        serde_json::from_str(std::str::from_utf8(line).ok()?).ok()?;
    // Match the writer's checks on the original bytes before trimming.
    crate::review_text::validate_single_line(&row.command, MAX_SHARED_HISTORY_COMMAND_BYTES)
        .ok()?;
    if let Some(cwd) = &row.cwd {
        if !valid_recorded_cwd(cwd) {
            return None;
        }
        // The shared format permits a lossy path. Keep the command but
        // never show or filter by an ambiguous directory.
        if cwd.contains('\u{fffd}') {
            row.cwd = None;
        }
    }
    Some(row)
}

// The shared read_recent_with_status API deduplicates by command text before
// returning results. The picker needs each run's cwd, status and timestamp
// until after filtering, so read the same bounded JSONL tail directly.
fn read_history_runs(
    file: &mut (impl Read + Seek),
    len: u64,
) -> io::Result<command_history::RecentHistory> {
    let tail_truncated = len > HISTORY_TAIL_BYTES;
    // One extra byte can prove the first in-window line starts after an LF.
    let lower = len.saturating_sub(HISTORY_TAIL_BYTES + 1);
    let mut offset = len;
    let mut buffer = Vec::new();
    let mut records = Vec::new();
    while offset > lower && records.len() < PICKER_MAX_ENTRIES {
        // Grow geometrically across long records. A short read after a
        // concurrent truncation must fail the snapshot, never publish a mix.
        let carry = buffer.len();
        let count = (offset - lower).min(carry.max(64 * 1024) as u64) as usize;
        offset -= count as u64;
        file.seek(SeekFrom::Start(offset))?;
        buffer.resize(count + carry, 0);
        buffer.copy_within(..carry, count);
        file.read_exact(&mut buffer[..count])?;

        // Only the beginning of a full file needs no preceding separator.
        // Defer the left fragment until a subsequent read proves its start.
        let keep = if offset == 0 && !tail_truncated {
            0
        } else {
            buffer[..count]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(buffer.len(), |i| i + 1)
        };
        let remaining = PICKER_MAX_ENTRIES - records.len();
        records.extend(
            buffer[keep..]
                .split_inclusive(|&byte| byte == b'\n')
                .rev()
                .filter_map(decode_history_run)
                .take(remaining),
        );
        buffer.truncate(keep);
        if keep > HISTORY_LINE_BYTES || !buffer.ends_with(b"\n") {
            buffer.clear();
        }
    }
    Ok(command_history::RecentHistory {
        records,
        tail_truncated,
    })
}

fn sanitize_entries(entries: &mut Vec<CommandHistoryRecord>) {
    entries.retain_mut(|record| {
        let Some(command) = sanitized_command(&record.command) else {
            return false;
        };
        if command.len() != record.command.len() {
            record.command = command.to_string();
        }
        if record
            .cwd
            .as_deref()
            .is_some_and(|cwd| sanitized_cwd(cwd).is_none())
        {
            record.cwd = None;
        }
        true
    });
}

#[derive(PartialEq, Eq)]
struct ExitFilter {
    exclude: bool,
    codes: Vec<std::ops::RangeInclusive<i32>>,
}

impl ExitFilter {
    // The shared JSONL format stores signed i32 statuses. Skip a leading
    // minus when looking for the separator, so -3--1 is a valid interval.
    fn range(value: &str) -> Option<std::ops::RangeInclusive<i32>> {
        if value.contains('+') {
            return None;
        }
        let start = usize::from(value.starts_with('-'));
        if let Some(separator) = value[start..].find('-') {
            let (left, right) = value.split_at(start + separator);
            let low = left.parse::<i32>().ok()?;
            let high = right[1..].parse::<i32>().ok()?;
            (low <= high).then_some(low..=high)
        } else {
            let code = value.parse::<i32>().ok()?;
            Some(code..=code)
        }
    }

    fn matches(&self, code: i32) -> bool {
        self.exclude != self.codes.iter().any(|range| range.contains(&code))
    }
}

#[derive(PartialEq, Eq)]
struct RunFilter {
    exclude: bool,
    range: std::ops::RangeInclusive<usize>,
}

impl RunFilter {
    fn parse(value: &str, exclude: bool) -> Option<Self> {
        let count = |text: &str| {
            if !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let n = text.parse::<usize>().ok()?;
            (1..=PICKER_MAX_ENTRIES).contains(&n).then_some(n)
        };
        let range = if let Some(min) = value.strip_suffix('+') {
            count(min)?..=PICKER_MAX_ENTRIES
        } else if let Some((min, max)) = value.split_once('-') {
            count(min)?..=count(max)?
        } else {
            let n = count(value)?;
            n..=n
        };
        (!range.is_empty()).then_some(Self { exclude, range })
    }

    fn matches(&self, runs: usize) -> bool {
        self.exclude != self.range.contains(&runs)
    }
}

#[derive(Clone, Copy, Default)]
struct RunCounts {
    success: usize,
    failed: usize,
}

impl RunCounts {
    fn total(self) -> usize {
        self.success + self.failed
    }

    fn mixed(self) -> bool {
        self.success != 0 && self.failed != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Mixed,
    Recovered,
    Regressed,
    Success,
    Failed,
}

impl Outcome {
    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("mixed") || value == "混合" {
            Some(Self::Mixed)
        } else if value.eq_ignore_ascii_case("recovered") || value == "已恢复" {
            Some(Self::Recovered)
        } else if value.eq_ignore_ascii_case("regressed") || value == "再失败" {
            Some(Self::Regressed)
        } else if value.eq_ignore_ascii_case("success") || value == "全成功" {
            Some(Self::Success)
        } else if value.eq_ignore_ascii_case("failed") || value == "全失败" {
            Some(Self::Failed)
        } else {
            None
        }
    }

    fn matches(self, counts: RunCounts, latest_success: bool) -> bool {
        match self {
            Self::Mixed => counts.mixed(),
            Self::Recovered => counts.mixed() && latest_success,
            Self::Regressed => counts.mixed() && !latest_success,
            Self::Success => counts.failed == 0,
            Self::Failed => counts.success == 0,
        }
    }
}

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

fn age_ms(opened_at_ms: Option<u64>, record: &CommandHistoryRecord) -> Option<u64> {
    opened_at_ms?.checked_sub(record.end_time_ms?)
}

fn duration_ms(value: &str) -> Option<u64> {
    history_age::duration_ms(value)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HistoryField {
    Command,
    Directory,
    DirectoryTree,
}

// Match recorded Linux paths lexically. Never resolve an old command's
// directory on disk or infer where ".." would have led through a symlink.
fn absolute_history_path(value: &str) -> Option<&Path> {
    let path = Path::new(value);
    (path.is_absolute()
        && !path
            .components()
            .any(|part| part == std::path::Component::ParentDir))
    .then_some(path)
}

#[derive(PartialEq, Eq)]
struct FieldFilter {
    field: HistoryField,
    exclude: bool,
    literal: String,
}

impl FieldFilter {
    // Use the same paired delimiters as Quick Select. Backslashes stay
    // literal, including a trailing separator in a quoted Windows path.
    fn value(input: &str) -> Option<(&str, &str)> {
        let first = input.chars().next()?;
        let close = match first {
            '"' => Some('"'),
            '“' => Some('”'),
            '「' => Some('」'),
            '『' => Some('』'),
            _ => None,
        };
        let (literal, tail) = if let Some(close) = close {
            let (literal, tail) = input[first.len_utf8()..].split_once(close)?;
            if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
                return None;
            }
            (literal, tail)
        } else {
            let end = input.find(char::is_whitespace).unwrap_or(input.len());
            let (literal, tail) = input.split_at(end);
            if literal.contains(['"', '“', '”', '「', '」', '『', '』']) {
                return None;
            }
            (literal, tail)
        };
        (!literal.trim().is_empty() && !contains_spoofing_or_replacement(literal))
            .then_some((literal, tail))
    }

    fn matches(&self, record: &CommandHistoryRecord) -> bool {
        let hit = match self.field {
            HistoryField::Command => record.command.contains(&self.literal),
            HistoryField::Directory => record
                .cwd
                .as_deref()
                .is_some_and(|cwd| cwd.contains(&self.literal)),
            HistoryField::DirectoryTree => record
                .cwd
                .as_deref()
                .and_then(absolute_history_path)
                .is_some_and(|cwd| cwd.starts_with(&self.literal)),
        };
        self.exclude != hit
    }
}

enum FilterKey {
    Field { field: HistoryField, exclude: bool },
    Exit { exclude: bool },
    Runs { exclude: bool },
    Outcome { exclude: bool },
    Within,
    Older,
    InvalidAge,
}

#[derive(Default, PartialEq, Eq)]
struct HistoryFilters {
    exits: Vec<ExitFilter>,
    fields: Vec<FieldFilter>,
    runs: Vec<RunFilter>,
    outcomes: Vec<(Outcome, bool)>,
    within_ms: Option<u64>,
    older_ms: Option<u64>,
}

impl HistoryFilters {
    fn prefix(text: &str) -> Option<(FilterKey, &str)> {
        let (key, value) = text.split_once([':', '：'])?;
        let kind = if key.starts_with('-') && history_age::is_key(key) {
            FilterKey::InvalidAge
        } else if key.eq_ignore_ascii_case("within") || key == "近" {
            FilterKey::Within
        } else if key.eq_ignore_ascii_case("older") || key == "早于" {
            FilterKey::Older
        } else {
            let name = key.strip_prefix('-').unwrap_or(key);
            let exclude = key.starts_with('-');
            if name.eq_ignore_ascii_case("exit") || name == "退出码" {
                FilterKey::Exit { exclude }
            } else if name.eq_ignore_ascii_case("runs") || name == "次数" {
                FilterKey::Runs { exclude }
            } else if name.eq_ignore_ascii_case("outcome") || name == "结果" {
                FilterKey::Outcome { exclude }
            } else if name.eq_ignore_ascii_case("cmd") || name == "命令" {
                FilterKey::Field {
                    field: HistoryField::Command,
                    exclude,
                }
            } else if name.eq_ignore_ascii_case("cwd") || name == "目录" {
                FilterKey::Field {
                    field: HistoryField::Directory,
                    exclude,
                }
            } else if name.eq_ignore_ascii_case("under") || name == "目录树" {
                FilterKey::Field {
                    field: HistoryField::DirectoryTree,
                    exclude,
                }
            } else {
                return None;
            }
        };
        Some((kind, value))
    }

    // Only consecutive leading filters are special. The remaining text,
    // including spaces and literal filter strings, uses the existing scorer.
    fn parse(query: &str) -> Result<(Self, &str), &'static str> {
        const BAD_EXIT: &str = "Invalid exit filter. Try exit:0 or exit:1,126-130";
        const BAD_RUNS: &str = "Use counts from 1 to 2000, e.g. runs:3, runs:2-5 or runs:3+";
        const BAD_OUTCOME: &str = "Use outcome:mixed, recovered, regressed, success or failed";
        const BAD_AGE: &str = "Invalid age filter. Try within:30m, within:24h or older:7d";
        const BAD_FIELD: &str =
            r#"Try cmd:git, cwd:app or under:"/work/My App" with paired quotes."#;
        let mut filters = Self::default();
        let mut seen_fields = std::collections::HashSet::new();
        let mut rest = query;
        while let Some((key, values)) = Self::prefix(rest.trim_start()) {
            let (value, tail) = if matches!(key, FilterKey::Field { .. }) {
                FieldFilter::value(values).ok_or(BAD_FIELD)?
            } else {
                values.split_at(values.find(char::is_whitespace).unwrap_or(values.len()))
            };
            match key {
                FilterKey::InvalidAge => return Err(BAD_AGE),
                FilterKey::Field { field, exclude } => {
                    if field == HistoryField::DirectoryTree
                        && absolute_history_path(value).is_none()
                    {
                        return Err("Use an absolute path without '..', e.g. under:/work");
                    }
                    // Validate before deduplication. Repeated tokens, including
                    // aliases and quoted forms, must not repeatedly scan each
                    // full command in the history window.
                    if seen_fields.insert((field, exclude, value)) {
                        filters.fields.push(FieldFilter {
                            field,
                            exclude,
                            literal: value.to_owned(),
                        });
                    }
                }
                FilterKey::Exit { exclude } => {
                    let mut codes = value
                        .split([',', '，', '、'])
                        .map(ExitFilter::range)
                        .collect::<Option<Vec<_>>>()
                        .ok_or(BAD_EXIT)?;
                    // Comma-separated alternatives are unordered, but each
                    // separate exit token must still enforce its own group.
                    codes.sort_unstable_by_key(|range| (*range.start(), *range.end()));
                    codes.dedup();
                    let filter = ExitFilter { exclude, codes };
                    if !filters.exits.contains(&filter) {
                        filters.exits.push(filter);
                    }
                }
                FilterKey::Runs { exclude } => {
                    let filter = RunFilter::parse(value, exclude).ok_or(BAD_RUNS)?;
                    if !filters.runs.contains(&filter) {
                        filters.runs.push(filter);
                    }
                }
                FilterKey::Outcome { exclude } => {
                    let filter = (Outcome::parse(value).ok_or(BAD_OUTCOME)?, exclude);
                    if !filters.outcomes.contains(&filter) {
                        filters.outcomes.push(filter);
                    }
                }
                FilterKey::Within => {
                    let ms = duration_ms(value).ok_or(BAD_AGE)?;
                    filters.within_ms = Some(filters.within_ms.unwrap_or(ms).min(ms));
                }
                FilterKey::Older => {
                    let ms = duration_ms(value).ok_or(BAD_AGE)?;
                    filters.older_ms = Some(filters.older_ms.unwrap_or(ms).max(ms));
                }
            }
            rest = tail.trim_start();
        }
        Ok((filters, rest))
    }

    fn matches_metadata(&self, record: &CommandHistoryRecord, opened_at_ms: Option<u64>) -> bool {
        if self.within_ms.is_some() || self.older_ms.is_some() {
            let Some(age) = age_ms(opened_at_ms, record) else {
                return false;
            };
            // The exact cutoff belongs to within, never to older.
            if self.within_ms.is_some_and(|limit| age > limit)
                || self.older_ms.is_some_and(|limit| age <= limit)
            {
                return false;
            }
        }
        self.exits
            .iter()
            .all(|filter| filter.matches(record.exit_code))
    }

    fn matches_group(&self, counts: RunCounts, latest_success: bool) -> bool {
        self.runs
            .iter()
            .all(|filter| filter.matches(counts.total()))
            && self
                .outcomes
                .iter()
                .all(|&(outcome, exclude)| outcome.matches(counts, latest_success) != exclude)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryIntent {
    Refresh,
    Fill,
    Copy,
    CopyDirectory { revision: u64, index: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grouping {
    All,
    Unique,
    Frequent,
}

// The same total order drives page partitioning and selection after refresh.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RankedHit {
    frequency: Reverse<usize>,
    score: Reverse<i64>,
    index: usize,
}

// Retain only changed search text and never more than this many bytes per
// picker. Larger keys still participate in full, using a temporary value.
const MAX_HISTORY_KEY_BYTES: usize = 256 * 1024;

#[derive(Default)]
enum HistoryKey {
    #[default]
    Unknown,
    Original,
    Changed(Box<str>),
}

impl HistoryKey {
    fn changed(
        &mut self,
        text: &str,
        transform: fn(&str) -> Cow<'_, str>,
        used: &mut usize,
    ) -> Option<Cow<'_, str>> {
        if matches!(self, Self::Unknown) {
            *self = match transform(text) {
                Cow::Borrowed(_) => Self::Original,
                Cow::Owned(key) if key.len() <= MAX_HISTORY_KEY_BYTES - *used => {
                    *used += key.len();
                    Self::Changed(key.into_boxed_str())
                }
                Cow::Owned(key) => return Some(Cow::Owned(key)),
            };
        }
        match self {
            Self::Changed(key) => Some(Cow::Borrowed(key)),
            _ => None,
        }
    }
}

#[derive(Default)]
struct HistoryGroups {
    // Stable across filter edits. Hash each (possibly long) command and
    // directory at most once per snapshot, on the first fuzzy or grouped view.
    ids: Vec<usize>,
    // One NFC and one optional lowercase transformation per raw group.
    // Invalidated together with ids on a changed library snapshot.
    keys: Vec<[HistoryKey; 2]>,
    key_bytes: usize,
    // Only the newest eligible record of a group has a nonzero count.
    counts: Vec<RunCounts>,
    // Each eligible occurrence points to that record. Keeping membership
    // also caches the latest outcome via the representative's exit code.
    representatives: Vec<Option<usize>>,
    #[cfg(test)]
    count_passes: usize,
}

impl HistoryGroups {
    fn ensure_ids(&mut self, entries: &[CommandHistoryRecord]) {
        if !self.ids.is_empty() {
            return;
        }
        let mut groups = std::collections::HashMap::with_capacity(entries.len());
        self.ids
            .extend(entries.iter().enumerate().map(|(i, entry)| {
                let key = (entry.command.as_str(), entry.cwd.as_deref());
                *groups.entry(key).or_insert(i)
            }));
    }

    fn count_matches(
        &mut self,
        entries: &[CommandHistoryRecord],
        mut eligible: impl FnMut(usize) -> bool,
    ) {
        if !self.counts.is_empty() {
            return;
        }
        #[cfg(test)]
        {
            self.count_passes += 1;
        }
        let mut newest = vec![None; self.ids.len()];
        self.counts.resize(self.ids.len(), RunCounts::default());
        self.representatives.clear();
        for (i, &group) in self.ids.iter().enumerate() {
            let member = eligible(i).then(|| *newest[group].get_or_insert(i));
            self.representatives.push(member);
            if let Some(representative) = member {
                if entries[i].exit_code == 0 {
                    self.counts[representative].success += 1;
                } else {
                    self.counts[representative].failed += 1;
                }
            }
        }
    }
}

/// 历史选择器状态。`entries` 最新在前（`read_recent` 的顺序），在打开浮层
/// 时加载一次；期间新完成的命令会在下一次打开时出现。
pub struct HistoryPickerState {
    opening_id: u64,
    // One clock reading per opening keeps pagination and refreshes stable.
    opened_at_ms: Option<u64>,
    target_session_id: Option<String>,
    source_path: Option<PathBuf>,
    library_revision: u64,
    library_value: Option<Arc<HistoryLibrary>>,
    loading: bool,
    load_error: Option<String>,
    tail_truncated: bool,
    query: String,
    query_buffer: String,
    // Scores belong to the fuzzy suffix alone. A malformed filter hides
    // all rows without discarding the last valid candidate set.
    fuzzy_query: String,
    filters: Result<HistoryFilters, &'static str>,
    /// 当前过滤结果中的高亮位置。
    pub selected: usize,
    /// 是否需要聚焦搜索框（egui 文本框在浮层打开后的第一帧取焦）。
    pub needs_focus: bool,
    entries: Vec<CommandHistoryRecord>,
    // Keep every matching index, including rows outside the visible top 15.
    // A longer query can promote any of them without reviving a non-match.
    candidates: Vec<(i64, usize)>,
    // Filter/page changes reuse scores, even for very long commands.
    failed_only: bool,
    mixed_only: bool,
    grouping: Grouping,
    current_directory: Option<String>,
    directory_only: bool,
    // Indexed in source order, independent of query, rank and page.
    groups: HistoryGroups,
    in_directory: Vec<bool>,
    // Literal scans over long commands are independent of rank, age and
    // status. Cache only candidates actually examined for these fields.
    field_hits: Vec<Option<bool>>,
    ranked: Vec<RankedHit>,
    page_start: usize,
    results: Vec<usize>,
    scroll_to_selected: bool,
    intent: Option<HistoryIntent>,
    pub(crate) viewport: crate::command_palette::viewport::Viewport,
    #[cfg(test)]
    rebuild_count: usize,
    #[cfg(test)]
    scored_rows: usize,
}

impl HistoryPickerState {
    pub fn new(mut entries: Vec<CommandHistoryRecord>) -> Self {
        let opened_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok());
        sanitize_entries(&mut entries);
        let mut state = Self {
            opening_id: next_history_opening(),
            opened_at_ms,
            target_session_id: None,
            source_path: None,
            library_revision: 0,
            library_value: None,
            loading: false,
            load_error: None,
            tail_truncated: false,
            query: String::new(),
            query_buffer: String::new(),
            fuzzy_query: String::new(),
            filters: Ok(HistoryFilters::default()),
            selected: 0,
            needs_focus: true,
            entries,
            candidates: Vec::new(),
            failed_only: false,
            mixed_only: false,
            grouping: Grouping::All,
            current_directory: None,
            directory_only: false,
            groups: HistoryGroups::default(),
            in_directory: Vec::new(),
            field_hits: Vec::new(),
            ranked: Vec::new(),
            page_start: 0,
            results: Vec::new(),
            scroll_to_selected: true,
            intent: None,
            viewport: Default::default(),
            #[cfg(test)]
            rebuild_count: 0,
            #[cfg(test)]
            scored_rows: 0,
        };
        state.rebuild_results(false);
        state
    }

    /// 从持久化索引加载最近的一段。读取是有界的（文件尾部窗口 + 条数上限），
    /// 文件缺失或损坏时得到一个空的选择器而不是错误。
    #[cfg(test)]
    pub fn load(path: &Path) -> Self {
        Self::new(HistoryLibrary::load(path.to_owned()).records)
    }

    pub fn with_target(mut self, target: String) -> Self {
        self.target_session_id = Some(target);
        self
    }

    pub fn target_session_id(&self) -> Option<&str> {
        self.target_session_id.as_deref()
    }

    fn age_label(&self, record: &CommandHistoryRecord) -> Option<String> {
        let age = age_ms(self.opened_at_ms, record)?;
        Some(if age >= DAY_MS {
            format!("{}d ago", age / DAY_MS)
        } else if age >= HOUR_MS {
            format!("{}h ago", age / HOUR_MS)
        } else if age >= MINUTE_MS {
            format!("{}m ago", age / MINUTE_MS)
        } else {
            "just now".into()
        })
    }

    fn counts_runs(&self, filters: &HistoryFilters) -> bool {
        self.unique_only()
            || self.mixed_only
            || !filters.runs.is_empty()
            || !filters.outcomes.is_empty()
    }

    /// Successes and failures for a grouped row on the current page.
    pub fn run_outcomes(&self, position: usize) -> Option<(usize, usize)> {
        if !self.unique_only() {
            return None;
        }
        let counts = self.groups.counts.get(*self.results.get(position)?)?;
        Some((counts.success, counts.failed))
    }

    pub fn row_detail(&self, position: usize) -> Option<String> {
        let index = *self.results.get(position)?;
        let age = self.age_label(&self.entries[index]);
        if !self.counts_runs(self.filters.as_ref().ok()?) {
            return age;
        }
        let count = self.groups.counts[self.groups.representatives[index]?].total();
        let mut detail = if count == 1 {
            "1 run".to_owned()
        } else {
            format!("{count} runs")
        };
        if let Some(age) = age {
            detail.push_str(" · ");
            detail.push_str(&age);
        }
        Some(detail)
    }

    /// Capture the opening pane's directory. Keep the original spelling,
    /// including significant spaces, without consulting the filesystem.
    pub fn with_current_directory(mut self, cwd: Option<String>) -> Self {
        let cwd = cwd.filter(|s| sanitized_cwd(s).is_some() && !s.trim().is_empty());
        if self.current_directory != cwd {
            self.current_directory = cwd;
            self.in_directory.clear();
            if self.directory_only {
                self.directory_only = self.current_directory.is_some();
                self.filter_changed();
            }
        }
        self
    }

    pub fn current_directory(&self) -> Option<&str> {
        self.current_directory.as_deref()
    }

    pub fn begin_loading(&mut self, path: PathBuf, revision: u64) {
        self.source_path = Some(path);
        self.library_revision = revision;
        self.loading = true;
        self.load_error = None;
        self.intent = None;
    }

    pub fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn tail_truncated(&self) -> bool {
        self.tail_truncated
    }

    pub fn library_revision(&self) -> u64 {
        self.library_revision
    }

    pub fn apply_library_snapshot(
        &mut self,
        snapshot: &jterm_core::workflows::RefreshSnapshot<HistoryLibrary>,
    ) -> bool {
        if snapshot.revision < self.library_revision
            || (!snapshot.loading
                && snapshot.error.is_none()
                && snapshot.value.path.as_deref() != self.source_path())
        {
            return false;
        }
        self.loading = snapshot.loading;
        if snapshot.loading {
            self.intent = None;
            return false;
        }
        self.load_error = snapshot
            .error
            .clone()
            .or_else(|| snapshot.value.error.clone());
        if snapshot.revision == self.library_revision {
            return false;
        }
        self.library_revision = snapshot.revision;
        if snapshot.value.path.as_deref() != self.source_path() {
            return false;
        }
        self.tail_truncated = snapshot.value.tail_truncated;
        let unchanged = self
            .library_value
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, &snapshot.value))
            || self.entries == snapshot.value.records;
        self.library_value = Some(Arc::clone(&snapshot.value));
        if unchanged {
            return true;
        }
        let selected = self
            .results
            .get(self.selected)
            .map(|&i| self.entries.swap_remove(i));
        // A refresh may remove the command an earlier Enter targeted.
        self.intent = None;
        self.groups = HistoryGroups::default();
        self.in_directory.clear();
        self.field_hits.clear();
        self.entries = snapshot.value.records.clone();
        sanitize_entries(&mut self.entries);
        self.rebuild_results(false);
        // A refresh can push the selected record across a page boundary.
        // Identical commands in different directories are distinct records.
        if let Some(hit) = selected.and_then(|record| {
            self.ranked.iter().copied().find(|hit| {
                let entry = &self.entries[hit.index];
                if self.unique_only() {
                    entry.command == record.command && entry.cwd == record.cwd
                } else {
                    entry == &record
                }
            })
        }) {
            let position = self.ranked.iter().filter(|&&other| other < hit).count();
            if position >= MAX_RESULTS {
                self.show_page(position / MAX_RESULTS * MAX_RESULTS);
            }
            self.selected = position % MAX_RESULTS;
        }
        true
    }

    /// 当前过滤结果（最多 [`MAX_RESULTS`] 条）。默认按模糊匹配分数降序；
    /// Frequent 模式优先比较符合条件的执行次数，同分时保留最新记录。
    pub fn filtered(&self) -> smallvec::SmallVec<[&CommandHistoryRecord; MAX_RESULTS]> {
        self.results
            .iter()
            .map(|index| &self.entries[*index])
            .collect()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Scope widget focus, scroll state and gestures to this opening.
    pub fn opening_id(&self) -> u64 {
        self.opening_id
    }

    /// egui edits a draft; sync it once after a real edit, never on idle frames.
    pub fn query_buffer_mut(&mut self) -> &mut String {
        &mut self.query_buffer
    }

    pub fn sync_query(&mut self) {
        let query = std::mem::take(&mut self.query_buffer);
        self.set_query(query);
    }

    /// Only a changed normalized query invalidates matching and navigation.
    pub fn set_query(&mut self, query: impl Into<String>) {
        let raw = query.into();
        let mut query = bound_input_line(&raw, MAX_HISTORY_QUERY_BYTES);
        if raw != query {
            // Even a long run of leading spaces can clip the entire prefix.
            if HistoryFilters::prefix(raw.trim_start()).is_some() {
                query = bound_input_line(raw.trim_start(), MAX_HISTORY_QUERY_BYTES);
            }
            if let Some((_, value)) = HistoryFilters::prefix(query.trim_start()) {
                // A clipped or rewritten filter can silently broaden the
                // search. Keep the edit visibly invalid until corrected.
                query.insert(query.len() - value.len(), '\u{fffd}');
                query = bound_input_line(&query, MAX_HISTORY_QUERY_BYTES);
            }
        }
        self.query_buffer.clone_from(&query);
        if self.query == query {
            return;
        }

        self.query = query;
        let (filters, fuzzy) = match HistoryFilters::parse(&self.query) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.filters = Err(error);
                self.groups.counts.clear();
                self.apply_filter();
                return;
            }
        };
        if self.filters.as_ref().ok() != Some(&filters) {
            let previous = self.filters.as_ref().ok();
            let fields_changed = previous.is_none_or(|old| old.fields != filters.fields);
            if fields_changed {
                self.field_hits.clear();
            }
            // runs: and outcome: consume the same group summary after row filters.
            if fields_changed
                || previous.is_none_or(|old| {
                    old.exits != filters.exits
                        || old.within_ms != filters.within_ms
                        || old.older_ms != filters.older_ms
                })
            {
                self.groups.counts.clear();
            }
            self.filters = Ok(filters);
        }
        // Only the fuzzy suffix is canonicalized. Appending a combining
        // mark can rewrite its last letter, so test the NFC prefix for reuse.
        let fuzzy = canonical_text(fuzzy);
        if self.fuzzy_query == fuzzy {
            self.apply_filter();
            return;
        }
        let extending = !self.fuzzy_query.is_empty() && fuzzy.starts_with(&self.fuzzy_query);
        self.fuzzy_query.clear();
        self.fuzzy_query.push_str(&fuzzy);
        self.rebuild_results(extending);
    }

    pub fn filter_error(&self) -> Option<&'static str> {
        self.filters.as_ref().err().copied()
    }

    fn rebuild_results(&mut self, extending: bool) {
        #[cfg(test)]
        {
            self.rebuild_count += 1;
            self.scored_rows = 0;
        }
        if self.fuzzy_query.is_empty() || contains_spoofing_or_replacement(&self.fuzzy_query) {
            self.candidates.clear();
            self.apply_filter();
            return;
        }
        if !extending {
            self.candidates.clear();
            self.candidates
                .extend((0..self.entries.len()).map(|index| (0, index)));
        }

        self.groups.ensure_ids(&self.entries);
        let query = self.fuzzy_query.as_str();
        // Skim's smart case only detects ASCII capitals.
        let sensitive = query.chars().any(char::is_uppercase);
        let matcher = || {
            let matcher = SkimMatcherV2::default();
            if sensitive {
                matcher.respect_case()
            } else {
                matcher.ignore_case()
            }
        };
        let linear_matcher = matcher().element_limit(1);
        // Keep scratch space local to this query. Folding final sigma can
        // change which characters repeat, so check the two keys separately.
        let shared = matcher();
        let reuse = history_can_share_scores(query, sensitive);
        let folded_query = (!sensitive).then(|| lowercase_key(query));
        let folded_reuse = folded_query
            .as_ref()
            .is_some_and(|key| history_can_share_scores(key, false));
        let mut previous = String::new();
        let mut previous_score = None;
        let mut score = |text: &str, pattern: &str, share: bool| {
            if use_linear_history_match(text, pattern) {
                return linear_matcher.fuzzy_match(text, pattern);
            }
            // No alignment can finish past the last occurrence of the
            // final character. Skim scores prefixes, with no trailing
            // penalty. Keep the original length for the work limit above.
            let last = pattern.chars().next_back()?;
            let offset = if sensitive || !last.is_ascii_alphabetic() {
                text.rfind(last)?
            } else {
                text.rfind(|ch: char| ch.eq_ignore_ascii_case(&last))?
            };
            let text = &text[..offset + last.len_utf8()];
            if share {
                return shared.fuzzy_match(text, pattern);
            }

            // No leading gap penalty. Retain one scalar of context for
            // word boundaries, camel case and the first-column bonus.
            let first = pattern.chars().next()?;
            let start = if sensitive || !first.is_ascii_alphabetic() {
                text.find(first)?
            } else {
                text.find(|ch: char| ch.eq_ignore_ascii_case(&first))?
            };
            let start = text[..start]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i);
            let text = &text[start..];
            // Repeated options or paths can produce identical score windows
            // even for different commands. Remember one short window per
            // query, never reusing its score for a different folded pattern.
            if text.len() > MAX_HISTORY_WINDOW_BYTES || pattern != query {
                return matcher().fuzzy_match(text, pattern);
            }
            if previous != text {
                previous.clear();
                previous.push_str(text);
                previous_score = matcher().fuzzy_match(text, pattern);
            }
            previous_score
        };
        // Reuse one join buffer per edit. Preserve the literal space between
        // command and cwd so a query can still match across the boundary.
        let mut joined = String::new();
        let mut score_row = |index: usize| {
            #[cfg(test)]
            {
                self.scored_rows += 1;
            }
            let record = &self.entries[index];
            let haystack = if let Some(cwd) = &record.cwd {
                joined.clear();
                joined.reserve(record.command.len() + 1 + cwd.len());
                joined.push_str(&record.command);
                joined.push(' ');
                joined.push_str(cwd);
                joined.as_str()
            } else {
                record.command.as_str()
            };
            if haystack.is_ascii() && !matches!(folded_query, Some(Cow::Owned(_))) {
                return score(haystack, query, reuse);
            }
            if self.groups.keys.is_empty() {
                self.groups
                    .keys
                    .resize_with(self.entries.len(), Default::default);
            }
            let [nfc, folded] = &mut self.groups.keys[index];
            let canonical = nfc.changed(haystack, canonical_text, &mut self.groups.key_bytes);
            let text = canonical.as_deref().unwrap_or(haystack);
            // Preserve Skim's case bonuses. Retry misses only when Unicode
            // lowercasing changes a key, charging the actual transformed size.
            score(text, query, reuse).or_else(|| {
                let pattern = folded_query.as_ref()?;
                let lower = folded.changed(text, lowercase_key, &mut self.groups.key_bytes);
                if lower.is_none() && matches!(pattern, Cow::Borrowed(_)) {
                    return None;
                }
                score(lower.as_deref().unwrap_or(text), pattern, folded_reuse)
            })
        };
        // Once indexed, reuse hits and misses within this edit only. Retain
        // every matching run so changing exit/age filters never needs a rescore.
        let mut scores = vec![None; self.groups.ids.len()];
        self.candidates.retain_mut(|(score, index)| {
            let id = self.groups.ids[*index];
            let Some(value) = *scores[id].get_or_insert_with(|| score_row(id)) else {
                return false;
            };
            *score = value;
            true
        });
        self.apply_filter();
    }

    fn apply_filter(&mut self) {
        self.viewport.reset(0.);
        if self.directory_copy_requested() {
            self.intent = None;
        }
        self.ranked.clear();
        // Equal (command, cwd) pairs have the same fuzzy score and Folder
        // membership. Neither a fuzzy edit nor Folder changes group counts.
        let grouped = self.unique_only();
        let frequent = self.frequent();
        let Ok(filters) = &self.filters else {
            self.show_page(0);
            return;
        };
        let count_runs = self.counts_runs(filters);
        if !filters.fields.is_empty() {
            self.field_hits.resize(self.entries.len(), None);
        }
        let mut eligible = |i: usize| {
            let record = &self.entries[i];
            (!self.failed_only || record.exit_code != 0)
                && filters.matches_metadata(record, self.opened_at_ms)
                && (filters.fields.is_empty()
                    || *self.field_hits[i].get_or_insert_with(|| {
                        filters.fields.iter().all(|field| field.matches(record))
                    }))
        };
        if count_runs {
            self.groups.ensure_ids(&self.entries);
            self.groups.count_matches(&self.entries, &mut eligible);
        }
        // Unique already groups by directory. Compare potentially deep paths
        // just once per source, regardless of query edits or filters.
        if self.directory_only && self.in_directory.is_empty() {
            self.in_directory.extend(
                self.entries
                    .iter()
                    .map(|entry| entry.cwd == self.current_directory),
            );
        }
        let rank = |(score, i): (i64, usize)| {
            if self.directory_only && !self.in_directory[i] {
                return None;
            }
            if count_runs {
                let representative = self.groups.representatives[i]?;
                if grouped && i != representative {
                    return None;
                }
                let counts = self.groups.counts[representative];
                if (self.mixed_only && !counts.mixed())
                    || !filters.matches_group(counts, self.entries[representative].exit_code == 0)
                {
                    return None;
                }
            } else if !eligible(i) {
                return None;
            }
            Some(RankedHit {
                frequency: Reverse(if frequent {
                    self.groups.counts[i].total()
                } else {
                    0
                }),
                score: Reverse(score),
                index: i,
            })
        };
        if self.fuzzy_query.is_empty() {
            self.ranked
                .extend((0..self.entries.len()).map(|i| (0, i)).filter_map(rank));
        } else {
            self.ranked
                .extend(self.candidates.iter().copied().filter_map(rank));
        }
        self.show_page(0);
    }

    fn show_page(&mut self, start: usize) {
        self.page_start = start;
        let end = (start + MAX_RESULTS).min(self.ranked.len());
        // Only order the displayed slice. Explicit recency ties make its
        // contents independent of partitions made for previous pages.
        if !self.fuzzy_query.is_empty() || self.frequent() {
            if end < self.ranked.len() {
                self.ranked.select_nth_unstable(end);
            }
            if start > 0 {
                self.ranked[..end].select_nth_unstable(start);
            }
            self.ranked[start..end].sort_unstable();
        }
        self.results.clear();
        self.results
            .extend(self.ranked[start..end].iter().map(|hit| hit.index));
        self.selected = 0;
        self.scroll_to_selected = true;
    }

    pub fn failed_only(&self) -> bool {
        self.failed_only
    }

    pub fn toggle_failed(&mut self) {
        self.failed_only = !self.failed_only;
        self.groups.counts.clear();
        self.filter_changed();
    }

    pub fn mixed_only(&self) -> bool {
        self.mixed_only
    }

    pub fn toggle_mixed(&mut self) {
        self.mixed_only = !self.mixed_only;
        if self.mixed_only && !self.unique_only() {
            self.grouping = Grouping::Unique;
        }
        self.filter_changed();
    }

    pub fn unique_only(&self) -> bool {
        self.grouping != Grouping::All
    }

    pub fn toggle_unique(&mut self) {
        self.grouping = if self.unique_only() {
            Grouping::All
        } else {
            Grouping::Unique
        };
        self.filter_changed();
    }

    pub fn frequent(&self) -> bool {
        self.grouping == Grouping::Frequent
    }

    pub fn toggle_frequent(&mut self) {
        self.grouping = if self.frequent() {
            Grouping::Unique
        } else {
            Grouping::Frequent
        };
        self.filter_changed();
    }

    pub fn directory_only(&self) -> bool {
        self.directory_only
    }

    pub fn toggle_directory(&mut self) {
        if self.current_directory.is_none() {
            self.intent = None;
            return;
        }
        self.directory_only = !self.directory_only;
        self.filter_changed();
    }

    fn filter_changed(&mut self) {
        self.apply_filter();
        self.needs_focus = true;
        self.intent = None;
    }

    pub fn visible_range(&self) -> std::ops::Range<usize> {
        self.page_start..self.page_start + self.results.len()
    }

    pub fn match_count(&self) -> usize {
        self.ranked.len()
    }

    pub fn change_page(&mut self, forward: bool) {
        let start = if forward {
            self.page_start + MAX_RESULTS
        } else {
            self.page_start.saturating_sub(MAX_RESULTS)
        };
        if self.loading || start == self.page_start || start >= self.ranked.len() {
            return;
        }
        self.show_page(start);
        self.select_first();
    }

    /// Jump over all intermediate pages, including a partial last page.
    pub fn jump_to_boundary(&mut self, last: bool) {
        if self.loading || self.ranked.is_empty() {
            return;
        }
        let position = if last { self.ranked.len() - 1 } else { 0 };
        let start = position / MAX_RESULTS * MAX_RESULTS;
        if start != self.page_start {
            self.show_page(start);
        }
        self.select_by_keyboard(position - start);
    }

    /// The input prepass records intent; the renderer confirms only after
    /// TextEdit applies this frame's text, paste and IME events.
    pub fn request_confirm(&mut self) {
        if !self.loading && !self.copy_requested() {
            self.intent = Some(HistoryIntent::Fill);
        }
    }

    pub fn take_confirm_request(&mut self) -> bool {
        self.take_intent(HistoryIntent::Fill)
    }

    pub fn request_refresh(&mut self) {
        if !self.loading && self.source_path.is_some() {
            self.intent = Some(HistoryIntent::Refresh);
        }
    }

    pub fn take_refresh_request(&mut self) -> bool {
        if self.intent != Some(HistoryIntent::Refresh) {
            return false;
        }
        self.intent = None;
        !self.loading
    }

    pub fn request_copy_directory(&mut self) {
        self.intent = (!self.loading)
            .then(|| self.results.get(self.selected).copied())
            .flatten()
            .map(|index| HistoryIntent::CopyDirectory {
                revision: self.library_revision,
                index,
            });
    }

    pub fn directory_copy_requested(&self) -> bool {
        matches!(self.intent, Some(HistoryIntent::CopyDirectory { .. }))
    }

    pub fn take_directory_copy_request(&mut self) -> bool {
        let Some(HistoryIntent::CopyDirectory { revision, index }) = self.intent else {
            return false;
        };
        self.intent = None;
        !self.loading
            && self.filter_error().is_none()
            && self.library_revision == revision
            && self.results.get(self.selected).copied() == Some(index)
    }

    pub fn take_directory_copy_action(&mut self, button_clicked: bool) -> bool {
        // Drain keyboard ownership even when the button also fired this frame.
        let pending = self.take_directory_copy_request();
        button_clicked || pending
    }

    pub fn request_copy(&mut self) {
        self.intent = (!self.loading).then_some(HistoryIntent::Copy);
    }

    pub fn copy_requested(&self) -> bool {
        matches!(
            self.intent,
            Some(HistoryIntent::Copy | HistoryIntent::CopyDirectory { .. })
        )
    }

    pub fn take_copy_request(&mut self) -> bool {
        self.take_intent(HistoryIntent::Copy)
    }

    fn take_intent(&mut self, intent: HistoryIntent) -> bool {
        if self.intent != Some(intent) {
            return false;
        }
        self.intent = None;
        !self.loading && self.filter_error().is_none()
    }

    /// One-shot keyboard/query scroll intent; pointer and wheel retain control.
    pub fn take_scroll_to_selected(&mut self) -> bool {
        std::mem::take(&mut self.scroll_to_selected)
    }

    pub fn select_hovered(&mut self, index: usize) {
        if index < self.results.len() {
            self.selected = index;
        }
    }

    fn select_by_keyboard(&mut self, index: usize) {
        if self.loading || self.results.is_empty() {
            return;
        }
        // A navigation key after Enter in one batch cannot confirm the
        // replacement row. A subsequent Enter can confirm it normally.
        self.intent = None;
        self.selected = index;
        self.scroll_to_selected = true;
        self.needs_focus = true;
    }

    pub fn select_next(&mut self) {
        let next = self.selected + 1;
        self.select_by_keyboard(if next < self.results.len() { next } else { 0 });
    }

    pub fn select_prev(&mut self) {
        self.select_by_keyboard(if self.selected == 0 {
            self.results.len().saturating_sub(1)
        } else {
            self.selected - 1
        });
    }

    pub fn select_viewport_page(&mut self, forward: bool) {
        let next = self
            .viewport
            .target(self.selected, self.results.len(), forward);
        self.select_by_keyboard(next);
    }

    pub fn select_first(&mut self) {
        self.select_by_keyboard(0);
    }

    pub fn select_last(&mut self) {
        self.select_by_keyboard(self.results.len().saturating_sub(1));
    }

    pub fn selected_directory(&self) -> Option<&str> {
        if self.loading || self.filter_error().is_some() {
            return None;
        }
        let record = &self.entries[*self.results.get(self.selected)?];
        record
            .cwd
            .as_deref()
            .filter(|cwd| history_age::copyable_directory(cwd))
    }

    pub fn selected_command(&self) -> Option<String> {
        self.results
            .get(self.selected)
            .and_then(|index| sanitized_command(&self.entries[*index].command))
            .map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for_history(
        loader: &jterm_core::workflows::BackgroundRefresh<HistoryLibrary>,
    ) -> jterm_core::workflows::RefreshSnapshot<HistoryLibrary> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let snapshot = loader.snapshot();
            if !snapshot.loading {
                return snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "history read did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn recorded_directory_copy_is_exact_and_retires_on_navigation_or_filter_edits() {
        let mut state = HistoryPickerState::new(vec![
            record("echo one", Some("/project/中文 folder "), 0),
            record("echo two", Some("relative"), 0),
            record("echo three", None, 0),
        ]);
        assert_eq!(state.selected_directory(), Some("/project/中文 folder "));
        state.request_copy_directory();
        assert!(state.take_directory_copy_request());
        state.request_copy_directory();
        assert!(state.take_directory_copy_action(true));
        assert!(!state.take_directory_copy_action(false));
        state.request_copy_directory();
        state.select_next();
        assert!(!state.take_directory_copy_request());
        assert_eq!(state.selected_directory(), None);
        state.select_first();
        state.request_copy_directory();
        state.set_query("within:");
        assert!(!state.take_directory_copy_request());
        assert_eq!(state.selected_directory(), None);
        state.set_query("echo one");
        assert_eq!(state.selected_directory(), Some("/project/中文 folder "));
    }

    #[test]
    fn history_viewport_paging_reuses_the_complete_row_layout() {
        let mut state = HistoryPickerState::new(
            (0..12)
                .map(|i| record(&format!("echo {i}"), None, 0))
                .collect(),
        );
        state.viewport.reset(100.);
        for i in 0..12 {
            state.viewport.record(i as f32 * 24., i as f32 * 24. + 20.);
        }
        state.select_viewport_page(true);
        assert_eq!(state.selected, 3);
        state.select_viewport_page(false);
        assert_eq!(state.selected, 0);
        state.set_query("echo 1");
        state.select_viewport_page(true);
        assert_eq!(state.selected, 1);
    }

    #[test]
    fn background_history_reopen_keeps_query_and_target_and_rejects_old_path() {
        let root = TestDir::new("async-path-switch");
        let old_path = root.join("old.jsonl");
        let new_path = root.join("new.jsonl");
        for (path, command) in [(&old_path, "printf old"), (&new_path, "printf new")] {
            let bytes = format!(
                "{}\n",
                serde_json::to_string(&record(command, None, 0)).unwrap()
            );
            write_private(path, bytes);
        }
        let loader = jterm_core::workflows::BackgroundRefresh::new(HistoryLibrary::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let old_source = old_path.clone();
        assert!(loader.refresh(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            HistoryLibrary::load(old_source)
        }));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let mut picker = HistoryPickerState::new(Vec::new()).with_target("new pane".into());
        picker.begin_loading(new_path.clone(), loader.snapshot().revision);
        let opening = picker.opening_id();
        picker.set_query("new");
        picker.request_confirm();
        assert!(!picker.take_confirm_request());
        assert!(!loader.refresh(|| panic!("a second read must be coalesced")));
        release_tx.send(()).unwrap();
        assert!(!picker.apply_library_snapshot(&wait_for_history(&loader)));
        assert!(picker.is_loading());
        assert!(picker.filtered().is_empty());

        let baseline = loader.snapshot().revision;
        picker.begin_loading(new_path.clone(), baseline);
        assert!(loader.refresh(move || HistoryLibrary::load(new_path)));
        assert!(picker.apply_library_snapshot(&wait_for_history(&loader)));
        assert!(!picker.is_loading());
        assert_eq!(picker.opening_id(), opening);
        assert_eq!(picker.target_session_id(), Some("new pane"));
        assert_eq!(picker.query(), "new");
        assert_eq!(picker.selected_command().as_deref(), Some("printf new"));
        assert!(
            !picker.take_confirm_request(),
            "loading Enter cannot accept later results"
        );
    }

    #[test]
    fn history_refresh_retains_selection_and_unchanged_snapshots_do_not_rescore() {
        let path = PathBuf::from("/history.jsonl");
        let mut picker = HistoryPickerState::new(Vec::new());
        picker.begin_loading(path.clone(), 0);
        let mut snapshot = jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path),
                records: vec![record("first", None, 0), record("second", None, 0)],
                error: None,
                tail_truncated: true,
            }),
            revision: 2,
            loading: false,
            error: None,
        };
        assert!(picker.apply_library_snapshot(&snapshot));
        picker.select_next();
        let rebuilds = picker.rebuild_count;
        snapshot.revision = 4;
        snapshot.error = Some("worker failed".into());
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.selected_command().as_deref(), Some("second"));
        assert_eq!(picker.rebuild_count, rebuilds);
        assert_eq!(picker.load_error(), Some("worker failed"));
        assert!(picker.tail_truncated());

        snapshot.value = Arc::new(HistoryLibrary {
            path: snapshot.value.path.clone(),
            records: vec![record("second", None, 0), record("third", None, 0)],
            error: None,
            tail_truncated: false,
        });
        snapshot.revision = 6;
        snapshot.error = None;
        picker.request_confirm();
        assert!(picker.apply_library_snapshot(&snapshot));
        assert!(!picker.take_confirm_request());
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.selected_command().as_deref(), Some("second"));
        assert!(!picker.tail_truncated());
        assert_eq!(picker.load_error(), None);
    }

    #[test]
    fn history_load_distinguishes_missing_file_from_refused_source() {
        let root = TestDir::new("read-errors");
        let missing = HistoryLibrary::load(root.join("missing.jsonl"));
        assert!(missing.error.is_none());
        assert!(missing.records.is_empty());
        let refused = HistoryLibrary::load(root.0.clone());
        assert!(refused.error.is_some());
        assert!(refused.records.is_empty());
    }

    #[test]
    fn cwd_bound_matches_the_shared_history_writer() {
        // 家族共享同一个 JSONL 历史文件：核心的写入方（以及 forge 的读取方）
        // 用 16 KiB。这里如果更小，ember 写入时会把深层目录静默降级成
        // cwd: None（永久丢失），读取时又会把兄弟终端写进来的 cwd 抹掉。
        let deep = "/".to_string() + &"segment/".repeat(1024);
        assert!(deep.len() > 4 * 1024 && deep.len() < 16 * 1024);
        assert_eq!(
            sanitized_cwd(&deep),
            Some(deep.as_str()),
            "a cwd the shared writer accepts must survive ember's filter"
        );
        // 超过共享上限的仍然拒绝，而且拒绝的理由与控制字符/欺骗字符一致。
        assert_eq!(sanitized_cwd(&"x".repeat(MAX_HISTORY_CWD_BYTES + 1)), None);
        assert_eq!(sanitized_cwd("/tmp/\u{202e}gnp.sh"), None);
        assert_eq!(sanitized_cwd("/tmp/a\nb"), None);
        assert_eq!(sanitized_cwd("/tmp/\u{fffd}spoof"), None);
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "ember-history-picker-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(path)
        }

        fn join(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_private(path: &std::path::Path, contents: impl AsRef<[u8]>) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn record(command: &str, cwd: Option<&str>, exit_code: i32) -> CommandHistoryRecord {
        CommandHistoryRecord {
            command: command.to_string(),
            cwd: cwd.map(str::to_string),
            exit_code,
            end_time_ms: None,
        }
    }

    #[test]
    fn sanitized_command_trims_and_rejects_unsafe_text() {
        assert_eq!(sanitized_command("  cargo test  "), Some("cargo test"));
        assert_eq!(sanitized_command(""), None);
        assert_eq!(sanitized_command("   "), None);
        // 多行重建文本（heredoc）无法回填到单行提示符，家族的 review-only
        // 历史格式也拒绝控制字节。
        assert_eq!(sanitized_command("cat <<EOF\nhello\nEOF"), None);
        assert_eq!(sanitized_command("printf \u{7}"), None);
        assert_eq!(sanitized_command("printf safe\u{202e}txt"), None);
        assert_eq!(sanitized_command("printf ok\u{fffd}"), None);
        assert_eq!(sanitized_command("echo\u{00a0}not-a-separator"), None);
        assert_eq!(
            sanitized_command(&"x".repeat(MAX_SHARED_HISTORY_COMMAND_BYTES + 1)),
            None
        );
    }

    #[test]
    fn the_shared_history_command_budget_is_the_core_writers_own() {
        // 上限必须来自共享文件的写入契约，而不是 ember 自己的 OSC 133 重放
        // 预算。之前用 64 KiB：兄弟终端按核心的 256 KiB 合法写入的记录，在
        // ember 这一侧被整条丢掉，既不显示也不参与模糊匹配。
        //
        // 写成字面量而不是它自己的定义式：这个常量*就是*
        // `jterm_core::review_input::MAX_REVIEW_INPUT_BYTES`，两者相比是
        // `assert_eq!(x, x)`，对核心将来采用的任何值都成立。写死数字，核心
        // 挪动预算时这里会红，而不是无声跟随。
        assert_eq!(MAX_SHARED_HISTORY_COMMAND_BYTES, 256 * 1024);
        let over_embers_old_budget = format!("echo {}", "x".repeat(100 * 1024));
        assert!(over_embers_old_budget.len() > 64 * 1024);
        assert_eq!(
            sanitized_command(&over_embers_old_budget),
            Some(over_embers_old_budget.as_str())
        );
        // 显示侧用同一个上限，否则一条可召回的记录会显示成 "(command
        // omitted)"，用户看得到却读不懂。
        assert!(!display_command(&over_embers_old_budget).contains("omitted"));

        let state = HistoryPickerState::new(vec![record(&over_embers_old_budget, None, 0)]);
        assert_eq!(state.entries.len(), 1);
        // 召回那一步在 `app::commands` 里钉住
        // （`a_shared_history_row_the_picker_lists_is_one_the_prompt_will_accept`）：
        // 展示这一条却在回填时条条拒绝，比过去直接不展示更糟。
    }

    #[test]
    fn display_command_truncates_only_over_long_lines() {
        assert_eq!(display_command("cargo test"), "cargo test");
        let long = "x".repeat(500);
        let shown = display_command(&long);
        assert_eq!(shown.chars().count(), 120);
        assert!(shown.ends_with('…'));
        assert_eq!(display_command("safe\u{202e}hidden"), "safe\\u{202E}hidden");
    }

    #[test]
    fn command_labels_truncate_at_complete_escape_boundaries() {
        let prefix = "界".repeat(116);
        assert_eq!(
            display_command(&format!("{prefix}\u{202e}tail")),
            format!("{prefix}…")
        );
        let exact = "界".repeat(112);
        assert_eq!(
            display_command(&format!("{exact}\u{202e}")),
            format!("{exact}\\u{{202E}}")
        );
        assert_eq!(
            display_command(&format!("{exact}\u{202e}x")),
            format!("{exact}…")
        );
        let long = "🙂".repeat(120);
        assert_eq!(display_command(&long), long);
        assert_eq!(
            display_command(&format!("{long}x")),
            format!("{}…", "🙂".repeat(119))
        );
    }

    #[test]
    fn constructor_drops_unsafe_commands_and_untrusted_cwds() {
        let state = HistoryPickerState::new(vec![
            record("echo safe\u{2066}hidden", Some("/tmp"), 0),
            record("cargo test", Some("/tmp/\u{202e}spoof"), 0),
        ]);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].command, "cargo test");
        assert_eq!(state.entries[0].cwd, None);
        assert_eq!(state.selected_command().as_deref(), Some("cargo test"));
    }

    #[test]
    fn empty_query_keeps_newest_first_order() {
        let state = HistoryPickerState::new(vec![
            record("newest", None, 0),
            record("middle", None, 0),
            record("oldest", None, 0),
        ]);
        let commands: Vec<&str> = state
            .filtered()
            .iter()
            .map(|r| r.command.as_str())
            .collect();
        assert_eq!(commands, vec!["newest", "middle", "oldest"]);
    }

    #[test]
    fn extending_history_query_can_promote_hits_beyond_the_visible_cap() {
        let mut entries: Vec<_> = (0..MAX_RESULTS + 5)
            .map(|i| record("build", Some("/home"), i as i32))
            .collect();
        entries.push(record("build", Some("/目标X"), 77));
        entries.push(record("BUILD", Some("/目标X"), 88));
        let mut picker = HistoryPickerState::new(entries);
        picker.set_query("build");
        assert_eq!(picker.results, (0..MAX_RESULTS).collect::<Vec<_>>());
        assert_eq!(picker.candidates.len(), MAX_RESULTS + 7);
        picker.set_query("build 目标");
        assert_eq!(picker.candidates.len(), 2);
        picker.set_query("build 目标X");
        assert_eq!(picker.filtered().len(), 1);
        assert_eq!(picker.filtered()[0].exit_code, 77);
        picker.set_query("build 目标XYZ");
        assert!(picker.filtered().is_empty());
        picker.set_query("build");
        assert_eq!(picker.results, (0..MAX_RESULTS).collect::<Vec<_>>());
        picker.set_query("");
        assert_eq!(picker.results, (0..MAX_RESULTS).collect::<Vec<_>>());
    }

    #[test]
    fn history_refresh_replaces_empty_candidate_set_before_the_next_keystroke() {
        let mut picker = HistoryPickerState::new(vec![record("old", None, 0)]);
        picker.set_query("编");
        assert!(picker.candidates.is_empty());
        let path = PathBuf::from("/history.jsonl");
        picker.begin_loading(path.clone(), 0);
        let snapshot = jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path),
                records: vec![record("编译", Some("/工作"), 0)],
                ..Default::default()
            }),
            revision: 1,
            loading: false,
            error: None,
        };
        assert!(picker.apply_library_snapshot(&snapshot));
        picker.set_query("编译 工");
        assert_eq!(picker.selected_command().as_deref(), Some("编译"));
    }

    #[test]
    fn fuzzy_query_drops_non_matches_and_ranks_ties_by_recency() {
        let mut state = HistoryPickerState::new(vec![
            record("cargo test", None, 0),
            record("git status", None, 0),
            record("cargo test", None, 1),
        ]);
        state.set_query("cargo");
        let filtered = state.filtered();
        assert_eq!(filtered.len(), 2);
        // 相同 haystack 得分相同；稳定排序保持较新的记录在前。
        assert_eq!(filtered[0].exit_code, 0);
        assert_eq!(filtered[1].exit_code, 1);
    }

    #[test]
    fn history_unicode_fuzzy_search_preserves_literals_directories_and_groups() {
        let dir = "/工程/CAFE\u{301}";
        let command = "РЫБА ΣΙΣΥΦΟΣ";
        let mut picker = HistoryPickerState::new(vec![
            record(command, Some(dir), 0),
            record(command, Some("/工程/CAFÉ"), 1),
            record(command, Some(dir), 2),
        ])
        .with_current_directory(Some(dir.into()));
        picker.toggle_unique();
        picker.set_query("рыба σισυφος café");
        assert_eq!(picker.results, [0, 1]);
        assert_eq!(picker.selected_command().as_deref(), Some(command));
        assert_eq!(picker.selected_directory(), Some(dir));
        picker.toggle_directory();
        assert_eq!(picker.results, [0]);
        picker.toggle_directory();
        picker.set_query("cwd:CAFÉ рыба");
        assert_eq!(picker.results, [1]);
        for miss in ["cafe", "Рыба", "рыба\u{202e}"] {
            picker.set_query(miss);
            assert!(picker.filtered().is_empty(), "{miss:?}");
        }
    }

    #[test]
    fn history_unicode_incremental_search_matches_a_fresh_query_after_composition() {
        let rows = vec![
            record("café", None, 0),
            record("cafe\u{301}", None, 1),
            record("cafe", None, 0),
            record(
                &format!("{}CAFÉ", "x".repeat(MAX_HISTORY_FUZZY_WORK)),
                None,
                0,
            ),
        ];
        let mut picker = HistoryPickerState::new(rows.clone());
        for (query, count) in [
            ("caf", 4),
            ("cafe", 1),
            ("cafe\u{301}", 3),
            ("exit:1 café", 1),
        ] {
            picker.set_query(query);
            let mut fresh = HistoryPickerState::new(rows.clone());
            fresh.set_query(query);
            assert_eq!(picker.candidates, fresh.candidates, "{query:?}");
            assert_eq!(picker.results, fresh.results, "{query:?}");
            assert_eq!(picker.match_count(), count, "{query:?}");
        }
        assert_eq!(picker.selected_command().as_deref(), Some("cafe\u{301}"));
    }

    #[test]
    fn history_keys_follow_raw_groups_and_refresh() {
        let command = "CAFE\u{301}";
        let mut picker = HistoryPickerState::new(vec![
            record(command, Some("/界"), 0),
            record(command, Some("/界"), 1),
        ]);
        picker.set_query("caf");
        assert_eq!(picker.groups.key_bytes, "CAFÉ /界".len());
        for query in ["café", "exit:1 café", "é 界", "cafe\u{301}"] {
            picker.set_query(query);
            assert_eq!(picker.groups.key_bytes, 2 * "CAFÉ /界".len());
            assert_eq!(picker.selected_command().as_deref(), Some(command));
        }
        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: vec![record("other", None, 0)],
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert!(picker.filtered().is_empty());
        assert!(picker.groups.keys.is_empty());
        assert_eq!(picker.groups.key_bytes, 0);
    }

    #[test]
    fn history_key_budget_preserves_uncached_fuzzy_matches() {
        let mut key = HistoryKey::default();
        let mut used = MAX_HISTORY_KEY_BYTES - "é".len();
        assert_eq!(
            key.changed("e\u{301}", canonical_text, &mut used)
                .as_deref(),
            Some("é")
        );
        assert_eq!(used, MAX_HISTORY_KEY_BYTES);
        let mut picker = HistoryPickerState::new(vec![record("CAFE\u{301}", None, 0)]);
        picker.groups.key_bytes = used;
        for query in ["café", "fé", "é"] {
            picker.set_query(query);
            assert_eq!(picker.match_count(), 1);
            assert_eq!(picker.groups.key_bytes, MAX_HISTORY_KEY_BYTES);
        }
    }

    #[test]
    fn history_unicode_uppercase_selects_strict_case_for_the_entire_query() {
        let rows = vec![
            record("Éb", None, 0),
            record("ÉB", None, 0),
            record("éb", None, 0),
            record(
                &format!("{}ÉB", "x".repeat(MAX_HISTORY_FUZZY_WORK)),
                None,
                0,
            ),
        ];
        let mut picker = HistoryPickerState::new(rows.clone());
        for (query, count) in [("É", 3), ("Éb", 1), ("éb", 4), ("E\u{301}B", 2), ("éb", 4)] {
            picker.set_query(query);
            let mut fresh = HistoryPickerState::new(rows.clone());
            fresh.set_query(query);
            assert_eq!(picker.candidates, fresh.candidates, "{query}");
            assert_eq!(picker.match_count(), count, "{query}");
        }
    }

    #[test]
    fn history_skim_reuse_checks_the_actual_pattern_and_case_mode() {
        assert!(history_can_share_scores("cargo", false));
        assert!(!history_can_share_scores("aab", false));
        assert!(history_can_share_scores("Aa", false));
        assert!(history_can_share_scores("Aab", true));
        assert!(!history_can_share_scores("Aab", false));
        assert!(history_can_share_scores("test", false));
        assert!(history_can_share_scores("cacao", false));
        assert!(!history_can_share_scores("abcat", false));
        assert!(history_can_share_scores("ςσb", false));
        assert!(!history_can_share_scores(&lowercase_key("ςσb"), false));
    }

    #[test]
    fn repeated_history_patterns_preserve_fresh_scores_in_both_orders() {
        let mut rows = vec![
            record("aab", None, 0),
            record("_aab", None, 0),
            record("one/aab", None, 0),
            record("two/aab end", None, 0),
            record("three/Aab", None, 0),
            record("four/ab", None, 0),
            record("five/ab end", None, 0),
            record("🦊aab", None, 0),
            record("one/ééb", None, 0),
            record("two/ééb", None, 0),
            record("cacao", Some("/test"), 0),
            record("test", Some("/cacao"), 0),
            record("a", Some("ab"), 0),
        ];
        for size in [MAX_HISTORY_WINDOW_BYTES - 3, MAX_HISTORY_WINDOW_BYTES - 2] {
            rows.push(record(&format!("a{}ab", "x".repeat(size)), None, 0));
        }
        for _ in 0..2 {
            rows.reverse();
            let mut picker = HistoryPickerState::new(rows.clone());
            for query in ["a", "aa", "aab", "a ab", "test", "cacao", "ééb", "aab"] {
                picker.set_query(query);
                let expected: Vec<_> = picker
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, row)| {
                        let text = match &row.cwd {
                            Some(cwd) => format!("{} {cwd}", row.command),
                            None => row.command.clone(),
                        };
                        SkimMatcherV2::default()
                            .ignore_case()
                            .fuzzy_match(&text, query)
                            .map(|s| (s, i))
                    })
                    .collect();
                assert_eq!(picker.candidates, expected, "{query}");
            }
        }
    }

    #[test]
    fn history_suffix_pruning_matches_full_skim_scores() {
        let mut picker = HistoryPickerState::new(vec![
            record("_aab", None, 0),
            record("aab", None, 0),
            record("a bc a-bc /abc tail", None, 0),
            record("abc ABC", Some("/A_B-C"), 0),
            record("git café", Some("/界/🦊/data"), 0),
            record("abc", Some(&"x".repeat(MAX_HISTORY_CWD_BYTES)), 0),
        ]);
        for query in [
            "aab", "a", "ab", "abc", "abC", "ABC", "café", "é 界", "🦊", "a-bc", "missing",
        ] {
            picker.set_query(query);
            let full: Vec<_> = picker
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    let mut text = row.command.clone();
                    if let Some(cwd) = &row.cwd {
                        text.push(' ');
                        text.push_str(cwd);
                    }
                    let matcher = if use_linear_history_match(&text, query) {
                        SkimMatcherV2::default().element_limit(1)
                    } else {
                        SkimMatcherV2::default()
                    };
                    matcher.fuzzy_match(&text, query).map(|score| (score, i))
                })
                .collect();
            assert_eq!(picker.candidates, full, "{query}");
        }
    }

    #[test]
    fn cached_history_preserves_selection_and_only_rescores_changed_queries() {
        let mut state = HistoryPickerState::new(vec![
            record("cargo test", None, 0),
            record("cargo build", Some("/work/ember"), 1),
            record("git status", None, 0),
        ]);
        assert_eq!(state.rebuild_count, 1);
        state.set_query("cargo");
        assert_eq!(state.rebuild_count, 2);
        state.select_next();
        assert_eq!(state.selected, 1);
        for _ in 0..20 {
            assert_eq!(state.filtered().len(), 2);
        }
        assert!(state.selected_command().is_some());
        state.set_query("cargo\n");
        assert_eq!(
            state.selected, 1,
            "same normalized query preserves navigation"
        );
        *state.query_buffer_mut() = "cargo".into();
        state.sync_query();
        assert_eq!(state.selected, 1);
        assert_eq!(
            state.rebuild_count, 2,
            "idle reads, navigation and sync do not rescore"
        );
        state.set_query("git");
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_command().as_deref(), Some("git status"));
        assert_eq!(state.rebuild_count, 3);
        state.set_query("git\u{202e}");
        assert!(state.filtered().is_empty());
        assert_eq!(state.selected_command(), None);
    }

    #[test]
    fn history_scroll_intent_is_one_shot_and_pointer_does_not_recenter() {
        let mut state =
            HistoryPickerState::new(vec![record("one", None, 0), record("two", None, 0)]);
        assert!(state.take_scroll_to_selected());
        assert!(!state.take_scroll_to_selected());
        state.select_next();
        assert!(state.take_scroll_to_selected());
        assert!(!state.take_scroll_to_selected());
        state.select_hovered(0);
        assert!(!state.take_scroll_to_selected());
        state.select_hovered(100);
        assert_eq!(state.selected, 0);
        state.set_query("two");
        assert!(state.take_scroll_to_selected());
        state.set_query("two");
        assert!(!state.take_scroll_to_selected());
    }

    #[test]
    fn history_fuzzy_work_budget_keeps_full_text_and_normal_ranking() {
        assert!(!use_linear_history_match(
            &"x".repeat(256),
            &"x".repeat(256)
        ));
        assert!(use_linear_history_match(&"x".repeat(257), &"x".repeat(256)));
        let command = format!(
            "{} target",
            "a".repeat(MAX_SHARED_HISTORY_COMMAND_BYTES - 7)
        );
        let cwd = format!("/{}目录", "d".repeat(MAX_HISTORY_CWD_BYTES - 7));
        let mut state = HistoryPickerState::new(vec![
            record(&command, Some(&cwd), 0),
            record(&command, Some(&cwd), 1),
        ]);
        state.set_query(format!("{} target", "a".repeat(512)));
        assert_eq!(state.filtered().len(), 2);
        assert_eq!(state.filtered()[0].exit_code, 0, "ties retain recency");
        assert_eq!(state.selected_command().as_deref(), Some(command.as_str()));
        state.set_query("target 目录");
        assert_eq!(state.filtered().len(), 2, "matching spans command and cwd");
        state.set_query("TARGET");
        assert!(state.filtered().is_empty(), "smart case is unchanged");
        let mut state = HistoryPickerState::new(vec![
            record("cargo test", None, 0),
            record("cat config", None, 0),
            record("git status", None, 0),
        ]);
        state.set_query("ct");
        let matcher = SkimMatcherV2::default();
        let mut expected: Vec<_> = state
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                matcher
                    .fuzzy_match(&row.command, "ct")
                    .map(|score| (score, i))
            })
            .collect();
        expected.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        assert_eq!(
            state.results,
            expected.into_iter().map(|(_, i)| i).collect::<Vec<_>>()
        );
    }

    #[test]
    fn linear_fallback_changes_ranking_not_match_membership() {
        let exact = SkimMatcherV2::default();
        let linear = SkimMatcherV2::default().element_limit(1);
        let choices = [
            "",
            "cargo test",
            "CARGO test",
            "a___b__c",
            "aaabaaaab",
            "目录/项目",
            "İstanbul Straße",
            "编译🙂终端",
            "foo/bar.rs",
            "foo BAR baz",
            " /é/É/ ",
        ];
        let patterns = [
            "",
            "ct",
            "CT",
            "ab",
            "aaaa",
            "目录",
            "目项",
            "🙂端",
            "İS",
            "st",
            "ß",
            "fb",
            "fB",
            " ",
            "éÉ",
            "unmatched",
        ];
        for choice in choices {
            for pattern in patterns {
                assert_eq!(
                    exact.fuzzy_match(choice, pattern).is_some(),
                    linear.fuzzy_match(choice, pattern).is_some(),
                    "choice {choice:?}, pattern {pattern:?}",
                );
            }
        }
    }

    #[test]
    fn cwd_participates_in_matching() {
        let mut state = HistoryPickerState::new(vec![
            record("make -j8", Some("/home/u/myproj"), 0),
            record("make -j8", Some("/home/u/other"), 0),
        ]);
        state.set_query("myproj");
        let filtered = state.filtered();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].cwd.as_deref(), Some("/home/u/myproj"));
    }

    #[test]
    fn history_query_is_bounded_and_rewritten_queries_do_not_match() {
        let mut state = HistoryPickerState::new(vec![record("cargo test", None, 0)]);
        state.set_query("cargo\n\u{1b}");
        assert_eq!(state.query, "cargo");
        assert_eq!(state.filtered().len(), 1);
        state.set_query("cargo\u{202e}");
        assert_eq!(state.query, "cargo\u{fffd}");
        assert!(state.filtered().is_empty());
        state.set_query(format!("{}z", "x".repeat(MAX_HISTORY_QUERY_BYTES)));
        assert_eq!(state.query.len(), MAX_HISTORY_QUERY_BYTES);
        assert!(!state.query.contains('z'));
    }

    #[test]
    fn exit_filters_accept_signed_statuses_and_only_leading_tokens() {
        let mut picker = HistoryPickerState::new(
            [i32::MIN, -2, -1, 0, 1, 2, 126, 127, 130, 131, i32::MAX]
                .map(|code| record("printf exit:0", Some("/proj"), code))
                .into(),
        );
        for (query, expected) in [
            ("exit:0", vec![0]),
            ("退出码：1，2、126-130", vec![1, 2, 126, 127, 130]),
            ("  EXIT:-2--1,1 -退出码：-1 proj", vec![-2, 1]),
            (
                "exit:-2147483648-2147483647 -exit:-2-131",
                vec![i32::MIN, i32::MAX],
            ),
            ("exit:127 printf exit:0", vec![127]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let codes: Vec<_> = picker.filtered().iter().map(|row| row.exit_code).collect();
            assert_eq!(codes, expected, "{query}");
        }
        picker.set_query("printf exit:0");
        assert_eq!(picker.match_count(), 11);
        picker.set_query("-exit:0");
        assert_eq!(picker.match_count(), 10);
    }

    const OPENED_MS: u64 = 10 * DAY_MS;

    fn timed_record(age: u64, cwd: &str, code: i32) -> CommandHistoryRecord {
        CommandHistoryRecord {
            end_time_ms: Some(OPENED_MS - age),
            ..record("make", Some(cwd), code)
        }
    }

    #[test]
    fn age_filters_partition_known_finish_times_at_the_exact_millisecond() {
        let mut picker = HistoryPickerState::new(vec![
            CommandHistoryRecord {
                end_time_ms: Some(OPENED_MS + 1),
                ..record("future", None, 0)
            },
            record("printf within:30m older:7d", None, 0),
            timed_record(0, "/one", 0),
            timed_record(MINUTE_MS - 1, "/one", 0),
            timed_record(30 * MINUTE_MS, "/one", 0),
            timed_record(30 * MINUTE_MS + 1, "/one", 0),
            timed_record(HOUR_MS, "/one", 0),
            timed_record(DAY_MS, "/one", 0),
            timed_record(7 * DAY_MS + 1, "/one", 0),
        ]);
        picker.opened_at_ms = Some(OPENED_MS);
        let labels: Vec<_> = picker
            .entries
            .iter()
            .map(|row| picker.age_label(row))
            .collect();
        assert_eq!(
            labels.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                None,
                None,
                Some("just now"),
                Some("just now"),
                Some("30m ago"),
                Some("30m ago"),
                Some("1h ago"),
                Some("1d ago"),
                Some("7d ago"),
            ]
        );
        for (query, indices) in [
            ("exit:0", (0..9).collect::<Vec<_>>()),
            ("printf within:30m older:7d", vec![1]),
            ("within:30m", vec![2, 3, 4]),
            ("早于：30分钟", vec![5, 6, 7, 8]),
            ("  近：24小时 OLDER:30M", vec![5, 6, 7]),
            ("within:24h within:7d older:1H older:30m", vec![7]),
            ("older:7d", vec![8]),
            ("早于:1天 WITHIN：7D", vec![]),
            ("within:1d older:24h", vec![]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            assert_eq!(picker.results, indices, "{query}");
        }
        picker.opened_at_ms = None;
        assert_eq!(picker.age_label(&picker.entries[2]), None);
        picker.set_query("within:7d");
        assert!(picker.results.is_empty());
        picker.set_query("older:1m");
        assert!(picker.results.is_empty());
    }

    #[test]
    fn age_edits_reuse_scores_and_apply_before_unique_even_after_refresh() {
        let mut picker = HistoryPickerState::new(vec![
            timed_record(0, "/one", 0),
            timed_record(HOUR_MS, "/one", 1),
            timed_record(DAY_MS, "/one", 2),
            timed_record(DAY_MS, "/two", 2),
        ])
        .with_current_directory(Some("/one".into()));
        picker.opened_at_ms = Some(OPENED_MS);
        picker.set_query("make");
        picker.toggle_unique();
        let scores = picker.rebuild_count;
        assert_eq!(picker.results, [0, 3]);
        picker.set_query("older:30m exit:1,2 make");
        assert_eq!(picker.results, [1, 3]);
        picker.set_query("exit:2 近：1天 make");
        assert_eq!(picker.results, [2, 3]);
        picker.toggle_directory();
        picker.toggle_failed();
        picker.set_query("within:1h make");
        assert_eq!(picker.results, [1]);
        picker.set_query("older: make");
        assert!(picker.results.is_empty());
        picker.set_query("older:1h make");
        assert_eq!(picker.results, [2]);
        assert_eq!(picker.rebuild_count, scores);

        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: vec![
                        timed_record(HOUR_MS, "/one", 1),
                        timed_record(HOUR_MS + 1, "/one", 2),
                    ],
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert_eq!(picker.results, [1]);
        assert_eq!(
            picker.age_label(&picker.entries[1]).as_deref(),
            Some("1h ago")
        );
    }

    #[test]
    fn literal_filters_distinguish_command_directory_and_free_search_words() {
        let mut picker = HistoryPickerState::new(vec![
            record("git log --stat", Some("/work/My App"), 0),
            record("git  log", Some("/work/My App 2"), 1),
            record("Git log", None, 2),
            record("ls", Some("/work/git log"), 3),
            record(r#"printf "日志 文件""#, Some(r"C:\My App\"), 4),
            record("printf cmd:literal cwd:home", Some("/work"), 5),
        ]);
        for (query, expected) in [
            ("CMD:git", vec![0, 1]),
            ("cmd:Git", vec![2]),
            ("cmd:git cmd:log -cmd:--stat", vec![1]),
            ("cmd:g*t", vec![]),
            ("cwd:git", vec![3]),
            ("-cwd:/work", vec![2, 4]),
            ("命令：「git log」", vec![0]),
            ("命令：『git  log』 -目录：git", vec![1]),
            (r#"cwd:"/work/My App" -命令：--stat"#, vec![1]),
            ("  目录：“My App” exit:1,4", vec![1, 4]),
            (r#"CWD:"C:\My App\" cmd:「"日志 文件"」"#, vec![4]),
            ("printf cmd:literal cwd:home", vec![5]),
            ("cmd:printf printf cmd:literal", vec![5]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            assert_eq!(picker.results, expected, "{query}");
        }
    }

    #[test]
    fn history_tree_filters_match_directory_components_and_keep_exclusions_literal() {
        let mut picker = HistoryPickerState::new(vec![
            record("make", Some("/work/项目 A"), 0),
            record("make", Some("/work//项目 A/./src"), 1),
            record("make", Some("/work/项目 A/tests/集成"), 2),
            record("make", Some("/work/项目 AB"), 3),
            record("make", Some("/work/项目 A/../sibling"), 4),
            record("make", Some("work/项目 A"), 5),
            record("make", None, 6),
            record("printf under:/stuff", Some("/"), 7),
        ]);
        for (query, expected) in [
            (r#"UNDER:"/work/项目 A/""#, vec![0, 1, 2]),
            (
                "目录树：「/work/项目 A」 -目录树：『/work/项目 A/tests』",
                vec![0, 1],
            ),
            ("under:/work 目录树：“/work/项目 A” exit:1 make", vec![1]),
            ("under:/work -under:「/work/项目 A」", vec![3]),
            ("under:/", vec![0, 1, 2, 3, 7]),
            ("-under:/", vec![4, 5, 6]),
            ("printf under:/stuff", vec![7]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            assert_eq!(picker.results, expected, "{query}");
        }
    }

    #[test]
    fn repeated_field_and_exit_tokens_collapse_after_validation() {
        let query = concat!(
            r#"cmd:git 命令：「git」 CMD:"git" cwd:git -cmd:git cmd:Git "#,
            "exit:2,1,2,1-1 退出码：01、02 EXIT:1,2 -exit:1,2 ",
            "within:24h 近：1天 older:1h 早于：60分钟 git git"
        );
        let (filters, suffix) = HistoryFilters::parse(query).unwrap();
        assert_eq!(filters.fields.len(), 4);
        assert_eq!(filters.exits.len(), 2);
        assert_eq!(filters.exits[0].codes, [1..=1, 2..=2]);
        assert_eq!(filters.within_ms, Some(DAY_MS));
        assert_eq!(filters.older_ms, Some(HOUR_MS));
        assert_eq!(suffix, "git git");

        let mut picker = HistoryPickerState::new(vec![record("git", Some("git"), 1)]);
        picker.set_query(query);
        assert_eq!(picker.match_count(), 0);
        let repeated = "-cmd:z ".repeat(MAX_HISTORY_QUERY_BYTES / "-cmd:z ".len());
        picker.set_query(repeated);
        assert_eq!(picker.filters.as_ref().unwrap().fields.len(), 1);
        assert_eq!(picker.match_count(), 1);
        for invalid in [
            "cmd:git 命令：「git」x",
            "cwd:git cwd:\"git",
            "exit:1,2 exit:2,1,",
        ] {
            picker.request_copy();
            picker.set_query(invalid);
            assert!(picker.filter_error().is_some());
            assert!(!picker.take_copy_request());
            assert_eq!(picker.match_count(), 0);
        }
    }

    #[test]
    fn literal_filters_cache_only_eligible_rows_and_expire_on_edits_and_refresh() {
        let mut picker = HistoryPickerState::new(vec![
            timed_record(0, "/work", 0),
            timed_record(HOUR_MS, "/work", 1),
            timed_record(DAY_MS, "/work", 2),
            timed_record(HOUR_MS, "/other", 1),
        ])
        .with_current_directory(Some("/work".into()));
        picker.opened_at_ms = Some(OPENED_MS);
        picker.set_query("make");
        let scores = picker.rebuild_count;
        picker.set_query("exit:2 cmd:mak cwd:work make");
        assert_eq!(picker.results, [2]);
        assert_eq!(picker.field_hits, [None, None, Some(true), None]);
        picker.set_query("within:1h cmd:mak cwd:work make");
        assert_eq!(picker.results, [0, 1]);
        assert_eq!(
            picker.field_hits,
            [Some(true), Some(true), Some(true), Some(false)]
        );
        picker.toggle_failed();
        picker.toggle_unique();
        picker.toggle_directory();
        assert_eq!(picker.results, [1]);
        picker.set_query("older:1h cmd:mak cwd:work make");
        assert_eq!(picker.results, [2]);
        picker.set_query("cwd:other make");
        assert_eq!(picker.match_count(), 0);
        picker.toggle_directory();
        assert_eq!(picker.results, [3]);
        picker.set_query("cmd:missing make");
        assert_eq!(picker.match_count(), 0);
        picker.set_query("cmd: make");
        assert!(picker.filter_error().is_some());
        picker.set_query("cwd:work make");
        assert_eq!(picker.results, [1]);
        assert_eq!(picker.rebuild_count, scores);

        picker.request_copy();
        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: vec![
                        timed_record(HOUR_MS, "/other", 1),
                        timed_record(DAY_MS, "/other", 2),
                        timed_record(HOUR_MS, "/work", 1),
                    ],
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert!(!picker.take_copy_request());
        assert_eq!(picker.results, [2]);
    }

    #[test]
    fn field_filters_apply_to_whole_records_before_paging_or_copying() {
        let long = format!(
            "echo {} --final",
            "中".repeat(MAX_SHARED_HISTORY_COMMAND_BYTES / 4)
        );
        let mut rows = vec![record(&long, Some("/deep"), 1)];
        rows.extend((0..MAX_RESULTS * 2).map(|i| {
            let path = if i % 2 == 0 { "/deep" } else { "/other" };
            record(&format!("echo {i}"), Some(path), 0)
        }));
        let mut picker = HistoryPickerState::new(rows);
        picker.set_query("cmd:echo cwd:deep");
        assert_eq!(picker.match_count(), MAX_RESULTS + 1);
        picker.change_page(true);
        assert_eq!(picker.selected_command().as_deref(), Some("echo 28"));
        picker.request_copy();
        *picker.query_buffer_mut() = "cmd:--final cwd:deep".into();
        picker.sync_query();
        assert!(picker.take_copy_request());
        assert_eq!(picker.visible_range(), 0..1);
        assert_eq!(picker.selected_command().as_deref(), Some(long.as_str()));
        picker.set_query("-cmd:--final");
        assert_eq!(picker.results[0], 1);
    }

    #[test]
    fn runs_filters_count_command_directory_pairs_without_forcing_grouping() {
        let mut picker = HistoryPickerState::new(vec![
            record("pwd", Some("/work"), 0),
            record("make", Some("/other"), 2),
            record("make", Some("/work"), 2),
            record("make", Some("/work"), 1),
            record("make", Some("/other"), 1),
            record("make", Some("/work"), 0),
            record("printf runs:1", None, 0),
        ]);
        for (query, expected) in [
            ("runs:3", vec![2, 3, 5]),
            ("RUNS:2-3", vec![1, 2, 3, 4, 5]),
            ("次数：3+", vec![2, 3, 5]),
            ("-runs:1", vec![1, 2, 3, 4, 5]),
            ("-次数：2-3", vec![0, 6]),
            ("runs:2+ -runs:3+", vec![1, 4]),
            ("runs:1-3 runs:2-5 -runs:2", vec![2, 3, 5]),
            ("runs:2+ runs:1", vec![]),
            ("printf runs:1", vec![6]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            assert_eq!(picker.results, expected, "{query}");
            assert!(!picker.unique_only());
        }
        picker.set_query("runs:2+ 次数：2+ RUNS:02-2000");
        assert_eq!(picker.filters.as_ref().unwrap().runs.len(), 1);
        assert_eq!(picker.row_detail(4).as_deref(), Some("3 runs"));
        picker.toggle_unique();
        assert_eq!(picker.results, [1, 2]);
        picker.toggle_frequent();
        assert_eq!(picker.results, [2, 1]);
        picker.toggle_unique();
        assert_eq!(picker.results, [1, 2, 3, 4, 5]);
        assert_eq!(picker.groups.count_passes, 1);
    }

    #[test]
    fn runs_filters_count_eligible_rows_before_matching_and_reuse_cached_scores() {
        let mut picker = HistoryPickerState::new(vec![
            timed_record(0, "/work", 0),
            timed_record(MINUTE_MS, "/work", 1),
            timed_record(HOUR_MS, "/work", 2),
            timed_record(DAY_MS, "/work", 1),
            timed_record(0, "/work/src", 2),
            timed_record(HOUR_MS, "/work/src", 1),
            timed_record(MINUTE_MS, "/other", 1),
        ])
        .with_current_directory(Some("/work".into()));
        picker.opened_at_ms = Some(OPENED_MS);
        picker.set_query("runs:2 within:1h under:/work make");
        let rebuilds = picker.rebuild_count;
        assert_eq!(picker.results, [4, 5]);
        picker.set_query("within:1h under:/work 次数：3+ make");
        assert_eq!(picker.results, [0, 1, 2]);
        picker.toggle_directory();
        assert_eq!(picker.groups.count_passes, 1);
        picker.toggle_failed();
        assert!(picker.results.is_empty());
        picker.set_query("within:1h under:/work runs:2 make");
        assert_eq!(picker.results, [1, 2]);
        assert_eq!(picker.row_detail(1).as_deref(), Some("2 runs · 1h ago"));
        picker.toggle_directory();
        assert_eq!(picker.results, [1, 2, 4, 5]);
        assert_eq!(picker.groups.count_passes, 2);
        picker.set_query("runs:2 exit:1 under:/work make");
        assert_eq!(picker.results, [1, 3]);
        picker.toggle_unique();
        assert_eq!(picker.results, [1]);
        picker.set_query("runs:2 exit:1 within:1h under:/work make");
        assert!(picker.results.is_empty());
        assert_eq!(picker.rebuild_count, rebuilds);
    }

    #[test]
    fn runs_filters_span_pages_and_recheck_membership_after_a_refresh() {
        let rows = vec![record("make", None, 1); PICKER_MAX_ENTRIES];
        let mut picker = HistoryPickerState::new(rows);
        picker.set_query("runs:2000");
        picker.jump_to_boundary(true);
        assert_eq!(picker.visible_range().end, PICKER_MAX_ENTRIES);
        assert_eq!(
            picker.row_detail(picker.selected).as_deref(),
            Some("2000 runs")
        );
        picker.request_copy();
        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: vec![record("make", None, 1), record("make", Some("/work"), 1)],
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert!(!picker.take_copy_request());
        assert!(picker.selected_command().is_none());
        picker.set_query("runs:1");
        assert_eq!(picker.results, [0, 1]);
    }

    #[test]
    fn outcomes_classify_command_directory_pairs_without_hiding_individual_runs() {
        let mut picker = HistoryPickerState::new(vec![
            record("make", Some("/work"), 0),
            record("make", Some("/other"), -9),
            record("make", None, 0),
            record("make", Some("/work"), 1),
            record("make", Some("/other"), 0),
            record("make", Some("/work"), 2),
            record("make", None, 0),
            record("check", Some("/work"), 1),
            record("check", Some("/work"), -1),
            record("printf outcome:mixed", None, 0),
        ]);
        for (query, expected) in [
            ("outcome:mixed", vec![0, 1, 3, 4, 5]),
            ("OuTcOmE:ReCoVeReD", vec![0, 3, 5]),
            ("outcome:regressed", vec![1, 4]),
            ("outcome:success", vec![2, 6, 9]),
            ("outcome:failed", vec![7, 8]),
            ("结果：混合 次数：3", vec![0, 3, 5]),
            ("结果：已恢复", vec![0, 3, 5]),
            ("结果：再失败", vec![1, 4]),
            ("结果：全成功 -runs:1", vec![2, 6]),
            ("结果：全失败", vec![7, 8]),
            ("-outcome:mixed", vec![2, 6, 7, 8, 9]),
            ("outcome:mixed -结果：已恢复", vec![1, 4]),
            ("outcome:regressed outcome:recovered", vec![]),
            ("outcome:mixed -outcome:mixed", vec![]),
            ("printf outcome:mixed", vec![9]),
        ] {
            picker.set_query(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            assert_eq!(picker.results, expected, "{query}");
            assert!(!picker.unique_only());
            assert_eq!(picker.run_outcomes(0), None);
        }
        picker.set_query("outcome:mixed 结果：混合");
        assert_eq!(picker.filters.as_ref().unwrap().outcomes.len(), 1);
        assert_eq!(picker.row_detail(3).as_deref(), Some("2 runs"));
        picker.toggle_unique();
        assert_eq!(picker.results, [0, 1]);
        assert_eq!(picker.run_outcomes(0), Some((1, 2)));
        assert_eq!(picker.run_outcomes(1), Some((1, 1)));
        assert_eq!(picker.groups.count_passes, 1);
    }

    #[test]
    fn outcomes_use_latest_eligible_status_and_share_counts_with_runs() {
        let mut picker = HistoryPickerState::new(vec![
            timed_record(0, "/work", 2),
            timed_record(MINUTE_MS, "/work", 0),
            timed_record(HOUR_MS, "/work", 1),
            timed_record(DAY_MS, "/work", 0),
            timed_record(MINUTE_MS, "/work/src", 1),
            timed_record(HOUR_MS, "/work/src", 0),
            timed_record(MINUTE_MS, "/other", 1),
            timed_record(HOUR_MS, "/other", 0),
        ])
        .with_current_directory(Some("/work".into()));
        picker.opened_at_ms = Some(OPENED_MS);
        picker.set_query("under:/work within:1h outcome:regressed make");
        let rebuilds = picker.rebuild_count;
        picker.toggle_unique();
        assert_eq!(picker.results, [0, 4]);
        assert_eq!(picker.run_outcomes(0), Some((1, 2)));
        picker.toggle_directory();
        assert_eq!(picker.results, [0]);
        picker.set_query("under:/work within:1h outcome:mixed runs:3 make");
        assert_eq!(picker.results, [0]);
        assert_eq!(picker.groups.count_passes, 1);
        picker.set_query("-exit:2 under:/work within:1h outcome:recovered runs:2 make");
        assert_eq!(picker.results, [1]);
        assert_eq!(picker.run_outcomes(0), Some((1, 1)));
        picker.toggle_failed();
        assert!(picker.results.is_empty());
        picker.set_query("-exit:2 under:/work within:1h outcome:failed make");
        assert_eq!(picker.results, [2]);
        assert_eq!(picker.run_outcomes(0), Some((0, 1)));
        assert_eq!(picker.groups.count_passes, 3);
        picker.toggle_failed();
        picker.set_query("older:1m outcome:regressed make");
        assert_eq!(picker.results, [2]);
        assert_eq!(picker.run_outcomes(0), Some((1, 1)));
        picker.set_query("exit:0 outcome:success make");
        assert_eq!(picker.results, [1]);
        assert_eq!(picker.run_outcomes(0), Some((2, 0)));
        picker.set_query("exit:0 outcome:mixed make");
        assert!(picker.results.is_empty());
        assert_eq!(picker.rebuild_count, rebuilds);
    }

    #[test]
    fn mixed_toggle_keeps_group_order_and_refresh_replaces_counts_and_old_actions() {
        let mut rows = vec![
            record("make", None, 1),
            record("test", None, 0),
            record("pwd", None, 0),
            record("test", None, 0),
            record("make", None, 0),
            record("test", None, 2),
        ];
        let mut picker = HistoryPickerState::new(rows.clone());
        picker.request_confirm();
        picker.toggle_mixed();
        assert!(!picker.take_confirm_request());
        assert!(picker.mixed_only() && picker.unique_only() && !picker.frequent());
        assert_eq!(picker.results, [0, 1]);
        picker.request_copy();
        picker.toggle_mixed();
        assert!(!picker.take_copy_request());
        assert!(!picker.mixed_only() && picker.unique_only());
        assert_eq!(picker.results, [0, 1, 2]);
        picker.toggle_frequent();
        picker.toggle_mixed();
        assert!(picker.frequent());
        assert_eq!(picker.results, [1, 0]);
        assert_eq!(picker.run_outcomes(0), Some((2, 1)));
        picker.toggle_unique();
        assert_eq!(picker.results, [0, 1, 3, 4, 5]);
        assert_eq!(picker.run_outcomes(0), None);
        picker.toggle_frequent();
        assert_eq!(picker.groups.count_passes, 1);
        picker.select_next();
        assert_eq!(picker.selected_command().as_deref(), Some("make"));
        picker.request_copy();
        rows.insert(0, record("make", None, 0));
        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: rows,
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert!(!picker.take_copy_request());
        assert!(picker.mixed_only() && picker.frequent());
        assert_eq!(picker.results, [0, 2]);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.run_outcomes(0), Some((2, 1)));
        picker.set_query("outcome:recovered");
        assert_eq!(picker.results, [0, 2]);
        picker.set_query("-outcome:mixed");
        assert!(picker.selected_command().is_none());
        assert_eq!(picker.run_outcomes(0), None);
    }

    #[test]
    fn run_outcomes_use_page_local_positions_and_follow_frequency_sorting() {
        let mut rows = Vec::new();
        for i in 0..=MAX_RESULTS {
            let command = format!("make {i}");
            rows.push(record(&command, None, 0));
            rows.push(record(&command, None, 1));
        }
        rows.push(record(&format!("make {MAX_RESULTS}"), None, 2));
        let mut picker = HistoryPickerState::new(rows);
        picker.toggle_mixed();
        assert_eq!(picker.run_outcomes(0), Some((1, 1)));
        assert_eq!(picker.run_outcomes(MAX_RESULTS), None);
        picker.change_page(true);
        assert_eq!(picker.run_outcomes(0), Some((1, 2)));
        assert_eq!(picker.run_outcomes(1), None);
        picker.toggle_frequent();
        assert_eq!(picker.visible_range(), 0..MAX_RESULTS);
        assert_eq!(picker.run_outcomes(0), Some((1, 2)));
        assert_eq!(picker.run_outcomes(1), Some((1, 1)));
        assert_eq!(picker.groups.count_passes, 1);
    }

    #[test]
    fn invalid_history_filters_never_reveal_or_confirm_rows() {
        let mut picker = HistoryPickerState::new(vec![record("ok", None, 0)]);
        for query in [
            "cmd:",
            "-cmd: ok",
            "-目录：",
            "cmd:\"\"",
            "cwd:「  」",
            "命令：『ok」",
            "cmd:\"ok\"suffix",
            "-cwd:foo\"",
            "exit:0 cmd:\"ok",
            "-cmd:\u{fffd}",
            "-cwd:bad\u{202e}path",
            "cm\td:ok",
            "cwd:dir\nname",
            "cmd:ok -cwd:x\ny",
            "under:",
            "under:../work",
            "under:/work/../home",
            "-under:~/work",
            "目录树：「/work",
            "命令：ok -目录树：/work/..",
            "runs:",
            "runs:0",
            "-runs:0+",
            "次数：3-1",
            "-次数：2-",
            "runs:2+3",
            "runs:1-2+",
            "runs:1-2-3",
            "runs:3++",
            "runs:+1",
            "-runs:-1",
            "runs:1,2",
            "runs:1.0",
            "runs:1 runs:1x",
            "runs:1-2001",
            "-runs:2001+",
            "次数：18446744073709551616",
            "ru\tns:1",
            "runs:1\n2",
            "-次数：1\u{202e}2",
            &format!("{}-runs:1", " ".repeat(MAX_HISTORY_QUERY_BYTES)),
            &format!(
                "-runs:{}19",
                "0".repeat(MAX_HISTORY_QUERY_BYTES - "-runs:1".len())
            ),
            &format!("-cmd:{}", "x".repeat(MAX_HISTORY_QUERY_BYTES)),
            &format!("{}-cwd:abc", " ".repeat(MAX_HISTORY_QUERY_BYTES)),
            "outcome:",
            "-outcome: mixed",
            "结果：恢复",
            "-结果：全成功或全失败",
            "outcome:mixed,failed",
            "outcome:success -outcome:bad",
            "runs:1 结果：混合x",
            "outcome:mix\ned",
            "out\tcome:success",
            &format!("{}-outcome:failed", " ".repeat(MAX_HISTORY_QUERY_BYTES)),
            &format!("-outcome:mixed {}", "x".repeat(MAX_HISTORY_QUERY_BYTES)),
            "exit:",
            "-exit:1,",
            "exit:1,,2",
            "-exit:2-1",
            "exit:1-",
            "exit:1-+2",
            "exit:+1",
            "exit:--1",
            "exit:1-2-3",
            "exit:1--2",
            "-exit:-2147483649",
            "exit:2147483648",
            "exit:0 -exit:bad ok",
            "-退出码：3，",
            "exit:0\n1",
            "exit:0\u{202e}",
            "ex\tit:0",
            &format!("-exit:{}911", "1,".repeat(MAX_HISTORY_QUERY_BYTES / 2 - 4)),
            "within:",
            "older:0h",
            "近：000天",
            "早于：-1小时",
            "within:+1d",
            "within:1.5h",
            "within:1",
            "older:1w",
            "older:h",
            "within:1h30m",
            "within:18446744073709551616m",
            "older:18446744073709551615d",
            "within:1\n0m",
            "wit\thin:30m",
            "exit:0 older:1\u{202e}d",
            "within:1m exit:0 older:0d",
            &format!(
                "within:{}1m0",
                "0".repeat(MAX_HISTORY_QUERY_BYTES - "within:1m".len())
            ),
            &format!("{}older:1d", " ".repeat(MAX_HISTORY_QUERY_BYTES)),
        ] {
            picker.set_query(query);
            assert!(picker.query().len() <= MAX_HISTORY_QUERY_BYTES);
            assert!(picker.filter_error().is_some(), "{query:?}");
            picker.toggle_unique();
            assert_eq!(picker.match_count(), 0);
            assert_eq!(picker.selected_command(), None);
            picker.request_confirm();
            assert!(!picker.take_confirm_request());
            picker.request_copy();
            assert!(!picker.take_copy_request());
            assert!(!picker.copy_requested());
        }
        picker.set_query("exit:0");
        assert_eq!(picker.selected_command().as_deref(), Some("ok"));
    }

    #[test]
    fn exit_edits_reuse_scores_and_recompute_unique_after_eligibility() {
        let mut picker = HistoryPickerState::new(vec![
            record("make", Some("/one"), 0),
            record("make", Some("/one"), 1),
            record("make", Some("/one"), 2),
            record("make", Some("/two"), 2),
        ])
        .with_current_directory(Some("/one".into()));
        picker.set_query("make");
        picker.toggle_unique();
        let scores = picker.rebuild_count;
        assert_eq!(picker.results, [0, 3]);
        picker.set_query("exit:1,2 make");
        assert_eq!(picker.results, [1, 3]);
        picker.set_query("exit: make");
        assert!(picker.results.is_empty());
        picker.set_query("exit:2 make");
        assert_eq!(picker.results, [2, 3]);
        picker.toggle_directory();
        assert_eq!(picker.results, [2]);
        picker.toggle_failed();
        picker.set_query("exit:0 make");
        assert!(picker.results.is_empty());
        picker.toggle_failed();
        assert_eq!(picker.results, [0]);
        assert_eq!(picker.rebuild_count, scores);
        // Typing the colon switches from a literal to a filter. It must
        // restore candidates even when the previous fuzzy search found none.
        picker.set_query("exit");
        assert!(picker.results.is_empty());
        picker.set_query("exit:2 make");
        assert_eq!(picker.results, [2]);
    }

    #[test]
    fn copy_wins_over_fill_and_uses_full_command_after_final_edit() {
        let long = "abcdef".repeat(200);
        let mut picker =
            HistoryPickerState::new(vec![record("other", None, 0), record(&long, None, 1)]);
        for copy_first in [true, false] {
            picker.set_query("exit:0");
            if copy_first {
                picker.request_copy();
                picker.request_confirm();
            } else {
                picker.request_confirm();
                picker.request_copy();
            }
            *picker.query_buffer_mut() = "exit:1".into();
            picker.sync_query();
            assert!(!picker.take_confirm_request());
            assert!(picker.copy_requested());
            assert!(picker.take_copy_request());
            assert!(!picker.take_copy_request());
            assert_eq!(picker.selected_command().as_deref(), Some(long.as_str()));
            assert_ne!(display_command(&long), long);
        }
        picker.request_confirm();
        assert!(!picker.take_copy_request());
        assert!(picker.take_confirm_request());
    }

    #[test]
    fn history_copy_expires_on_navigation_filters_and_source_changes() {
        let rows: Vec<_> = (0..=MAX_RESULTS)
            .map(|i| record(&format!("make {i}"), Some("/work"), 1))
            .collect();
        let mut picker =
            HistoryPickerState::new(rows.clone()).with_current_directory(Some("/work".into()));
        picker.set_query("exit:1");
        for action in [
            HistoryPickerState::toggle_directory,
            HistoryPickerState::toggle_failed,
            HistoryPickerState::toggle_unique,
            HistoryPickerState::select_next,
        ] {
            picker.request_copy();
            action(&mut picker);
            assert!(!picker.take_copy_request());
        }
        picker.request_copy();
        picker.change_page(true);
        assert_eq!(picker.visible_range().start, MAX_RESULTS);
        assert!(!picker.take_copy_request());
        let path = PathBuf::from("/history.jsonl");
        picker.request_copy();
        picker.begin_loading(path.clone(), 0);
        assert!(!picker.copy_requested());
        picker.request_copy();
        assert!(!picker.copy_requested());
        let snapshot = |revision, records| jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path.clone()),
                records,
                ..Default::default()
            }),
            revision,
            loading: false,
            error: None,
        };
        assert!(picker.apply_library_snapshot(&snapshot(1, rows)));
        picker.request_copy();
        assert!(picker.apply_library_snapshot(&snapshot(
            2,
            vec![
                record("replacement", Some("/work"), 2),
                record("matching", Some("/work"), 1),
            ]
        )));
        assert!(!picker.take_copy_request());
        assert_eq!(picker.selected_command().as_deref(), Some("matching"));
    }

    #[test]
    fn paging_and_failure_filter_reuse_scores_and_match_a_full_sort() {
        let entries = (0..PICKER_MAX_ENTRIES)
            .map(|i| {
                record(
                    &format!("{}cargo test {i}", "x".repeat(i % 7)),
                    None,
                    if i % 3 == 0 { -1 } else { 0 },
                )
            })
            .collect();
        let mut picker = HistoryPickerState::new(entries);
        for query in ["", "ct", "ct2", "no such command"] {
            picker.set_query(query);
            let rebuilds = picker.rebuild_count;
            for failed in [true, false] {
                picker.toggle_failed();
                let mut expected: Vec<_> = picker
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !failed || entry.exit_code != 0)
                    .filter_map(|(i, entry)| {
                        if query.is_empty() {
                            Some((0, i))
                        } else {
                            SkimMatcherV2::default()
                                .fuzzy_match(&entry.command, query)
                                .map(|score| (score, i))
                        }
                    })
                    .collect();
                expected.sort_by_key(|&(score, _)| std::cmp::Reverse(score));
                assert_eq!(picker.match_count(), expected.len());
                assert_eq!(picker.visible_range().start, 0);
                picker.jump_to_boundary(true);
                assert_eq!(picker.visible_range().end, expected.len());
                assert_eq!(
                    picker.results.get(picker.selected),
                    expected.last().map(|(_, i)| i)
                );
                picker.jump_to_boundary(false);
                assert_eq!(picker.visible_range().start, 0);
                assert_eq!(
                    picker.results.get(picker.selected),
                    expected.first().map(|(_, i)| i)
                );
                picker.change_page(false);
                for (page, rows) in expected.chunks(MAX_RESULTS).enumerate() {
                    assert_eq!(picker.visible_range().start, page * MAX_RESULTS);
                    assert_eq!(
                        picker.results,
                        rows.iter().map(|&(_, i)| i).collect::<Vec<_>>()
                    );
                    picker.select_last();
                    assert_eq!(
                        picker.selected_command().unwrap(),
                        picker.entries[rows.last().unwrap().1].command
                    );
                    picker.change_page(true);
                }
                if expected.is_empty() {
                    assert!(picker.selected_command().is_none());
                } else {
                    assert_eq!(picker.visible_range().end, expected.len());
                    while picker.visible_range().start > 0 {
                        let previous = picker.visible_range().start - MAX_RESULTS;
                        picker.change_page(false);
                        assert_eq!(picker.results[0], expected[previous].1);
                    }
                }
                assert_eq!(picker.rebuild_count, rebuilds);
            }
        }
    }

    #[test]
    fn directory_filter_is_exact_and_reuses_scores_and_unique_groups() {
        let cwd = "/work/项目 ";
        let mut picker = HistoryPickerState::new(vec![
            record("git status", Some("/work/项目"), 1),
            record("git status", Some(cwd), 0),
            record("git status", Some("/work/项目 /sub"), 1),
            record("git status", Some(cwd), 1),
            record("git status", Some(cwd), 2),
            record("git status", Some("/WORK/项目 "), 1),
            record("git status", None, 1),
            record("pwd", Some(cwd), 0),
        ])
        .with_current_directory(Some(cwd.into()));
        assert_eq!(picker.current_directory(), Some(cwd));
        assert!(!picker.directory_only());
        picker.set_query("git");
        let rebuilds = picker.rebuild_count;
        picker.toggle_unique();
        picker.select_last();
        picker.needs_focus = false;
        picker.request_confirm();
        picker.toggle_directory();
        assert!(picker.directory_only() && picker.needs_focus);
        assert!(!picker.take_confirm_request());
        assert_eq!(picker.results, [1]);
        picker.toggle_failed();
        assert_eq!(picker.results, [3]);
        picker.toggle_directory();
        assert_eq!(picker.match_count(), 5);
        picker.toggle_directory();
        picker.toggle_unique();
        assert_eq!(picker.results, [3, 4]);
        assert_eq!(picker.rebuild_count, rebuilds);
        picker.toggle_failed();
        picker.set_query("");
        assert_eq!(picker.results, [1, 3, 4, 7]);
    }

    #[test]
    fn unavailable_directory_does_not_match_unknown_rows_or_confirm_them() {
        for cwd in [
            None,
            Some(String::new()),
            Some("   ".into()),
            Some("/bad\npath".into()),
            Some("/bad\u{202e}".into()),
            Some("/bad\u{fffd}".into()),
            Some("x".repeat(MAX_HISTORY_CWD_BYTES + 1)),
        ] {
            let mut picker = HistoryPickerState::new(vec![
                record("pwd", Some("/ok"), 0),
                record("make", None, 1),
            ])
            .with_current_directory(cwd);
            assert_eq!(picker.current_directory(), None);
            picker.select_last();
            picker.request_confirm();
            picker.toggle_directory();
            assert!(!picker.take_confirm_request());
            assert!(!picker.directory_only());
            assert_eq!(picker.results, [0, 1]);
            assert_eq!(picker.selected, 1);
        }
    }

    #[test]
    fn directory_filter_follows_refreshes_and_resets_paging() {
        let path = PathBuf::from("/history.jsonl");
        let snapshot = |revision, records| jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path.clone()),
                records,
                ..Default::default()
            }),
            revision,
            loading: false,
            error: None,
        };
        let mut picker =
            HistoryPickerState::new(Vec::new()).with_current_directory(Some("/work".into()));
        picker.begin_loading(path.clone(), 0);
        picker.toggle_directory();
        let entries = (0..=MAX_RESULTS)
            .map(|i| record(&format!("test {i}"), Some("/work"), 0))
            .collect();
        assert!(picker.apply_library_snapshot(&snapshot(1, entries)));
        picker.change_page(true);
        assert_eq!(picker.visible_range().start, MAX_RESULTS);
        picker.toggle_directory();
        assert_eq!(picker.visible_range().start, 0);
        picker.toggle_directory();
        picker.request_confirm();
        let entries = vec![
            record("make", Some("/other"), 0),
            record("pwd", Some("/work"), 0),
        ];
        assert!(picker.apply_library_snapshot(&snapshot(2, entries)));
        assert!(!picker.take_confirm_request());
        assert_eq!(picker.results, [1]);
        assert!(picker.apply_library_snapshot(&snapshot(3, vec![])));
        assert!(picker.directory_only());
        assert_eq!(picker.selected_command(), None);
        let entries = vec![record("make", Some("/other"), 0)];
        assert!(picker.apply_library_snapshot(&snapshot(4, entries)));
        assert_eq!(picker.match_count(), 0);
        picker.toggle_directory();
        assert_eq!(picker.selected_command().as_deref(), Some("make"));
    }

    #[test]
    fn unique_keeps_newest_matching_command_per_directory_without_rescoring() {
        let long = "cargo test ".repeat(100);
        let other = format!("{long}x");
        let mut picker = HistoryPickerState::new(vec![
            record("cargo test", Some("/a"), 0),
            record("cargo test", Some("/b"), 1),
            record("cargo test", Some("/a"), 2),
            record("cargo test", Some("/a"), 3),
            record("cargo test", None, 4),
            record("cargo test", None, 5),
            record(&long, None, 6),
            record(&other, None, 7),
        ]);
        assert!(!picker.unique_only());
        assert_eq!(picker.match_count(), 8);
        picker.request_confirm();
        picker.toggle_unique();
        assert!(!picker.take_confirm_request());
        assert_eq!(picker.results, [0, 1, 4, 6, 7]);
        picker.select_last();
        assert_eq!(picker.selected_command().as_deref(), Some(other.as_str()));
        picker.set_query("cargo /");
        let rebuilds = picker.rebuild_count;
        assert_eq!(picker.results, [0, 1]);
        picker.toggle_failed();
        assert_eq!(picker.results, [1, 2]);
        picker.toggle_unique();
        assert_eq!(picker.results, [1, 2, 3]);
        picker.toggle_unique();
        picker.toggle_failed();
        assert_eq!(picker.results, [0, 1]);
        assert_eq!(picker.rebuild_count, rebuilds);
        picker.set_query("cargo /a");
        assert_eq!(picker.results, [0]);
        picker.toggle_failed();
        assert_eq!(picker.results, [2]);
    }

    #[test]
    fn frequent_counts_only_matching_runs_and_keeps_latest_status_per_directory() {
        let mut picker = HistoryPickerState::new(vec![
            timed_record(0, "/work", 0),
            timed_record(MINUTE_MS, "/work/src", 1),
            timed_record(HOUR_MS, "/work", 2),
            timed_record(DAY_MS, "/work/src", 3),
            timed_record(DAY_MS, "/work/src", 4),
            record("make", None, 0),
        ])
        .with_current_directory(Some("/work".into()));
        picker.opened_at_ms = Some(OPENED_MS);
        picker.set_query("make");
        let rebuilds = picker.rebuild_count;
        picker.request_copy();
        picker.toggle_frequent();
        assert!(!picker.take_copy_request());
        assert!(picker.unique_only() && picker.frequent());
        assert_eq!(picker.results, [1, 0, 5]);
        assert_eq!(picker.row_detail(0).as_deref(), Some("3 runs · 1m ago"));
        assert_eq!(picker.row_detail(2).as_deref(), Some("1 run"));
        picker.set_query("under:/work within:1h make");
        assert_eq!(picker.results, [0, 1]);
        assert_eq!(picker.row_detail(0).as_deref(), Some("2 runs · just now"));
        picker.toggle_failed();
        assert_eq!(picker.row_detail(0).as_deref(), Some("1 run · 1m ago"));
        picker.toggle_directory();
        assert_eq!(picker.results, [2]);
        picker.toggle_directory();
        picker.set_query("under:/work -exit:1 make");
        assert_eq!(picker.results, [3, 2]);
        assert_eq!(picker.row_detail(0).as_deref(), Some("2 runs · 1d ago"));
        picker.request_confirm();
        picker.toggle_frequent();
        assert!(!picker.take_confirm_request());
        assert!(picker.unique_only() && !picker.frequent());
        picker.toggle_frequent();
        picker.toggle_unique();
        assert!(!picker.unique_only() && !picker.frequent());
        assert_eq!(picker.results.len(), 3);
        assert_eq!(picker.rebuild_count, rebuilds);
    }

    #[test]
    fn frequent_order_uses_fuzzy_score_then_recency_and_tracks_groups_across_pages() {
        let mut rows = vec![record("xxbuild", None, 0), record("build", None, 0)];
        rows.extend((0..MAX_RESULTS * 2).flat_map(|i| {
            let row = record(&format!("build {i:02}"), None, 2);
            [row.clone(), row]
        }));
        let mut picker = HistoryPickerState::new(rows.clone());
        picker.toggle_frequent();
        assert_eq!(picker.selected_command().as_deref(), Some("build 00"));
        picker.jump_to_boundary(true);
        assert_eq!(picker.results, [0, 1]);
        picker.set_query("build");
        picker.jump_to_boundary(true);
        assert_eq!(picker.results, [1, 0]);
        picker.request_copy();
        let newer = record("xxbuild", None, 1);
        rows.splice(..0, [newer.clone(), newer.clone()]);
        assert!(
            picker.apply_library_snapshot(&jterm_core::workflows::RefreshSnapshot {
                value: Arc::new(HistoryLibrary {
                    records: rows,
                    ..Default::default()
                }),
                revision: 1,
                loading: false,
                error: None,
            })
        );
        assert!(!picker.take_copy_request());
        assert_eq!(picker.visible_range(), 0..MAX_RESULTS);
        assert_eq!(picker.filtered()[picker.selected], &newer);
        assert_eq!(picker.row_detail(0).as_deref(), Some("3 runs"));
        picker.change_page(true);
        picker.change_page(false);
        assert_eq!(picker.selected_command().as_deref(), Some("xxbuild"));
    }

    #[test]
    fn history_scores_each_distinct_pair_once_including_misses() {
        let mut picker = HistoryPickerState::new(
            (0..PICKER_MAX_ENTRIES)
                .map(|i| {
                    let cwd = if i % 3 == 0 { "/src" } else { "/docs" };
                    record("build", Some(cwd), (i % 2) as i32)
                })
                .collect(),
        );
        picker.set_query("build /r");
        assert_eq!(picker.scored_rows, 2);
        assert_eq!(picker.match_count(), PICKER_MAX_ENTRIES.div_ceil(3));
        picker.toggle_unique();
        assert_eq!(picker.results, [0]);
        picker.set_query("exit:1 build /rc");
        assert_eq!(picker.scored_rows, 1);
        assert_eq!(picker.results, [3]);
        picker.toggle_unique();
        assert_eq!(picker.match_count(), PICKER_MAX_ENTRIES / 6);
        picker.set_query("build");
        assert_eq!(picker.scored_rows, 2);
        assert_eq!(picker.match_count(), PICKER_MAX_ENTRIES);
    }

    #[test]
    fn unique_refresh_preserves_the_group_but_requires_new_confirmation() {
        let rows = (0..=MAX_RESULTS)
            .map(|i| record("make", Some(&format!("/work/{i}")), 1))
            .collect::<Vec<_>>();
        let mut picker = HistoryPickerState::new(rows.clone());
        picker.toggle_unique();
        picker.jump_to_boundary(true);
        assert_eq!(picker.visible_range().start, MAX_RESULTS);
        let mut newer = rows.last().unwrap().clone();
        newer.exit_code = 2;
        let path = PathBuf::from("/history.jsonl");
        picker.begin_loading(path.clone(), 0);
        let snapshot = jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path),
                records: [record("pwd", None, 0), newer.clone()]
                    .into_iter()
                    .chain(rows)
                    .collect(),
                ..Default::default()
            }),
            revision: 1,
            loading: false,
            error: None,
        };
        assert!(picker.apply_library_snapshot(&snapshot));
        assert_eq!(picker.match_count(), MAX_RESULTS + 2);
        assert_eq!(picker.filtered()[picker.selected], &newer);
        assert_eq!(picker.visible_range().start, 0);
        assert!(!picker.take_confirm_request());
        picker.jump_to_boundary(true);
        picker.toggle_unique();
        assert_eq!(picker.visible_range().start, 0);
        assert_eq!(picker.match_count(), MAX_RESULTS + 3);
    }

    #[test]
    fn refresh_tracks_the_exact_record_across_pages_and_resets_on_query_edit() {
        let history = (0..MAX_RESULTS * 2)
            .map(|i| record("cargo test", Some(&format!("/work/{i}")), 1))
            .collect::<Vec<_>>();
        let mut picker = HistoryPickerState::new(history.clone());
        picker.set_query("cargo");
        picker.toggle_failed();
        picker.select_last();
        let selected = picker.filtered()[picker.selected].clone();
        let path = PathBuf::from("/history.jsonl");
        picker.begin_loading(path.clone(), 0);
        picker.change_page(true);
        picker.jump_to_boundary(true);
        picker.select_next();
        picker.select_first();
        assert_eq!(picker.visible_range().start, 0);
        assert_eq!(picker.filtered()[picker.selected], &selected);
        let mut records = history;
        records.insert(0, record("cargo test", Some("/work/new"), 1));
        let snapshot = jterm_core::workflows::RefreshSnapshot {
            value: Arc::new(HistoryLibrary {
                path: Some(path),
                records,
                ..Default::default()
            }),
            revision: 1,
            loading: false,
            error: None,
        };
        assert!(picker.apply_library_snapshot(&snapshot));
        assert!(picker.failed_only());
        assert_eq!(picker.visible_range().start, MAX_RESULTS);
        assert_eq!(picker.filtered()[picker.selected], &selected);
        picker.set_query("cargo test");
        assert_eq!(picker.visible_range().start, 0);
        assert_eq!(picker.filtered()[0].cwd.as_deref(), Some("/work/new"));
        picker.set_query("cargo\u{202e}");
        picker.toggle_failed();
        assert_eq!(picker.match_count(), 0);
        assert_eq!(picker.selected_command(), None);
    }

    #[test]
    fn results_are_capped_so_navigation_matches_the_drawn_list() {
        let entries = (0..MAX_RESULTS + 5)
            .map(|i| record(&format!("command-{i}"), None, 0))
            .collect();
        let mut state = HistoryPickerState::new(entries);
        assert_eq!(state.filtered().len(), MAX_RESULTS);

        state.select_prev();
        assert_eq!(state.selected, MAX_RESULTS - 1);
        state.select_next();
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_command().as_deref(), Some("command-0"));
    }

    #[test]
    fn history_file_keeps_repeated_runs_until_after_status_and_directory_filtering() {
        let root = TestDir::new("runs");
        let path = root.join("history.jsonl");
        for (command, cwd, status, time) in [
            ("make", "/work", 1, 100),
            ("make", "/work/src", 2, 110),
            ("make", "/work", 0, 120),
            ("pwd", "/work", 0, 130),
        ] {
            command_history::append(
                &path,
                PICKER_MAX_ENTRIES,
                command,
                Some(cwd),
                status,
                Some(time),
            )
            .unwrap();
        }
        let mut picker = HistoryPickerState::load(&path);
        assert_eq!(picker.match_count(), 4);
        assert_eq!(picker.selected_command().as_deref(), Some("pwd"));
        picker.set_query("under:/work runs:2");
        assert_eq!(picker.match_count(), 2);
        assert!(picker
            .filtered()
            .iter()
            .all(|row| row.cwd.as_deref() == Some("/work")));
        picker.set_query("");
        picker.toggle_frequent();
        assert_eq!(picker.match_count(), 3);
        assert_eq!(picker.selected_command().as_deref(), Some("make"));
        assert!(picker.row_detail(0).unwrap().starts_with("2 runs"));
        assert_eq!(picker.filtered()[0].end_time_ms, Some(120));
        picker.set_query("under:/work outcome:recovered");
        assert_eq!(picker.match_count(), 1);
        assert_eq!(picker.run_outcomes(0), Some((1, 1)));
        assert_eq!(picker.filtered()[0].end_time_ms, Some(120));
        picker.set_query("under:/work exit:1,2 make");
        assert_eq!(picker.match_count(), 2);
        assert_eq!(picker.filtered()[0].cwd.as_deref(), Some("/work/src"));
        picker.set_query("-under:/work/src exit:1 make");
        assert_eq!(picker.match_count(), 1);
        assert_eq!(picker.filtered()[0].end_time_ms, Some(100));
    }

    #[test]
    fn history_file_requires_complete_bounded_lines_and_valid_metadata() {
        let root = TestDir::new("framing");
        let path = root.join("history.jsonl");
        let command = "界".repeat(MAX_SHARED_HISTORY_COMMAND_BYTES / 3) + "x";
        let cwd = "/".repeat(MAX_HISTORY_CWD_BYTES);
        let valid = record(&command, Some(&cwd), i32::MIN);
        let mut bytes = serde_json::to_vec(&valid).unwrap();
        bytes.resize(HISTORY_LINE_BYTES - 2, b' ');
        bytes.extend_from_slice(b"\r\n");
        // This otherwise-valid line exceeds the budget by its final LF.
        bytes.extend_from_slice(br#"{"command":"too long","exit_code":0}"#);
        bytes.resize(2 * HISTORY_LINE_BYTES, b' ');
        bytes.push(b'\n');
        for invalid in [
            record(&(command + " "), None, 0),
            record("oversize cwd", Some(&(cwd + "x")), 0),
            record("echo\nrun", None, 0),
            record("pwd", Some("/bad\u{202e}path"), 1),
        ] {
            serde_json::to_writer(&mut bytes, &invalid).unwrap();
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(b"\xff\n");
        bytes.extend_from_slice(
            br#"{"command":"bad status","exit_code":2147483648}
{"command":"bad time","exit_code":0,"end_time_ms":-1}
{"command":"bad cwd","cwd":false,"exit_code":0}
{"command":"bad fields","exit_code":0,"exit_code":1}
{"command":"pwd","cwd":"/work/\ufffd","exit_code":0}
{"command":"echo \u754c","cwd":"\/work","exit_code":1}
{"command":"incomplete","exit_code":0}"#,
        );
        write_private(&path, bytes);
        let loaded = HistoryLibrary::load(path);
        assert!(loaded.error.is_none());
        assert!(!loaded.tail_truncated);
        assert_eq!(
            loaded.records,
            [
                record("echo 界", Some("/work"), 1),
                record("pwd", None, 0),
                valid
            ]
        );
    }

    #[test]
    fn history_file_tail_boundary_requires_a_separator_and_rejects_short_reads() {
        let root = TestDir::new("tail");
        let path = root.join("history.jsonl");
        let mut bytes = b"x{\"command\":\"first\",\"exit_code\":0}\n".to_vec();
        let last = b"\n{\"command\":\"last\",\"exit_code\":0}\n";
        bytes.resize(HISTORY_TAIL_BYTES as usize + 1 - last.len(), b'x');
        bytes.extend_from_slice(last);
        for (separator, count) in [(b'x', 1), (b'\n', 2)] {
            bytes[0] = separator;
            write_private(&path, &bytes);
            let loaded = HistoryLibrary::load(path.clone());
            assert!(loaded.tail_truncated);
            assert_eq!(loaded.records.len(), count);
            assert_eq!(loaded.records[0].command, "last");
        }
        write_private(&path, &bytes[1..]);
        let loaded = HistoryLibrary::load(path);
        assert!(!loaded.tail_truncated);
        assert_eq!(loaded.records.len(), 2);
        let mut short = io::Cursor::new(last);
        assert!(matches!(
            read_history_runs(&mut short, last.len() as u64 + 1),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[cfg(unix)]
    #[test]
    fn history_file_refuses_linked_history_and_lock_entries() {
        let root = TestDir::new("links");
        let path = root.join("history.jsonl");
        write_private(&path, b"{\"command\":\"pwd\",\"exit_code\":0}\n");
        let linked = root.join("linked.jsonl");
        std::os::unix::fs::symlink(&path, &linked).unwrap();
        assert!(HistoryLibrary::load(linked).error.is_some());
        std::os::unix::fs::symlink(&path, root.join("history.jsonl.lock")).unwrap();
        assert!(HistoryLibrary::load(path).error.is_some());
    }

    #[test]
    fn load_reads_a_bounded_newest_first_slice() {
        let root = TestDir::new("bounded-load");
        let path = root.join("history.jsonl");
        let mut contents = String::new();
        for i in 0..PICKER_MAX_ENTRIES + 10 {
            contents.push_str(&format!("{{\"command\":\"cmd-{i}\",\"exit_code\":0}}\n"));
        }
        write_private(&path, contents);

        let state = HistoryPickerState::load(&path);

        assert_eq!(state.entries.len(), PICKER_MAX_ENTRIES);
        assert_eq!(
            state.entries.first().map(|r| r.command.as_str()),
            Some(format!("cmd-{}", PICKER_MAX_ENTRIES + 9).as_str())
        );
    }

    #[test]
    fn load_of_a_missing_file_yields_an_empty_picker() {
        let root = TestDir::new("missing-file");
        let path = root.join("history.jsonl");
        let state = HistoryPickerState::load(&path);
        assert!(state.filtered().is_empty());
        assert_eq!(state.selected_command(), None);
    }
}
