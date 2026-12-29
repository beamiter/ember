#[path = "../vendor/palette_viewport.rs"]
pub(crate) mod viewport;
use crate::review_text::{bound_input_line, contains_spoofing_or_replacement};
use fuzzy_matcher::skim::SkimMatcherV2;
/// 命令调色板模块
use fuzzy_matcher::FuzzyMatcher;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

static NEXT_PALETTE_OPENING: AtomicU64 = AtomicU64::new(1);

// On X11 a focus change can deliver these notifications with the next
// keystroke. Neither edits text. Preedit, commit and delete still own input.
#[allow(deprecated)]
pub(crate) fn ime_lifecycle(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Ime(egui::ImeEvent::Enabled | egui::ImeEvent::Disabled)
    )
}

fn allocate_palette_opening(counter: &AtomicU64) -> u64 {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current
            .checked_add(1)
            .expect("palette opening identity exhausted");
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return current,
            Err(observed) => current = observed,
        }
    }
}

/// Ask-AI request budget, enforced fail-closed at the palette entry (forge's
/// `MAX_AI_QUERY_BYTES`). The number is core's own `MAX_USER_PROMPT_BYTES`
/// (jterm_core/src/ai/mod.rs:41), which is private: past it `sample_output`
/// elides the middle of the request, so an unbounded request reaches the
/// model with a hole in it and the review card presents the resulting command
/// as an ordinary suggestion. Refusing is the only honest answer.
pub const MAX_AI_QUERY_BYTES: usize = 64 * 1024;
/// One-line overlay query budget, shared with the workflow and history
/// pickers so a paste cannot grow the field and the fuzzy haystack without bound.
pub(crate) const MAX_PALETTE_QUERY_BYTES: usize = jterm_core::workflows::MAX_PICKER_QUERY_BYTES;

/// 命令类别
#[derive(Clone, Debug, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandCategory {
    Session,
    Edit,
    Search,
    Terminal,
    Window,
    Config,
}

impl CommandCategory {
    pub const ALL: [Self; 6] = [
        Self::Session,
        Self::Edit,
        Self::Search,
        Self::Terminal,
        Self::Window,
        Self::Config,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Edit => "Edit",
            Self::Search => "Search",
            Self::Terminal => "Terminal",
            Self::Window => "Window",
            Self::Config => "Config",
        }
    }

    pub fn chinese_name(self) -> &'static str {
        match self {
            Self::Session => "会话",
            Self::Edit => "编辑",
            Self::Search => "搜索",
            Self::Terminal => "终端",
            Self::Window => "窗口",
            Self::Config => "配置",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|category| {
            value.eq_ignore_ascii_case(category.name()) || value == category.chinese_name()
        })
    }
}

impl std::fmt::Display for CommandCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CategoryFilter {
    All,
    Only(CommandCategory),
    Invalid,
}

// Only the first field may narrow the catalog. Keep the remaining query intact
// for the exact binding, agent and fuzzy matchers.
fn split_category(query: &str) -> (CategoryFilter, &str) {
    let Some((field, rest)) = query.trim_start_matches(' ').split_once([':', '：']) else {
        return (CategoryFilter::All, query);
    };
    if !field.eq_ignore_ascii_case("cat") && field != "分类" {
        return (CategoryFilter::All, query);
    }
    let (name, query) = rest.split_once(' ').unwrap_or((rest, ""));
    let filter = CommandCategory::parse(name)
        .map(CategoryFilter::Only)
        .unwrap_or(CategoryFilter::Invalid);
    (filter, query.trim_start_matches(' '))
}

/// 单个命令的信息
#[derive(Clone, Debug)]
pub struct CommandInfo {
    /// 命令名称（显示用）
    pub name: String,
    /// 命令类别
    pub category: CommandCategory,
    /// 命令描述
    pub description: String,
    /// 实际执行的命令
    pub command: crate::keybindings::Command,
}

impl CommandInfo {
    pub fn new(
        name: &str,
        category: CommandCategory,
        description: &str,
        command: crate::keybindings::Command,
    ) -> Self {
        Self {
            name: name.to_string(),
            category,
            description: description.to_string(),
            command,
        }
    }
}

struct SearchKey {
    text: String,
    id: String,
    aliases: &'static [&'static str],
}

impl SearchKey {
    fn fuzzy_score(&self, matcher: &SkimMatcherV2, query: &str) -> Option<i64> {
        // Skim requires an ordered subsequence and folds only ASCII case.
        // Every matching character sequence is also a UTF-8 byte subsequence.
        // Reject misses before Skim builds character buffers, leaving smart
        // case, multibyte boundaries and all scoring to the matcher.
        if query.len() > self.text.len() {
            return None;
        }
        let mut bytes = self.text.bytes();
        for needle in query.bytes() {
            bytes.find(|byte| byte.eq_ignore_ascii_case(&needle))?;
        }
        matcher.fuzzy_match(&self.text, query)
    }
}

/// 命令调色板
pub struct CommandPalette {
    opening: u64,
    /// 所有可用的命令
    all_commands: Vec<CommandInfo>,
    // Keep binding IDs out of ordinary fuzzy scores. Both keys are immutable.
    search_keys: Vec<SearchKey>,
    pub(crate) organism_target: Option<String>,
    pub(crate) query_widget_id: Option<egui::Id>,
    pub(crate) previous_focus: Option<egui::Id>,
    // Rank immutable catalog indices. The native picker borrows its rows and
    // only callers of the original slice API need owned copies.
    category_order: Vec<usize>,
    search_results: Vec<(usize, i64)>,
    owned_results: OnceLock<Vec<(CommandInfo, i64)>>,
    /// 搜索输入
    pub search_query: String,
    /// An oversized Ask-AI edit remains invalid even though its display is bounded.
    ask_ai_input_too_large: bool,
    /// 当前选中的命令索引
    pub selected_index: usize,
    /// 是否打开
    pub is_open: bool,
    /// 是否需要聚焦搜索框
    pub needs_focus: bool,
    /// 最近使用的命令
    recent_commands: VecDeque<crate::keybindings::Command>,
    /// 最大保存的最近使用命令数
    max_recent: usize,
    /// 模糊匹配器
    matcher: SkimMatcherV2,
    /// One-shot keyboard/query scroll intent; pointer and wheel retain control.
    scroll_to_selected: bool,
    /// Resolve Enter only after the query widget applies this frame's edits.
    confirm_requested: Option<Confirmation>,
    /// A failed opening paste must not let next-frame Enter run a recent command.
    awaiting_paste_edit: bool,
    /// Frozen results and the exact active-session generation that owns them.
    pub(crate) quick_select: Option<(u64, crate::quick_select::QuickSelect)>,
    pub(crate) tab_picker: Option<crate::tab_picker::TabPicker>,
    quick_generation: u64,
    pub(crate) viewport: viewport::Viewport,
    /// Keep mark shortcut repeats out of TextEdit even when modifiers lift first.
    pub(crate) quick_mark_held: bool,
    pub(crate) quick_copy_failed: bool,
    query_preedit: bool,
}

/// A confirmed palette action, resolved after the query widget has been edited.
#[derive(Debug, PartialEq, Eq)]
pub enum PaletteAction {
    Command(crate::keybindings::Command),
    AskAi(String),
    /// Copy a command ID or a Quick Select value without dispatching it.
    QuickCopy(String),
    SwitchTab(crate::tab_picker::TabTarget, String),
}

enum Confirmation {
    Selected,
    Control(egui::Id),
    CtrlEnter { ask_ai: bool, composing: bool },
    OpeningAgent,
    Slot(usize),
    AllMatches,
    JsonMatches,
    Paths,
    Arguments,
    FileNames,
    Directories,
    Mark { range: bool },
    MarkedMatches,
}

// The first alias is the visible title. Keep the two split directions in terms
// of their visible layout, as terminal toolkits name their axes differently.
const CHINESE_COMMANDS: &[(crate::keybindings::Command, &[&str])] = {
    use crate::keybindings::Command::*;
    &[
        (
            QuickSelect,
            &["快速选择", "快速提取", "提取路径", "复制路径"],
        ),
        (EditCopy, &["复制", "复制选区"]),
        (
            SearchOpen,
            &["查找文本", "查找终端", "搜索终端", "终端查找", "终端搜索"],
        ),
        (
            SearchReplaceToggle,
            &["查找替换", "查找和替换", "查找与替换", "替换选区"],
        ),
        (SearchNext, &["下一个匹配", "查找下一个"]),
        (SearchPrev, &["上一个匹配", "查找上一个"]),
        (
            WorkflowPickerToggle,
            &["工作流", "打开工作流", "搜索工作流"],
        ),
        (
            BlockSearchToggle,
            &["跨块搜索", "跨块查找", "搜索命令块", "查找命令块"],
        ),
        (
            HistoryPickerToggle,
            &["命令历史", "历史命令", "搜索命令历史", "查找历史命令"],
        ),
        (UiHistoryReload, &["重载界面历史", "重新加载界面历史"]),
        (SessionNew, &["新建标签页", "新建标签", "新标签页"]),
        (SessionNewChat, &["新建聊天标签页"]),
        (SessionNewBlock, &["新建命令块标签页"]),
        (SessionPrev, &["上一个标签页", "上一个标签", "上一标签页"]),
        (SessionNext, &["下一个标签页", "下一个标签", "下一标签页"]),
        (SessionRecent, &["最近标签页", "最近标签", "切回标签页"]),
        (
            SessionSwitcher,
            &["切换标签", "切换标签页", "搜索标签页", "查找标签页"],
        ),
        (SessionLast, &["最后一个标签页"]),
        (TerminalSplitVertical, &["左右分屏", "左右拆分", "左右分栏"]),
        (
            TerminalSplitHorizontal,
            &["上下分屏", "上下拆分", "上下分栏"],
        ),
        (PaneZoomToggle, &["缩放窗格", "缩放分屏", "最大化窗格"]),
        (PaneFocusNext, &["下一个窗格"]),
        (PaneFocusPrev, &["上一个窗格"]),
        (PaneFocusLeft, &["聚焦左侧窗格", "向左切换窗格"]),
        (PaneFocusRight, &["聚焦右侧窗格", "向右切换窗格"]),
        (PaneFocusUp, &["聚焦上方窗格", "向上切换窗格"]),
        (PaneFocusDown, &["聚焦下方窗格", "向下切换窗格"]),
        (PaneEqualize, &["均分窗格", "平分窗格"]),
        (PaneSwap, &["交换窗格"]),
        (FontIncrease, &["放大字体", "增大字号", "字体放大"]),
        (FontDecrease, &["缩小字体", "减小字号", "字体缩小"]),
        (FontReset, &["重置字体", "重置字号", "恢复字号"]),
        (ConfigOpen, &["打开设置", "设置", "终端设置"]),
        (BlockJumpPrevBookmark, &["上一个书签"]),
        (BlockJumpNextBookmark, &["下一个书签"]),
        (BlockToggleBookmark, &["切换命令块书签", "切换书签"]),
        (BlockJumpFirstFailed, &["首个失败命令块"]),
        (BlockJumpPrevFailed, &["上一个失败命令块"]),
        (BlockJumpNextFailed, &["下一个失败命令块"]),
        (BlockCompareSelected, &["比较命令块输出", "对比命令块"]),
        (BlockCopyCommand, &["复制命令块命令", "复制命令"]),
        (BlockCopyOutput, &["复制命令块输出", "复制输出"]),
        (BlockCollapseSelected, &["折叠选中命令块", "折叠输出"]),
        (BlockExpandSelected, &["展开选中命令块", "展开输出"]),
        (AgentSessions, &["智能体会话", "代理会话"]),
        (
            AgentWorkspaceToggle,
            &["切换智能体工作区", "切换代理工作区"],
        ),
        (TaskToggle, &["切换任务面板", "智能体任务"]),
        (SidebarToggle, &["切换侧栏", "切换侧边栏"]),
        (CopyDirectory, &["复制当前目录", "复制工作目录", "复制目录"]),
        (WallpaperToggle, &["切换壁纸", "切换工作区壁纸"]),
        (WallpaperShow, &["显示壁纸"]),
        (WallpaperHide, &["隐藏壁纸"]),
        (WallpaperMotion, &["切换壁纸动画", "壁纸动画"]),
        (WallpaperNext, &["下一张壁纸", "下一个壁纸"]),
        (WallpaperPrevious, &["上一张壁纸", "上一个壁纸"]),
        (HelpToggle, &["键盘快捷键", "快捷键帮助"]),
        (RemotePicker, &["连接远程主机", "远程连接"]),
        (RemoteDesktop, &["远程桌面"]),
        (Vim9QuickOpen, &["快速打开文件"]),
        (Vim9Goto, &["跳转到行"]),
        (Vim9Search, &["项目搜索", "搜索项目"]),
    ]
};

pub fn chinese_aliases(command: &crate::keybindings::Command) -> &'static [&'static str] {
    if let crate::keybindings::Command::WallpaperSet(theme) = command {
        return theme.command_aliases();
    }
    CHINESE_COMMANDS
        .iter()
        .find(|(candidate, _)| candidate == command)
        .map_or(&[], |(_, aliases)| *aliases)
}

fn chinese_term(query: &str) -> Option<String> {
    let text = query.trim_start_matches([' ', '　']);
    let text = text.strip_prefix('>').unwrap_or(text);
    if text.is_ascii()
        || !text
            .chars()
            .all(|c| matches!(c, ' ' | '　' | '\u{4e00}'..='\u{9fff}'))
    {
        return None;
    }
    let text = text.replace([' ', '　'], "");
    (text.chars().count() >= 2).then_some(text)
}

fn chinese_terminal_action(query: &str) -> Option<crate::keybindings::Command> {
    if let Some(show) = crate::config::WelcomeTheme::visibility_query(query) {
        return Some(if show {
            crate::keybindings::Command::WallpaperShow
        } else {
            crate::keybindings::Command::WallpaperHide
        });
    }
    let text = chinese_term(query)?;
    CHINESE_COMMANDS
        .iter()
        .find(|(_, aliases)| aliases.contains(&text.as_str()))
        .map(|(command, _)| command.clone())
}

// A complete binding ID is an exact lookup. An explicit field also accepts
// contiguous fragments such as "id:focus_" or a namespace like "id:block:".
enum IdQuery<'a> {
    Exact { namespace: &'a str, id: &'a str },
    Fragment(&'a str),
}

fn id_query(query: &str) -> Option<IdQuery<'_>> {
    let query = query.trim_matches(' ');
    let (field, term) = query.split_once([':', '：'])?;
    if field.eq_ignore_ascii_case("id") || field == "标识" {
        Some(IdQuery::Fragment(term.trim_matches(' ')))
    } else if query
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
    {
        Some(IdQuery::Exact {
            namespace: field,
            id: query,
        })
    } else {
        None
    }
}

// An IME can commit a whole phrase with ideographic spaces. Normalize
// only recognized local commands, before the general review-text filter.
// Keep prompt text, Quick Select values and other Unicode controls untouched.
fn terminal_query(query: &str) -> String {
    if query.len() <= MAX_PALETTE_QUERY_BYTES && query.contains('　') {
        let normalized = query.replace('　', " ");
        let (category, term) = split_category(&normalized);
        if matches!(category, CategoryFilter::Only(_))
            || chinese_terminal_action(term).is_some()
            || crate::config::WelcomeTheme::palette_query(&normalized).is_some()
        {
            return crate::review_text::bounded_picker_filter(&normalized);
        }
    }
    let mut bounded = bound_input_line(query, MAX_PALETTE_QUERY_BYTES);
    // Never turn a truncated or joined paste into a different ID, category
    // or localized action.
    if query != bounded
        && ((query.trim_ascii() != bounded.trim_ascii() && id_query(&bounded).is_some())
            || split_category(&bounded).0 != CategoryFilter::All
            || chinese_term(&bounded).is_some()
            || crate::config::WelcomeTheme::palette_query(query).is_some()
            || crate::config::WelcomeTheme::palette_query(&bounded).is_some()
            || crate::config::WelcomeTheme::visibility_query(query).is_some()
            || crate::config::WelcomeTheme::visibility_query(&bounded).is_some())
    {
        bounded = bound_input_line(&format!("\u{fffd}{bounded}"), MAX_PALETTE_QUERY_BYTES);
    }
    bounded
}

// A short, explicit agent query can put the provider before or after
// the action. Avoid letting a word in a resume description outrank
// the requested new session. All other queries keep their fuzzy order.
fn preferred_agent_action(query: &str) -> Option<crate::keybindings::Command> {
    use crate::keybindings::Command;
    if query.chars().any(char::is_control) {
        return None;
    }
    let lower = query.to_ascii_lowercase();
    // A Chinese verb can touch either end of the product name. Move only
    // one verb to the front so the exact grammar still rejects extra words.
    let text = lower.trim_matches(' ');
    let (verb, rest) = [
        ("打开", "open"),
        ("新建", "new"),
        ("恢复", "resume"),
        ("继续", "resume"),
    ]
    .into_iter()
    .find_map(|(word, verb)| {
        text.strip_prefix(word)
            .or_else(|| text.strip_suffix(word))
            .map(|rest| (Some(verb), rest))
    })
    .unwrap_or((None, text));
    let mut words = verb.into_iter().chain(rest.split_ascii_whitespace());
    let first = words.next()?;
    let second = words.next().unwrap_or("");
    let third = words.next();
    if words.next().is_some() {
        return None;
    }
    let (provider, action) = match (first, second, third) {
        ("codex", "resume", Some("--last")) => return Some(Command::AgentResumeCodex),
        #[cfg(unix)]
        ("codex", "ide", None) | ("open", "codex", Some("ide")) => {
            return Some(Command::ShowCodexIde)
        }
        ("new" | "open" | "resume" | "continue", provider, None | Some("cli")) => (provider, first),
        (provider, "cli", action) => (provider, action.unwrap_or("")),
        (provider, action, None) => (provider, action),
        _ => return None,
    };
    match (provider, action) {
        ("codex", "" | "sidebar") => Some(Command::ShowCodexCli),
        ("codex", "new" | "open") => Some(Command::AgentLaunchCodex),
        ("codex", "resume" | "continue" | "--last") => Some(Command::AgentResumeCodex),
        ("agy" | "antigravity", "" | "new" | "open") => Some(Command::AgentLaunchAgy),
        ("agy" | "antigravity", "resume" | "continue" | "--continue") => {
            Some(Command::AgentResumeAgy)
        }
        _ => None,
    }
}

impl CommandPalette {
    pub fn new() -> Self {
        let matcher = SkimMatcherV2::default();
        let all_commands = Self::build_commands();
        let mut category_order: Vec<_> = (0..all_commands.len()).collect();
        category_order.sort_unstable_by_key(|&i| (all_commands[i].category, i));
        let search_keys = all_commands
            .iter()
            .map(|cmd| SearchKey {
                text: format!("{} {}", cmd.name, cmd.description),
                id: cmd.command.to_string(),
                aliases: chinese_aliases(&cmd.command),
            })
            .collect();

        Self {
            opening: 0,
            search_results: Vec::with_capacity(all_commands.len()),
            owned_results: OnceLock::new(),
            category_order,
            all_commands,
            search_keys,
            organism_target: None,
            query_widget_id: None,
            previous_focus: None,
            search_query: String::new(),
            ask_ai_input_too_large: false,
            selected_index: 0,
            is_open: false,
            needs_focus: false,
            recent_commands: VecDeque::new(),
            max_recent: 10,
            matcher,
            scroll_to_selected: true,
            confirm_requested: None,
            awaiting_paste_edit: false,
            quick_select: None,
            tab_picker: None,
            quick_generation: 0,
            viewport: Default::default(),
            quick_mark_held: false,
            quick_copy_failed: false,
            query_preedit: false,
        }
    }

    /// Stable for one opening; no command or user query appears in this key.
    pub fn window_id(&self) -> egui::Id {
        egui::Id::new(("command_palette", self.opening))
    }

    /// Gesture identity follows the complete action, not its visible row index.
    pub fn command_row_id(&self, command: &crate::keybindings::Command) -> egui::Id {
        self.window_id().with(("command", command))
    }

    /// A changed request cannot inherit an earlier Ask-AI button press.
    pub fn ask_ai_row_id(&self, request: &str) -> egui::Id {
        self.window_id().with(("ask_ai", request))
    }

    /// 所有可用命令（供帮助面板等枚举使用）
    pub fn all_commands(&self) -> &[CommandInfo] {
        &self.all_commands
    }

    /// 构建所有可用命令列表
    fn build_commands() -> Vec<CommandInfo> {
        let mut commands = vec![
            CommandInfo::new(
                "Show Codex CLI conversations",
                CommandCategory::Session,
                "Focus sidebar search in Agent Workspace without resuming a session",
                crate::keybindings::Command::ShowCodexCli,
            ),
            #[cfg(unix)]
            CommandInfo::new(
                "Show Codex IDE",
                CommandCategory::Session,
                "Choose a local project or return to the open conversation",
                crate::keybindings::Command::ShowCodexIde,
            ),
            CommandInfo::new(
                "Open Codex CLI in new tab",
                CommandCategory::Session,
                "Start in the active local terminal directory without sending a prompt",
                crate::keybindings::Command::AgentLaunchCodex,
            ),
            CommandInfo::new(
                "Open agy CLI in new tab",
                CommandCategory::Session,
                "Start in the active local terminal directory without sending a prompt",
                crate::keybindings::Command::AgentLaunchAgy,
            ),
            CommandInfo::new(
                "Resume Codex CLI in new tab",
                CommandCategory::Session,
                "Continue the latest conversation with codex resume --last",
                crate::keybindings::Command::AgentResumeCodex,
            ),
            CommandInfo::new(
                "Resume agy CLI in new tab",
                CommandCategory::Session,
                "Continue the latest Antigravity conversation with agy --continue",
                crate::keybindings::Command::AgentResumeAgy,
            ),
            CommandInfo::new(
                "Agent Sessions",
                CommandCategory::Session,
                "Find Codex and Claude conversations, inspect activity and resume in a new tab",
                crate::keybindings::Command::AgentSessions,
            ),
            CommandInfo::new(
                "Toggle Agent Tasks Panel",
                CommandCategory::Window,
                "Show or hide the agent Tasks dashboard in the sidebar (experimental; enable it in Settings → AI)",
                crate::keybindings::Command::TaskToggle,
            ),
            // === 会话管理 ===
            CommandInfo::new(
                "New Tab",
                CommandCategory::Session,
                "Open a new tab with a fresh terminal session",
                crate::keybindings::Command::SessionNew,
            ),
            CommandInfo::new(
                "New Shell tab",
                CommandCategory::Session,
                "Open a local Shell tab without changing the new-tab default",
                crate::keybindings::Command::SessionNewShell,
            ),
            CommandInfo::new(
                "New Block tab",
                CommandCategory::Session,
                "Open a local Block tab without changing the new-tab default",
                crate::keybindings::Command::SessionNewBlock,
            ),
            CommandInfo::new(
                "New Unified tab",
                CommandCategory::Session,
                "Open a local Unified tab without changing the new-tab default",
                crate::keybindings::Command::SessionNewUnified,
            ),
            CommandInfo::new(
                "New Chat tab",
                CommandCategory::Session,
                "Open a local Chat tab without changing the new-tab default",
                crate::keybindings::Command::SessionNewChat,
            ),
            CommandInfo::new(
                "Close Tab",
                CommandCategory::Session,
                "Close the current tab and every pane in it",
                crate::keybindings::Command::SessionClose,
            ),
            CommandInfo::new(
                "Next Tab",
                CommandCategory::Session,
                "Switch to the next tab",
                crate::keybindings::Command::SessionNext,
            ),
            CommandInfo::new(
                "Previous Tab",
                CommandCategory::Session,
                "Switch to the previous tab",
                crate::keybindings::Command::SessionPrev,
            ),
            CommandInfo::new(
                "Last Tab",
                CommandCategory::Session,
                "Switch to the last tab",
                crate::keybindings::Command::SessionLast,
            ),
            CommandInfo::new(
                "Switch Tab",
                CommandCategory::Session,
                "Search open tabs by their visible titles and state",
                crate::keybindings::Command::SessionSwitcher,
            ),
            CommandInfo::new(
                "Switch to last used tab",
                CommandCategory::Session,
                "Return to the most recent other tab and its focused pane",
                crate::keybindings::Command::SessionRecent,
            ),
            CommandInfo::new(
                "Last Active Session",
                CommandCategory::Session,
                "Switch back to the most recently focused pane, in whichever tab it lives",
                crate::keybindings::Command::SessionPrevActive,
            ),
            // === 编辑操作 ===
            CommandInfo::new(
                "Copy",
                CommandCategory::Edit,
                "Copy selected text to clipboard",
                crate::keybindings::Command::EditCopy,
            ),
            CommandInfo::new(
                "Quick Select",
                CommandCategory::Edit,
                "Copy paths, URLs, addresses, hashes and UUIDs from this pane",
                crate::keybindings::Command::QuickSelect,
            ),
            CommandInfo::new(
                "Paste",
                CommandCategory::Edit,
                "Paste from clipboard",
                crate::keybindings::Command::EditPaste,
            ),
            // === 搜索操作 ===
            CommandInfo::new(
                "Open Search",
                CommandCategory::Search,
                "Open the search panel",
                crate::keybindings::Command::SearchOpen,
            ),
            CommandInfo::new(
                "Close Search",
                CommandCategory::Search,
                "Close the search panel",
                crate::keybindings::Command::SearchClose,
            ),
            CommandInfo::new(
                "Search Next",
                CommandCategory::Search,
                "Jump to next search match",
                crate::keybindings::Command::SearchNext,
            ),
            CommandInfo::new(
                "Search Previous",
                CommandCategory::Search,
                "Jump to previous search match",
                crate::keybindings::Command::SearchPrev,
            ),
            CommandInfo::new(
                "Previous Search History",
                CommandCategory::Search,
                "Load the previous search query",
                crate::keybindings::Command::SearchHistoryPrev,
            ),
            CommandInfo::new(
                "Next Search History",
                CommandCategory::Search,
                "Load the next search query",
                crate::keybindings::Command::SearchHistoryNext,
            ),
            CommandInfo::new(
                "Reload UI History",
                CommandCategory::Search,
                "Replace this window's unsaved palette and Find history with the saved lists",
                crate::keybindings::Command::UiHistoryReload,
            ),
            CommandInfo::new(
                "Find and Replace",
                CommandCategory::Search,
                "Preview replacements in the selection, copy the result or type it into the terminal",
                crate::keybindings::Command::SearchReplaceToggle,
            ),
            CommandInfo::new(
                "Search Command History",
                CommandCategory::Search,
                "Search saved commands, filter failures or hide repeats. Enter fills the prompt for review",
                crate::keybindings::Command::HistoryPickerToggle,
            ),
            CommandInfo::new(
                "Open Workflows",
                CommandCategory::Search,
                "Fuzzy-search parameterized command templates; Enter fills the prompt without running it",
                crate::keybindings::Command::WorkflowPickerToggle,
            ),
            // === 终端操作 ===
            CommandInfo::new(
                "Scroll Up",
                CommandCategory::Terminal,
                "Scroll terminal output up; with Ctrl, start selecting command blocks from the newest one",
                crate::keybindings::Command::TerminalScrollUp,
            ),
            CommandInfo::new(
                "Scroll Down",
                CommandCategory::Terminal,
                "Scroll terminal output down; with Ctrl, move or leave the block selection",
                crate::keybindings::Command::TerminalScrollDown,
            ),
            CommandInfo::new(
                "Clear Screen",
                CommandCategory::Terminal,
                "Clear the terminal screen",
                crate::keybindings::Command::TerminalClear,
            ),
            CommandInfo::new(
                "Send Interrupt",
                CommandCategory::Terminal,
                "Send Ctrl+C to the terminal",
                crate::keybindings::Command::TerminalSendSigint,
            ),
            CommandInfo::new(
                "Send End of File",
                CommandCategory::Terminal,
                "Send Ctrl+D to the terminal",
                crate::keybindings::Command::TerminalSendEof,
            ),
            CommandInfo::new(
                "Previous Command Mark",
                CommandCategory::Terminal,
                "Jump to the previous shell command mark",
                crate::keybindings::Command::TerminalJumpPrevMark,
            ),
            CommandInfo::new(
                "Next Command Mark",
                CommandCategory::Terminal,
                "Jump to the next shell command mark",
                crate::keybindings::Command::TerminalJumpNextMark,
            ),
            // === 命令块（block mode）===
            CommandInfo::new(
                "Jump to First Failed Block",
                CommandCategory::Terminal,
                "Select and reveal the oldest command that exited nonzero",
                crate::keybindings::Command::BlockJumpFirstFailed,
            ),
            CommandInfo::new(
                "Copy Block Command",
                CommandCategory::Terminal,
                "Copy the selected (or most recent) command block's command text",
                crate::keybindings::Command::BlockCopyCommand,
            ),
            CommandInfo::new(
                "Copy Block Output",
                CommandCategory::Terminal,
                "Copy the selected (or most recent) command block's output",
                crate::keybindings::Command::BlockCopyOutput,
            ),
            CommandInfo::new(
                "Recall Block Command",
                CommandCategory::Terminal,
                "Insert the selected (or latest) command at the prompt without running it",
                crate::keybindings::Command::BlockRecallCommand,
            ),
            CommandInfo::new(
                "Select Previous Block",
                CommandCategory::Terminal,
                "Move the block selection to the next older command block",
                crate::keybindings::Command::BlockSelectPrev,
            ),
            CommandInfo::new(
                "Select Next Block",
                CommandCategory::Terminal,
                "Move the block selection to the next newer command block",
                crate::keybindings::Command::BlockSelectNext,
            ),
            CommandInfo::new(
                "Select All Blocks",
                CommandCategory::Terminal,
                "Select every completed command block in the active pane",
                crate::keybindings::Command::BlockSelectAll,
            ),
            CommandInfo::new(
                "Reinput Selected Commands",
                CommandCategory::Terminal,
                "Insert selected block commands at the prompt in terminal order without running them",
                crate::keybindings::Command::BlockReinputSelectedCommands,
            ),
            CommandInfo::new(
                "Copy Block",
                CommandCategory::Terminal,
                "Copy the selected (or most recent) block's command and output as plain text",
                crate::keybindings::Command::BlockCopyBlock,
            ),
            CommandInfo::new(
                "Copy Block as Markdown",
                CommandCategory::Terminal,
                "Copy the selected (or most recent) block as a Markdown document",
                crate::keybindings::Command::BlockCopyMarkdown,
            ),
            CommandInfo::new(
                "Jump to Previous Failed Block",
                CommandCategory::Terminal,
                "Select and reveal the nearest failed block older than the selection",
                crate::keybindings::Command::BlockJumpPrevFailed,
            ),
            CommandInfo::new(
                "Jump to Next Failed Block",
                CommandCategory::Terminal,
                "Select and reveal the nearest failed block newer than the selection",
                crate::keybindings::Command::BlockJumpNextFailed,
            ),
            CommandInfo::new(
                "Search Blocks",
                CommandCategory::Terminal,
                "Search every command block's command and output in this session",
                crate::keybindings::Command::BlockSearchToggle,
            ),
            CommandInfo::new(
                "Toggle Block Bookmark",
                CommandCategory::Terminal,
                "Add or remove a bookmark on the active completed block",
                crate::keybindings::Command::BlockToggleBookmark,
            ),
            CommandInfo::new(
                "Toggle Selected Block Collapse",
                CommandCategory::Terminal,
                "Collapse or expand output of the explicitly selected block in the active pane",
                crate::keybindings::Command::BlockToggleCollapse,
            ),
            CommandInfo::new(
                "Collapse Selected Block Outputs",
                CommandCategory::Terminal,
                "Collapse exact retained output for all selected completed blocks in the active pane",
                crate::keybindings::Command::BlockCollapseSelected,
            ),
            CommandInfo::new(
                "Expand Selected Block Outputs",
                CommandCategory::Terminal,
                "Expand output for all selected completed blocks in the active pane",
                crate::keybindings::Command::BlockExpandSelected,
            ),
            CommandInfo::new(
                "Previous Block Bookmark",
                CommandCategory::Terminal,
                "Jump to the previous bookmarked block, wrapping at the start",
                crate::keybindings::Command::BlockJumpPrevBookmark,
            ),
            CommandInfo::new(
                "Next Block Bookmark",
                CommandCategory::Terminal,
                "Jump to the next bookmarked block, wrapping at the end",
                crate::keybindings::Command::BlockJumpNextBookmark,
            ),
            CommandInfo::new(
                "Clear Blocks",
                CommandCategory::Terminal,
                "Remove every completed command block in the active pane (undoable)",
                crate::keybindings::Command::BlockClear,
            ),
            CommandInfo::new(
                "Undo Clear Blocks",
                CommandCategory::Terminal,
                "Restore the blocks removed by the most recent Clear Blocks",
                crate::keybindings::Command::BlockUndoClear,
            ),
            CommandInfo::new(
                "Compare Selected Block Outputs",
                CommandCategory::Terminal,
                "Compare captured output of two completed commands in terminal order",
                crate::keybindings::Command::BlockCompareSelected,
            ),
            CommandInfo::new(
                "Export Selected Blocks as Markdown",
                CommandCategory::Terminal,
                "Write only selected command blocks and captured output to a private Markdown file",
                crate::keybindings::Command::BlockExportSelectedMarkdown,
            ),
            CommandInfo::new(
                "Export Selected Blocks as JSON",
                CommandCategory::Terminal,
                "Write only selected command blocks and captured output to a private JSON file",
                crate::keybindings::Command::BlockExportSelectedJson,
            ),
            CommandInfo::new(
                "Export Session Blocks as Markdown",
                CommandCategory::Terminal,
                "Write retained finalized blocks to a private Markdown file",
                crate::keybindings::Command::BlockExportSessionMarkdown,
            ),
            CommandInfo::new(
                "Export Session Blocks as JSON",
                CommandCategory::Terminal,
                "Write retained finalized blocks to a private JSON file",
                crate::keybindings::Command::BlockExportSessionJson,
            ),
            CommandInfo::new(
                "Split Vertically",
                CommandCategory::Terminal,
                "Create a terminal pane side by side",
                crate::keybindings::Command::TerminalSplitVertical,
            ),
            CommandInfo::new(
                "Split Horizontally",
                CommandCategory::Terminal,
                "Create a terminal pane above or below",
                crate::keybindings::Command::TerminalSplitHorizontal,
            ),
            CommandInfo::new(
                "Close Pane",
                CommandCategory::Terminal,
                "Close the focused pane and its shell session",
                crate::keybindings::Command::TerminalClosePane,
            ),
            CommandInfo::new(
                "Focus Next Pane",
                CommandCategory::Terminal,
                "Move keyboard focus to the next pane",
                crate::keybindings::Command::PaneFocusNext,
            ),
            CommandInfo::new(
                "Focus Previous Pane",
                CommandCategory::Terminal,
                "Move keyboard focus to the previous pane",
                crate::keybindings::Command::PaneFocusPrev,
            ),
            CommandInfo::new(
                "Focus Pane Left",
                CommandCategory::Terminal,
                "Focus the pane physically to the left",
                crate::keybindings::Command::PaneFocusLeft,
            ),
            CommandInfo::new(
                "Focus Pane Right",
                CommandCategory::Terminal,
                "Focus the pane physically to the right",
                crate::keybindings::Command::PaneFocusRight,
            ),
            CommandInfo::new(
                "Focus Pane Up",
                CommandCategory::Terminal,
                "Focus the pane physically above",
                crate::keybindings::Command::PaneFocusUp,
            ),
            CommandInfo::new(
                "Focus Pane Down",
                CommandCategory::Terminal,
                "Focus the pane physically below",
                crate::keybindings::Command::PaneFocusDown,
            ),
            CommandInfo::new(
                "Resize Divider Left",
                CommandCategory::Terminal,
                "Move a vertical pane divider left",
                crate::keybindings::Command::PaneResizeLeft,
            ),
            CommandInfo::new(
                "Resize Divider Right",
                CommandCategory::Terminal,
                "Move a vertical pane divider right",
                crate::keybindings::Command::PaneResizeRight,
            ),
            CommandInfo::new(
                "Resize Divider Up",
                CommandCategory::Terminal,
                "Move a horizontal pane divider up",
                crate::keybindings::Command::PaneResizeUp,
            ),
            CommandInfo::new(
                "Resize Divider Down",
                CommandCategory::Terminal,
                "Move a horizontal pane divider down",
                crate::keybindings::Command::PaneResizeDown,
            ),
            CommandInfo::new(
                "Toggle Pane Zoom",
                CommandCategory::Terminal,
                "Temporarily maximize or restore the focused pane",
                crate::keybindings::Command::PaneZoomToggle,
            ),
            CommandInfo::new(
                "Equalize Panes",
                CommandCategory::Terminal,
                "Reset every pane divider to an even split",
                crate::keybindings::Command::PaneEqualize,
            ),
            CommandInfo::new(
                "Swap Panes",
                CommandCategory::Terminal,
                "Exchange the focused pane with the next one",
                crate::keybindings::Command::PaneSwap,
            ),
            CommandInfo::new(
                "Increase Font Size",
                CommandCategory::Terminal,
                "Make terminal text larger",
                crate::keybindings::Command::FontIncrease,
            ),
            CommandInfo::new(
                "Decrease Font Size",
                CommandCategory::Terminal,
                "Make terminal text smaller",
                crate::keybindings::Command::FontDecrease,
            ),
            CommandInfo::new(
                "Reset Font Size",
                CommandCategory::Terminal,
                "Restore the default terminal text size",
                crate::keybindings::Command::FontReset,
            ),
            // === 窗口操作 ===
            CommandInfo::new(
                "Increase Opacity",
                CommandCategory::Window,
                "Make the window background more opaque",
                crate::keybindings::Command::OpacityIncrease,
            ),
            CommandInfo::new(
                "Decrease Opacity",
                CommandCategory::Window,
                "Make the window background more transparent",
                crate::keybindings::Command::OpacityDecrease,
            ),
            CommandInfo::new(
                "Close Window",
                CommandCategory::Window,
                "Close the entire application",
                crate::keybindings::Command::WindowClose,
            ),
            CommandInfo::new(
                "Copy current directory",
                CommandCategory::Edit,
                "Copy the focused session directory using the same privacy and redaction rules as Session context",
                crate::keybindings::Command::CopyDirectory,
            ),
            CommandInfo::new(
                "Toggle workspace wallpaper",
                CommandCategory::Window,
                "Show or hide the current wallpaper behind terminal sessions",
                crate::keybindings::Command::WallpaperToggle,
            ),
            CommandInfo::new(
                "Show wallpaper",
                CommandCategory::Window,
                "Show the workspace wallpaper without changing the scene or motion preference",
                crate::keybindings::Command::WallpaperShow,
            ),
            CommandInfo::new(
                "Hide wallpaper",
                CommandCategory::Window,
                "Hide the workspace wallpaper without changing the scene or motion preference",
                crate::keybindings::Command::WallpaperHide,
            ),
            CommandInfo::new(
                "Toggle wallpaper animation",
                CommandCategory::Window,
                "Pause or resume wallpaper motion while keeping the background visible",
                crate::keybindings::Command::WallpaperMotion,
            ),
            CommandInfo::new(
                "Next wallpaper",
                CommandCategory::Window,
                "Choose the next scene and enable the workspace wallpaper",
                crate::keybindings::Command::WallpaperNext,
            ),
            CommandInfo::new(
                "Previous wallpaper",
                CommandCategory::Window,
                "Choose the previous scene and enable the workspace wallpaper",
                crate::keybindings::Command::WallpaperPrevious,
            ),
            CommandInfo::new(
                "Toggle Sidebar",
                CommandCategory::Window,
                "Show/hide the file tree sidebar",
                crate::keybindings::Command::SidebarToggle,
            ),
            CommandInfo::new(
                "Toggle Agent Workspace",
                CommandCategory::Window,
                "Switch the sidebar between conversations and terminal tabs (also in Settings > Advanced)",
                crate::keybindings::Command::AgentWorkspaceToggle,
            ),
            CommandInfo::new(
                "Toggle AI Agent",
                CommandCategory::Window,
                "Open/close the AI agent panel (per-command approval)",
                crate::keybindings::Command::AgentToggle,
            ),
            CommandInfo::new(
                "Toggle AI Chats",
                CommandCategory::Window,
                "Open/close the persistent AI chats library (read-only conversations; nothing runs)",
                crate::keybindings::Command::AiChatToggle,
            ),
            CommandInfo::new(
                "Connect to remote host",
                CommandCategory::Session,
                "Open a [[remote_hosts]] destination (ssh or container) in a new session",
                crate::keybindings::Command::RemotePicker,
            ),
            CommandInfo::new(
                "Remote Desktop",
                CommandCategory::Session,
                "Open a JWM remote desktop viewer",
                crate::keybindings::Command::RemoteDesktop,
            ),
            CommandInfo::new(
                "Install or update jsh",
                CommandCategory::Terminal,
                "Install jterm's companion shell, or update the installed one, in a new session",
                crate::keybindings::Command::JshInstall,
            ),
            CommandInfo::new(
                "Toggle Command Palette",
                CommandCategory::Window,
                "Open or close the command palette",
                crate::keybindings::Command::CommandPaletteToggle,
            ),
            CommandInfo::new(
                "Keyboard Shortcuts",
                CommandCategory::Window,
                "Open or close the keyboard shortcut reference",
                crate::keybindings::Command::HelpToggle,
            ),
            CommandInfo::new(
                jterm_core::keybindings::EvaAction::Ask.title(),
                CommandCategory::Window,
                jterm_core::keybindings::EvaAction::Ask.description(),
                crate::keybindings::Command::EvaAsk,
            ),
            CommandInfo::new(
                jterm_core::keybindings::EvaAction::ExplainSelection.title(),
                CommandCategory::Window,
                jterm_core::keybindings::EvaAction::ExplainSelection.description(),
                crate::keybindings::Command::EvaExplainSelection,
            ),
            CommandInfo::new(
                jterm_core::keybindings::EvaAction::NeedsYou.title(),
                CommandCategory::Window,
                jterm_core::keybindings::EvaAction::NeedsYou.description(),
                crate::keybindings::Command::EvaNeedsYou,
            ),
            CommandInfo::new(
                jterm_core::keybindings::EvaAction::PauseCloud.title(),
                CommandCategory::Window,
                jterm_core::keybindings::EvaAction::PauseCloud.description(),
                crate::keybindings::Command::EvaPauseCloud,
            ),
            CommandInfo::new(
                "ASCII Organism: Say hello",
                CommandCategory::Window,
                "Greet the local companion in Full or Calm mode; shared 8-second cooldown",
                crate::keybindings::Command::OrganismHello,
            ),
            CommandInfo::new(
                "ASCII Organism: Keep me company",
                CommandCategory::Window,
                "A few words from your window's companion",
                crate::keybindings::Command::OrganismCompany,
            ),
            CommandInfo::new(
                "ASCII Organism: Tell me a story",
                CommandCategory::Window,
                "A short local story; the same companion remembers the next one",
                crate::keybindings::Command::OrganismStory,
            ),
            CommandInfo::new(
                "ASCII Organism: Take a break together",
                CommandCategory::Window,
                "A gentle invitation to rest, stretch, or drink some water",
                crate::keybindings::Command::OrganismRest,
            ),
            CommandInfo::new(
                "ASCII Organism: Toggle gentle break reminders",
                CommandCategory::Window,
                "Optional reminders after 45 minutes of active use; off by default, your choice is saved",
                crate::keybindings::Command::OrganismCareToggle,
            ),
            CommandInfo::new(
                "ASCII Organism: Snooze break reminders",
                CommandCategory::Window,
                "Give me another 20 minutes before a gentle reminder",
                crate::keybindings::Command::OrganismCareSnooze,
            ),
            // === 配置 ===
            CommandInfo::new(
                "Open Settings",
                CommandCategory::Config,
                "Open the settings panel",
                crate::keybindings::Command::ConfigOpen,
            ),
            CommandInfo::new(
                "Close Settings",
                CommandCategory::Config,
                "Close the settings panel",
                crate::keybindings::Command::ConfigClose,
            ),
            CommandInfo::new(
                "Toggle Settings",
                CommandCategory::Config,
                "Open or close the settings panel",
                crate::keybindings::Command::ConfigToggle,
            ),
            CommandInfo::new(
                "Toggle Debug Overlay",
                CommandCategory::Config,
                "Show or hide renderer diagnostics",
                crate::keybindings::Command::DebugToggle,
            ),
            CommandInfo::new(
                "Vim9 IDE: Open Project",
                CommandCategory::Session,
                "Open a real Vim9 editor with native buffers, code actions, project search and build diagnostics",
                crate::keybindings::Command::Vim9Open,
            ),
        ];

        for (label, description, command) in [
            (
                "Quick Open",
                "Find a file in the active Vim project",
                crate::keybindings::Command::Vim9QuickOpen,
            ),
            (
                "Go to Line",
                "Jump to a line or line:column in the active Vim buffer",
                crate::keybindings::Command::Vim9Goto,
            ),
            (
                "Navigate Back",
                "Return to the previous location in the active Vim window's jump list",
                crate::keybindings::Command::Vim9NavigateBack,
            ),
            (
                "Navigate Forward",
                "Move forward in the active Vim window's jump list",
                crate::keybindings::Command::Vim9NavigateForward,
            ),
            (
                "Save",
                "Write the current Vim buffer",
                crate::keybindings::Command::Vim9Save,
            ),
            (
                "Save All",
                "Write all modified Vim buffers",
                crate::keybindings::Command::Vim9SaveAll,
            ),
            (
                "Project Search",
                "Focus the active editor's project search field",
                crate::keybindings::Command::Vim9Search,
            ),
            (
                "Cancel Project Search",
                "Stop the active Vim project's running search",
                crate::keybindings::Command::Vim9CancelSearch,
            ),
            (
                "Build Command",
                "Focus the build command field without running a command",
                crate::keybindings::Command::Vim9Build,
            ),
            (
                "Previous Buffer",
                "Select the previous listed Vim buffer",
                crate::keybindings::Command::Vim9PreviousBuffer,
            ),
            (
                "Next Buffer",
                "Select the next listed Vim buffer",
                crate::keybindings::Command::Vim9NextBuffer,
            ),
            (
                "Close Buffer",
                "Close the current Vim buffer with modified-buffer protection",
                crate::keybindings::Command::Vim9CloseBuffer,
            ),
            (
                "Next Problem",
                "Go to the next quickfix entry",
                crate::keybindings::Command::Vim9NextProblem,
            ),
            (
                "Previous Problem",
                "Go to the previous quickfix entry",
                crate::keybindings::Command::Vim9PreviousProblem,
            ),
        ] {
            commands.push(CommandInfo::new(
                &format!("Vim9 IDE: {label}"),
                CommandCategory::Session,
                description,
                command,
            ));
        }

        for theme in crate::config::WelcomeTheme::ALL {
            commands.push(CommandInfo::new(theme.command_label(), CommandCategory::Window, "Choose this scene and show the workspace wallpaper; retain the animation preference", crate::keybindings::Command::WallpaperSet(theme)));
        }

        for index in 0..8 {
            commands.push(CommandInfo::new(
                &format!("Go to Session {}", index + 1),
                CommandCategory::Session,
                "Switch directly to a numbered session",
                crate::keybindings::Command::SessionJump(index),
            ));
        }

        commands
    }

    /// 打开调色板
    pub fn open(&mut self) {
        self.opening = allocate_palette_opening(&NEXT_PALETTE_OPENING);
        self.organism_target = None;
        self.query_widget_id = None;
        self.previous_focus = None;
        self.is_open = true;
        self.confirm_requested = None;
        self.awaiting_paste_edit = false;
        self.quick_select = None;
        self.tab_picker = None;
        self.quick_mark_held = false;
        self.quick_copy_failed = false;
        self.query_preedit = false;
        self.needs_focus = true;
        self.search_query.clear();
        self.ask_ai_input_too_large = false;
        self.selected_index = 0;
        self.scroll_to_selected = true;
        self.update_search_results();
    }

    /// Ask-AI palette mode (anvil/forge's `?` prefix). When the raw query
    /// starts with `?`, the remainder is a natural-language command request
    /// for the review-only AI command suggestion — never a command to run.
    /// Returns `Some` only for a non-empty request within the request budget.
    ///
    /// The leading trim matches anvil/forge, which parse `raw.trim_start()`
    /// before looking for the `?`: a space typed (or left behind by a
    /// backspace) in front of the prefix must not silently drop the user back
    /// into ordinary command matching.
    pub fn ask_ai_request(&self) -> Option<String> {
        if self.quick_select.is_some() || self.tab_picker.is_some() || self.ask_ai_input_too_large {
            return None;
        }
        let rest = self.search_query.trim_start().strip_prefix('?')?;
        let rest = rest.trim();
        if rest.is_empty()
            || rest.len() > MAX_AI_QUERY_BYTES
            || contains_spoofing_or_replacement(rest)
        {
            None
        } else {
            Some(rest.to_string())
        }
    }

    /// True as soon as the query starts with `?`, even before the request is
    /// non-empty, so the overlay can switch to the Ask-AI affordance.
    pub fn ask_ai_mode(&self) -> bool {
        self.quick_select.is_none()
            && self.tab_picker.is_none()
            && self.search_query.trim_start().starts_with('?')
    }

    /// An Ask-AI request past the request budget. The affordance fails closed
    /// (no row to accept) and the overlay says why, rather than sending a
    /// request whose middle core would elide — forge's behaviour.
    pub fn ask_ai_request_too_large(&self) -> bool {
        if self.quick_select.is_some() || self.tab_picker.is_some() {
            return false;
        }
        self.ask_ai_input_too_large
            || self
                .search_query
                .trim_start()
                .strip_prefix('?')
                .is_some_and(|rest| rest.trim().len() > MAX_AI_QUERY_BYTES)
    }

    /// 关闭调色板
    pub fn close(&mut self) {
        self.is_open = false;
        self.confirm_requested = None;
        self.quick_mark_held = false;
        self.quick_copy_failed = false;
        let dynamic = self.quick_select.take().is_some() | self.tab_picker.take().is_some();
        if dynamic {
            self.search_query.clear();
        }
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "The native binary supplies live tab choices")
    )]
    pub(crate) fn set_tab_choices(&mut self, entries: Vec<crate::tab_picker::TabChoice>) {
        self.quick_select = None;
        self.tab_picker = Some(crate::tab_picker::TabPicker::new(entries));
        self.confirm_requested = None;
        self.query_preedit = false;
        self.needs_focus = true;
        self.search_query.clear();
        self.update_search_results();
        self.selected_index = self
            .tab_picker
            .as_ref()
            .map_or(0, |p| p.initial_selection());
    }

    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "The native binary supplies live tab choices")
    )]
    pub(crate) fn refresh_tab_choices(&mut self, entries: Vec<crate::tab_picker::TabChoice>) {
        let Some(picker) = self.tab_picker.as_mut() else {
            return;
        };
        if picker.same_entries(&entries) {
            return;
        }
        let target = picker
            .selected(self.selected_index)
            .map(|row| row.target.clone());
        picker.replace_entries(entries, &self.search_query);
        self.selected_index = target
            .and_then(|target| picker.rows().position(|row| row.target == target))
            .unwrap_or(0);
        self.confirm_requested = None;
        self.scroll_to_selected = true;
        self.viewport.reset(0.);
    }

    pub fn request_confirm(&mut self) {
        // An extra Return in the same batch must not turn a copy into dispatch.
        if !self.ctrl_enter_pending() {
            self.confirm_requested = self.is_open.then_some(Confirmation::Selected);
        }
    }

    pub fn ctrl_enter_pending(&self) -> bool {
        matches!(self.confirm_requested, Some(Confirmation::CtrlEnter { .. }))
    }

    pub fn request_ctrl_enter(&mut self) {
        // Pin the gesture to the mode visible on key press. A paste can
        // switch modes before TextEdit resolves this batch.
        self.confirm_requested = (self.is_open
            && self.quick_select.is_none()
            && self.tab_picker.is_none())
        .then_some(Confirmation::CtrlEnter {
            ask_ai: self.ask_ai_mode(),
            composing: self.query_preedit,
        });
    }

    /// Keep the query widget, cursor and focus history intact. Only the
    /// result gestures and queued confirmations belong to the old frame.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "The native host supplies terminal frames")
    )]
    pub(crate) fn set_quick_select(
        &mut self,
        epoch: u64,
        picker: crate::quick_select::QuickSelect,
    ) {
        self.quick_generation = self.quick_generation.wrapping_add(1);
        self.tab_picker = None;
        self.quick_select = Some((epoch, picker));
        self.quick_copy_failed = false;
        self.confirm_requested = None;
        self.scroll_to_selected = true;
        self.needs_focus = true;
        self.update_search_results();
    }

    pub fn quick_results_id(&self) -> egui::Id {
        self.window_id()
            .with(("quick-results", self.quick_generation))
    }

    pub fn note_quick_copy_failure(&mut self, ctx: &egui::Context) {
        self.quick_copy_failed = true;
        if let Some(id) = self.query_widget_id {
            ctx.memory_mut(|memory| {
                // Requesting an already focused editor interrupts its IME.
                if !memory.has_focus(id) {
                    memory.request_focus(id);
                }
            });
        } else {
            self.needs_focus = true;
        }
        ctx.request_repaint();
    }

    fn query_in_progress(&self) -> bool {
        self.query_preedit
            || self
                .quick_select
                .as_ref()
                .is_some_and(|(_, picker)| picker.keycap_in_progress())
    }

    pub fn can_refresh_quick_select(&self) -> bool {
        self.is_open && self.quick_select.is_some() && !self.query_in_progress()
    }

    pub fn request_quick_slot(&mut self, position: usize) {
        if self.quick_select.is_some() && position < 9 {
            self.confirm_requested = Some(Confirmation::Slot(position));
        }
    }

    pub fn request_copy_json(&mut self) {
        if self.quick_select.is_some() {
            self.confirm_requested = Some(Confirmation::JsonMatches);
        }
    }

    pub fn request_copy_matches(&mut self) {
        if self.quick_select.is_some() {
            self.confirm_requested = Some(Confirmation::AllMatches);
        }
    }

    pub fn request_copy_paths(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::Paths);
        }
    }

    pub fn request_copy_args(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::Arguments);
        }
    }

    pub fn request_copy_file_names(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::FileNames);
        }
    }

    pub fn request_copy_directories(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::Directories);
        }
    }

    pub fn request_toggle_mark(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::Mark { range: false });
        }
    }

    pub fn request_mark_range(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::Mark { range: true });
        }
    }

    pub fn cancel_quick_confirmation(&mut self) {
        if self.quick_select.is_some() {
            self.confirm_requested = None;
        }
    }

    pub fn request_copy_marked(&mut self) {
        if self.can_refresh_quick_select() {
            self.confirm_requested = Some(Confirmation::MarkedMatches);
        }
    }

    /// Candidate Return belongs to the query editor, including a commit and
    /// its Enter delivered together. Leave composition events and releases
    /// intact and report only a candidate press still held at batch end.
    #[cfg_attr(not(test), allow(dead_code, reason = "Native window IME input hook"))]
    pub(crate) fn guard_ime_confirmation(&mut self, events: &mut Vec<egui::Event>) -> bool {
        use egui::{Event, ImeEvent, Key};

        // Some backends deliver the confirming Enter before the IME commit.
        // Resolve the entire gesture before removing presses. A key release
        // or a blur ends it, so a later fresh Enter can still confirm.
        let boundary = |event: &Event| {
            matches!(
                event,
                Event::WindowFocused(false)
                    | Event::Key {
                        key: Key::Enter,
                        pressed: false,
                        ..
                    }
            )
        };
        let mut candidate = self.query_preedit;
        let mut held = false;
        let mut offset = 0;
        let mut consumed = Vec::new();
        for gesture in events.split_inclusive(boundary) {
            for event in gesture {
                match event {
                    Event::Ime(ImeEvent::Preedit { text, .. }) => {
                        self.query_preedit = !text.is_empty();
                        candidate |= self.query_preedit;
                    }
                    Event::Ime(ImeEvent::Commit(text)) => {
                        self.query_preedit = false;
                        candidate |= !text.is_empty();
                    }
                    _ => {}
                }
            }
            if candidate {
                for (index, event) in gesture.iter().enumerate() {
                    if matches!(
                        event,
                        Event::Key {
                            key: Key::Enter,
                            pressed: true,
                            ..
                        }
                    ) {
                        consumed.push(offset + index);
                        held = true;
                    }
                }
            }
            offset += gesture.len();
            if let Some(last) = gesture.last().filter(|event| boundary(event)) {
                held = false;
                candidate = self.query_preedit && !matches!(last, Event::WindowFocused(false));
            }
        }
        if !consumed.is_empty() {
            let mut indices = consumed.into_iter().peekable();
            let mut index = 0;
            events.retain(|_| {
                let keep = indices.next_if_eq(&index).is_none();
                index += 1;
                keep
            });
        }
        held
    }

    /// The shortcut runs after the palette's input handler. Hand only its
    /// keyboard suffix to the first TextEdit pass, before focus would normally
    /// be assigned. Only a native paste tied to a surviving press after this
    /// shortcut can join the edit. It can never authorize opening-frame Enter.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "Native window palette input hook")
    )]
    pub(crate) fn route_opening_edits(
        &mut self,
        ctx: &egui::Context,
        frame: &[egui::Event],
        first: usize,
        can_edit: bool,
        paste: Option<(usize, String)>,
    ) {
        use egui::{Event, Key};
        let Some((prefix, edits)) = frame.split_at_checked(first) else {
            return;
        };
        // Arm before any rejection, including lost focus or an IME handoff.
        // An empty clipboard can leave only V's release in the suffix.
        self.awaiting_paste_edit = edits.iter().any(|event| match event {
            Event::Paste(_) => true,
            Event::Key {
                key: Key::V,
                pressed,
                modifiers,
                ..
            } => !pressed || modifiers.ctrl || modifiers.command,
            _ => false,
        });
        if !can_edit {
            return;
        }
        // Returning focus from the previous palette can put IME lifecycle
        // notifications before the shortcut. They carry no composition text.
        // On X11 a newly focused window can also report its pointer position
        // in the same frame as the shortcut. Discard these passive prefix
        // notifications, but keep rejecting focus loss, clicks and composition.
        // Never admit a preedit or commit, or an IME event after the shortcut.
        let clean_prefix = prefix.iter().all(|event| {
            ime_lifecycle(event)
                || matches!(
                    event,
                    Event::Key { .. }
                        | Event::Text(_)
                        | Event::ModifiersChanged(_)
                        | Event::WindowFocused(true)
                        | Event::PointerMoved(_)
                )
        });
        if !clean_prefix {
            return;
        }
        if let Some((index, text)) = &paste {
            // One opener, no other command or text owner before it. The
            // dispatch path has already verified focus and the binding.
            let mut keys = prefix.iter().filter(|event| {
                matches!(event, Event::Key { pressed: true, key, .. } if !crate::ui::is_modifier_only_key(*key))
            });
            if *index < first
                || *index >= frame.len()
                || text.chars().any(char::is_control)
                || !matches!(keys.next(), Some(Event::Key { repeat: false, .. }))
                || keys.next().is_some()
                || prefix.iter().any(|e| matches!(e, Event::Text(_)))
            {
                return;
            }
        }
        let mut typed = false;
        let mut confirm = false;
        for (index, event) in edits.iter().enumerate() {
            match event {
                Event::Key { pressed: false, .. } | Event::ModifiersChanged(_) => {}
                _ if confirm => return,
                _ if paste.as_ref().is_some_and(|(pos, _)| *pos == first + index) => {
                    typed = true;
                }
                Event::Text(text) if !text.chars().any(char::is_control) => {
                    typed |= !text.is_empty();
                }
                Event::Key {
                    key: Key::Enter,
                    modifiers,
                    repeat: false,
                    ..
                } if modifiers.is_none() && typed => confirm = true,
                Event::Key { key, modifiers, .. }
                    if !modifiers.alt
                        && !modifiers.mac_cmd
                        && (matches!(
                            key,
                            Key::ArrowLeft
                                | Key::ArrowRight
                                | Key::Home
                                | Key::End
                                | Key::Backspace
                                | Key::Delete
                                | Key::ControlLeft
                                | Key::ControlRight
                                | Key::ShiftLeft
                                | Key::ShiftRight
                        ) || (modifiers.ctrl && *key == Key::A)
                            || (!modifiers.command
                                && !modifiers.ctrl
                                && matches!(edits.get(index + 1), Some(Event::Text(_))))) => {}
                _ => return,
            }
        }
        let pasted = paste.is_some();
        if !typed
            || !ctx.input_mut(|input| {
                if input.events != frame {
                    return false;
                }
                if let Some((index, text)) = paste {
                    input.events[index] = Event::Paste(text);
                }
                input.events.drain(..first);
                input.events.retain(|event| {
                    !matches!(
                        event,
                        Event::Key {
                            key: Key::Enter,
                            pressed: true,
                            ..
                        }
                    )
                });
                true
            })
        {
            return;
        }
        ctx.memory_mut(|memory| memory.request_focus(self.window_id().with("query")));
        if confirm
            && !pasted
            && !edits
                .iter()
                .any(|e| matches!(e, Event::Text(t) if !t.is_ascii()))
        {
            self.confirm_requested = Some(if self.tab_picker.is_some() {
                Confirmation::Selected
            } else {
                Confirmation::OpeningAgent
            });
        }
    }

    pub fn take_confirm_action(&mut self) -> Option<PaletteAction> {
        let confirmation = self.confirm_requested.take()?;
        if !self.is_open || self.awaiting_paste_edit || self.query_in_progress() {
            return None;
        }
        if let Some(picker) = &self.tab_picker {
            return matches!(confirmation, Confirmation::Selected)
                .then(|| picker.selected(self.selected_index))
                .flatten()
                .map(|row| {
                    PaletteAction::SwitchTab(row.target.clone(), self.search_query.clone())
                });
        }
        if let Some((_, picker)) = &mut self.quick_select {
            let text = match confirmation {
                Confirmation::Selected => picker.copy_at(self.selected_index),
                Confirmation::OpeningAgent
                | Confirmation::CtrlEnter { .. }
                | Confirmation::Control(_) => None,
                Confirmation::Slot(position) => picker.copy_at(position),
                Confirmation::AllMatches => picker.copy_all(),
                Confirmation::JsonMatches => picker.copy_json(),
                Confirmation::Paths => picker.copy_paths(),
                Confirmation::Arguments => picker.copy_args(),
                Confirmation::FileNames => picker.copy_file_names(),
                Confirmation::Directories => picker.copy_directories(),
                Confirmation::MarkedMatches => picker.copy_marked(),
                Confirmation::Mark { range } => {
                    let (id, _) = picker.results().nth(self.selected_index)?;
                    if range {
                        picker.mark_range(id);
                    } else {
                        picker.toggle_mark(id);
                    }
                    None
                }
            };
            return text.map(PaletteAction::QuickCopy);
        }
        if let Confirmation::CtrlEnter { ask_ai, composing } = confirmation {
            if composing || ask_ai != self.ask_ai_mode() {
                return None;
            }
            if ask_ai {
                return self.ask_ai_request().map(PaletteAction::AskAi);
            }
            let id = self.ranked_command_id(self.selected_index)?;
            return Some(PaletteAction::QuickCopy(id.to_owned()));
        }
        if matches!(confirmation, Confirmation::OpeningAgent) {
            // Never run a recent command or fuzzy fallback on the opening
            // shortcut. Require an exact query after native edits. Browsing
            // conversations or showing the IDE must not launch a new tab.
            use crate::keybindings::Command;
            let command = preferred_agent_action(&self.search_query)?;
            let allowed = Self::launches_cli(&command)
                || matches!(command, Command::ShowCodexCli | Command::ShowCodexIde);
            return (allowed && self.get_selected_command().as_ref() == Some(&command))
                .then_some(PaletteAction::Command(command));
        }
        if !matches!(confirmation, Confirmation::Selected) {
            return None;
        }
        if self.ask_ai_mode() {
            self.ask_ai_request().map(PaletteAction::AskAi)
        } else {
            self.get_selected_command().map(PaletteAction::Command)
        }
    }

    /// Pointer actions and keyboard confirmation share the same admission
    /// check after this frame's TextEdit has resolved the query.
    pub(crate) fn query_ready(&self, ctx: &egui::Context) -> bool {
        !self.query_in_progress() && crate::edit_guard::window_focused(ctx)
    }

    /// Keep keyboard confirmation and pointer rows on the same normalized query.
    pub fn query_edit(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let id = self.window_id().with("query");
        let (response, composing) = crate::edit_guard::field(ui, |ui| {
            ui.add(crate::edit_guard::query_widget(
                egui::TextEdit::singleline(&mut self.search_query)
                    .id(id)
                    .hint_text(if self.tab_picker.is_some() {
                        "Filter tabs, e.g. is:pinned panes:2+ title:project"
                    } else if self.quick_select.is_some() {
                        "Filter, e.g. tree:src ext:rs line:7…"
                    } else {
                        "Search commands, cat:terminal, id:… or ? for AI"
                    })
                    .desired_width(ui.available_width())
                    .return_key(None),
            ))
        });
        self.query_widget_id = Some(response.id);
        self.query_preedit = composing;
        // Mark and file shortcuts need the filter's own focus and a settled
        // IME, including the commit frame. Pointer activation owns the frame.
        let needs_query = matches!(
            self.confirm_requested,
            Some(
                Confirmation::Mark { .. }
                    | Confirmation::MarkedMatches
                    | Confirmation::Paths
                    | Confirmation::Arguments
                    | Confirmation::FileNames
                    | Confirmation::Directories
            )
        );
        let tab_navigation = self
            .tab_picker
            .as_mut()
            .is_some_and(|picker| std::mem::take(&mut picker.keyboard_navigation));
        if !self.query_ready(ui.ctx())
            || (self.tab_picker.is_some() && self.awaiting_paste_edit)
            || ((self.quick_select.is_some() || self.tab_picker.is_some())
                && (tab_navigation || self.confirm_requested.is_some())
                && ui.input(|input| {
                    input.events.iter().any(|event| {
                        matches!(event, egui::Event::PointerButton { .. })
                            || matches!(event, egui::Event::AccessKitActionRequest(request)
                                if request.action == egui::accesskit::Action::Click)
                            || (needs_query
                                && matches!(event, egui::Event::Ime(_))
                                && !ime_lifecycle(event))
                    })
                }))
            || (needs_query && !response.has_focus())
        {
            self.confirm_requested = None;
        } else if tab_navigation {
            // The picker already handled the key. Stop egui from moving
            // focus a second time, possibly to a sidebar behind the list.
            ui.memory_mut(|memory| {
                memory.move_focus(egui::FocusDirection::None);
                if !memory.has_focus(id) {
                    memory.request_focus(id);
                }
            });
        } else if matches!(self.confirm_requested, Some(Confirmation::Selected))
            && !self.needs_focus
        {
            // Only the focused control may accept Return, never the
            // highlighted command or Quick Select row underneath it.
            if let Some(focused) = ui
                .memory(|memory| memory.focused())
                .filter(|&id| id != response.id)
            {
                self.confirm_requested = Some(Confirmation::Control(focused));
            }
        }
        if response.changed() {
            let query = std::mem::take(&mut self.search_query);
            self.set_query(query);
        }
        // Mark the final filtered row or range before the list is painted. This
        // consumes the gesture without dispatching a copy or moving focus.
        if matches!(self.confirm_requested, Some(Confirmation::Mark { .. })) {
            let _ = self.take_confirm_action();
        }
        if self.needs_focus {
            response.request_focus();
            self.needs_focus = false;
        }
        response
    }

    /// The text field is the single source of truth for both pointer and typed
    /// filtering. A category change cancels pending confirmation of the old row.
    fn switch_category(&mut self, ctx: &egui::Context, category: Option<CommandCategory>) {
        self.confirm_requested = None;
        if self.quick_select.is_some()
            || self.tab_picker.is_some()
            || self.ask_ai_mode()
            || !self.query_ready(ctx)
            || contains_spoofing_or_replacement(&self.search_query)
        {
            return;
        }
        let (_, query) = split_category(&self.search_query);
        let updated = match category {
            Some(category) => format!("cat:{} {query}", category.name().to_ascii_lowercase()),
            None => query.to_owned(),
        };
        // Don't silently drop a suffix or expose a prompt when removing a filter.
        if updated.len() <= MAX_PALETTE_QUERY_BYTES && !updated.trim_start().starts_with('?') {
            self.set_query(updated);
        }
        if let Some(id) = self.query_widget_id {
            if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
                let end = egui::text::CCursor::new(self.search_query.chars().count());
                state
                    .cursor
                    .set_char_range(Some(egui::text::CCursorRange::one(end)));
                state.store(ctx, id);
            }
            ctx.memory_mut(|memory| memory.request_focus(id));
        }
    }

    /// The input router already consumed Enter. Only the still-focused
    /// control that owned the key may activate when its row is drawn.
    pub(crate) fn control_activated(&self, response: &egui::Response) -> bool {
        response.clicked()
            || (matches!(self.confirm_requested, Some(Confirmation::Control(id)) if id == response.id)
                && response.has_focus()
                && response.enabled())
    }

    pub fn category_bar(&mut self, ui: &mut egui::Ui) {
        let (filter, _) = split_category(&self.search_query);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if self.control_activated(
                &ui.selectable_label(filter == CategoryFilter::All, "All")
                    .on_hover_text("Remove the category filter"),
            ) {
                self.switch_category(ui.ctx(), None);
            }
            for category in CommandCategory::ALL {
                let selected = filter == CategoryFilter::Only(category);
                if self.control_activated(
                    &ui.selectable_label(selected, category.name())
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "cat:{} · 分类：{}",
                                category.name(),
                                category.chinese_name()
                            ));
                        }),
                ) {
                    self.switch_category(ui.ctx(), (!selected).then_some(category));
                }
            }
        });
    }

    pub fn empty_result_hint(&self) -> &'static str {
        let (filter, term) = split_category(&self.search_query);
        if contains_spoofing_or_replacement(&self.search_query) {
            "Edit the search to remove hidden characters or shortened input."
        } else if filter == CategoryFilter::Invalid || split_category(term).0 != CategoryFilter::All
        {
            "Choose one category, e.g. cat:terminal or 分类：终端."
        } else if term.starts_with('?') {
            "Start the search with ? to ask AI."
        } else if filter != CategoryFilter::All {
            "Choose All or remove the category prefix to search every command."
        } else if id_query(term).is_some() {
            "Try a binding ID, e.g. session:new, or browse with id:block:."
        } else {
            "Try a shorter name, e.g. split, 分屏 or 书签."
        }
    }

    pub fn ranked_chinese_name(&self, index: usize) -> Option<&'static str> {
        let &(catalog, _) = self.search_results.get(index)?;
        self.search_keys[catalog].aliases.first().copied()
    }

    /// Ordinary searches use the picker budget. Ask-AI validates the original
    /// request before bounding its display; truncation must never turn an
    /// oversized instruction into an accepted request with its tail missing.
    pub fn set_query(&mut self, query: impl Into<String>) {
        let query = query.into();
        self.ask_ai_input_too_large = false;
        self.search_query = if self.tab_picker.is_some() {
            crate::review_text::bounded_picker_filter(&query)
        } else if self.quick_select.is_some() {
            crate::quick_select::bounded_query(query)
        } else if let Some(request) = query.trim_start().strip_prefix('?') {
            let request = request.trim();
            // Keep the editor's cursor and IME range aligned. Inserting a space
            // after '?' or trimming after each keystroke can reorder the text.
            // Also bound whitespace outside the 64 KiB request itself.
            const MAX_EDIT_BYTES: usize = MAX_AI_QUERY_BYTES * 3 + 2;
            self.ask_ai_input_too_large =
                request.len() > MAX_AI_QUERY_BYTES || query.len() > MAX_EDIT_BYTES;
            if self.ask_ai_input_too_large {
                let preview: String = request.chars().take(MAX_PALETTE_QUERY_BYTES).collect();
                bound_input_line(&format!("? {preview}"), MAX_PALETTE_QUERY_BYTES)
            } else {
                let edited = bound_input_line(&query, MAX_EDIT_BYTES);
                if edited.trim() == query.trim() {
                    edited
                } else {
                    // Do not submit a joined or shortened request, or fall
                    // through to a palette command after rewriting its prefix.
                    bound_input_line(&format!("? \u{fffd}{request}"), MAX_EDIT_BYTES)
                }
            }
        } else {
            terminal_query(&query)
        };
        if self.awaiting_paste_edit && !self.search_query.trim().is_empty() {
            self.awaiting_paste_edit = false;
        }
        self.selected_index = 0;
        self.scroll_to_selected = true;
        self.update_search_results();
    }

    /// 更新搜索结果
    pub fn update_search_results(&mut self) {
        self.viewport.reset(0.);
        self.owned_results.take();
        self.search_results.clear();
        self.selected_index = 0;
        if let Some(picker) = &mut self.tab_picker {
            picker.filter(&self.search_query);
            return;
        }
        if let Some((_, picker)) = &mut self.quick_select {
            // A shortcut pressed during a partial keycap must not activate
            // the first match when the next edit finishes that keycap.
            if picker.keycap_in_progress() {
                self.confirm_requested = None;
            }
            picker.filter(&self.search_query);
            return;
        }

        // `?` switches to Ask-AI mode: the fixed command list is replaced by
        // the single AI row, mirroring anvil's palette mode switch.
        if self.ask_ai_mode() {
            return;
        }

        if let Some(needle) = crate::config::WelcomeTheme::palette_query(&self.search_query) {
            if contains_spoofing_or_replacement(&self.search_query) {
                return;
            }
            self.search_results
                .extend(
                    self.all_commands
                        .iter()
                        .enumerate()
                        .filter_map(|(i, item)| match item.command {
                            crate::keybindings::Command::WallpaperSet(theme)
                                if theme.matches_query(needle) =>
                            {
                                Some((i, 0))
                            }
                            _ => None,
                        }),
                );
            return;
        }
        if self.search_query.is_empty() {
            for recent in self.recent_commands.iter().take(5) {
                if let Some(index) = self.all_commands.iter().position(|c| c.command == *recent) {
                    self.search_results.push((index, 100));
                }
            }

            let promoted = self.search_results.len();
            for &index in &self.category_order {
                if !self.search_results[..promoted]
                    .iter()
                    .any(|&(i, _)| i == index)
                {
                    self.search_results.push((index, 50));
                }
            }
        } else {
            if contains_spoofing_or_replacement(&self.search_query) {
                return;
            }
            let (category, query) = split_category(&self.search_query);
            if category == CategoryFilter::Invalid
                || query.starts_with('?')
                || split_category(query).0 != CategoryFilter::All
            {
                return;
            }
            let candidates = self.search_keys.iter().enumerate().filter(|&(index, _)| {
                category == CategoryFilter::All
                    || category == CategoryFilter::Only(self.all_commands[index].category)
            });
            if query.is_empty() {
                self.search_results
                    .extend(candidates.map(|(index, _)| (index, 50)));
                return;
            }
            // A description can contain tokens such as "line:column". Only
            // reserve bare prefixes that belong to a real binding namespace.
            let lookup = id_query(query).filter(|lookup| match lookup {
                IdQuery::Fragment(_) => true,
                IdQuery::Exact { namespace, .. } => self.search_keys.iter().any(|key| {
                    key.id
                        .split_once(':')
                        .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(namespace))
                }),
            });
            if let Some(lookup) = lookup {
                let (term, partial) = match lookup {
                    IdQuery::Exact { id, .. } => (id, false),
                    IdQuery::Fragment(fragment) => (fragment, true),
                };
                if term.is_empty() || term.starts_with(':') || term.contains("::") {
                    return;
                }
                let term = term.to_ascii_lowercase();
                for (index, key) in candidates {
                    let score = if key.id == term {
                        i64::MAX
                    } else if partial && key.id.contains(&term) {
                        i64::from(key.id.starts_with(&term))
                    } else {
                        continue;
                    };
                    self.search_results.push((index, score));
                }
            } else if let Some(term) = chinese_term(query) {
                // Keep localized discovery separate from fuzzy scores. A
                // destructive history reload still needs its complete phrase.
                for (index, key) in candidates {
                    let score = if key.aliases.contains(&term.as_str()) {
                        i64::MAX
                    } else if self.all_commands[index].command
                        != crate::keybindings::Command::UiHistoryReload
                        && key.aliases.iter().any(|alias| alias.contains(&term))
                    {
                        i64::from(key.aliases.iter().any(|alias| alias.starts_with(&term)))
                    } else {
                        continue;
                    };
                    self.search_results.push((index, score));
                }
            } else {
                let preferred = preferred_agent_action(query);
                for (index, key) in candidates {
                    if preferred.as_ref() == Some(&self.all_commands[index].command) {
                        self.search_results.push((index, i64::MAX));
                    } else if self.all_commands[index].name.eq_ignore_ascii_case(query) {
                        // A longer item's description can outscore an exact title
                        // in Skim. Keep complete titles ahead of fuzzy matches.
                        self.search_results.push((index, i64::MAX - 1));
                    } else if let Some(score) = key.fuzzy_score(&self.matcher, query) {
                        self.search_results.push((index, score));
                    }
                }
            }
            // Preserve catalog order on ties without allocating sort scratch.
            self.search_results
                .sort_unstable_by_key(|&(index, score)| (std::cmp::Reverse(score), index));
        }
    }

    fn result_count(&self) -> usize {
        self.tab_picker.as_ref().map_or_else(
            || {
                self.quick_select
                    .as_ref()
                    .map_or(self.search_results.len(), |(_, picker)| picker.len())
            },
            |picker| picker.len(),
        )
    }

    fn note_navigation(&mut self) {
        self.awaiting_paste_edit = false;
        self.scroll_to_selected = true;
        if let Some(picker) = &mut self.tab_picker {
            picker.keyboard_navigation = true;
        }
    }

    /// 选择下一个命令
    pub fn select_next(&mut self) {
        if self.result_count() > 0 {
            self.selected_index = (self.selected_index + 1) % self.result_count();
            self.note_navigation();
        }
    }

    /// 选择上一个命令
    pub fn select_prev(&mut self) {
        if self.result_count() > 0 {
            self.selected_index = if self.selected_index == 0 {
                self.result_count() - 1
            } else {
                self.selected_index - 1
            };
            self.note_navigation();
        }
    }

    pub fn select_viewport_page(&mut self, forward: bool) {
        let next = self
            .viewport
            .target(self.selected_index, self.result_count(), forward);
        self.select_page(next as isize - self.selected_index as isize);
    }

    pub fn select_page(&mut self, delta: isize) {
        let len = self.result_count();
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = if delta >= 0 {
            self.selected_index
                .saturating_add(delta as usize)
                .min(len - 1)
        } else {
            self.selected_index.saturating_sub(delta.unsigned_abs())
        };
        self.note_navigation();
    }

    pub fn select_first(&mut self) {
        if self.result_count() > 0 {
            self.selected_index = 0;
            self.note_navigation();
        }
    }

    pub fn select_last(&mut self) {
        if self.result_count() > 0 {
            self.selected_index = self.result_count() - 1;
            self.note_navigation();
        }
    }

    pub fn take_scroll_to_selected(&mut self) -> bool {
        std::mem::take(&mut self.scroll_to_selected)
    }

    /// 获取当前选中的命令
    pub fn get_selected_command(&self) -> Option<crate::keybindings::Command> {
        self.search_results
            .get(self.selected_index)
            .map(|&(index, _)| self.all_commands[index].command.clone())
    }

    // Keep CLI launches and history replacement out of the default Enter
    // action, including when reading recents from an older window.
    fn eligible_for_recents(command: &crate::keybindings::Command) -> bool {
        !Self::launches_cli(command)
            && !matches!(
                command,
                crate::keybindings::Command::UiHistoryReload
                    | crate::keybindings::Command::CopyDirectory
            )
    }

    fn launches_cli(command: &crate::keybindings::Command) -> bool {
        use crate::keybindings::Command;
        matches!(
            command,
            Command::AgentLaunchCodex
                | Command::AgentLaunchAgy
                | Command::AgentResumeCodex
                | Command::AgentResumeAgy
        )
    }

    /// 执行命令（记录到最近使用）
    pub fn execute_command(&mut self, command: crate::keybindings::Command) {
        if !Self::eligible_for_recents(&command) {
            return;
        }
        self.recent_commands.retain(|cmd| cmd != &command);
        self.recent_commands.push_front(command);
        while self.recent_commands.len() > self.max_recent {
            self.recent_commands.pop_back();
        }
    }

    /// Borrow the current ranking directly from the command catalog.
    pub fn ranked_commands(&self) -> impl ExactSizeIterator<Item = (&CommandInfo, i64)> {
        self.search_results
            .iter()
            .map(|&(index, score)| (&self.all_commands[index], score))
    }

    /// The canonical binding ID of a ranked row, shared by display and copy.
    pub fn ranked_command_id(&self, index: usize) -> Option<&str> {
        let &(catalog_index, _) = self.search_results.get(index)?;
        Some(&self.search_keys[catalog_index].id)
    }

    /// Compatibility slice for library clients. Native rendering uses
    /// [`Self::ranked_commands`] to avoid cloning every command on each edit.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "public library compatibility API")
    )]
    pub fn get_results(&self) -> &[(CommandInfo, i64)] {
        self.owned_results.get_or_init(|| {
            self.ranked_commands()
                .map(|(cmd, score)| (cmd.clone(), score))
                .collect()
        })
    }

    /// 持久化用:取出最近命令快照(最近的在前)。
    pub fn recent_commands_snapshot(&self) -> Vec<crate::keybindings::Command> {
        self.recent_commands.iter().cloned().collect()
    }

    /// 持久化恢复:从磁盘读出的列表(最近的在前)灌回内部队列,超长则截断。
    /// 校验上限避免被手改后的脏数据撑大内存。
    pub fn restore_recent_commands(&mut self, list: Vec<crate::keybindings::Command>) {
        self.recent_commands.clear();
        for cmd in list
            .into_iter()
            .take(self.max_recent)
            .filter(Self::eligible_for_recents)
        {
            self.recent_commands.push_back(cmd);
        }
    }
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_visibility_queries_have_explicit_show_and_hide_actions() {
        use crate::keybindings::Command;
        let mut p = CommandPalette::new();
        p.open();
        for (query, expected) in [
            ("显示壁纸", Command::WallpaperShow),
            ("Show wallpaper", Command::WallpaperShow),
            ("wallpaper:show", Command::WallpaperShow),
            ("隐藏壁纸", Command::WallpaperHide),
            ("Hide wallpaper", Command::WallpaperHide),
            ("wallpaper:hide", Command::WallpaperHide),
        ] {
            p.set_query(query);
            assert_eq!(p.get_selected_command(), Some(expected), "{query}");
        }
    }

    #[test]
    fn wallpaper_scene_queries_are_a_separate_exact_catalog_scope() {
        use crate::config::WelcomeTheme;
        use crate::keybindings::Command;
        let mut p = CommandPalette::new();
        p.open();
        for prefix in ["wallpaper:", "壁纸："] {
            p.set_query(prefix);
            assert_eq!(p.ranked_commands().len(), 12);
            assert!(p
                .ranked_commands()
                .all(|(item, _)| matches!(item.command, Command::WallpaperSet(_))));
        }
        for theme in WelcomeTheme::ALL {
            for query in [
                theme.command_id().to_owned(),
                format!("壁纸：{}", theme.chinese_name()),
                theme.as_str().to_owned(),
                theme.chinese_name().to_owned(),
            ] {
                p.set_query(&query);
                assert_eq!(p.ranked_commands().len(), 1, "{query}");
                assert_eq!(
                    p.get_selected_command(),
                    Some(Command::WallpaperSet(theme)),
                    "{query}"
                );
            }
        }
        for invalid in [
            "wallpaper:unknown",
            "壁纸：不存在",
            "wallpaper:aurora extra",
        ] {
            p.set_query(invalid);
            assert_eq!(p.get_selected_command(), None, "{invalid}");
        }
        for oversized in [
            format!(
                "wallpaper:aurora{}suffix",
                " ".repeat(MAX_PALETTE_QUERY_BYTES)
            ),
            format!("Aurora{}", " ".repeat(MAX_PALETTE_QUERY_BYTES)),
        ] {
            p.set_query(oversized);
            p.request_confirm();
            assert_eq!(p.take_confirm_action(), None);
        }
        for (query, command) in [
            ("wallpaper:toggle", Command::WallpaperToggle),
            ("wallpaper:motion", Command::WallpaperMotion),
            ("wallpaper:next", Command::WallpaperNext),
            ("wallpaper:previous", Command::WallpaperPrevious),
            ("Show wallpaper", Command::WallpaperShow),
            ("显示壁纸", Command::WallpaperShow),
            ("Hide wallpaper", Command::WallpaperHide),
            ("隐藏壁纸", Command::WallpaperHide),
        ] {
            p.set_query(query);
            assert_eq!(p.get_selected_command(), Some(command), "{query}");
        }
        p.set_query("? wallpaper:aurora");
        assert!(p.ask_ai_mode());
        assert_eq!(p.ask_ai_request().as_deref(), Some("wallpaper:aurora"));
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./wallpaper:aurora.rs");
        p.set_quick_select(3, picker);
        p.set_query("wallpaper:aurora");
        assert_eq!(p.get_selected_command(), None);
    }

    #[test]
    fn page_navigation_follows_the_rendered_viewport_and_wrapped_rows() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.viewport.reset(100.);
        for (top, bottom) in [(0., 18.), (20., 77.), (80., 98.)] {
            palette.viewport.record(top, bottom);
        }
        for i in 3..palette.result_count() {
            let y = (i as f32) * 34.;
            palette.viewport.record(y, y + 30.);
        }
        palette.select_viewport_page(true);
        assert_eq!(palette.selected_index, 2);
        palette.select_viewport_page(false);
        assert_eq!(palette.selected_index, 0);
        palette.set_query("wallpaper");
        palette.select_viewport_page(true);
        assert_eq!(palette.selected_index, 1);
    }

    #[test]
    fn workspace_productivity_actions_are_searchable_in_both_languages() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        palette.open();
        for (query, expected) in [
            ("Toggle sidebar", Command::SidebarToggle),
            ("Copy current directory", Command::CopyDirectory),
            ("复制当前目录", Command::CopyDirectory),
            ("Toggle workspace wallpaper", Command::WallpaperToggle),
            ("切换壁纸", Command::WallpaperToggle),
            ("Toggle wallpaper animation", Command::WallpaperMotion),
            ("切换壁纸动画", Command::WallpaperMotion),
            ("壁纸动画", Command::WallpaperMotion),
            ("wallpaper:motion", Command::WallpaperMotion),
            ("wallpaper:next", Command::WallpaperNext),
            ("下一张壁纸", Command::WallpaperNext),
            ("Previous wallpaper", Command::WallpaperPrevious),
            ("上一张壁纸", Command::WallpaperPrevious),
        ] {
            palette.set_query(query);
            assert_eq!(palette.get_selected_command(), Some(expected), "{query}");
        }
        palette.execute_command(Command::CopyDirectory);
        assert!(!palette
            .recent_commands_snapshot()
            .contains(&Command::CopyDirectory));
    }

    #[test]
    fn quick_select_refresh_retires_gestures_but_keeps_filter_and_editor() {
        let mut palette = CommandPalette::new();
        palette.open();
        assert!(!palette.can_refresh_quick_select());
        let mut old = crate::quick_select::QuickSelect::new();
        old.scan("./old.rs:12 /tmp/old.txt");
        palette.set_quick_select(11, old);
        palette.set_query("line:12");
        let window = palette.window_id();
        let results = palette.quick_results_id();
        palette.request_copy_matches();
        let mut fresh = crate::quick_select::QuickSelect::new();
        fresh.scan("./other.rs:4 ./new.rs:12");
        palette.set_quick_select(11, fresh);
        assert!(palette.can_refresh_quick_select());
        assert_eq!(window, palette.window_id());
        assert_ne!(results, palette.quick_results_id());
        assert_eq!(palette.search_query, "line:12");
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_copy_matches();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./new.rs:12".into()))
        );
        palette.query_preedit = true;
        assert!(!palette.can_refresh_quick_select());
        palette.query_preedit = false;
        palette.set_quick_select(11, crate::quick_select::QuickSelect::unavailable());
        palette.request_confirm();
        assert_eq!(palette.take_confirm_action(), None);
        assert!(palette.can_refresh_quick_select());
        palette.close();
        assert!(!palette.can_refresh_quick_select());
    }

    #[test]
    fn arguments_reject_shortened_filters_and_pending_requests_from_a_replaced_snapshot() {
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./a.rs:1 ./b.rs:2");
        palette.set_quick_select(7, picker);
        palette.request_copy_args();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("'./a.rs' './b.rs'".into()))
        );
        palette.set_query(format!(
            "type:path {} -name:b.rs",
            " ".repeat(MAX_PALETTE_QUERY_BYTES)
        ));
        palette.request_copy_args();
        assert_eq!(palette.take_confirm_action(), None);
        palette.set_query("");
        palette.request_copy_args();
        let mut fresh = crate::quick_select::QuickSelect::new();
        fresh.scan("./new.rs:9");
        palette.set_quick_select(8, fresh);
        assert_eq!(palette.take_confirm_action(), None);
        palette.query_preedit = true;
        palette.request_copy_args();
        assert_eq!(palette.take_confirm_action(), None);
        palette.query_preedit = false;
        palette.request_copy_args();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("'./new.rs'".into()))
        );
    }

    fn tab_choice(
        index: usize,
        id: &str,
        title: &str,
        private: bool,
    ) -> crate::tab_picker::TabChoice {
        crate::tab_picker::TabChoice::new(
            index,
            vec![id.into()],
            title,
            private,
            false,
            false,
            index == 0,
        )
        .unwrap()
    }

    #[test]
    fn tabs_are_separate_from_commands_ai_and_copy_id_confirmation() {
        let mut palette = CommandPalette::new();
        palette.open();
        let choices = vec![
            tab_choice(0, "one", "alpha", false),
            tab_choice(1, "two", "beta", false),
            tab_choice(2, "hidden", "hidden-secret-title", true),
        ];
        let beta = choices[1].target.clone();
        palette.set_tab_choices(choices);
        assert_eq!(palette.get_selected_command(), None);
        assert_eq!(palette.ranked_commands().len(), 0);
        palette.set_query("beta");
        palette.request_ctrl_enter();
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_confirm();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::SwitchTab(beta.clone(), "beta".into()))
        );
        palette.set_query("? beta");
        assert!(!palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);
        palette.request_confirm();
        assert_eq!(palette.take_confirm_action(), None);
        palette.set_query("hidden-secret-title");
        palette.request_confirm();
        assert_eq!(palette.take_confirm_action(), None);
        palette.set_query("is:private title:Private");
        assert_eq!(palette.tab_picker.as_ref().unwrap().len(), 1);
        palette.close();
        assert!(palette.tab_picker.is_none());
        palette.open();
        assert!(palette.ranked_commands().len() > 0);
    }

    #[test]
    fn tab_metadata_refresh_retires_pending_confirmation_and_keeps_membership_selection() {
        let mut palette = CommandPalette::new();
        palette.open();
        let alpha = tab_choice(0, "one", "alpha", false);
        let beta = tab_choice(1, "two", "beta", false);
        palette.set_tab_choices(vec![alpha.clone(), beta.clone()]);
        palette.set_query("beta");
        palette.request_confirm();
        let mut beta_now = beta.clone();
        beta_now.index = 0;
        let mut alpha_now = alpha;
        alpha_now.index = 1;
        palette.refresh_tab_choices(vec![beta_now.clone(), alpha_now]);
        assert_eq!(palette.take_confirm_action(), None);
        assert_eq!(
            palette
                .tab_picker
                .as_ref()
                .unwrap()
                .selected(palette.selected_index)
                .unwrap()
                .target,
            beta.target
        );
        palette.request_confirm();
        assert!(
            matches!(palette.take_confirm_action(),Some(PaletteAction::SwitchTab(target,_)) if target==beta.target)
        );
        palette.request_confirm();
        beta_now.target.private = true;
        beta_now.title = "Private".into();
        palette.refresh_tab_choices(vec![beta_now]);
        assert_eq!(palette.take_confirm_action(), None);
        assert_eq!(palette.tab_picker.as_ref().unwrap().len(), 0);
    }

    #[test]
    fn tab_queries_reject_shortened_prefixes_preedit_and_window_blur() {
        use egui::{Event, ImeEvent};
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_tab_choices(vec![tab_choice(0, "one", "alpha", false)]);
        palette.set_query(format!(
            "is:active {} -is:active",
            " ".repeat(MAX_PALETTE_QUERY_BYTES)
        ));
        palette.request_confirm();
        assert_eq!(palette.take_confirm_action(), None);
        palette.set_query("");
        let ctx = egui::Context::default();
        query_frame(&ctx, &mut palette, vec![]);
        palette.request_confirm();
        assert_eq!(
            query_frame(
                &ctx,
                &mut palette,
                vec![Event::Ime(ImeEvent::Preedit {
                    text: "a".into(),
                    active_range_chars: None
                })]
            ),
            None
        );
        assert!(!palette.query_ready(&ctx));
        assert_eq!(
            query_frame(
                &ctx,
                &mut palette,
                vec![Event::Ime(ImeEvent::Commit("alpha".into()))]
            ),
            None
        );
        palette.request_confirm();
        assert_eq!(
            query_frame(&ctx, &mut palette, vec![Event::WindowFocused(false)]),
            None
        );
        assert_eq!(palette.take_confirm_action(), None);
    }

    #[test]
    fn quick_select_keeps_emoji_filenames_on_paste_and_ime_commit() {
        use egui::{Event, ImeEvent};

        let query = "type:path name:✈️.rs";
        for event in [
            Event::Paste(query.into()),
            Event::Ime(ImeEvent::Commit(query.into())),
        ] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./✈️.rs:86:9 ./other.rs");
            palette.set_quick_select(1, picker);
            query_frame(&ctx, &mut palette, vec![]);
            assert_eq!(query_frame(&ctx, &mut palette, vec![event]), None);
            assert_eq!(palette.search_query, query);
            palette.request_copy_matches();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::QuickCopy("./✈️.rs:86:9".into()))
            );
        }
    }

    #[test]
    fn quick_select_waits_for_the_entire_keycap_across_input_frames() {
        use egui::{Event, ImeEvent};
        for (key, selector, finish) in [
            (
                "*",
                Event::Text("\u{fe0f}".into()),
                Event::Paste("\u{20e3}".into()),
            ),
            (
                "#",
                Event::Paste("\u{fe0f}".into()),
                Event::Ime(ImeEvent::Commit("\u{20e3}".into())),
            ),
            (
                "1",
                Event::Ime(ImeEvent::Commit("\u{fe0f}".into())),
                Event::Text("\u{20e3}".into()),
            ),
        ] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./*️⃣.rs ./#️⃣.rs ./1️⃣.rs ./demo.rs");
            palette.set_quick_select(1, picker);
            query_frame(&ctx, &mut palette, vec![]);
            let prefix = format!("name:{key}");
            query_frame(&ctx, &mut palette, vec![Event::Text(prefix.clone())]);
            palette.request_copy_matches();
            assert_eq!(query_frame(&ctx, &mut palette, vec![selector]), None);
            assert_eq!(palette.search_query, format!("{prefix}\u{fe0f}"));
            assert!(!palette.can_refresh_quick_select());
            assert!(!palette.query_ready(&ctx));
            palette.request_quick_slot(0);
            assert_eq!(query_frame(&ctx, &mut palette, vec![finish]), None);
            assert!(palette.can_refresh_quick_select());
            query_frame(&ctx, &mut palette, vec![Event::Text(".rs".into())]);
            assert_eq!(palette.search_query, format!("{prefix}️⃣.rs"));
            palette.request_confirm();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::QuickCopy(format!("./{key}️⃣.rs")))
            );
        }
    }

    #[test]
    fn quick_select_backspace_retires_an_unfinished_keycap() {
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./one.rs ./two.md");
        palette.set_quick_select(1, picker);
        query_frame(&ctx, &mut palette, vec![]);
        query_frame(
            &ctx,
            &mut palette,
            vec![egui::Event::Paste("name:*\u{fe0f}".into())],
        );
        palette.request_copy_json();
        let undo = opening_key(egui::Key::Backspace, egui::Modifiers::NONE);
        assert_eq!(query_frame(&ctx, &mut palette, vec![undo]), None);
        assert_eq!(palette.search_query, "name:*");
        query_frame(&ctx, &mut palette, vec![egui::Event::Text(".rs".into())]);
        palette.request_copy_json();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy(r#"["./one.rs"]"#.into()))
        );
    }

    #[test]
    fn quick_select_never_copies_a_shortened_or_joined_exclusion() {
        let mut palette = CommandPalette::new();
        palette.open();
        let snapshot = || {
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("src/one.rs:7:2 src/two.rs:7:3");
            picker
        };
        palette.set_quick_select(1, snapshot());
        for query in [
            format!("{}-col:2,3", " ".repeat(MAX_PALETTE_QUERY_BYTES - 6)),
            "-col:2\n3".into(),
            "-col:2\u{202e}3".into(),
            "-name:a\u{fe0f}.rs".into(),
            "-name:*\u{fe0f}\u{fe0f}.rs".into(),
            "-name:*\u{fe0f}.rs -dir:#\u{fe0f}".into(),
            "-name:#\u{fe0f}\u{200b}.rs".into(),
            format!("-name:*\u{fe0f}{}", "a".repeat(MAX_PALETTE_QUERY_BYTES)),
        ] {
            palette.request_copy_matches();
            palette.set_query(query);
            assert!(palette.search_query.len() <= MAX_PALETTE_QUERY_BYTES);
            assert_eq!(palette.take_confirm_action(), None);
            palette.set_quick_select(1, snapshot());
            let picker = &palette.quick_select.as_ref().unwrap().1;
            assert_eq!(picker.filter_error(), Some("Invalid filter"));
            assert!(picker.copy_row(0).is_none());
            palette.request_copy_json();
            assert_eq!(palette.take_confirm_action(), None);
            palette.request_quick_slot(0);
            assert_eq!(palette.take_confirm_action(), None);
            palette.request_confirm();
            assert_eq!(palette.take_confirm_action(), None);
        }
        palette.set_query("-col:2");
        palette.request_copy_matches();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("src/two.rs:7:3".into()))
        );
    }

    #[test]
    fn quick_select_confirms_after_edits_without_ai_or_history() {
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("/tmp/a https://example.test/?x=1 ./b");
        palette.quick_select = Some((11, picker));
        palette.update_search_results();
        assert_eq!(palette.get_selected_command(), None);
        palette.select_prev();
        assert_eq!(palette.selected_index, 2);
        palette.request_confirm();
        palette.set_query("?x=");
        assert!(!palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("https://example.test/?x=1".into()))
        );
        palette.request_quick_slot(1);
        palette.set_query("path");
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./b".into()))
        );
        palette.request_copy_matches();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("/tmp/a\n./b".into()))
        );
        palette.request_copy_json();
        palette.set_query("type:url");
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy(
                r#"["https://example.test/?x=1"]"#.into()
            ))
        );
        palette.request_copy_json();
        palette.set_query("-name:");
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_confirm();
        palette.set_query("no hits");
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_copy_matches();
        palette.close();
        assert!(palette.quick_select.is_none());
        assert!(palette.search_query.is_empty());
        palette.open();
        assert_eq!(palette.take_confirm_action(), None);
        assert!(palette.get_selected_command().is_some());
        assert!(palette.recent_commands_snapshot().is_empty());
    }

    #[test]
    fn quick_marks_follow_the_edited_filter_and_leave_the_editor_focused() {
        use egui::Event;
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./first.rs ./second.md ./third.rs");
        palette.set_quick_select(1, picker);
        query_frame(&ctx, &mut palette, vec![]);
        palette.select_last();
        palette.request_toggle_mark();
        assert_eq!(
            query_frame(&ctx, &mut palette, vec![Event::Text("md".into())]),
            None
        );
        assert!(palette.is_open);
        assert_eq!(ctx.memory(|m| m.focused()), palette.query_widget_id);
        assert_eq!(palette.search_query, "md");
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("copy button")));
        palette.note_quick_copy_failure(&ctx);
        assert!(palette.quick_copy_failed && palette.is_open);
        assert_eq!(ctx.memory(|m| m.focused()), palette.query_widget_id);
        assert_eq!(palette.search_query, "md");
        palette.set_query("");
        palette.request_copy_marked();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./second.md".into()))
        );
        palette.request_copy_marked();
        palette.set_query("ext:rs");
        assert_eq!(palette.take_confirm_action(), None);
        palette.select_last();
        palette.request_toggle_mark();
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_copy_marked();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./third.rs".into()))
        );
        palette.request_toggle_mark();
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_copy_marked();
        assert_eq!(palette.take_confirm_action(), None);
        palette.set_query("");
        palette.request_copy_marked();
        palette.set_quick_select(1, crate::quick_select::QuickSelect::new());
        assert!(!palette.quick_copy_failed);
        assert_eq!(palette.take_confirm_action(), None);
    }

    #[test]
    fn quick_range_uses_snapshot_ids_after_edits_and_keeps_the_editor_focused() {
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./skip.md ./first.rs ./other.md ./last.rs");
        palette.set_quick_select(1, picker);
        query_frame(&ctx, &mut palette, vec![]);
        palette.select_last();
        palette.request_mark_range();
        let edit = egui::Event::Text("ext:rs".into());
        assert_eq!(query_frame(&ctx, &mut palette, vec![edit]), None);
        let picker = &palette.quick_select.as_ref().unwrap().1;
        assert_eq!(picker.mark_anchor(), Some(1));
        assert_eq!(picker.copy_marked().as_deref(), Some("./first.rs"));
        palette.select_last();
        palette.request_mark_range();
        assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
        let picker = &palette.quick_select.as_ref().unwrap().1;
        assert_eq!(picker.marked_count(), 2);
        assert_eq!(
            picker.copy_marked().as_deref(),
            Some("./first.rs\n./last.rs")
        );
        palette.request_toggle_mark();
        assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
        palette.select_first();
        palette.request_mark_range();
        assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        assert!(palette.is_open);
        assert_eq!(ctx.memory(|m| m.focused()), palette.query_widget_id);
    }

    #[test]
    fn pointer_marks_cancel_pending_quick_actions_only() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("session:new");
        palette.request_confirm();
        palette.cancel_quick_confirmation();
        assert!(matches!(
            palette.take_confirm_action(),
            Some(PaletteAction::Command(_))
        ));
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./one.rs ./two.rs");
        palette.set_query("");
        palette.set_quick_select(1, picker);
        palette.request_mark_range();
        palette.cancel_quick_confirmation();
        assert_eq!(palette.take_confirm_action(), None);
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        palette.request_confirm();
        palette.quick_select.as_mut().unwrap().1.toggle_mark(1);
        palette.cancel_quick_confirmation();
        assert_eq!(palette.take_confirm_action(), None);
        assert_eq!(
            palette.quick_select.as_ref().unwrap().1.mark_anchor(),
            Some(1)
        );
        assert!(palette.is_open);
    }

    #[test]
    #[allow(deprecated)]
    fn quick_marks_survive_ime_lifecycle_but_never_confirm_an_edit() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./main.rs");
        palette.set_quick_select(1, picker);
        query_frame(&ctx, &mut palette, vec![]);
        let notices = || {
            vec![
                Event::Ime(ImeEvent::Disabled),
                Event::Ime(ImeEvent::Enabled),
            ]
        };
        palette.request_mark_range();
        assert_eq!(query_frame(&ctx, &mut palette, notices()), None);
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 1);
        palette.note_quick_copy_failure(&ctx);
        palette.request_copy_marked();
        assert_eq!(
            query_frame(&ctx, &mut palette, notices()),
            Some(PaletteAction::QuickCopy("./main.rs".into()))
        );
        for edit in [
            ImeEvent::Commit("main".into()),
            ImeEvent::DeleteSurrounding {
                before_chars: 1,
                after_chars: 0,
            },
            ImeEvent::Preedit {
                text: "中".into(),
                active_range_chars: None,
            },
        ] {
            let mut events = notices();
            events.push(Event::Ime(edit));
            palette.request_copy_marked();
            assert_eq!(query_frame(&ctx, &mut palette, events), None);
        }
    }

    #[test]
    fn quick_marks_retire_on_composition_focus_change_and_snapshot_replacement() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let snapshot = || {
            let mut picker = crate::quick_select::QuickSelect::new();
            picker.scan("./alpha.rs");
            picker
        };
        palette.set_quick_select(1, snapshot());
        query_frame(&ctx, &mut palette, vec![]);
        palette.request_mark_range();
        palette.set_quick_select(1, snapshot());
        query_frame(&ctx, &mut palette, vec![]);
        for events in [
            vec![Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: egui::Id::new("mark control").accesskit_id(),
                    data: None,
                },
            )],
            vec![Event::Ime(ImeEvent::Commit("alpha".into()))],
            vec![Event::WindowFocused(false), Event::WindowFocused(true)],
            vec![Event::PointerButton {
                pos: egui::Pos2::ZERO,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ] {
            palette.request_mark_range();
            assert_eq!(query_frame(&ctx, &mut palette, events), None);
            assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        }
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("copy button")));
        palette.request_mark_range();
        query_frame(&ctx, &mut palette, vec![]);
        assert_eq!(palette.quick_select.as_ref().unwrap().1.marked_count(), 0);
        palette.request_toggle_mark();
        palette.close();
        palette.open();
        assert_eq!(palette.take_confirm_action(), None);
    }

    #[test]
    fn query_ime_owns_candidate_return_but_releases_a_fresh_confirm() {
        let mut palette = CommandPalette::new();
        palette.open();
        let enter = |pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "字".into(),
            active_range_chars: None,
        });
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("字".into()));
        let mut starts = vec![preedit.clone()];
        assert!(!palette.guard_ime_confirmation(&mut starts));
        assert_eq!(starts, vec![preedit]);

        let mut candidate_pressed = vec![enter(true)];
        assert!(palette.guard_ime_confirmation(&mut candidate_pressed));
        assert!(candidate_pressed.is_empty());

        let mut commits = vec![commit.clone(), enter(true), enter(false), enter(true)];
        assert!(!palette.guard_ime_confirmation(&mut commits));
        assert_eq!(commits, vec![commit.clone(), enter(false), enter(true)]);

        let mut late = vec![enter(true), commit.clone(), enter(false), enter(true)];
        assert!(!palette.guard_ime_confirmation(&mut late));
        assert_eq!(late, vec![commit.clone(), enter(false), enter(true)]);

        let mut held = vec![enter(true), commit.clone()];
        assert!(palette.guard_ime_confirmation(&mut held));
        assert_eq!(held, vec![commit]);
    }

    #[test]
    fn quick_select_late_commit_edits_the_filter_without_copying() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./main.rs ./main.rb");
        palette.set_quick_select(1, picker);
        query_frame(&ctx, &mut palette, vec![]);
        query_frame(&ctx, &mut palette, vec![Event::Text("ext:r".into())]);
        let enter = opening_key(Key::Enter, Modifiers::NONE);
        let mut release = enter.clone();
        if let Event::Key { pressed, .. } = &mut release {
            *pressed = false;
        }
        let commit = Event::Ime(ImeEvent::Commit("s".into()));
        let mut events = vec![enter, commit.clone(), release.clone()];
        assert!(!palette.guard_ime_confirmation(&mut events));
        assert_eq!(events, vec![commit, release]);
        assert_eq!(query_frame(&ctx, &mut palette, events), None);
        assert_eq!(palette.search_query, "ext:rs");
        palette.request_confirm();
        assert_eq!(
            query_frame(&ctx, &mut palette, vec![]),
            Some(PaletteAction::QuickCopy("./main.rs".into()))
        );
    }

    fn query_frame(
        ctx: &egui::Context,
        palette: &mut CommandPalette,
        events: Vec<egui::Event>,
    ) -> Option<PaletteAction> {
        let mut action = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                palette.query_edit(ui);
                action = palette.take_confirm_action();
            },
        );
        output.textures_delta.clear();
        action
    }

    fn opening_frame(edits: Vec<egui::Event>) -> (String, Option<PaletteAction>) {
        opening_frame_with_prefix(Vec::new(), edits)
    }

    fn opening_frame_with_prefix(
        events: Vec<egui::Event>,
        edits: Vec<egui::Event>,
    ) -> (String, Option<PaletteAction>) {
        opening_frame_with_paste(events, edits, None)
    }

    fn opening_frame_with_paste(
        mut events: Vec<egui::Event>,
        edits: Vec<egui::Event>,
        paste: Option<(usize, &str)>,
    ) -> (String, Option<PaletteAction>) {
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        // egui-winit includes the actual modifier transitions on either side
        // of the shortcut, even when the whole sequence fits in one frame.
        let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        let chord = ctrl | egui::Modifiers::SHIFT;
        let first = events.len() + 3;
        events.extend([
            egui::Event::ModifiersChanged(ctrl),
            egui::Event::ModifiersChanged(chord),
            opening_key(egui::Key::P, chord),
            egui::Event::ModifiersChanged(ctrl),
            egui::Event::ModifiersChanged(egui::Modifiers::NONE),
        ]);
        let mut paste = paste.map(|(index, text)| (index + events.len(), text.to_owned()));
        events.extend(edits);
        let mut action = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                if !palette.is_open {
                    palette.open();
                    let frame = ui.input(|input| input.events.clone());
                    palette.route_opening_edits(ui.ctx(), &frame, first, true, paste.take());
                }
                egui::Window::new("Command Palette")
                    .id(palette.window_id())
                    .show(ui.ctx(), |ui| {
                        palette.query_edit(ui);
                    });
                if let Some(resolved) = palette.take_confirm_action() {
                    assert!(action.replace(resolved).is_none());
                }
            },
        );
        out.textures_delta.clear();
        (palette.search_query, action)
    }

    fn opening_key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    #[allow(deprecated)]
    fn reopening_accepts_ime_lifecycle_before_the_shortcut_but_not_composition() {
        use egui::{Event, ImeEvent};
        let edits = vec![Event::Text("resume agy".into())];
        for prefix in [
            vec![Event::Ime(ImeEvent::Disabled)],
            vec![
                Event::Ime(ImeEvent::Disabled),
                Event::Ime(ImeEvent::Enabled),
            ],
        ] {
            assert_eq!(
                opening_frame_with_prefix(prefix, edits.clone()),
                ("resume agy".into(), None)
            );
        }
        let commit = Event::Ime(ImeEvent::Commit("中".into()));
        assert_eq!(
            opening_frame_with_prefix(vec![commit], edits),
            (String::new(), None)
        );
        assert_eq!(
            opening_frame(vec![
                Event::Ime(ImeEvent::Enabled),
                Event::Text("resume agy".into())
            ]),
            (String::new(), None)
        );
    }

    #[test]
    fn opening_edits_use_native_cursor_and_selection_before_cli_confirmation() {
        use crate::keybindings::Command;
        use egui::{Event::Text, Key, Modifiers};
        for (query, missing, expected, command) in [
            (
                "resume codx",
                "e",
                "resume codex",
                Command::AgentResumeCodex,
            ),
            ("resume ay", "g", "resume agy", Command::AgentResumeAgy),
        ] {
            let (result, action) = opening_frame(vec![
                Text(query.into()),
                opening_key(Key::ArrowLeft, Modifiers::NONE),
                Text(missing.into()),
                opening_key(Key::Enter, Modifiers::NONE),
            ]);
            assert_eq!(result, expected);
            assert_eq!(action, Some(PaletteAction::Command(command)));
        }
        assert_eq!(
            opening_frame(vec![
                Text("temporary".into()),
                opening_key(Key::A, Modifiers::COMMAND | Modifiers::CTRL),
                Text("codex ie".into()),
                opening_key(Key::ArrowLeft, Modifiers::NONE),
                Text("d".into())
            ]),
            ("codex ide".into(), None)
        );
    }

    // Mirror native input instead of supplying the entire query as one Text.
    // In particular each '-' has its own press, text and release.
    fn corrected_resume_keys(typed: &str, missing: char) -> Vec<egui::Event> {
        use egui::{Event, Key, Modifiers};
        let mut events = Vec::new();
        let mut stroke = |key: Key, text: Option<String>| {
            events.push(opening_key(key, Modifiers::NONE));
            if let Some(text) = text {
                events.push(Event::Text(text));
            }
            events.push(Event::Key {
                key,
                physical_key: Some(key),
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
        };
        for ch in typed.chars() {
            let text = ch.to_string();
            stroke(Key::from_name(&text).unwrap(), Some(text));
        }
        stroke(Key::ArrowLeft, None);
        let text = missing.to_string();
        stroke(Key::from_name(&text).unwrap(), Some(text));
        stroke(Key::Enter, None);
        events
    }

    #[test]
    fn passive_startup_events_before_palette_preserve_corrected_resume_queries() {
        use crate::keybindings::Command;
        use egui::Event;
        for (typed, missing, expected, command) in [
            (
                "codex resume --lat",
                's',
                "codex resume --last",
                Command::AgentResumeCodex,
            ),
            (
                "agy --contine",
                'u',
                "agy --continue",
                Command::AgentResumeAgy,
            ),
        ] {
            for prefix in [
                vec![],
                vec![Event::WindowFocused(true)],
                vec![Event::PointerMoved(egui::pos2(12.0, 12.0))],
                vec![
                    Event::PointerMoved(egui::pos2(800.0, 512.0)),
                    Event::WindowFocused(true),
                    Event::ModifiersChanged(egui::Modifiers::NONE),
                    Event::PointerMoved(egui::pos2(800.0, 512.0)),
                ],
            ] {
                let result = opening_frame_with_prefix(
                    prefix.clone(),
                    corrected_resume_keys(typed, missing),
                );
                assert_eq!(
                    result,
                    (
                        expected.to_owned(),
                        Some(PaletteAction::Command(command.clone()))
                    ),
                    "{prefix:?}"
                );
            }
        }
    }

    #[test]
    fn passive_prefix_does_not_bypass_focus_loss_composition_or_pointer_boundaries() {
        use egui::{Event, ImeEvent, Modifiers, PointerButton};
        let edits = corrected_resume_keys("agy --contine", 'u');
        for boundary in [
            Event::WindowFocused(false),
            Event::PointerButton {
                pos: egui::pos2(12.0, 12.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::Paste("unrelated".into()),
            Event::Ime(ImeEvent::Preedit {
                text: "ni".into(),
                active_range_chars: None,
            }),
            Event::Ime(ImeEvent::Commit("你".into())),
        ] {
            let prefix = vec![boundary.clone(), Event::WindowFocused(true)];
            assert_eq!(
                opening_frame_with_prefix(prefix, edits.clone()),
                (String::new(), None),
                "{boundary:?}"
            );
        }
        for event in [
            Event::WindowFocused(true),
            Event::PointerMoved(egui::pos2(12.0, 12.0)),
        ] {
            let mut suffix = edits.clone();
            suffix.insert(0, event.clone());
            assert_eq!(opening_frame(suffix), (String::new(), None), "{event:?}");
        }
    }

    #[test]
    fn opening_enter_confirms_only_the_exact_agent_destination_after_edits() {
        use crate::keybindings::Command;
        use egui::{Event::Text, Key, Modifiers};
        let enter = opening_key(Key::Enter, Modifiers::NONE);
        for (query, expected) in [
            ("codex resume --last", Command::AgentResumeCodex),
            ("agy --continue", Command::AgentResumeAgy),
            ("codex cli", Command::ShowCodexCli),
            #[cfg(unix)]
            ("open codex ide", Command::ShowCodexIde),
        ] {
            let (result, action) = opening_frame(vec![Text(query.into()), enter.clone()]);
            assert_eq!(result, query);
            assert_eq!(action, Some(PaletteAction::Command(expected)), "{query}");
        }
        #[cfg(unix)]
        assert_eq!(
            opening_frame(vec![
                Text("codex ie".into()),
                opening_key(Key::ArrowLeft, Modifiers::NONE),
                Text("d".into()),
                enter.clone(),
            ]),
            (
                "codex ide".into(),
                Some(PaletteAction::Command(Command::ShowCodexIde))
            )
        );
        for text in [
            "codex i",
            "codex resume uuid",
            "codex resume --last prompt",
            "agy --continue extra",
        ] {
            assert_eq!(
                opening_frame(vec![Text(text.into()), enter.clone()]),
                (text.into(), None)
            );
        }
    }

    #[test]
    fn missed_opening_paste_blocks_later_enter_until_an_edit_or_navigation() {
        use crate::keybindings::Command;
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.execute_command(Command::SessionClose);
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let open = opening_key(Key::P, ctrl | Modifiers::SHIFT);
        for (can_edit, paste) in [
            (true, opening_key(Key::V, ctrl)),
            (true, Event::Paste("unattributed".into())),
            (false, Event::Paste("lost focus".into())),
            (
                true,
                Event::Key {
                    key: Key::V,
                    physical_key: Some(Key::V),
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ),
        ] {
            palette.open();
            assert_eq!(palette.get_selected_command(), Some(Command::SessionClose));
            let frame = [open.clone(), paste];
            palette.route_opening_edits(&ctx, &frame, 1, can_edit, None);
            palette.request_confirm();
            assert_eq!(palette.take_confirm_action(), None);
            palette.set_query(" ");
            palette.request_confirm();
            assert_eq!(palette.take_confirm_action(), None);
            palette.request_confirm();
            palette.set_query("new agy");
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::Command(Command::AgentLaunchAgy))
            );

            palette.open();
            palette.route_opening_edits(&ctx, &frame, 1, can_edit, None);
            palette.select_next();
            palette.request_confirm();
            assert!(palette.take_confirm_action().is_some());

            palette.open();
            palette.route_opening_edits(&ctx, &frame, 1, can_edit, None);
            palette.close();
            palette.open();
            palette.request_confirm();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::Command(Command::SessionClose))
            );
        }
    }

    #[test]
    fn opening_paste_edits_a_query_but_never_confirms_it() {
        use egui::{Event, Key, Modifiers};
        let paste = opening_key(Key::V, Modifiers::CTRL | Modifiers::COMMAND);
        let enter = opening_key(Key::Enter, Modifiers::NONE);
        for text in ["新建Codex CLI", "Open agy", "普通", "Close Tab", "半截搜"] {
            let edits = vec![paste.clone(), enter.clone()];
            assert_eq!(
                opening_frame_with_paste(vec![], edits, Some((0, text))),
                (text.to_owned(), None)
            );
        }
        let edits = vec![
            Event::Text("新建".into()),
            paste,
            Event::Text(" CLI".into()),
            enter,
        ];
        assert_eq!(
            opening_frame_with_paste(vec![], edits, Some((1, "Codex"))),
            ("新建Codex CLI".to_owned(), None)
        );
    }

    #[test]
    fn opening_paste_rejects_focus_changes_composition_and_other_owners() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let paste = opening_key(Key::V, Modifiers::CTRL | Modifiers::COMMAND);
        for event in [
            Event::WindowFocused(false),
            Event::Ime(ImeEvent::Commit("旧".into())),
            Event::Copy,
            opening_key(Key::V, Modifiers::CTRL | Modifiers::COMMAND),
        ] {
            assert_eq!(
                opening_frame_with_paste(
                    vec![event.clone()],
                    vec![paste.clone()],
                    Some((0, "new"))
                ),
                (String::new(), None)
            );
            assert_eq!(
                opening_frame_with_paste(vec![], vec![paste.clone(), event], Some((0, "new"))),
                (String::new(), None)
            );
        }
        assert_eq!(
            opening_frame_with_paste(vec![], vec![paste], Some((0, "new\ncommand"))),
            (String::new(), None)
        );
    }

    #[test]
    fn opening_edits_never_confirm_unrelated_actions_or_adopt_paste_and_ime() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let enter = opening_key(Key::Enter, Modifiers::NONE);
        for event in [
            Event::Paste("resume codex".into()),
            Event::Ime(ImeEvent::Commit("中文".into())),
            Event::WindowFocused(false),
            opening_key(Key::V, Modifiers::CTRL),
            enter.clone(),
        ] {
            assert_eq!(
                opening_frame(vec![event, enter.clone()]),
                (String::new(), None)
            );
        }
        for text in ["Close Tab", "? run this", "中文", "resume c"] {
            assert_eq!(
                opening_frame(vec![Event::Text(text.into()), enter.clone()]),
                (text.to_owned(), None)
            );
        }
    }

    #[test]
    fn mixed_ime_and_keys_copy_once_across_a_discarded_palette_pass() {
        use egui::{Event, ImeEvent, Key, Modifiers, OutputCommand};

        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.max_passes = 2.try_into().unwrap());
        let mut palette = CommandPalette::new();
        palette.open();
        // Give TextEdit focus before the batch containing both candidates and Ctrl+C.
        assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
        let up = |key| Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let preedit = |text: &str| {
            Event::Ime(ImeEvent::Preedit {
                text: text.into(),
                active_range_chars: None,
            })
        };
        let events = vec![
            opening_key(Key::A, Modifiers::NONE),
            Event::Text("a".into()),
            up(Key::A),
            preedit("ni"),
            Event::Ime(ImeEvent::Commit("你".into())),
            opening_key(Key::Enter, Modifiers::NONE),
            up(Key::Enter),
            preedit("hao"),
            Event::Ime(ImeEvent::Commit("好".into())),
            opening_key(Key::Enter, Modifiers::NONE),
            up(Key::Enter),
            opening_key(Key::B, Modifiers::NONE),
            Event::Text("b".into()),
            up(Key::B),
            opening_key(Key::A, Modifiers::CTRL | Modifiers::COMMAND),
            Event::Copy,
        ];
        let mut passes = 0;
        let mut out = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                passes += 1;
                ui.ctx().input_mut(|input| {
                    assert!(!palette.guard_ime_confirmation(&mut input.events));
                    assert!(!input.key_pressed(Key::Enter));
                    assert_eq!(input.key_released(Key::Enter), passes == 1);
                });
                palette.query_edit(ui);
                assert_eq!(palette.search_query, "a你好b");
                assert_eq!(palette.take_confirm_action(), None);
                if passes == 1 {
                    ui.ctx()
                        .request_discard("redo layout after a native input burst");
                }
            },
        );
        out.textures_delta.clear();
        assert_eq!(passes, 2);
        let copied: Vec<_> = out
            .platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, ["a你好b"]);
    }

    #[test]
    fn draft_queries_do_not_dispatch_copy_or_refresh_after_ime_disable() {
        use egui::{Event, ImeEvent};
        for (query, quick) in [("Close Tab", false), ("?ask", false), ("local", true)] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            if quick {
                let mut picker = crate::quick_select::QuickSelect::new();
                picker.scan("./local.txt");
                palette.set_quick_select(1, picker);
            }
            query_frame(&ctx, &mut palette, vec![]);
            let draft = Event::Ime(ImeEvent::Preedit {
                text: query.into(),
                active_range_chars: None,
            });
            palette.request_confirm();
            assert_eq!(query_frame(&ctx, &mut palette, vec![draft]), None);
            assert!(!palette.query_ready(&ctx));
            #[allow(deprecated)]
            let mut disabled = vec![Event::Ime(ImeEvent::Disabled), Event::WindowFocused(false)];
            assert!(!palette.guard_ime_confirmation(&mut disabled));
            assert_eq!(query_frame(&ctx, &mut palette, disabled), None);
            assert!(!palette.query_ready(&ctx));
            assert!(!palette.can_refresh_quick_select());
            palette.request_confirm();
            assert_eq!(
                query_frame(&ctx, &mut palette, vec![Event::WindowFocused(true)]),
                None
            );
            if quick {
                palette.request_quick_slot(0);
                assert_eq!(palette.take_confirm_action(), None);
                palette.request_copy_json();
                assert_eq!(palette.take_confirm_action(), None);
                palette.request_copy_matches();
            } else {
                palette.request_ctrl_enter();
            }
            assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
            assert_eq!(palette.take_confirm_action(), None);
            let select_all = opening_key(
                egui::Key::A,
                egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
            );
            query_frame(
                &ctx,
                &mut palette,
                vec![select_all, Event::Paste(query.into())],
            );
            assert!(palette.query_ready(&ctx));
            assert_eq!(palette.can_refresh_quick_select(), quick);
            palette.request_confirm();
            let action = palette.take_confirm_action();
            if quick {
                assert_eq!(action, Some(PaletteAction::QuickCopy("./local.txt".into())));
            } else if query.starts_with('?') {
                assert_eq!(action, Some(PaletteAction::AskAi("ask".into())));
            } else {
                assert_eq!(
                    action,
                    Some(PaletteAction::Command(
                        crate::keybindings::Command::SessionClose
                    ))
                );
            }
        }
    }

    #[test]
    fn ai_preedit_retains_the_ime_range_until_commit() {
        use egui::{Event, ImeEvent};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        query_frame(&ctx, &mut palette, vec![]);
        let draft = Event::Ime(ImeEvent::Preedit {
            text: "?wen".into(),
            active_range_chars: None,
        });
        query_frame(&ctx, &mut palette, vec![draft]);
        assert_eq!(palette.search_query, "?wen");
        query_frame(
            &ctx,
            &mut palette,
            vec![Event::Ime(ImeEvent::Commit("?问".into()))],
        );
        assert!(palette.query_ready(&ctx));
        palette.request_confirm();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::AskAi("问".into()))
        );
    }

    #[test]
    fn unfocused_query_retires_actions_instead_of_replaying_on_return() {
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        query_frame(&ctx, &mut palette, vec![]);
        palette.set_query("Close Tab");
        for focused in [true, false] {
            palette.request_confirm();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    focused,
                    events: if focused {
                        vec![egui::Event::WindowFocused(false)]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                },
                |ui| {
                    palette.query_edit(ui);
                    assert!(!palette.query_ready(ui.ctx()));
                },
            );
            output.textures_delta.clear();
            assert_eq!(palette.take_confirm_action(), None);
        }
        assert_eq!(query_frame(&ctx, &mut palette, vec![]), None);
        assert!(palette.query_ready(&ctx));
    }

    #[test]
    fn ai_typing_preserves_cursor_offsets_separators_and_committed_words() {
        use egui::{Event, ImeEvent};
        for raw in ["?cat x", "? cat x", "  ?  cat x  ", "?问候 你"] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            query_frame(&ctx, &mut palette, vec![]);
            for ch in raw.chars() {
                let event = if ch.is_ascii() {
                    Event::Text(ch.to_string())
                } else {
                    query_frame(
                        &ctx,
                        &mut palette,
                        vec![Event::Ime(ImeEvent::Preedit {
                            text: "pin".into(),
                            active_range_chars: None,
                        })],
                    );
                    Event::Ime(ImeEvent::Commit(ch.to_string()))
                };
                query_frame(&ctx, &mut palette, vec![event]);
            }
            assert_eq!(palette.search_query, raw);
            palette.request_confirm();
            let expected = raw.trim().strip_prefix('?').unwrap().trim();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::AskAi(expected.into()))
            );
        }
    }

    #[test]
    fn late_unfocused_paste_or_commit_cannot_change_the_selected_action() {
        use egui::{Event, ImeEvent};
        for late in [
            Event::Paste(" Tab".into()),
            Event::Ime(ImeEvent::Commit(" Tab".into())),
        ] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            query_frame(&ctx, &mut palette, vec![]);
            query_frame(&ctx, &mut palette, vec![Event::Text("Close".into())]);
            let before = palette.get_selected_command();
            palette.request_confirm();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    focused: false,
                    events: vec![late],
                    ..Default::default()
                },
                |ui| {
                    palette.query_edit(ui);
                },
            );
            output.textures_delta.clear();
            assert_eq!(palette.take_confirm_action(), None);
            assert_eq!(
                query_frame(&ctx, &mut palette, vec![Event::WindowFocused(true)]),
                None
            );
            assert_eq!(palette.search_query, "Close");
            assert_eq!(palette.get_selected_command(), before);
        }
    }

    #[test]
    fn ai_hidden_prefix_and_joined_lines_cannot_dispatch() {
        let mut palette = CommandPalette::new();
        palette.open();
        for input in [
            format!("{}? Close Tab", " ".repeat(MAX_AI_QUERY_BYTES * 4)),
            format!("?{}show files", " ".repeat(MAX_AI_QUERY_BYTES * 4)),
            "? list\nfiles".to_owned(),
            "? one\u{202e}two".to_owned(),
        ] {
            palette.set_query(input);
            assert!(palette.ask_ai_mode());
            assert!(palette.ask_ai_request().is_none());
            palette.request_confirm();
            assert_eq!(palette.take_confirm_action(), None);
        }
    }

    #[test]
    fn palette_confirmation_uses_this_frames_text_and_paste() {
        for edit in [
            egui::Event::Text("Close Tab".into()),
            egui::Event::Paste("Close Tab".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("Close Tab".into())),
        ] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            query_frame(&ctx, &mut palette, vec![]);
            assert_ne!(
                palette.get_selected_command(),
                Some(crate::keybindings::Command::SessionClose)
            );
            if matches!(edit, egui::Event::Ime(_)) {
                query_frame(
                    &ctx,
                    &mut palette,
                    vec![egui::Event::Ime(egui::ImeEvent::Preedit {
                        text: "Close Tab".into(),
                        active_range_chars: Some(0..9),
                    })],
                );
            }
            palette.request_confirm();
            assert_eq!(
                query_frame(
                    &ctx,
                    &mut palette,
                    vec![
                        edit,
                        egui::Event::Key {
                            key: egui::Key::Enter,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
                Some(PaletteAction::Command(
                    crate::keybindings::Command::SessionClose
                ))
            );
            assert_eq!(palette.take_confirm_action(), None);
        }
    }

    #[test]
    fn palette_confirmation_uses_this_frames_ai_mode_and_bounds() {
        for (query, expected) in [
            (
                "? list files".into(),
                Some(PaletteAction::AskAi("list files".into())),
            ),
            ("?".into(), None),
            ("? bad\u{202e}request".into(), None),
            (format!("? {}", "x".repeat(MAX_AI_QUERY_BYTES + 1)), None),
            ("a command that does not exist 0123456789".into(), None),
        ] {
            let ctx = egui::Context::default();
            let mut palette = CommandPalette::new();
            palette.open();
            query_frame(&ctx, &mut palette, vec![]);
            palette.request_confirm();
            assert_eq!(
                query_frame(&ctx, &mut palette, vec![egui::Event::Paste(query)]),
                expected
            );
        }
    }

    #[test]
    fn copy_id_resolves_the_final_query_without_dispatch_or_history_changes() {
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        query_frame(&ctx, &mut palette, vec![]);
        palette.request_ctrl_enter();
        palette.request_confirm();
        assert_eq!(
            query_frame(
                &ctx,
                &mut palette,
                vec![egui::Event::Paste("block:toggle_collapse".into())]
            ),
            Some(PaletteAction::QuickCopy("block:toggle_collapse".into()))
        );
        palette.set_query("id:session:");
        palette.select_next();
        let selected = palette.get_selected_command().unwrap().to_string();
        assert_eq!(
            palette.ranked_command_id(palette.selected_index),
            Some(selected.as_str())
        );
        assert_eq!(
            palette.ranked_command_id(palette.ranked_commands().len()),
            None
        );
        palette.request_ctrl_enter();
        assert!(palette.ctrl_enter_pending());
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy(selected))
        );
        assert!(!palette.ctrl_enter_pending());
        assert_eq!(palette.take_confirm_action(), None);
        assert!(palette.is_open && palette.recent_commands.is_empty());
        assert!(palette.owned_results.get().is_none());
    }

    #[test]
    fn copy_id_rejects_non_command_modes_ime_and_cancellation() {
        let mut palette = CommandPalette::new();
        palette.open();
        for query in ["? ask", "id:missing", "id:", "id:block:\u{202e}clear"] {
            palette.set_query("session:new");
            palette.request_ctrl_enter();
            palette.set_query(query);
            assert_eq!(palette.take_confirm_action(), None);
        }
        palette.set_query("? ask");
        palette.request_ctrl_enter();
        palette.set_query("session:new");
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_ctrl_enter();
        palette.query_preedit = true;
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_ctrl_enter();
        palette.query_preedit = false;
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_ctrl_enter();
        palette.close();
        palette.open();
        assert_eq!(palette.take_confirm_action(), None);
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./local");
        palette.request_ctrl_enter();
        palette.set_quick_select(1, picker);
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_ctrl_enter();
        assert_eq!(palette.take_confirm_action(), None);
    }

    #[test]
    fn palette_close_and_reopen_retire_deferred_confirmation() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.request_confirm();
        palette.close();
        assert_eq!(palette.take_confirm_action(), None);
        palette.open();
        assert_eq!(palette.take_confirm_action(), None);
        palette.request_confirm();
        palette.open();
        assert_eq!(palette.take_confirm_action(), None);
    }

    fn gesture_frame(ctx: &egui::Context, id: egui::Id, events: Vec<egui::Event>) -> bool {
        let mut clicked = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 240.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                let rect =
                    egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(200.0, 30.0));
                clicked = ui.interact(rect, id, egui::Sense::click()).clicked();
            },
        );
        output.textures_delta.clear();
        clicked
    }

    fn release_on_replacement(pressed_id: egui::Id, released_id: egui::Id) -> bool {
        let ctx = egui::Context::default();
        let pos = egui::pos2(30.0, 30.0);
        gesture_frame(&ctx, pressed_id, vec![]);
        gesture_frame(&ctx, pressed_id, vec![egui::Event::PointerMoved(pos)]);
        assert!(!gesture_frame(
            &ctx,
            pressed_id,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }]
        ));
        // The filter replaces the row while the pointer is still held.
        gesture_frame(&ctx, released_id, vec![]);
        gesture_frame(
            &ctx,
            released_id,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
    }

    #[test]
    fn palette_pointer_release_cannot_dispatch_a_replacement_command() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("new tab");
        let pressed = palette.command_row_id(&Command::SessionNew);
        palette.set_query("close tab");
        let replacement = palette.command_row_id(&Command::SessionClose);
        assert!(!release_on_replacement(pressed, replacement));
        // Same-action clicks remain valid even when the query text changes.
        assert!(release_on_replacement(
            pressed,
            palette.command_row_id(&Command::SessionNew)
        ));
    }

    #[test]
    fn palette_pointer_release_cannot_change_ai_request_or_opening() {
        let mut palette = CommandPalette::new();
        palette.open();
        let pressed = palette.ask_ai_row_id("explain listing files");
        assert!(!release_on_replacement(
            pressed,
            palette.ask_ai_row_id("explain removing files")
        ));
        assert!(release_on_replacement(
            pressed,
            palette.ask_ai_row_id("explain listing files")
        ));
        let old_window = palette.window_id();
        palette.close();
        palette.open();
        assert_ne!(old_window, palette.window_id());
        assert!(!release_on_replacement(
            pressed,
            palette.ask_ai_row_id("explain listing files")
        ));
    }

    #[test]
    fn palette_opening_is_retained_while_editing_and_never_wraps() {
        let mut palette = CommandPalette::new();
        palette.open();
        let opening = palette.window_id();
        palette.set_query("session");
        palette.select_next();
        assert_eq!(palette.window_id(), opening);
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(allocate_palette_opening(&counter), u64::MAX - 1);
        assert!(std::panic::catch_unwind(|| allocate_palette_opening(&counter)).is_err());
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn palette_rendering_uses_opening_and_exact_action_gesture_keys() {
        let source = include_str!("app/rendering.rs");
        let palette = source
            .split("egui::Window::new(\"Command Palette\")")
            .nth(1)
            .unwrap()
            .split("// 历史命令选择器")
            .next()
            .unwrap();
        assert!(palette.contains(".id(self.command_palette.window_id())"));
        assert!(palette.contains("self.command_palette.command_row_id(&cmd_info.command)"));
        assert!(palette.contains("self.command_palette.ask_ai_row_id(&request)"));
        assert!(!palette.contains(".with(\"palette_click\")"));
        assert!(!palette.contains(".with(\"palette_ask_ai\")"));
    }

    #[test]
    fn eva_actions_are_searchable_and_bindable() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        palette.open();
        for (name, command) in [
            ("Ask Eva", Command::EvaAsk),
            ("Explain selection with Eva", Command::EvaExplainSelection),
            ("Show what Eva needs from you", Command::EvaNeedsYou),
            ("Pause Eva cloud", Command::EvaPauseCloud),
        ] {
            palette.set_query(name);
            assert!(palette
                .get_results()
                .iter()
                .any(|(row, _)| row.name == name && row.command == command));
            assert_eq!(command.to_string().parse(), Ok(command));
        }
    }

    #[test]
    fn organism_palette_target_and_query_identity_belong_to_one_opening() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.organism_target = Some("original".to_owned());
        let id = egui::Id::new("actual query");
        palette.query_widget_id = Some(id);
        palette.set_query("ASCII Organism: Say hello");
        assert_eq!(palette.organism_target.as_deref(), Some("original"));
        assert_eq!(palette.query_widget_id, Some(id));
        assert!(palette
            .all_commands()
            .iter()
            .any(|entry| entry.command == crate::keybindings::Command::OrganismHello));
        palette.close();
        palette.open();
        assert!(palette.organism_target.is_none());
        assert!(palette.query_widget_id.is_none());
    }

    #[test]
    fn palette_hello_surrenders_only_its_exact_query_focus() {
        let ctx = egui::Context::default();
        let query = egui::Id::new("palette query");
        let other = egui::Id::new("other editor");
        ctx.memory_mut(|memory| memory.request_focus(other));
        ctx.memory_mut(|memory| memory.surrender_focus(query));
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(other));
        ctx.memory_mut(|memory| memory.request_focus(query));
        ctx.memory_mut(|memory| memory.surrender_focus(query));
        assert_eq!(ctx.memory(|memory| memory.focused()), None);
    }

    #[test]
    fn selected_block_collapse_is_discoverable_by_output_action() {
        let mut palette = CommandPalette::new();
        palette.search_query = "collapse".to_owned();
        palette.update_search_results();
        assert!(palette.ranked_commands().any(|(entry, _)| {
            entry.command == crate::keybindings::Command::BlockToggleCollapse
                && entry.name == "Toggle Selected Block Collapse"
        }));
    }

    #[test]
    fn test_command_palette_open() {
        let mut palette = CommandPalette::new();
        assert!(!palette.is_open);
        palette.open();
        assert!(palette.is_open);
    }

    #[test]
    fn category_search_borrows_the_matching_catalog_slice_in_both_languages() {
        let mut palette = CommandPalette::new();
        palette.open();
        let buffer = palette.search_results.as_ptr();
        for category in CommandCategory::ALL {
            for query in [
                format!("CAT:{}", category.name()),
                format!("分类：{} ", category.chinese_name()),
            ] {
                palette.set_query(&query);
                let expected = palette
                    .all_commands
                    .iter()
                    .filter(|command| command.category == category);
                assert!(palette.ranked_commands().len() > 0, "{query}");
                assert!(
                    palette
                        .ranked_commands()
                        .map(|(entry, _)| &entry.command)
                        .eq(expected.map(|entry| &entry.command)),
                    "{query}"
                );
                assert_eq!(palette.search_results.as_ptr(), buffer);
                assert!(palette.owned_results.get().is_none());
            }
        }
        for query in ["cat:terminal id:block:", "分类：终端　标识：BLOCK:"] {
            palette.set_query(query);
            assert!(palette.ranked_commands().len() > 1);
            assert!(palette
                .ranked_commands()
                .all(|(entry, _)| entry.category == CommandCategory::Terminal
                    && entry.command.to_string().starts_with("block:")));
            palette.select_last();
            let selected = palette.get_selected_command().unwrap();
            palette.request_ctrl_enter();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::QuickCopy(selected.to_string()))
            );
        }
        palette.set_query("cat:session session:new");
        assert_eq!(palette.ranked_commands().len(), 1);
        palette.set_query("cat:terminal split");
        assert!(palette.ranked_commands().len() >= 2);
        assert!(palette
            .ranked_commands()
            .all(|(entry, _)| entry.category == CommandCategory::Terminal));
    }

    #[test]
    fn invalid_or_empty_category_matches_cannot_fall_back_to_recent_or_ai() {
        let mut palette = CommandPalette::new();
        palette.execute_command(crate::keybindings::Command::EditCopy);
        palette.open();
        for query in [
            "cat:",
            "分类：未知",
            "cat:terminal cat:terminal",
            "cat:edit cat:session",
            "cat:terminal session:new",
            "cat:search id:block:",
            "分类：编辑 分屏",
            "cat:se\nssion new",
            "cat:window ? question",
            "cat:edit id:edit:\u{202e}copy",
            "查找\n文本",
            "重载界面",
            "分",
            "关闭标签页",
        ] {
            palette.request_confirm();
            palette.set_query(query);
            assert_eq!(palette.result_count(), 0, "{query}");
            assert_eq!(palette.take_confirm_action(), None);
            palette.request_ctrl_enter();
            assert_eq!(palette.take_confirm_action(), None);
            assert!(!palette.empty_result_hint().is_empty());
        }
        palette.set_query(format!(
            "cat:session {}wrong",
            " ".repeat(MAX_PALETTE_QUERY_BYTES)
        ));
        assert_eq!(palette.get_selected_command(), None);
        palette.set_query("? cat:session");
        assert_eq!(palette.ask_ai_request().as_deref(), Some("cat:session"));
    }

    #[test]
    fn localized_fragments_have_visible_titles_and_rank_complete_phrases_first() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        for (command, aliases) in CHINESE_COMMANDS {
            for alias in *aliases {
                palette.set_query(*alias);
                assert_eq!(
                    palette.get_selected_command().as_ref(),
                    Some(command),
                    "{alias}"
                );
                assert_eq!(palette.ranked_chinese_name(0), aliases.first().copied());
            }
        }
        palette.set_query("分类：终端 分屏");
        assert_eq!(palette.result_count(), 3);
        assert_eq!(
            palette.get_selected_command(),
            Some(Command::TerminalSplitVertical)
        );
        palette.select_next();
        assert_eq!(
            palette.get_selected_command(),
            Some(Command::TerminalSplitHorizontal)
        );
        palette.set_query("书签");
        assert_eq!(palette.result_count(), 3);
        assert_eq!(palette.selected_index, 0);
        assert!(palette.take_scroll_to_selected());
        assert!(!palette.take_scroll_to_selected());
        palette.set_query("历史");
        assert!(palette
            .ranked_commands()
            .all(|(entry, _)| entry.command != Command::UiHistoryReload));
    }

    #[test]
    fn category_keyboard_focus_cannot_confirm_a_command_even_if_the_bar_disappears() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("cat:session Close Tab");
        let frame = |palette: &mut CommandPalette, tab, show_bar| {
            let events = if tab {
                vec![
                    opening_key(Key::Tab, Modifiers::NONE),
                    Event::Key {
                        key: Key::Tab,
                        physical_key: None,
                        pressed: false,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    },
                ]
            } else {
                vec![]
            };
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    palette.query_edit(ui);
                    if show_bar {
                        palette.category_bar(ui);
                    }
                },
            )
            .drop_without_applying_deltas();
            palette.take_confirm_action()
        };
        frame(&mut palette, false, true);
        frame(&mut palette, true, true);
        let query_id = palette.query_widget_id.unwrap();
        assert!(ctx.memory(|memory| memory.focused().is_some_and(|id| id != query_id)));
        palette.request_confirm();
        assert_eq!(frame(&mut palette, false, true), None);
        assert_eq!(palette.search_query, "Close Tab");
        assert!(ctx.memory(|memory| memory.has_focus(query_id)));
        palette.request_confirm();
        assert_eq!(
            frame(&mut palette, false, true),
            Some(PaletteAction::Command(
                crate::keybindings::Command::SessionClose
            ))
        );
        frame(&mut palette, true, true);
        palette.request_confirm();
        assert_eq!(frame(&mut palette, false, false), None);
    }

    #[test]
    fn clicking_a_category_keeps_the_query_caret_and_cancels_pending_dispatch() {
        use egui::{Event, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        ctx.set_visuals(crate::theme::workspace_visuals());
        ctx.all_styles_mut(|style| crate::theme::configure_workspace_text(style, 14.0));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(288.0, 240.0));
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("上一个");
        let frame = |palette: &mut CommandPalette, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    palette.query_edit(ui);
                    palette.category_bar(ui);
                    assert!(ui.min_rect().right() <= screen.right());
                },
            );
            output.textures_delta.clear();
            output
        };
        for (label, expected) in [
            ("Terminal", "cat:terminal 上一个"),
            ("Search", "cat:search 上一个"),
            ("All", "上一个"),
        ] {
            let output = frame(&mut palette, vec![]);
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            let click = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            let _ = frame(&mut palette, vec![Event::PointerMoved(pos), click(true)]);
            palette.request_confirm();
            let _ = frame(&mut palette, vec![click(false)]);
            assert_eq!(palette.take_confirm_action(), None);
            assert_eq!(palette.search_query, expected);
            let id = palette.query_widget_id.unwrap();
            assert!(ctx.memory(|memory| memory.has_focus(id)));
            let state = egui::TextEdit::load_state(&ctx, id).unwrap();
            assert_eq!(
                state.cursor.char_range().unwrap().primary.index,
                egui::text::CharIndex(expected.chars().count())
            );
        }
        let _ = frame(&mut palette, vec![Event::Text("书签".to_string())]);
        assert_eq!(palette.search_query, "上一个书签");
        assert_eq!(
            palette.get_selected_command(),
            Some(crate::keybindings::Command::BlockJumpPrevBookmark)
        );
    }

    #[test]
    fn every_palette_binding_id_selects_only_its_own_action() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        palette.open();
        for item in palette.all_commands.clone() {
            let id = item.command.to_string();
            assert_eq!(id.parse::<Command>().unwrap(), item.command);
            palette.set_query(&id);
            assert_eq!(palette.get_results().len(), 1, "{id}");
            palette.request_confirm();
            assert_eq!(
                palette.take_confirm_action(),
                Some(PaletteAction::Command(item.command)),
                "{id}"
            );
        }
        palette.set_query(" BLOCK:TOGGLE_COLLAPSE ");
        assert_eq!(
            palette.get_selected_command(),
            Some(Command::BlockToggleCollapse)
        );
        // The keybindings parser accepts jump:8, but the palette only offers 0..7.
        palette.set_query("session:jump:8");
        assert!(palette.get_results().is_empty());
    }

    #[test]
    fn colon_in_a_description_is_not_a_binding_namespace() {
        let mut palette = CommandPalette::new();
        palette.set_query("line:column");
        assert_eq!(
            palette.get_selected_command(),
            Some(crate::keybindings::Command::Vim9Goto)
        );
        palette.set_query("id:line:column");
        assert!(palette.get_results().is_empty());
        palette.set_query("session:ju");
        assert!(palette.get_results().is_empty());
    }

    #[test]
    fn id_fragments_match_only_canonical_bindings_and_rank_exact_ids_first() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        for (query, expected) in [
            ("id:block:", "block:"),
            ("标识：FOCUS_", "focus_"),
            (" ID： session:new ", "session:new"),
            ("标识:replace:toggle", "replace:toggle"),
        ] {
            palette.set_query(query);
            let ids: Vec<_> = palette
                .get_results()
                .iter()
                .map(|(item, _)| item.command.to_string())
                .collect();
            assert!(!ids.is_empty(), "{query}");
            assert!(ids.iter().all(|id| id.contains(expected)), "{query}");
            assert_eq!(
                ids.len(),
                palette
                    .all_commands()
                    .iter()
                    .filter(|item| item.command.to_string().contains(expected))
                    .count()
            );
        }
        palette.set_query("id:session:new");
        assert_eq!(palette.get_selected_command(), Some(Command::SessionNew));
        palette.select_next();
        assert_ne!(palette.get_selected_command(), Some(Command::SessionNew));
        palette.set_query("id:toggle_collapse");
        assert_eq!(
            palette.get_selected_command(),
            Some(Command::BlockToggleCollapse)
        );
    }

    #[test]
    fn invalid_id_filters_never_confirm_a_recent_or_fuzzy_fallback() {
        let mut palette = CommandPalette::new();
        palette.execute_command(crate::keybindings::Command::EditCopy);
        palette.open();
        for bad in [
            "id:",
            "标识： ",
            "id::",
            "id:b::",
            "id:new tab",
            "id:???",
            "id:se\nssion:new",
            "session:ne\tw",
            "id:block:\u{202e}clear",
            "id:missing",
            "id:sesion:new",
        ] {
            palette.request_confirm();
            palette.set_query(bad);
            assert!(palette.get_results().is_empty(), "{bad:?}");
            assert_eq!(palette.take_confirm_action(), None);
        }
        palette.set_query(format!(
            "id:session:new{}oops",
            " ".repeat(MAX_PALETTE_QUERY_BYTES)
        ));
        assert!(palette.get_results().is_empty());
        palette.set_query("session:new");
        assert!(palette.get_selected_command().is_some());
    }

    #[test]
    fn binding_id_tokens_do_not_override_ai_or_quick_select() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_query("? id:session:new");
        palette.request_confirm();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::AskAi("id:session:new".into()))
        );
        let mut picker = crate::quick_select::QuickSelect::new();
        picker.scan("./id:session:new");
        palette.set_quick_select(1, picker);
        palette.set_query("id:session:new");
        palette.request_confirm();
        assert_eq!(
            palette.take_confirm_action(),
            Some(PaletteAction::QuickCopy("./id:session:new".into()))
        );
    }

    #[test]
    fn test_command_palette_search() {
        let mut palette = CommandPalette::new();
        palette.search_query = "session".to_string();
        palette.update_search_results();
        assert!(!palette.search_results.is_empty());
        // 应该找到关于 session 的命令
        assert!(palette
            .ranked_commands()
            .any(|(cmd, _)| { cmd.name.to_lowercase().contains("session") }));
    }

    #[test]
    fn fuzzy_prefilter_preserves_skim_scores_and_tie_order_across_edits() {
        let mut palette = CommandPalette::new();
        // "ü©" contains the bytes of "é" in order, but no matching character.
        palette.search_keys[0].text.push_str(" αβ🌍 ü©");
        let long = "x".repeat(MAX_PALETTE_QUERY_BYTES);
        for input in [
            "s",
            "session",
            "cat:session session",
            "分类：终端 split",
            "SpLiT",
            "line:column",
            "α🌍",
            "é",
            "→",
            &long,
            "split",
        ] {
            palette.set_query(input);
            let (filter, query) = split_category(input);
            let mut expected = Vec::new();
            for (index, key) in palette.search_keys.iter().enumerate() {
                let category = palette.all_commands[index].category;
                if filter == CategoryFilter::All || filter == CategoryFilter::Only(category) {
                    if let Some(score) = palette.matcher.fuzzy_match(&key.text, query) {
                        expected.push((index, score));
                    }
                }
            }
            expected.sort_by_key(|&(_, score)| std::cmp::Reverse(score));
            assert_eq!(palette.search_results, expected, "{input:?}");
        }
    }

    #[test]
    fn palette_query_is_bounded_and_rewritten_queries_do_not_match() {
        let mut palette = CommandPalette::new();
        palette.set_query("session\n\u{1b}");
        assert_eq!(palette.search_query, "session");
        assert!(!palette.search_results.is_empty());
        palette.set_query("session\u{202e}");
        assert_eq!(palette.search_query, "session\u{fffd}");
        assert!(palette.search_results.is_empty());
        palette.set_query(format!("{}z", "x".repeat(MAX_PALETTE_QUERY_BYTES)));
        assert_eq!(palette.search_query.len(), MAX_PALETTE_QUERY_BYTES);
        assert!(!palette.search_query.contains('z'));
        palette.set_query("? ok\u{202e}request");
        assert!(palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);
    }

    #[test]
    fn reloading_ui_history_requires_an_explicit_palette_choice() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        palette.restore_recent_commands(vec![Command::UiHistoryReload, Command::EditCopy]);
        palette.execute_command(Command::UiHistoryReload);
        palette.open();
        assert_eq!(palette.get_selected_command(), Some(Command::EditCopy));
        assert_eq!(palette.recent_commands_snapshot(), [Command::EditCopy]);
        palette.set_query("Reload UI History");
        assert_eq!(
            palette.get_selected_command(),
            Some(Command::UiHistoryReload)
        );
    }

    #[test]
    fn cli_tabs_never_become_the_default_on_reopen_or_history_restore() {
        use crate::keybindings::Command;
        let launches = [
            Command::AgentLaunchCodex,
            Command::AgentLaunchAgy,
            Command::AgentResumeCodex,
            Command::AgentResumeAgy,
        ];
        let mut palette = CommandPalette::new();
        let mut saved = launches.to_vec();
        saved.push(Command::EditCopy);
        palette.restore_recent_commands(saved);
        for action in launches {
            palette.execute_command(action.clone());
            palette.open();
            assert_eq!(palette.get_selected_command(), Some(Command::EditCopy));
            assert_eq!(palette.recent_commands_snapshot(), [Command::EditCopy]);
            assert_eq!(
                palette
                    .get_results()
                    .iter()
                    .filter(|(item, _)| item.command == action)
                    .count(),
                1
            );
            palette.close();
        }
    }

    #[test]
    fn test_recent_commands() {
        let mut palette = CommandPalette::new();
        palette.execute_command(crate::keybindings::Command::SessionNew);
        palette.execute_command(crate::keybindings::Command::EditCopy);

        assert_eq!(palette.recent_commands.len(), 2);
        assert_eq!(
            palette.recent_commands[0],
            crate::keybindings::Command::EditCopy
        );
    }

    #[test]
    fn empty_query_keeps_recent_commands_outside_the_promoted_five() {
        for recent_count in [6, 10] {
            let mut palette = CommandPalette::new();
            let recent: Vec<_> = palette
                .all_commands()
                .iter()
                .filter(|entry| CommandPalette::eligible_for_recents(&entry.command))
                .take(recent_count)
                .map(|entry| entry.command.clone())
                .collect();
            for command in &recent {
                palette.execute_command(command.clone());
            }
            palette.open();

            assert_eq!(palette.get_results().len(), palette.all_commands().len());
            for command in palette.all_commands() {
                assert_eq!(
                    palette
                        .get_results()
                        .iter()
                        .filter(|(entry, _)| entry.command == command.command)
                        .count(),
                    1,
                    "every command remains discoverable exactly once: {}",
                    command.command
                );
            }
            let promoted: Vec<_> = palette
                .get_results()
                .iter()
                .take(5)
                .map(|(entry, _)| entry.command.clone())
                .collect();
            assert_eq!(
                promoted,
                recent.into_iter().rev().take(5).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn ranked_rows_borrow_the_catalog_and_reuse_the_ranking_buffer() {
        let mut palette = CommandPalette::new();
        palette.open();
        let storage = palette.search_results.as_ptr();
        let mut category_order: Vec<_> = palette.all_commands().iter().collect();
        category_order.sort_by_key(|cmd| cmd.category);
        assert_eq!(palette.ranked_commands().len(), category_order.len());
        for ((row, score), expected) in palette.ranked_commands().zip(category_order) {
            assert!(std::ptr::eq(row, expected));
            assert_eq!(score, 50);
        }
        for query in ["id:block:", "session", "命令历史", "id:missing", ""] {
            palette.set_query(query);
            assert_eq!(palette.search_results.as_ptr(), storage);
            if !query.is_empty() {
                // In both ID and fuzzy search, ties retain catalog order.
                assert!(palette
                    .search_results
                    .iter()
                    .is_sorted_by_key(|&(index, score)| { (std::cmp::Reverse(score), index) }));
            }
            palette.select_last();
            let expected = palette
                .ranked_commands()
                .last()
                .map(|(cmd, _)| cmd.command.clone());
            assert_eq!(palette.get_selected_command(), expected);
            assert!(palette.owned_results.get().is_none());
        }
    }

    #[test]
    fn compatibility_slice_is_lazy_and_tracks_mode_and_query_changes() {
        let mut palette = CommandPalette::new();
        palette.open();
        for query in [
            "",
            "id:session:",
            "line:column",
            "? explain",
            "id:",
            "session:new",
        ] {
            palette.set_query(query);
            assert!(palette.owned_results.get().is_none());
            let owned = palette.get_results();
            assert!(std::ptr::eq(owned, palette.get_results()));
            assert_eq!(owned.len(), palette.ranked_commands().len());
            for ((row, score), (copy, copied_score)) in palette.ranked_commands().zip(owned) {
                assert_eq!(row.command, copy.command);
                assert_eq!(score, *copied_score);
            }
        }
        assert_eq!(palette.get_results().len(), 1);
        palette.set_quick_select(1, crate::quick_select::QuickSelect::new());
        assert!(palette.get_results().is_empty());
        palette.open();
        assert_eq!(palette.get_results().len(), palette.all_commands().len());
    }

    #[test]
    fn test_selection_navigation() {
        let mut palette = CommandPalette::new();
        palette.open();

        let initial_idx = palette.selected_index;
        palette.select_next();
        assert!(palette.selected_index >= initial_idx || palette.search_results.len() <= 1);
    }

    #[test]
    fn ask_ai_prefix_switches_mode_and_extracts_the_request() {
        let mut palette = CommandPalette::new();
        palette.open();
        assert!(!palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);

        // A bare `?` is already the mode but not yet a request.
        palette.search_query = "?".to_string();
        palette.update_search_results();
        assert!(palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);
        assert!(palette.get_results().is_empty());

        palette.search_query = "?  undo the last git commit  ".to_string();
        palette.update_search_results();
        assert_eq!(
            palette.ask_ai_request().as_deref(),
            Some("undo the last git commit")
        );
        // The fixed command list is replaced by the AI affordance row.
        assert!(palette.get_results().is_empty());

        // Ordinary queries and mid-string question marks never enter AI mode.
        palette.search_query = "what does ? do".to_string();
        palette.update_search_results();
        assert!(!palette.ask_ai_mode());
        assert_eq!(palette.ask_ai_request(), None);

        // A leading space before the `?` is still Ask-AI (anvil/forge trim the
        // raw query first). Without the trim the user silently gets the
        // ordinary command list and Enter runs whatever row is highlighted.
        palette.search_query = "  ? find large files".to_string();
        palette.update_search_results();
        assert!(palette.ask_ai_mode());
        assert_eq!(
            palette.ask_ai_request().as_deref(),
            Some("find large files")
        );
        assert!(palette.get_results().is_empty());
    }

    #[test]
    fn ask_ai_fails_closed_on_an_oversized_request() {
        // Past the budget core elides the middle of the request and drafts a
        // command from an instruction with a hole in it. Refuse instead.
        let mut palette = CommandPalette::new();
        palette.open();
        let huge = "x".repeat(MAX_AI_QUERY_BYTES + 1);
        palette.search_query = format!("? {huge}");
        palette.update_search_results();
        assert!(palette.ask_ai_mode());
        assert!(palette.ask_ai_request_too_large());
        assert_eq!(palette.ask_ai_request(), None, "no row may be accepted");

        palette.search_query = format!("? {}", "x".repeat(MAX_AI_QUERY_BYTES));
        palette.update_search_results();
        assert!(!palette.ask_ai_request_too_large());
        assert!(
            palette.ask_ai_request().is_some(),
            "the limit itself passes"
        );
    }

    #[test]
    fn ask_ai_setter_preserves_valid_requests_and_rejects_oversized_originals() {
        let mut palette = CommandPalette::new();
        for request in [
            format!("{} KEEP_THIS_TAIL", "x".repeat(MAX_PALETTE_QUERY_BYTES)),
            "x".repeat(MAX_AI_QUERY_BYTES),
            format!("{}x", "界".repeat(MAX_AI_QUERY_BYTES / 3)),
        ] {
            palette.set_query(format!("  ? {request}  "));
            assert_eq!(palette.ask_ai_request().as_deref(), Some(request.as_str()));
            assert!(!palette.ask_ai_request_too_large());
        }
        for request in [
            "x".repeat(MAX_AI_QUERY_BYTES + 1),
            "界".repeat(MAX_AI_QUERY_BYTES / 3 + 1),
        ] {
            palette.set_query(format!("? {request} KEEP_THIS_TAIL"));
            assert!(palette.ask_ai_mode());
            assert!(palette.ask_ai_request_too_large());
            assert_eq!(palette.ask_ai_request(), None);
            assert!(palette.get_results().is_empty());
            assert!(palette.search_query.len() <= MAX_PALETTE_QUERY_BYTES);
        }
        palette.set_query("? valid again");
        assert_eq!(palette.ask_ai_request().as_deref(), Some("valid again"));
        assert!(!palette.ask_ai_request_too_large());
        palette.set_query(format!("? {}", "x".repeat(MAX_AI_QUERY_BYTES + 1)));
        palette.open();
        assert!(!palette.ask_ai_request_too_large());
        palette.set_query("x".repeat(MAX_PALETTE_QUERY_BYTES + 1));
        assert_eq!(palette.search_query.len(), MAX_PALETTE_QUERY_BYTES);
        assert!(!palette.ask_ai_mode());
    }

    #[test]
    fn every_command_variant_is_discoverable() {
        use crate::keybindings::Command;

        let palette = CommandPalette::new();
        let represented = |command: &Command| {
            palette
                .all_commands()
                .iter()
                .any(|entry| &entry.command == command)
        };
        let fixed_commands = [
            Command::SessionNew,
            Command::SessionClose,
            Command::SessionNext,
            Command::SessionPrev,
            Command::SessionLast,
            Command::SessionRecent,
            Command::SessionPrevActive,
            Command::EditCopy,
            Command::QuickSelect,
            Command::EditPaste,
            Command::SearchOpen,
            Command::SearchClose,
            Command::SearchNext,
            Command::SearchPrev,
            Command::SearchHistoryPrev,
            Command::SearchHistoryNext,
            Command::UiHistoryReload,
            Command::SearchReplaceToggle,
            Command::HistoryPickerToggle,
            Command::WorkflowPickerToggle,
            Command::OrganismHello,
            Command::OrganismCompany,
            Command::OrganismStory,
            Command::OrganismRest,
            Command::OrganismCareToggle,
            Command::OrganismCareSnooze,
            Command::TerminalSendSigint,
            Command::TerminalSendEof,
            Command::TerminalClear,
            Command::TerminalScrollUp,
            Command::TerminalScrollDown,
            Command::TerminalJumpPrevMark,
            Command::TerminalJumpNextMark,
            Command::BlockJumpFirstFailed,
            Command::BlockCopyCommand,
            Command::BlockCopyOutput,
            Command::BlockRecallCommand,
            Command::BlockSelectPrev,
            Command::BlockSelectNext,
            Command::BlockSelectAll,
            Command::BlockReinputSelectedCommands,
            Command::BlockCopyBlock,
            Command::BlockCopyMarkdown,
            Command::BlockJumpPrevFailed,
            Command::BlockJumpNextFailed,
            Command::BlockSearchToggle,
            Command::BlockToggleBookmark,
            Command::BlockToggleCollapse,
            Command::BlockCompareSelected,
            Command::BlockExportSelectedMarkdown,
            Command::BlockExportSelectedJson,
            Command::BlockJumpPrevBookmark,
            Command::BlockJumpNextBookmark,
            Command::FontIncrease,
            Command::FontDecrease,
            Command::FontReset,
            Command::OpacityIncrease,
            Command::OpacityDecrease,
            Command::TerminalSplitVertical,
            Command::TerminalSplitHorizontal,
            Command::TerminalClosePane,
            Command::PaneFocusNext,
            Command::PaneFocusPrev,
            Command::PaneFocusLeft,
            Command::PaneFocusRight,
            Command::PaneFocusUp,
            Command::PaneFocusDown,
            Command::PaneResizeLeft,
            Command::PaneResizeRight,
            Command::PaneResizeUp,
            Command::PaneResizeDown,
            Command::PaneZoomToggle,
            Command::PaneEqualize,
            Command::WindowClose,
            Command::CommandPaletteToggle,
            Command::HelpToggle,
            Command::ConfigOpen,
            Command::ConfigClose,
            Command::ConfigToggle,
            Command::DebugToggle,
            Command::SidebarToggle,
            Command::CopyDirectory,
            Command::WallpaperToggle,
            Command::WallpaperNext,
            Command::WallpaperPrevious,
            Command::AgentWorkspaceToggle,
            Command::ShowCodexCli,
            #[cfg(unix)]
            Command::ShowCodexIde,
            Command::AgentLaunchCodex,
            Command::AgentLaunchAgy,
            Command::AgentResumeCodex,
            Command::AgentResumeAgy,
            Command::AgentToggle,
            Command::AgentSessions,
            Command::TaskToggle,
            Command::AiChatToggle,
            Command::JshInstall,
            Command::RemoteDesktop,
        ];

        for command in fixed_commands {
            assert!(represented(&command), "missing palette entry for {command}");
        }
        for index in 0..8 {
            assert!(represented(&Command::SessionJump(index)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_ide_is_distinct_from_cli_search() {
        let mut palette = CommandPalette::new();
        for query in ["codex ide", "Show Codex IDE"] {
            palette.set_query(query);
            assert_eq!(
                palette.get_selected_command(),
                Some(crate::keybindings::Command::ShowCodexIde)
            );
        }
    }

    #[test]
    fn localized_agent_verbs_require_a_complete_destination() {
        for text in [
            "新建",
            "新建Codex继续",
            "Codex IDE恢复",
            "Codex --continue",
            "agy --continue打开",
            "Codex\n新建",
            "Codex CLI 新建 项目",
            "打开 Codex IDE extra",
            "继续 agy --continue",
            "恢复codex 项目",
            "恢复\ncodex",
            "? 新建 agy",
        ] {
            assert_eq!(preferred_agent_action(text), None, "{text:?}");
        }
    }

    #[test]
    fn chinese_terminal_phrases_select_existing_actions_by_layout() {
        assert_eq!(terminal_query("上下　分屏"), "上下 分屏");
        for text in [
            "打开　Codex",
            "?查询　文本",
            "上下　分屏\u{200b}",
            "新建　标签页 2",
        ] {
            assert_eq!(
                terminal_query(text),
                bound_input_line(text, MAX_PALETTE_QUERY_BYTES)
            );
        }
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        for (text, action) in [
            ("快速提取", Command::QuickSelect),
            ("查找文本", Command::SearchOpen),
            ("查找　替换", Command::SearchReplaceToggle),
            ("查找和替换", Command::SearchReplaceToggle),
            ("替换选区", Command::SearchReplaceToggle),
            ("打开工作流", Command::WorkflowPickerToggle),
            ("工作流", Command::WorkflowPickerToggle),
            ("跨块 搜索", Command::BlockSearchToggle),
            ("命令历史", Command::HistoryPickerToggle),
            ("重载界面历史", Command::UiHistoryReload),
            ("新建标签页", Command::SessionNew),
            ("上一个标签页", Command::SessionPrev),
            ("下一个标签", Command::SessionNext),
            ("最近标签", Command::SessionRecent),
            ("Switch Tab", Command::SessionSwitcher),
            ("切换标签", Command::SessionSwitcher),
            ("左右分屏", Command::TerminalSplitVertical),
            ("上下　分屏", Command::TerminalSplitHorizontal),
            ("缩放窗格", Command::PaneZoomToggle),
            ("放大字体", Command::FontIncrease),
            ("减小字号", Command::FontDecrease),
            ("重置字号", Command::FontReset),
            ("打开设置", Command::ConfigOpen),
            ("> 快速选择", Command::QuickSelect),
        ] {
            palette.set_query(text);
            assert_eq!(palette.get_selected_command(), Some(action), "{text}");
        }
        for text in [
            "分屏",
            "左右分屏 1",
            "打开设置项",
            "查找\n文本",
            "跨块\u{200B}搜索",
            "关闭标签页",
            "?快速提取",
            "@快速提取",
            ":快速提取",
        ] {
            assert_eq!(chinese_terminal_action(text), None, "{text:?}");
        }
    }

    #[test]
    fn fresh_cli_tabs_require_an_explicit_launch_action() {
        use crate::keybindings::Command;
        let mut palette = CommandPalette::new();
        for (query, expected) in [
            ("新建Codex CLI", Command::AgentLaunchCodex),
            ("恢复 Codex", Command::AgentResumeCodex),
            ("打开 AGY", Command::AgentLaunchAgy),
            ("继续Antigravity CLI", Command::AgentResumeAgy),
            #[cfg(unix)]
            ("打开Codex IDE", Command::ShowCodexIde),
            ("Codex CLI新建", Command::AgentLaunchCodex),
            ("AGY 打开", Command::AgentLaunchAgy),
            ("Codex继续", Command::AgentResumeCodex),
            ("Antigravity CLI 恢复", Command::AgentResumeAgy),
            #[cfg(unix)]
            ("Codex IDE打开", Command::ShowCodexIde),
            ("continue codex", Command::AgentResumeCodex),
            ("codex cli continue", Command::AgentResumeCodex),
            ("new codex", Command::AgentLaunchCodex),
            ("codex new", Command::AgentLaunchCodex),
            ("new agy", Command::AgentLaunchAgy),
            ("antigravity", Command::AgentLaunchAgy),
            ("Open Antigravity CLI", Command::AgentLaunchAgy),
            ("agy resume", Command::AgentResumeAgy),
            ("resume antigravity", Command::AgentResumeAgy),
            ("agy --continue", Command::AgentResumeAgy),
            ("codex resume", Command::AgentResumeCodex),
            ("codex --last", Command::AgentResumeCodex),
            ("codex cli resume", Command::AgentResumeCodex),
            ("new tab", Command::SessionNew),
            ("open codex", Command::AgentLaunchCodex),
            ("resume codex", Command::AgentResumeCodex),
            ("resume agy", Command::AgentResumeAgy),
            ("open codex cli in new tab", Command::AgentLaunchCodex),
            ("agy", Command::AgentLaunchAgy),
            ("open agy", Command::AgentLaunchAgy),
            ("open agy cli", Command::AgentLaunchAgy),
            ("Open agy CLI in new tab", Command::AgentLaunchAgy),
        ] {
            palette.set_query(query);
            assert_eq!(palette.get_selected_command(), Some(expected), "{query}");
        }
    }

    #[test]
    fn codex_cli_palette_opens_the_sidebar_before_generic_agent_sessions() {
        let mut palette = CommandPalette::new();
        for query in [
            "codex",
            "codex cli",
            "codex sidebar",
            "Show Codex CLI conversations",
        ] {
            palette.set_query(query);
            assert_eq!(
                palette.get_selected_command(),
                Some(crate::keybindings::Command::ShowCodexCli),
                "{query}"
            );
        }
    }

    #[test]
    fn agent_tasks_toggle_is_discoverable_by_name_and_shortcut_vocabulary() {
        use crate::keybindings::Command;
        for query in ["agent tasks", "tasks panel", "toggle tasks"] {
            let mut palette = CommandPalette::new();
            palette.set_query(query);
            assert!(
                palette
                    .get_results()
                    .iter()
                    .any(|(entry, _)| entry.command == Command::TaskToggle),
                "{query}"
            );
        }
        let palette = CommandPalette::new();
        let entry = palette
            .all_commands()
            .iter()
            .find(|entry| entry.command == Command::TaskToggle)
            .unwrap();
        assert_eq!(entry.name, "Toggle Agent Tasks Panel");
        assert!(entry.description.contains("Settings"));
        assert_eq!(
            crate::keybindings::KeyBindings::default_bindings()
                .pretty_bindings_for(&entry.command.to_string()),
            vec!["Ctrl+Shift+Alt+T".to_string()]
        );
    }
}

#[cfg(test)]
mod new_tab_mode_tests {
    use super::*;
    #[test]
    fn new_tab_mode_palette_contract() {
        use crate::config::TerminalMode;
        use crate::keybindings::{Command, KeyBindings};
        let palette = CommandPalette::new();
        let choices: Vec<_> = palette
            .all_commands()
            .iter()
            .filter_map(|item| {
                item.command
                    .new_tab_mode()
                    .map(|mode| (item.name.as_str(), mode, item.command.clone()))
            })
            .collect();
        assert_eq!(
            choices
                .iter()
                .map(|(label, mode, _)| (*label, *mode))
                .collect::<Vec<_>>(),
            vec![
                ("New Shell tab", TerminalMode::Shell),
                ("New Block tab", TerminalMode::Block),
                ("New Unified tab", TerminalMode::Unified),
                ("New Chat tab", TerminalMode::Chat),
            ]
        );
        let mut filtered = CommandPalette::new();
        filtered.open();
        for (label, _, command) in &choices {
            filtered.set_query(*label);
            assert_eq!(filtered.get_selected_command(), Some(command.clone()));
        }
        let bindings = KeyBindings::default_bindings();
        assert_eq!(
            bindings.get_command("ctrl+shift+t"),
            Some(Command::SessionNew)
        );
        for default in TerminalMode::PRESENTATIONS {
            for (_, requested, command) in &choices {
                let id = command.to_string();
                assert_eq!(id.parse::<Command>().unwrap(), *command);
                assert!(bindings.pretty_bindings_for(&id).is_empty());
                let mut tabs = crate::tab_manager::TabManager::new(0);
                assert_eq!(tabs.active_presentation(default), default);
                tabs.set_active_presentation(TerminalMode::Unified);
                tabs.insert_tab_after_active(1);
                tabs.set_active_presentation(*requested);
                assert_eq!(tabs.active_presentation(default), *requested);
                tabs.insert_tab_after_active(2);
                assert_eq!(tabs.active_presentation(default), default);
                tabs.set_active(0);
                assert_eq!(tabs.active_presentation(default), TerminalMode::Unified);
            }
        }
    }
}
