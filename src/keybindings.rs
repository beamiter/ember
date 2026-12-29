/// 快捷键可配置化系统
///
/// 组合键字符串的解析/规范化/美化交给家族共享的
/// `jterm_core::keybindings`（四个 jterm 语法的并集，一个 canonical
/// 存储形式）。本文件只保留 ember 的命令词表和绑定表本身。
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

/// A hand-written binding table should remain tiny; this generous ceiling also
/// bounds allocation and TOML parsing work for a planted configuration file.
const MAX_KEYBINDINGS_BYTES: u64 = 256 * 1024;

/// Invalid configuration text may itself contain display controls. Bound and
/// sanitize only the emitted warning; keep merging and returned errors intact.
fn write_binding_warning(writer: &mut impl std::io::Write, warning: &str) {
    let bounded = crate::review_text::bound_toast_text(warning);
    let _ = writeln!(writer, "[Keybindings] WARNING: {bounded}");
}

/// 所有可用的命令
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Command {
    Vim9Open,
    Vim9QuickOpen,
    Vim9Goto,
    Vim9NavigateBack,
    Vim9NavigateForward,
    Vim9Save,
    Vim9SaveAll,
    Vim9Search,
    Vim9CancelSearch,
    Vim9Build,
    Vim9PreviousBuffer,
    Vim9NextBuffer,
    Vim9CloseBuffer,
    Vim9NextProblem,
    Vim9PreviousProblem,
    // === 会话管理 ===
    SessionNew,
    SessionNewShell,
    SessionNewBlock,
    SessionNewUnified,
    SessionNewChat,

    SessionClose,
    SessionNext,
    SessionPrev,
    SessionJump(usize), // 跳转到第 N 个会话 (0-8)
    SessionLast,        // 浏览器语义：Ctrl+9 跳到最后一个会话
    SessionSwitcher,
    SessionRecent,     // 最近访问的另一个标签页，保留该标签内的窗格焦点
    SessionPrevActive, // 在最近两个会话间快速来回(类似 Vim Ctrl+^)

    // === 编辑操作 ===
    EditCopy,
    QuickSelect,
    EditPaste,

    // === 搜索操作 ===
    SearchOpen,
    SearchClose,
    SearchNext,
    SearchPrev,
    SearchHistoryPrev,
    SearchHistoryNext,
    /// Explicitly replace this window's palette and Find history from disk.
    UiHistoryReload,
    SearchReplaceToggle,
    /// 历史命令选择器（Ctrl+Shift+H）：模糊搜索持久化命令并回填提示符。
    HistoryPickerToggle,
    /// 工作流选择器（Ctrl+Shift+M，与 anvil/forge 同键位）：模糊搜索参数化
    /// 命令模板，填写参数后回填提示符（review-only，绝不自动执行）。
    WorkflowPickerToggle,

    // === 终端操作 ===
    TerminalSendSigint, // Ctrl+C
    TerminalSendEof,    // Ctrl+D
    TerminalClear,      // Ctrl+L
    TerminalScrollUp,
    TerminalScrollDown,
    TerminalJumpPrevMark,
    TerminalJumpNextMark,

    // === 命令块（block mode）===
    /// 跳到最早一条 exit != 0 的命令块并选中它。
    BlockJumpFirstFailed,
    #[allow(clippy::enum_variant_names)]
    BlockCopyCommand,
    BlockCopyOutput,
    /// 把选中/最近的命令放回提示符（只填入，绝不执行）。
    #[allow(clippy::enum_variant_names)]
    BlockRecallCommand,
    /// 键盘选块：移到更旧/更新的可选块（与 gutter 点击同一集合）。
    BlockSelectPrev,
    BlockSelectNext,
    /// 选择当前 pane 中的所有已完成块（oldest anchor, newest active）。
    BlockSelectAll,
    /// 按终端顺序把多选范围内的命令回填到提示符，绝不执行。
    BlockReinputSelectedCommands,
    /// 复制整个块的纯文本（命令 + 输出；背景块只复制输出）。
    BlockCopyBlock,
    /// 以 Markdown 文档形式复制块（与 frost 相同的固定格式）。
    BlockCopyMarkdown,
    /// 键盘选块（只在失败块之间跳）：更旧/更新的 FAILED 块。
    BlockJumpPrevFailed,
    BlockJumpNextFailed,
    /// 跨块搜索选择器（命令文本 + 输出行的大小写不敏感子串匹配）。
    BlockSearchToggle,
    BlockToggleBookmark,
    /// Toggle output collapse on the explicitly selected active-pane block.
    BlockToggleCollapse,
    /// Deterministic bulk output actions for the explicit active-pane selection.
    BlockCollapseSelected,
    BlockExpandSelected,
    BlockJumpPrevBookmark,
    BlockJumpNextBookmark,
    /// 清除当前 pane 中所有已完成块（frost 的 `block:clear`；可撤销）。
    BlockClear,
    /// 撤销最近一次 `block:clear`（anvil/forge 的单级 undo stash 语义）。
    BlockUndoClear,
    /// 把整个会话的已完成块导出为私有 Markdown/JSON 文件（frost 的会话导出）。
    BlockExportSessionMarkdown,
    BlockExportSessionJson,
    /// Compare two explicitly selected completed command outputs in Review.
    BlockCompareSelected,
    /// Export only the explicit reviewed selection, in terminal order.
    BlockExportSelectedMarkdown,
    BlockExportSelectedJson,

    FontIncrease,
    FontDecrease,
    FontReset,
    OpacityIncrease,
    OpacityDecrease,

    // === 分屏操作 ===
    TerminalSplitVertical,   // Ctrl+Shift+E
    TerminalSplitHorizontal, // Ctrl+Shift+D
    TerminalClosePane,       // Ctrl+Shift+W
    PaneFocusNext,
    PaneFocusPrev,
    PaneFocusLeft,
    PaneFocusRight,
    PaneFocusUp,
    PaneFocusDown,
    PaneResizeLeft,
    PaneResizeRight,
    PaneResizeUp,
    PaneResizeDown,
    PaneZoomToggle,
    PaneEqualize,
    /// 焦点窗格与渲染顺序中的下一个窗格互换内容（frost 的 `pane:swap`；
    /// 几何与比例不变，焦点跟随移动的会话）。
    PaneSwap,

    // === 窗口操作 ===
    WindowClose,
    #[allow(clippy::enum_variant_names)]
    CommandPaletteToggle,
    HelpToggle,
    /// Explicit local companion greeting; no default shortcut.
    OrganismHello,
    OrganismCompany,
    OrganismStory,
    OrganismRest,
    OrganismCareToggle,
    OrganismCareSnooze,
    EvaAsk,
    EvaExplainSelection,
    EvaNeedsYou,
    EvaPauseCloud,

    // === 配置 ===
    ConfigOpen,
    ConfigClose,
    ConfigToggle,
    DebugToggle,

    // === 侧边栏 ===
    SidebarToggle,
    CopyDirectory,
    WallpaperToggle,
    WallpaperShow,
    WallpaperHide,
    WallpaperSet(crate::config::WelcomeTheme),
    WallpaperMotion,
    WallpaperNext,
    WallpaperPrevious,

    /// Switch the sidebar between Agent Workspace and terminal tabs.
    AgentWorkspaceToggle,
    /// Reveal Codex CLI history in Agent Workspace without resuming a session.
    ShowCodexCli,
    /// Reveal the native Codex IDE without changing or closing the project.
    ShowCodexIde,
    /// Start one fresh local CLI. No default chord.
    AgentLaunchCodex,
    AgentResumeCodex,
    AgentLaunchAgy,
    AgentResumeAgy,
    /// Agent 面板（按命令逐条批准后才执行）。默认 `ctrl+alt+g`——与
    /// anvil/forge/frost 的 `OpenAgent` 同键位。此前 ember 把它放在
    /// Ctrl+Shift+Alt+A 上，而那个键位在其余三个终端都是 AI 聊天面板：
    /// 同一个手势在 ember 打开会执行命令的 Agent，在别处打开只读聊天库，
    /// 这是家族契约里最不该错的方向，所以 ember 让回家族键位。
    AgentToggle,
    AgentSessions,
    /// Agent Tasks 仪表盘（侧边栏 Tasks 视图）的开关。默认
    /// `ctrl+shift+alt+t`——与 anvil/forge 的 `ToggleTasksPanel`
    /// （Ctrl+Alt+Shift+T）同键位。仪表盘未启用时只给出如何启用的提示。
    TaskToggle,
    /// 持久化 AI 聊天库面板（anvil `ToggleAiPanel` 的 ember 对应物；会话级，
    /// 不绑定特定 pane，回复只读展示，绝不触碰 PTY）。默认
    /// `ctrl+shift+alt+a`——anvil/forge/frost 的 AI 面板键位，命令 id 用
    /// 家族 canonical 的单数形 `ai_chat:toggle`（与 `agent:toggle`、
    /// `sidebar:toggle`、`debug:toggle` 同构）。
    AiChatToggle,

    // === 配套 shell ===
    /// 在独立会话里安装或更新 jsh。
    JshInstall,

    // === 远程 ===
    /// 打开远程主机选择器（`[[remote_hosts]]` 配置的 ssh/容器目标）。
    RemotePicker,
    RemoteDesktop,
}

impl std::fmt::Display for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Vim9Open => write!(f, "ide:open"),
            Command::Vim9QuickOpen => write!(f, "ide:quick_open"),
            Command::Vim9Goto => write!(f, "ide:goto"),
            Command::Vim9NavigateBack => write!(f, "ide:back"),
            Command::Vim9NavigateForward => write!(f, "ide:forward"),
            Command::Vim9Save => write!(f, "ide:save"),
            Command::Vim9SaveAll => write!(f, "ide:save_all"),
            Command::Vim9Search => write!(f, "ide:search"),
            Command::Vim9CancelSearch => write!(f, "ide:cancel_search"),
            Command::Vim9Build => write!(f, "ide:build"),
            Command::Vim9PreviousBuffer => write!(f, "ide:previous_buffer"),
            Command::Vim9NextBuffer => write!(f, "ide:next_buffer"),
            Command::Vim9CloseBuffer => write!(f, "ide:close_buffer"),
            Command::Vim9NextProblem => write!(f, "ide:next_problem"),
            Command::Vim9PreviousProblem => write!(f, "ide:previous_problem"),
            Command::SessionNew => write!(f, "session:new"),
            Command::SessionNewShell => write!(f, "session:new_shell"),
            Command::SessionNewBlock => write!(f, "session:new_block"),
            Command::SessionNewUnified => write!(f, "session:new_unified"),
            Command::SessionNewChat => write!(f, "session:new_chat"),
            Command::SessionClose => write!(f, "session:close"),
            Command::SessionNext => write!(f, "session:next"),
            Command::SessionPrev => write!(f, "session:prev"),
            Command::SessionJump(n) => write!(f, "session:jump:{}", n),
            Command::SessionLast => write!(f, "session:last"),
            Command::SessionRecent => write!(f, "session:recent"),
            Command::SessionSwitcher => write!(f, "session:switcher"),
            Command::SessionPrevActive => write!(f, "session:prev_active"),
            Command::EditCopy => write!(f, "edit:copy"),
            Command::QuickSelect => write!(f, "edit:quick_select"),
            Command::EditPaste => write!(f, "edit:paste"),
            Command::SearchOpen => write!(f, "search:open"),
            Command::SearchClose => write!(f, "search:close"),
            Command::SearchNext => write!(f, "search:next"),
            Command::SearchPrev => write!(f, "search:prev"),
            Command::SearchHistoryPrev => write!(f, "search:history:prev"),
            Command::SearchHistoryNext => write!(f, "search:history:next"),
            Command::SearchReplaceToggle => write!(f, "search:replace:toggle"),
            Command::UiHistoryReload => write!(f, "history:reload_ui"),
            Command::HistoryPickerToggle => write!(f, "history:picker"),
            Command::WorkflowPickerToggle => write!(f, "workflow:picker"),
            Command::TerminalSendSigint => write!(f, "terminal:send_sigint"),
            Command::TerminalSendEof => write!(f, "terminal:send_eof"),
            Command::TerminalClear => write!(f, "terminal:clear"),
            Command::TerminalScrollUp => write!(f, "terminal:scroll_up"),
            Command::TerminalScrollDown => write!(f, "terminal:scroll_down"),
            Command::TerminalJumpPrevMark => write!(f, "terminal:jump_prev_command"),
            Command::TerminalJumpNextMark => write!(f, "terminal:jump_next_command"),
            Command::BlockJumpFirstFailed => write!(f, "block:jump_first_failed"),
            Command::BlockCopyCommand => write!(f, "block:copy_command"),
            Command::BlockCopyOutput => write!(f, "block:copy_output"),
            Command::BlockRecallCommand => write!(f, "block:recall_command"),
            Command::BlockSelectPrev => write!(f, "block:select_prev"),
            Command::BlockSelectNext => write!(f, "block:select_next"),
            Command::BlockSelectAll => write!(f, "block:select_all"),
            Command::BlockReinputSelectedCommands => {
                write!(f, "block:reinput_selected_commands")
            }
            Command::BlockCopyBlock => write!(f, "block:copy_block"),
            Command::BlockCopyMarkdown => write!(f, "block:copy_markdown"),
            Command::BlockJumpPrevFailed => write!(f, "block:jump_prev_failed"),
            Command::BlockJumpNextFailed => write!(f, "block:jump_next_failed"),
            Command::BlockSearchToggle => write!(f, "block:search"),
            Command::BlockToggleBookmark => write!(f, "block:toggle_bookmark"),
            Command::BlockToggleCollapse => write!(f, "block:toggle_collapse"),
            Command::BlockCollapseSelected => write!(f, "block:collapse_selected"),
            Command::BlockExpandSelected => write!(f, "block:expand_selected"),
            Command::BlockJumpPrevBookmark => write!(f, "block:jump_prev_bookmark"),
            Command::BlockJumpNextBookmark => write!(f, "block:jump_next_bookmark"),
            Command::BlockClear => write!(f, "block:clear"),
            Command::BlockUndoClear => write!(f, "block:undo_clear"),
            Command::BlockExportSessionMarkdown => {
                write!(f, "block:export_session_markdown")
            }
            Command::BlockExportSessionJson => write!(f, "block:export_session_json"),
            Command::BlockCompareSelected => write!(f, "block:compare_selected"),
            Command::BlockExportSelectedMarkdown => write!(f, "block:export_selected_markdown"),
            Command::BlockExportSelectedJson => write!(f, "block:export_selected_json"),
            Command::FontIncrease => write!(f, "font:increase"),
            Command::FontDecrease => write!(f, "font:decrease"),
            Command::FontReset => write!(f, "font:reset"),
            Command::OpacityIncrease => write!(f, "opacity:increase"),
            Command::OpacityDecrease => write!(f, "opacity:decrease"),
            Command::TerminalSplitVertical => write!(f, "terminal:split_vertical"),
            Command::TerminalSplitHorizontal => write!(f, "terminal:split_horizontal"),
            Command::TerminalClosePane => write!(f, "terminal:close_pane"),
            Command::PaneFocusNext => write!(f, "pane:focus_next"),
            Command::PaneFocusPrev => write!(f, "pane:focus_prev"),
            Command::PaneFocusLeft => write!(f, "pane:focus_left"),
            Command::PaneFocusRight => write!(f, "pane:focus_right"),
            Command::PaneFocusUp => write!(f, "pane:focus_up"),
            Command::PaneFocusDown => write!(f, "pane:focus_down"),
            Command::PaneResizeLeft => write!(f, "pane:resize_left"),
            Command::PaneResizeRight => write!(f, "pane:resize_right"),
            Command::PaneResizeUp => write!(f, "pane:resize_up"),
            Command::PaneResizeDown => write!(f, "pane:resize_down"),
            Command::PaneZoomToggle => write!(f, "pane:zoom_toggle"),
            Command::PaneEqualize => write!(f, "pane:equalize"),
            Command::PaneSwap => write!(f, "pane:swap"),
            Command::WindowClose => write!(f, "window:close"),
            Command::CommandPaletteToggle => write!(f, "command_palette:toggle"),
            Command::HelpToggle => write!(f, "help:toggle"),
            Command::OrganismHello => write!(f, "organism:hello"),
            Command::OrganismCompany => write!(f, "organism:company"),
            Command::OrganismStory => write!(f, "organism:story"),
            Command::OrganismRest => write!(f, "organism:rest"),
            Command::OrganismCareToggle => write!(f, "organism:care_toggle"),
            Command::OrganismCareSnooze => write!(f, "organism:care_snooze"),
            Command::EvaAsk => write!(f, "eva:ask"),
            Command::EvaExplainSelection => write!(f, "eva:explain_selection"),
            Command::EvaNeedsYou => write!(f, "eva:needs_you"),
            Command::EvaPauseCloud => write!(f, "eva:pause_cloud"),
            Command::ConfigOpen => write!(f, "config:open"),
            Command::ConfigClose => write!(f, "config:close"),
            Command::ConfigToggle => write!(f, "config:toggle"),
            Command::DebugToggle => write!(f, "debug:toggle"),
            Command::SidebarToggle => write!(f, "sidebar:toggle"),
            Command::CopyDirectory => write!(f, "edit:copy_directory"),
            Command::WallpaperToggle => write!(f, "wallpaper:toggle"),
            Command::WallpaperShow => write!(f, "wallpaper:show"),
            Command::WallpaperHide => write!(f, "wallpaper:hide"),
            Command::WallpaperSet(theme) => write!(f, "{}", theme.command_id()),
            Command::WallpaperMotion => write!(f, "wallpaper:motion"),
            Command::WallpaperNext => write!(f, "wallpaper:next"),
            Command::WallpaperPrevious => write!(f, "wallpaper:previous"),

            Command::AgentWorkspaceToggle => write!(f, "agent_workspace:toggle"),
            Command::ShowCodexCli => write!(f, "agent_workspace:codex"),
            Command::ShowCodexIde => write!(f, "codex_ide:show"),
            Command::AgentLaunchCodex => write!(f, "agent:launch:codex"),
            Command::AgentResumeCodex => write!(f, "agent:resume:codex"),
            Command::AgentLaunchAgy => write!(f, "agent:launch:agy"),
            Command::AgentResumeAgy => write!(f, "agent:resume:agy"),
            Command::AgentToggle => write!(f, "agent:toggle"),
            Command::AgentSessions => write!(f, "agent:sessions"),
            Command::TaskToggle => write!(f, "task:toggle"),
            Command::AiChatToggle => write!(f, "ai_chat:toggle"),
            Command::JshInstall => write!(f, "jsh:install"),
            Command::RemotePicker => write!(f, "remote:picker"),
            Command::RemoteDesktop => write!(f, "remote:desktop"),
        }
    }
}

impl std::str::FromStr for Command {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ide:open" => Ok(Command::Vim9Open),
            "ide:quick_open" => Ok(Command::Vim9QuickOpen),
            "ide:goto" => Ok(Command::Vim9Goto),
            "ide:back" => Ok(Command::Vim9NavigateBack),
            "ide:forward" => Ok(Command::Vim9NavigateForward),
            "ide:save" => Ok(Command::Vim9Save),
            "ide:save_all" => Ok(Command::Vim9SaveAll),
            "ide:search" => Ok(Command::Vim9Search),
            "ide:cancel_search" => Ok(Command::Vim9CancelSearch),
            "ide:build" => Ok(Command::Vim9Build),
            "ide:previous_buffer" => Ok(Command::Vim9PreviousBuffer),
            "ide:next_buffer" => Ok(Command::Vim9NextBuffer),
            "ide:close_buffer" => Ok(Command::Vim9CloseBuffer),
            "ide:next_problem" => Ok(Command::Vim9NextProblem),
            "ide:previous_problem" => Ok(Command::Vim9PreviousProblem),
            "session:new" => Ok(Command::SessionNew),
            "session:new_shell" => Ok(Command::SessionNewShell),
            "session:new_block" => Ok(Command::SessionNewBlock),
            "session:new_unified" => Ok(Command::SessionNewUnified),
            "session:new_chat" => Ok(Command::SessionNewChat),
            "session:close" => Ok(Command::SessionClose),
            "session:next" => Ok(Command::SessionNext),
            "session:prev" => Ok(Command::SessionPrev),
            "session:last" => Ok(Command::SessionLast),
            "session:recent" => Ok(Command::SessionRecent),
            "session:switcher" => Ok(Command::SessionSwitcher),
            "session:prev_active" => Ok(Command::SessionPrevActive),
            "edit:copy" => Ok(Command::EditCopy),
            "edit:quick_select" => Ok(Command::QuickSelect),
            "edit:paste" => Ok(Command::EditPaste),
            "search:open" => Ok(Command::SearchOpen),
            "search:close" => Ok(Command::SearchClose),
            "search:next" => Ok(Command::SearchNext),
            "search:prev" => Ok(Command::SearchPrev),
            "search:history:prev" => Ok(Command::SearchHistoryPrev),
            "search:history:next" => Ok(Command::SearchHistoryNext),
            "search:replace:toggle" => Ok(Command::SearchReplaceToggle),
            "history:reload_ui" => Ok(Command::UiHistoryReload),
            "history:picker" => Ok(Command::HistoryPickerToggle),
            "workflow:picker" => Ok(Command::WorkflowPickerToggle),
            "terminal:send_sigint" => Ok(Command::TerminalSendSigint),
            "terminal:send_eof" => Ok(Command::TerminalSendEof),
            "terminal:clear" => Ok(Command::TerminalClear),
            "terminal:scroll_up" => Ok(Command::TerminalScrollUp),
            "terminal:scroll_down" => Ok(Command::TerminalScrollDown),
            "terminal:jump_prev_command" => Ok(Command::TerminalJumpPrevMark),
            "terminal:jump_next_command" => Ok(Command::TerminalJumpNextMark),
            "block:jump_first_failed" => Ok(Command::BlockJumpFirstFailed),
            "block:copy_command" => Ok(Command::BlockCopyCommand),
            "block:copy_output" => Ok(Command::BlockCopyOutput),
            "block:recall_command" => Ok(Command::BlockRecallCommand),
            "block:select_prev" => Ok(Command::BlockSelectPrev),
            "block:select_next" => Ok(Command::BlockSelectNext),
            "block:select_all" => Ok(Command::BlockSelectAll),
            "block:reinput_selected_commands" => Ok(Command::BlockReinputSelectedCommands),
            "block:copy_block" => Ok(Command::BlockCopyBlock),
            "block:copy_markdown" => Ok(Command::BlockCopyMarkdown),
            "block:jump_prev_failed" => Ok(Command::BlockJumpPrevFailed),
            "block:jump_next_failed" => Ok(Command::BlockJumpNextFailed),
            "block:search" => Ok(Command::BlockSearchToggle),
            "block:toggle_bookmark" => Ok(Command::BlockToggleBookmark),
            "block:toggle_collapse" => Ok(Command::BlockToggleCollapse),
            "block:collapse_selected" => Ok(Command::BlockCollapseSelected),
            "block:expand_selected" => Ok(Command::BlockExpandSelected),
            "block:jump_prev_bookmark" => Ok(Command::BlockJumpPrevBookmark),
            "block:jump_next_bookmark" => Ok(Command::BlockJumpNextBookmark),
            "block:clear" => Ok(Command::BlockClear),
            "block:undo_clear" => Ok(Command::BlockUndoClear),
            "block:export_session_markdown" => Ok(Command::BlockExportSessionMarkdown),
            "block:export_session_json" => Ok(Command::BlockExportSessionJson),
            "block:compare_selected" => Ok(Command::BlockCompareSelected),
            "block:export_selected_markdown" => Ok(Command::BlockExportSelectedMarkdown),
            "block:export_selected_json" => Ok(Command::BlockExportSelectedJson),
            "font:increase" => Ok(Command::FontIncrease),
            "font:decrease" => Ok(Command::FontDecrease),
            "font:reset" => Ok(Command::FontReset),
            "opacity:increase" => Ok(Command::OpacityIncrease),
            "opacity:decrease" => Ok(Command::OpacityDecrease),
            "terminal:split_vertical" => Ok(Command::TerminalSplitVertical),
            "terminal:split_horizontal" => Ok(Command::TerminalSplitHorizontal),
            "terminal:close_pane" => Ok(Command::TerminalClosePane),
            "pane:focus_next" => Ok(Command::PaneFocusNext),
            "pane:focus_prev" => Ok(Command::PaneFocusPrev),
            "pane:focus_left" => Ok(Command::PaneFocusLeft),
            "pane:focus_right" => Ok(Command::PaneFocusRight),
            "pane:focus_up" => Ok(Command::PaneFocusUp),
            "pane:focus_down" => Ok(Command::PaneFocusDown),
            "pane:resize_left" => Ok(Command::PaneResizeLeft),
            "pane:resize_right" => Ok(Command::PaneResizeRight),
            "pane:resize_up" => Ok(Command::PaneResizeUp),
            "pane:resize_down" => Ok(Command::PaneResizeDown),
            "pane:zoom_toggle" => Ok(Command::PaneZoomToggle),
            "pane:equalize" => Ok(Command::PaneEqualize),
            "pane:swap" => Ok(Command::PaneSwap),
            "window:close" => Ok(Command::WindowClose),
            "command_palette:toggle" => Ok(Command::CommandPaletteToggle),
            "help:toggle" => Ok(Command::HelpToggle),
            "organism:hello" => Ok(Command::OrganismHello),
            "organism:company" => Ok(Command::OrganismCompany),
            "organism:story" => Ok(Command::OrganismStory),
            "organism:rest" => Ok(Command::OrganismRest),
            "organism:care_toggle" => Ok(Command::OrganismCareToggle),
            "organism:care_snooze" => Ok(Command::OrganismCareSnooze),
            "eva:ask" => Ok(Command::EvaAsk),
            "eva:explain_selection" => Ok(Command::EvaExplainSelection),
            "eva:needs_you" => Ok(Command::EvaNeedsYou),
            "eva:pause_cloud" => Ok(Command::EvaPauseCloud),
            "config:open" => Ok(Command::ConfigOpen),
            "config:close" => Ok(Command::ConfigClose),
            "config:toggle" => Ok(Command::ConfigToggle),
            "debug:toggle" => Ok(Command::DebugToggle),
            "sidebar:toggle" => Ok(Command::SidebarToggle),
            "edit:copy_directory" => Ok(Command::CopyDirectory),
            "wallpaper:toggle" => Ok(Command::WallpaperToggle),
            "wallpaper:show" => Ok(Command::WallpaperShow),
            "wallpaper:hide" => Ok(Command::WallpaperHide),
            "wallpaper:motion" => Ok(Command::WallpaperMotion),
            "wallpaper:next" => Ok(Command::WallpaperNext),
            "wallpaper:previous" => Ok(Command::WallpaperPrevious),

            "agent_workspace:toggle" => Ok(Command::AgentWorkspaceToggle),
            "agent_workspace:codex" => Ok(Command::ShowCodexCli),
            "codex_ide:show" => Ok(Command::ShowCodexIde),
            "agent:launch:codex" => Ok(Command::AgentLaunchCodex),
            "agent:resume:codex" => Ok(Command::AgentResumeCodex),
            "agent:launch:agy" => Ok(Command::AgentLaunchAgy),
            "agent:resume:agy" => Ok(Command::AgentResumeAgy),
            "agent:toggle" => Ok(Command::AgentToggle),
            "agent:sessions" => Ok(Command::AgentSessions),
            "task:toggle" => Ok(Command::TaskToggle),
            "ai_chat:toggle" => Ok(Command::AiChatToggle),
            "jsh:install" => Ok(Command::JshInstall),
            "remote:picker" => Ok(Command::RemotePicker),
            "remote:desktop" => Ok(Command::RemoteDesktop),
            s if s.starts_with("session:jump:") => {
                let num_str = &s[13..];
                let num = num_str
                    .parse::<usize>()
                    .map_err(|_| format!("Invalid session number: {}", num_str))?;
                if num < 9 {
                    Ok(Command::SessionJump(num))
                } else {
                    Err(format!("Session number out of range: {}", num))
                }
            }
            s if s.starts_with("wallpaper:") => crate::config::WelcomeTheme::ALL
                .into_iter()
                .find(|theme| theme.command_id() == s)
                .map(Command::WallpaperSet)
                .ok_or_else(|| format!("Unknown wallpaper command: {s}")),
            _ => Err(format!("Unknown command: {}", s)),
        }
    }
}

/// 快捷键绑定集合
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyBindings {
    #[serde(flatten)]
    pub bindings: HashMap<String, String>, // "ctrl+shift+a" => "command:name"
}

impl KeyBindings {
    pub fn new() -> Self {
        Self {
            bindings: HashMap::new(),
        }
    }

    /// 加载默认快捷键
    pub fn default_bindings() -> Self {
        let mut bindings = Self::new();

        // 会话管理
        bindings
            .bindings
            .insert("ctrl+shift+t".to_string(), "session:new".to_string());
        bindings
            .bindings
            .insert("ctrl+d".to_string(), "terminal:send_eof".to_string());
        bindings
            .bindings
            .insert("ctrl+tab".to_string(), "session:next".to_string());
        bindings
            .bindings
            .insert("ctrl+shift+tab".to_string(), "session:prev".to_string());
        bindings
            .bindings
            .insert("ctrl+pagedown".to_string(), "session:next".to_string());
        bindings
            .bindings
            .insert("ctrl+pageup".to_string(), "session:prev".to_string());
        bindings
            .bindings
            .insert("ctrl+alt+p".to_string(), "session:recent".to_string());
        bindings
            .bindings
            .insert("ctrl+`".to_string(), "session:prev_active".to_string());

        // 浏览器式会话切换：Ctrl+1..8 对应前 8 个，Ctrl+9 总是最后一个。
        // Ctrl+0 保留给字号复位，避免同一按键双触发。
        for i in 0..8 {
            bindings
                .bindings
                .insert(format!("ctrl+{}", i + 1), format!("session:jump:{}", i));
        }
        bindings
            .bindings
            .insert("ctrl+9".to_string(), "session:last".to_string());

        // 编辑操作
        bindings
            .bindings
            .insert("ctrl+shift+c".to_string(), "edit:copy".to_string());
        bindings.bindings.insert(
            "ctrl+shift+space".to_string(),
            "edit:quick_select".to_string(),
        );
        bindings
            .bindings
            .insert("ctrl+shift+v".to_string(), "edit:paste".to_string());
        bindings
            .bindings
            .insert("shift+insert".to_string(), "edit:paste".to_string());

        bindings
            .bindings
            .insert("ctrl+shift+l".into(), "session:switcher".into());

        // 搜索操作
        bindings
            .bindings
            .insert("ctrl+shift+f".to_string(), "search:open".to_string());
        bindings.bindings.insert(
            "ctrl+alt+r".to_string(),
            "search:replace:toggle".to_string(),
        );
        // 历史命令选择器，与 anvil/forge/frost 的 Ctrl+Shift+H 同键位
        // （ember 的默认表里 ctrl+shift+h 空闲）。
        bindings
            .bindings
            .insert("ctrl+shift+h".to_string(), "history:picker".to_string());
        // 工作流（参数化命令模板）选择器，与 anvil/forge 的 Ctrl+Shift+M
        // 同键位（ember 的默认表里 ctrl+shift+m 空闲）。
        bindings
            .bindings
            .insert("ctrl+shift+m".to_string(), "workflow:picker".to_string());

        // 配置操作
        bindings
            .bindings
            .insert("ctrl+shift+o".to_string(), "config:toggle".to_string());
        bindings
            .bindings
            .insert("f12".to_string(), "debug:toggle".to_string());

        // 全局界面
        bindings.bindings.insert(
            "ctrl+shift+p".to_string(),
            "command_palette:toggle".to_string(),
        );
        bindings
            .bindings
            .insert("ctrl+shift+/".to_string(), "help:toggle".to_string());

        // 侧边栏。存储用共享语法的 canonical 拼写 `backslash`：用户配置里
        // "ctrl+\\" 与 "ctrl+backslash" 都解析到同一 chord，TOML 无需转义。
        bindings
            .bindings
            .insert("ctrl+backslash".to_string(), "sidebar:toggle".to_string());

        bindings
            .bindings
            .insert("ctrl+shift+alt+g".to_string(), "agent:sessions".to_string());
        // Agent Tasks 面板，与 anvil/forge 的 Ctrl+Alt+Shift+T 同键位；
        // canonical 次序为 ctrl+shift+alt。ctrl+shift+t 仍是 session:new。
        bindings
            .bindings
            .insert("ctrl+shift+alt+t".to_string(), "task:toggle".to_string());

        // AI 面板。两个键位都跟随 anvil/forge/frost：Ctrl+Alt+G 打开会执行
        // 命令的 Agent，Ctrl+Shift+Alt+A 打开只读的 AI 聊天库。存储用
        // `jterm_core::keybindings::Chord::canonical` 的 ctrl+shift+alt+ 顺序。
        bindings
            .bindings
            .insert("ctrl+alt+g".to_string(), "agent:toggle".to_string());
        bindings
            .bindings
            .insert("ctrl+shift+alt+a".to_string(), "ai_chat:toggle".to_string());
        bindings
            .bindings
            .insert("ctrl+shift+s".to_string(), "remote:picker".to_string());

        // 终端操作
        bindings
            .bindings
            .insert("ctrl+up".to_string(), "terminal:scroll_up".to_string());
        bindings
            .bindings
            .insert("ctrl+down".to_string(), "terminal:scroll_down".to_string());
        // 统一的分屏与物理方向窗格操作。
        bindings.bindings.insert(
            "ctrl+shift+d".to_string(),
            "terminal:split_horizontal".to_string(),
        );
        bindings.bindings.insert(
            "ctrl+shift+e".to_string(),
            "terminal:split_vertical".to_string(),
        );
        bindings.bindings.insert(
            "ctrl+shift+w".to_string(),
            "terminal:close_pane".to_string(),
        );
        for (key, command) in [
            ("left", "pane:focus_left"),
            ("right", "pane:focus_right"),
            ("up", "pane:focus_up"),
            ("down", "pane:focus_down"),
        ] {
            bindings
                .bindings
                .insert(format!("ctrl+alt+{key}"), command.to_string());
        }
        for (key, command) in [
            ("left", "pane:resize_left"),
            ("right", "pane:resize_right"),
            ("up", "pane:resize_up"),
            ("down", "pane:resize_down"),
        ] {
            // `build_keybinding_string` 的内部次序为 Ctrl, Shift, Alt。
            bindings
                .bindings
                .insert(format!("ctrl+shift+alt+{key}"), command.to_string());
        }
        bindings.bindings.insert(
            "ctrl+shift+return".to_string(),
            "pane:zoom_toggle".to_string(),
        );
        // 家族契约的 zoom 键位（jterm_core DEFAULT_CHORDS）。保留上面的
        // ctrl+shift+return 以兼容既有肌肉记忆。
        bindings
            .bindings
            .insert("ctrl+shift+z".to_string(), "pane:zoom_toggle".to_string());

        // OSC 133 命令跳转：上一/下一个 shell 提示符
        bindings.bindings.insert(
            "ctrl+shift+up".to_string(),
            "terminal:jump_prev_command".to_string(),
        );
        bindings.bindings.insert(
            "ctrl+shift+down".to_string(),
            "terminal:jump_next_command".to_string(),
        );
        // 跳到最早的失败命令块,与 anvil/forge 的 filter_failed_blocks
        // 同键位。这条保持"最早的失败块"语义(与滚动条标记分类共享),
        // 不要改成步进。
        bindings.bindings.insert(
            "ctrl+shift+x".to_string(),
            "block:jump_first_failed".to_string(),
        );
        // 失败块步进。ctrl+alt+up/down 和 ctrl+alt+left/right 被
        // pane:focus_* 占用,所以这里选择与书签对 ctrl+,/ctrl+. 同形的
        // Shift 变体:Shift = "只在失败块之间走"。
        bindings.bindings.insert(
            "ctrl+shift+,".to_string(),
            "block:jump_prev_failed".to_string(),
        );
        bindings.bindings.insert(
            "ctrl+shift+.".to_string(),
            "block:jump_next_failed".to_string(),
        );
        // 逐块移动选择。方括号是"上一个/下一个同类项"的通用记法。
        // 两种拼写都要绑:egui 在 US 布局上把 Shift+[ 报成 OpenCurlyBracket
        // (即 `{`),其他布局则可能直接给出 `[`。与字体缩放绑定
        // ctrl+= / ctrl++ / ctrl+shift++ 的处理方式一致。
        for chord in ["ctrl+shift+[", "ctrl+shift+{"] {
            bindings
                .bindings
                .insert(chord.to_string(), "block:select_prev".to_string());
        }
        for chord in ["ctrl+shift+]", "ctrl+shift+}"] {
            bindings
                .bindings
                .insert(chord.to_string(), "block:select_next".to_string());
        }
        // 跨块搜索,与 anvil 的 cross-block search 同键位(ember 的默认
        // 表里 ctrl+shift+g 空闲)。
        bindings
            .bindings
            .insert("ctrl+shift+g".to_string(), "block:search".to_string());
        // Clear Blocks,与 frost/anvil/forge 同键位。Undo clear 和会话导出
        // 保持无默认键位(可在 TOML 里绑定);frost 的 pane:swap 键位
        // ctrl+shift+x 在本仓库已分给 block:jump_first_failed,因此
        // pane:swap 同样只进 palette/可绑定。
        bindings
            .bindings
            .insert("ctrl+shift+k".to_string(), "block:clear".to_string());
        // Warp/anvil/forge 的批量 block 工作流。Agent 让出这个键位给
        // Select all blocks（家族统一），自己搬到家族的 Ctrl+Alt+G。
        bindings
            .bindings
            .insert("ctrl+shift+a".to_string(), "block:select_all".to_string());
        bindings.bindings.insert(
            "ctrl+shift+i".to_string(),
            "block:reinput_selected_commands".to_string(),
        );
        bindings.bindings.insert(
            "ctrl+shift+b".to_string(),
            "block:toggle_bookmark".to_string(),
        );
        bindings
            .bindings
            .insert("ctrl+,".to_string(), "block:jump_prev_bookmark".to_string());
        bindings
            .bindings
            .insert("ctrl+.".to_string(), "block:jump_next_bookmark".to_string());
        // Keep font zoom in the same configurable command path as every other
        // keyboard shortcut. Different keyboard layouts can report `+` either
        // with or without Shift, while `Ctrl+=` is the conventional spelling.
        for chord in ["ctrl+=", "ctrl++", "ctrl+shift++"] {
            bindings
                .bindings
                .insert(chord.to_string(), "font:increase".to_string());
        }
        bindings
            .bindings
            .insert("ctrl+-".to_string(), "font:decrease".to_string());
        bindings
            .bindings
            .insert("ctrl+0".to_string(), "font:reset".to_string());

        // 窗口透明度实时调节，与 anvil/forge 相同的键位。
        bindings
            .bindings
            .insert("ctrl+alt+=".to_string(), "opacity:increase".to_string());
        bindings
            .bindings
            .insert("ctrl+alt+-".to_string(), "opacity:decrease".to_string());

        bindings
    }

    /// 获取快捷键对应的命令
    pub fn get_command(&self, key_str: &str) -> Option<Command> {
        let normalized = Self::normalize_binding(key_str).ok()?;
        self.bindings
            .get(&normalized)
            .and_then(|cmd_str| cmd_str.parse::<Command>().ok())
    }

    /// 反向查找：给定命令名，返回所有绑定的人类可读组合键（如 "Ctrl+Shift+T"）
    pub fn pretty_bindings_for(&self, command: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .bindings
            .iter()
            .filter(|(_, cmd)| cmd.as_str() == command)
            .map(|(key, _)| Self::prettify_binding(key))
            .collect();
        out.sort();
        out
    }

    /// Build all shortcut labels in one pass over the binding table.
    pub fn pretty_binding_labels(&self) -> HashMap<String, String> {
        let mut groups = HashMap::<&str, Vec<String>>::new();
        for (key, command) in &self.bindings {
            groups
                .entry(command)
                .or_default()
                .push(Self::prettify_binding(key));
        }
        groups
            .into_iter()
            .map(|(id, mut chords)| {
                chords.sort_unstable();
                (id.to_owned(), chords.join(" / "))
            })
            .collect()
    }

    /// 将 "ctrl+shift+t" 美化为 "Ctrl+Shift+T"（共享的 display 形式：
    /// `return` 显示为 Enter、`backslash` 显示为 `\`）。无法解析的字符串
    /// 原样返回，保证帮助面板不因单个坏键位而崩。
    pub(crate) fn prettify_binding(key: &str) -> String {
        match jterm_core::keybindings::parse(key) {
            Ok(chord) => chord.display(),
            Err(_) => key.to_string(),
        }
    }

    /// 加载配置文件，与默认配置合并
    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let path = Self::config_path()?;
        Self::load_path(&path)
    }

    /// Load one explicit path through ember's descriptor-based persistence
    /// boundary. Keeping this separate from environment-based path discovery
    /// makes the security contract directly testable without mutating HOME.
    fn load_path(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut bindings = Self::default_bindings();
        let revision = crate::persistence_file::read_revision(path, MAX_KEYBINDINGS_BYTES)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot read keybindings file {}: {error}", path.display()),
                )
            })?;
        let Some(bytes) = revision.bytes() else {
            return Ok(bindings);
        };
        let content = std::str::from_utf8(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("keybindings file {} is not valid UTF-8", path.display()),
            )
        })?;
        let user_bindings: KeyBindings = toml::from_str(content).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot parse keybindings file {}: {error}", path.display()),
            )
        })?;
        for warning in bindings.merge_user_bindings(user_bindings) {
            write_binding_warning(&mut std::io::stderr().lock(), &warning);
        }

        Ok(bindings)
    }

    /// Merge hand-edited overrides without letting one bad entry discard every
    /// valid customization. Keys are normalized to the exact modifier order
    /// emitted by the input router; `none` removes a default binding.
    fn merge_user_bindings(&mut self, user: KeyBindings) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut entries: Vec<_> = user.bindings.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (raw_key, raw_command) in entries {
            let key = match Self::normalize_binding(&raw_key) {
                Ok(key) => key,
                Err(error) => {
                    warnings.push(format!("ignoring binding '{raw_key}': {error}"));
                    continue;
                }
            };
            let command = raw_command.trim().to_ascii_lowercase();
            if jterm_core::keybindings::is_unbind_token(&command) {
                self.bindings.remove(&key);
                continue;
            }
            match command.parse::<Command>() {
                Ok(parsed) => {
                    // The palette and shortcut help index canonical IDs. Keep
                    // accepted spellings like session:jump:00 in the file only.
                    self.bindings.insert(key, parsed.to_string());
                }
                Err(error) => warnings.push(format!(
                    "ignoring binding '{raw_key}' = '{raw_command}': {error}"
                )),
            }
        }
        warnings
    }

    /// 组合键规范化：交给 `jterm_core::keybindings::parse`，返回共享的
    /// canonical 存储形式（小写、ctrl+shift+alt+super 次序、`\` 折叠为
    /// `backslash`）。相比旧的本地 allowlist，语法是四个 jterm 的并集：
    /// `space` 可绑定、f13–f24 与 X11 风格符号名（`minus`、`grave`…）
    /// 也能解析——这是有意的家族标准化。
    fn normalize_binding(binding: &str) -> Result<String, String> {
        jterm_core::keybindings::parse(binding)
            .map(|chord| chord.canonical())
            .map_err(|error| error.to_string())
    }

    /// 获取配置文件路径
    pub fn config_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
        let config_dir = dirs::config_dir().ok_or("Could not determine config directory")?;
        Ok(config_dir.join("ember/keybindings.toml"))
    }
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self::default_bindings()
    }
}

impl Command {
    /// Presentation requested by an explicit one-off new-tab command.
    pub fn new_tab_mode(&self) -> Option<crate::config::TerminalMode> {
        use crate::config::TerminalMode;
        match self {
            Self::SessionNewShell => Some(TerminalMode::Shell),
            Self::SessionNewBlock => Some(TerminalMode::Block),
            Self::SessionNewUnified => Some(TerminalMode::Unified),
            Self::SessionNewChat => Some(TerminalMode::Chat),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_scene_bindings_round_trip_only_canonical_ids() {
        for theme in crate::config::WelcomeTheme::ALL {
            let command = Command::WallpaperSet(theme);
            assert_eq!(command.to_string(), theme.command_id());
            assert_eq!(theme.command_id().parse::<Command>().unwrap(), command);
        }
        for bad in [
            "wallpaper:unknown",
            "wallpaper:AURORA",
            "wallpaper:极光",
            "wallpaper: aurora",
            "wallpaper:aurora extra",
        ] {
            assert!(bad.parse::<Command>().is_err(), "{bad}");
        }
        assert_eq!(
            "wallpaper:show".parse::<Command>().unwrap(),
            Command::WallpaperShow
        );
        assert_eq!(
            "wallpaper:hide".parse::<Command>().unwrap(),
            Command::WallpaperHide
        );
    }

    #[test]
    fn workspace_productivity_commands_are_opt_in_bindings() {
        let defaults = KeyBindings::default_bindings();
        for (id, expected) in [
            ("edit:copy_directory", Command::CopyDirectory),
            ("wallpaper:toggle", Command::WallpaperToggle),
            ("wallpaper:show", Command::WallpaperShow),
            ("wallpaper:hide", Command::WallpaperHide),
            ("wallpaper:motion", Command::WallpaperMotion),
            ("wallpaper:next", Command::WallpaperNext),
            ("wallpaper:previous", Command::WallpaperPrevious),
        ] {
            assert_eq!(id.parse::<Command>().unwrap(), expected);
            assert_eq!(expected.to_string(), id);
            assert!(defaults.pretty_bindings_for(id).is_empty());
        }
    }

    #[test]
    fn quick_select_uses_the_family_chord_and_round_trips() {
        let map = KeyBindings::default_bindings();
        assert_eq!(
            map.get_command("ctrl+shift+space"),
            Some(Command::QuickSelect)
        );
        assert_eq!(map.get_command("ctrl+space"), None);
        assert_eq!(Command::QuickSelect.to_string(), "edit:quick_select");
        assert_eq!(
            "edit:quick_select".parse::<Command>().unwrap(),
            Command::QuickSelect
        );
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn organism_hello_roundtrips_without_a_default_shortcut() {
        assert_eq!(
            "organism:hello".parse::<Command>().unwrap(),
            Command::OrganismHello
        );
        assert_eq!(Command::OrganismHello.to_string(), "organism:hello");
        assert!(!KeyBindings::default_bindings()
            .bindings
            .values()
            .any(|value| value == "organism:hello"));
        fn require_send<T: Send>() {}
        require_send::<Command>();
    }

    #[test]
    fn indexed_binding_labels_match_individual_lookups_after_edits() {
        let mut bindings = KeyBindings::default_bindings();
        bindings
            .bindings
            .insert("ctrl+f8".into(), "session:new".into());
        bindings
            .bindings
            .insert("ctrl+shift+t".into(), "session:next".into());
        let indexed = bindings.pretty_binding_labels();
        for id in bindings.bindings.values() {
            assert_eq!(indexed[id], bindings.pretty_bindings_for(id).join(" / "));
        }
        assert!(KeyBindings::new().pretty_binding_labels().is_empty());
    }

    #[test]
    fn invalid_binding_warnings_are_safe_at_the_output_boundary() {
        let mut bindings = KeyBindings::new();
        let warnings = bindings.merge_user_bindings(KeyBindings {
            bindings: HashMap::from([
                (
                    "ctrl+x".to_owned(),
                    format!("bad\n\u{1b}[2J\u{202e}{}", "界".repeat(1000)),
                ),
                ("ctrl+y".to_owned(), "session:new".to_owned()),
                ("\u{1b}[2J\n\u{202e}".to_owned(), "session:new".to_owned()),
            ]),
        });
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings.iter().all(|warning| warning.contains('\u{1b}')),
            "raw diagnostics stay intact"
        );
        assert_eq!(bindings.get_command("ctrl+x"), None);
        assert_eq!(bindings.get_command("ctrl+y"), Some(Command::SessionNew));
        for warning in &warnings {
            let mut output = Vec::new();
            write_binding_warning(&mut output, warning);
            let shown = String::from_utf8(output).unwrap();
            assert_eq!(shown.matches('\n').count(), 1);
            assert!(!shown.contains('\u{1b}'));
            assert!(!shown.contains('\u{202e}'));
            assert!(
                shown.len()
                    <= "[Keybindings] WARNING: ".len() + crate::review_text::MAX_TOAST_BYTES + 1
            );
        }
    }

    #[test]
    fn binding_warning_io_failure_is_best_effort() {
        struct FailingSink;
        impl std::io::Write for FailingSink {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        write_binding_warning(&mut FailingSink, "synthetic warning");
        let mut empty: &mut [u8] = &mut [];
        write_binding_warning(&mut empty, "synthetic warning");
    }

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ember-keybindings-{label}-{}-{id}",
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

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_private(path: &Path, contents: impl AsRef<[u8]>) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn path_loader_defaults_when_missing_and_keeps_valid_forward_compatible_entries() {
        let root = TestDir::new("missing-valid");
        let path = root.join("keybindings.toml");

        let missing = KeyBindings::load_path(&path).unwrap();
        assert_eq!(
            missing.get_command("ctrl+shift+t"),
            Some(Command::SessionNew)
        );

        write_private(
            &path,
            concat!(
                "\"ctrl+shift+t\" = \"session:close\"\n",
                "\"ctrl+shift+y\" = \"future:command\"\n"
            ),
        );
        let loaded = KeyBindings::load_path(&path).unwrap();
        assert_eq!(
            loaded.get_command("ctrl+shift+t"),
            Some(Command::SessionClose)
        );
        assert_eq!(loaded.get_command("ctrl+shift+y"), None);
    }

    #[test]
    fn padded_session_jump_ids_share_the_canonical_label_without_rewriting_toml() {
        let root = TestDir::new("padded-jump");
        let path = root.join("keybindings.toml");
        let source = concat!(
            "\"ctrl+1\" = \"session:jump:00\"\n",
            "\"ctrl+f8\" = \"session:jump:000\"\n",
        );
        write_private(&path, source);
        let loaded = KeyBindings::load_path(&path).unwrap();
        for key in ["ctrl+1", "ctrl+f8"] {
            assert_eq!(loaded.get_command(key), Some(Command::SessionJump(0)));
        }
        let id = "session:jump:0";
        assert_eq!(loaded.pretty_bindings_for(id), ["Ctrl+1", "Ctrl+F8"]);
        assert_eq!(loaded.pretty_binding_labels()[id], "Ctrl+1 / Ctrl+F8");
        assert_eq!(std::fs::read_to_string(path).unwrap(), source);
    }

    #[test]
    fn keybindings_size_limit_is_inclusive_and_checked_before_toml_parse() {
        let root = TestDir::new("size-limit");
        let path = root.join("keybindings.toml");
        let mut exact = b"\"ctrl+shift+t\" = \"session:close\"\n".to_vec();
        exact.resize(MAX_KEYBINDINGS_BYTES as usize, b' ');
        write_private(&path, &exact);

        assert_eq!(
            KeyBindings::load_path(&path)
                .unwrap()
                .get_command("ctrl+shift+t"),
            Some(Command::SessionClose)
        );

        // The first byte beyond the cap is invalid UTF-8: size rejection must
        // win before either text decoding or TOML parsing sees it.
        exact.push(0xff);
        write_private(&path, exact);
        let error = KeyBindings::load_path(&path).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::FileTooLarge)
        );
        let message = error.to_string();
        assert!(
            message.contains(path.to_string_lossy().as_ref()),
            "{message}"
        );
        assert!(message.contains("262144-byte limit"), "{message}");

        write_private(&path, [0xff]);
        let error = KeyBindings::load_path(&path).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );
        assert!(
            error.to_string().contains(path.to_string_lossy().as_ref()),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_keybinding_entries_are_rejected_and_fifo_open_is_bounded() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::time::Duration;

        let root = TestDir::new("unsafe-entries");
        let target = root.join("target.toml");
        write_private(&target, b"\"ctrl+shift+t\" = \"session:close\"\n");

        let linked = root.join("symlink.toml");
        symlink(&target, &linked).unwrap();
        let error = KeyBindings::load_path(&linked).unwrap_err().to_string();
        assert!(error.contains(linked.to_string_lossy().as_ref()), "{error}");

        let hard_linked = root.join("hard-link.toml");
        std::fs::hard_link(&target, &hard_linked).unwrap();
        let error = KeyBindings::load_path(&hard_linked).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(error.to_string().contains("hard link"), "{error}");

        let writable = root.join("writable.toml");
        std::fs::write(&writable, b"\"ctrl+shift+t\" = \"session:close\"\n").unwrap();
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o666)).unwrap();
        let error = KeyBindings::load_path(&writable).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );

        let fifo = root.join("fifo.toml");
        let encoded = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: encoded is a live NUL-terminated path for this call.
        assert_eq!(unsafe { libc::mkfifo(encoded.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let fifo_for_reader = fifo.clone();
        let reader = std::thread::spawn(move || {
            let outcome = KeyBindings::load_path(&fifo_for_reader)
                .map(|_| ())
                .map_err(|error| error.to_string());
            sender.send(outcome).unwrap();
        });
        let outcome = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("opening a keybindings FIFO must never wait for a writer");
        assert!(outcome.is_err());
        reader.join().unwrap();

        let device_error = KeyBindings::load_path(Path::new("/dev/null")).unwrap_err();
        assert_eq!(
            device_error
                .downcast_ref::<io::Error>()
                .map(io::Error::kind),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"\"ctrl+shift+t\" = \"session:close\"\n"
        );
    }

    #[test]
    fn selected_block_collapse_is_bindable_without_changing_defaults() {
        let command: Command = "block:toggle_collapse".parse().unwrap();
        assert_eq!(command, Command::BlockToggleCollapse);
        assert_eq!(command.to_string(), "block:toggle_collapse");
        let defaults = KeyBindings::default_bindings();
        assert!(!defaults
            .bindings
            .values()
            .any(|value| value == "block:toggle_collapse"));
        let mut configured = KeyBindings::new();
        configured
            .bindings
            .insert("alt+c".into(), command.to_string());
        assert_eq!(configured.get_command("alt+c"), Some(command));
    }

    #[test]
    fn selected_batch_output_actions_are_bindable_without_default_key_conflicts() {
        let defaults = KeyBindings::default_bindings();
        for (name, command, key) in [
            (
                "block:collapse_selected",
                Command::BlockCollapseSelected,
                "alt+shift+c",
            ),
            (
                "block:expand_selected",
                Command::BlockExpandSelected,
                "alt+shift+e",
            ),
            (
                "block:compare_selected",
                Command::BlockCompareSelected,
                "alt+shift+d",
            ),
            (
                "block:export_selected_markdown",
                Command::BlockExportSelectedMarkdown,
                "alt+shift+m",
            ),
            (
                "block:export_selected_json",
                Command::BlockExportSelectedJson,
                "alt+shift+j",
            ),
        ] {
            assert_eq!(name.parse::<Command>().unwrap(), command);
            assert_eq!(command.to_string(), name);
            assert!(!defaults.bindings.values().any(|value| value == name));
            let mut configured = KeyBindings::new();
            configured
                .bindings
                .insert(KeyBindings::normalize_binding(key).unwrap(), name.into());
            assert_eq!(configured.get_command(key), Some(command));
        }
    }

    #[test]
    fn test_command_parse() {
        let cmd: Command = "session:new".parse().unwrap();
        assert_eq!(cmd, Command::SessionNew);

        let cmd: Command = "session:jump:5".parse().unwrap();
        assert_eq!(cmd, Command::SessionJump(5));

        for command in [
            Command::SessionLast,
            Command::SessionRecent,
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
            Command::FontIncrease,
            Command::FontDecrease,
            Command::FontReset,
            Command::OpacityIncrease,
            Command::OpacityDecrease,
            Command::CommandPaletteToggle,
            Command::HelpToggle,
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
            Command::BlockJumpPrevBookmark,
            Command::BlockJumpNextBookmark,
            Command::BlockClear,
            Command::BlockUndoClear,
            Command::BlockExportSessionMarkdown,
            Command::BlockExportSessionJson,
            Command::PaneSwap,
            Command::HistoryPickerToggle,
            Command::UiHistoryReload,
            Command::WorkflowPickerToggle,
            Command::AiChatToggle,
            Command::TaskToggle,
            Command::AgentWorkspaceToggle,
            Command::ShowCodexCli,
            Command::ShowCodexIde,
            Command::AgentLaunchCodex,
            Command::AgentResumeCodex,
            Command::AgentLaunchAgy,
            Command::AgentResumeAgy,
        ] {
            assert_eq!(command.to_string().parse::<Command>().unwrap(), command);
        }
    }

    #[test]
    fn task_toggle_uses_the_family_chord_without_shadowing_session_new() {
        let bindings = KeyBindings::default_bindings();
        assert_eq!(Command::TaskToggle.to_string(), "task:toggle");
        assert_eq!(
            "task:toggle".parse::<Command>().unwrap(),
            Command::TaskToggle
        );
        // anvil/forge spell it Ctrl+Alt+Shift+T; every modifier order
        // normalizes to the one canonical chord.
        for spelling in ["ctrl+alt+shift+t", "Ctrl+Shift+Alt+T", "shift+alt+ctrl+t"] {
            assert_eq!(
                bindings.get_command(spelling),
                Some(Command::TaskToggle),
                "{spelling}"
            );
        }
        assert_eq!(
            bindings
                .bindings
                .values()
                .filter(|command| command.as_str() == "task:toggle")
                .count(),
            1
        );
        assert_eq!(
            bindings.get_command("ctrl+shift+t"),
            Some(Command::SessionNew)
        );
        assert_eq!(
            bindings.pretty_bindings_for("task:toggle"),
            vec!["Ctrl+Shift+Alt+T".to_string()]
        );
    }

    #[test]
    fn the_ai_chord_pair_matches_the_family_and_is_never_swapped() {
        // 这一对键位是家族契约里最不该错的一条：Ctrl+Shift+Alt+A 在
        // anvil/forge/frost 打开只读的 AI 聊天库，Ctrl+Alt+G 打开会把命令送进
        // PTY 的 Agent。ember 曾经把两者对调（Agent 占了 AI 面板的键位，
        // Agent 自己的家族键位空着），于是同一个手势在 ember 打开的是
        // 「批准后执行命令」的面板，用户却以为还是只读的那个。
        let bindings = KeyBindings::default_bindings();
        assert_eq!(
            bindings
                .bindings
                .get("ctrl+shift+alt+a")
                .map(String::as_str),
            Some("ai_chat:toggle")
        );
        assert_eq!(
            bindings.bindings.get("ctrl+alt+g").map(String::as_str),
            Some("agent:toggle")
        );
        // 命令 id 用家族 canonical 的单数形（与 `agent:toggle`、
        // `sidebar:toggle`、`debug:toggle` 同构），且必须能往返。
        assert_eq!(Command::AiChatToggle.to_string(), "ai_chat:toggle");
        assert_eq!(
            "ai_chat:toggle".parse::<Command>().unwrap(),
            Command::AiChatToggle
        );
        // 存储与展示拼写都跟 `jterm_core::keybindings` 的 canonical 顺序走
        // （Ctrl+Shift+Alt+Super+Key），而不是各家自己排。
        let chord = jterm_core::keybindings::parse("ctrl+shift+alt+a").unwrap();
        assert_eq!(chord.canonical(), "ctrl+shift+alt+a");
        assert_eq!(chord.display(), "Ctrl+Shift+Alt+A");
    }

    #[test]
    fn common_default_bindings_follow_the_shared_contract() {
        let bindings = KeyBindings::default_bindings();

        let expected = [
            ("ctrl+shift+t", Command::SessionNew),
            ("ctrl+shift+w", Command::TerminalClosePane),
            ("ctrl+shift+c", Command::EditCopy),
            ("ctrl+shift+v", Command::EditPaste),
            ("ctrl+shift+f", Command::SearchOpen),
            ("ctrl+shift+p", Command::CommandPaletteToggle),
            ("ctrl+shift+l", Command::SessionSwitcher),
            ("ctrl+tab", Command::SessionNext),
            ("ctrl+shift+tab", Command::SessionPrev),
            ("ctrl+pagedown", Command::SessionNext),
            ("ctrl+pageup", Command::SessionPrev),
            ("ctrl+alt+p", Command::SessionRecent),
            ("ctrl+shift+o", Command::ConfigToggle),
            ("ctrl+backslash", Command::SidebarToggle),
            // 家族契约：Ctrl+Shift+Alt+A 是 AI 聊天面板（anvil/forge/frost
            // 同键位），Agent 在 Ctrl+Alt+G。两者绝不能互换——一个只读展示，
            // 另一个会把命令送进 PTY。
            ("ctrl+shift+alt+a", Command::AiChatToggle),
            ("ctrl+alt+g", Command::AgentToggle),
            ("ctrl+shift+alt+g", Command::AgentSessions),
            ("ctrl+shift+alt+t", Command::TaskToggle),
            ("ctrl+shift+a", Command::BlockSelectAll),
            ("ctrl+shift+i", Command::BlockReinputSelectedCommands),
            ("ctrl+shift+b", Command::BlockToggleBookmark),
            ("ctrl+,", Command::BlockJumpPrevBookmark),
            ("ctrl+.", Command::BlockJumpNextBookmark),
            ("ctrl+shift+e", Command::TerminalSplitVertical),
            ("ctrl+shift+d", Command::TerminalSplitHorizontal),
            ("ctrl+shift+return", Command::PaneZoomToggle),
            ("ctrl+shift+z", Command::PaneZoomToggle),
            ("ctrl+alt+r", Command::SearchReplaceToggle),
            ("ctrl+shift+/", Command::HelpToggle),
            ("shift+insert", Command::EditPaste),
            ("ctrl+=", Command::FontIncrease),
            ("ctrl+-", Command::FontDecrease),
            ("ctrl+0", Command::FontReset),
            ("ctrl+alt+=", Command::OpacityIncrease),
            ("ctrl+alt+-", Command::OpacityDecrease),
            ("f12", Command::DebugToggle),
            ("ctrl+shift+x", Command::BlockJumpFirstFailed),
            ("ctrl+shift+g", Command::BlockSearchToggle),
            ("ctrl+shift+k", Command::BlockClear),
            ("ctrl+shift+,", Command::BlockJumpPrevFailed),
            ("ctrl+shift+.", Command::BlockJumpNextFailed),
            ("ctrl+shift+[", Command::BlockSelectPrev),
            ("ctrl+shift+{", Command::BlockSelectPrev),
            ("ctrl+shift+]", Command::BlockSelectNext),
            ("ctrl+shift+}", Command::BlockSelectNext),
            ("ctrl+shift+h", Command::HistoryPickerToggle),
            ("ctrl+shift+m", Command::WorkflowPickerToggle),
        ];
        for (key, command) in expected {
            assert_eq!(
                bindings.get_command(key),
                Some(command.clone()),
                "unexpected command for {key}"
            );
            assert_eq!(
                bindings
                    .bindings
                    .iter()
                    .filter(|(bound_key, _)| bound_key.as_str() == key)
                    .count(),
                1,
                "duplicate default chord {key}"
            );
        }

        // NOTE: "ctrl+shift+," left this list deliberately — it used to be
        // config:toggle and is now block:jump_prev_failed (asserted above).
        for removed in ["ctrl+shift+r", "ctrl+shift+q", "alt+left", "alt+right"] {
            assert_eq!(
                bindings.get_command(removed),
                None,
                "stale binding {removed}"
            );
        }
        assert_eq!(bindings.get_command("ctrl+0"), Some(Command::FontReset));

        // 侧边栏存储为 canonical 的 "ctrl+backslash"，但字面反斜杠拼写
        // （既有用户配置的写法）必须命中同一绑定。
        assert_eq!(
            bindings.get_command("ctrl+\\"),
            Some(Command::SidebarToggle)
        );
    }

    /// ember 对家族默认键位契约每一行的本地命令。ember 目前实现了
    /// `DEFAULT_CHORDS` 的全部行（含 sidebar），因此没有跳过项；若
    /// jterm_core 新增了 ember 尚未实现的行，穷举 match 会编译失败，
    /// 迫使在这里显式选择：给出映射，或返回 `None` 并留注释说明跳过。
    fn local_command_for(action: jterm_core::keybindings::CommonAction) -> Option<Command> {
        use jterm_core::keybindings::CommonAction as A;
        Some(match action {
            A::NewTab => Command::SessionNew,
            A::ClosePaneOrTab => Command::TerminalClosePane,
            A::Copy => Command::EditCopy,
            A::Paste => Command::EditPaste,
            A::NextTab => Command::SessionNext,
            A::PrevTab => Command::SessionPrev,
            A::NextTabPage => Command::SessionNext,
            A::PrevTabPage => Command::SessionPrev,
            A::QuickSwitch(n) => Command::SessionJump(usize::from(n) - 1),
            A::LastTab => Command::SessionLast,
            A::FontIncrease => Command::FontIncrease,
            A::FontDecrease => Command::FontDecrease,
            A::FontReset => Command::FontReset,
            A::Search => Command::SearchOpen,
            A::CommandPalette => Command::CommandPaletteToggle,
            A::Settings => Command::ConfigToggle,
            A::Sidebar => Command::SidebarToggle,
            A::DebugPanel => Command::DebugToggle,
            A::ScrollUp => Command::TerminalScrollUp,
            A::ScrollDown => Command::TerminalScrollDown,
            A::PaneFocusLeft => Command::PaneFocusLeft,
            A::PaneFocusRight => Command::PaneFocusRight,
            A::PaneFocusUp => Command::PaneFocusUp,
            A::PaneFocusDown => Command::PaneFocusDown,
            A::PaneResizeLeft => Command::PaneResizeLeft,
            A::PaneResizeRight => Command::PaneResizeRight,
            A::PaneResizeUp => Command::PaneResizeUp,
            A::PaneResizeDown => Command::PaneResizeDown,
            A::SplitSideBySide => Command::TerminalSplitVertical,
            A::SplitStacked => Command::TerminalSplitHorizontal,
            A::PaneZoom => Command::PaneZoomToggle,
        })
    }

    #[test]
    fn default_bindings_implement_every_row_of_the_family_chord_contract() {
        let bindings = KeyBindings::default_bindings();
        for (action, chord) in jterm_core::keybindings::DEFAULT_CHORDS {
            let Some(command) = local_command_for(*action) else {
                continue; // 显式跳过：ember 未实现的契约行（目前没有）。
            };
            // 契约行必须以 canonical 拼写直接存在于绑定表中（map 键即
            // canonical 形式），并且经 get_command 的规范化路径可解析。
            assert_eq!(
                bindings.bindings.get(*chord),
                Some(&command.to_string()),
                "family contract row {action:?} must be stored under canonical chord {chord:?}"
            );
            assert_eq!(
                bindings.get_command(chord),
                Some(command),
                "family contract row {action:?} ({chord}) must resolve via get_command"
            );
        }
    }

    #[test]
    fn default_binding_keys_are_core_canonical_and_commands_parse() {
        let bindings = KeyBindings::default_bindings();
        for (key, command) in &bindings.bindings {
            assert_eq!(
                KeyBindings::normalize_binding(key).as_deref(),
                Ok(key.as_str()),
                "default chord {key:?} must be a canonical fixed point, or runtime lookups miss it"
            );
            assert!(
                command.parse::<Command>().is_ok(),
                "default command {command:?} must parse"
            );
        }
    }

    #[test]
    fn numeric_tabs_use_browser_semantics_and_ctrl_zero_resets_zoom() {
        let bindings = KeyBindings::default_bindings();
        for index in 0..8 {
            assert_eq!(
                bindings.get_command(&format!("ctrl+{}", index + 1)),
                Some(Command::SessionJump(index))
            );
        }
        assert_eq!(bindings.get_command("ctrl+9"), Some(Command::SessionLast));
        assert_eq!(bindings.get_command("ctrl+0"), Some(Command::FontReset));
    }

    #[test]
    fn directional_pane_bindings_cover_focus_and_resize() {
        let bindings = KeyBindings::default_bindings();
        for (key, focus, resize) in [
            ("left", Command::PaneFocusLeft, Command::PaneResizeLeft),
            ("right", Command::PaneFocusRight, Command::PaneResizeRight),
            ("up", Command::PaneFocusUp, Command::PaneResizeUp),
            ("down", Command::PaneFocusDown, Command::PaneResizeDown),
        ] {
            assert_eq!(
                bindings.get_command(&format!("ctrl+alt+{key}")),
                Some(focus)
            );
            assert_eq!(
                bindings.get_command(&format!("ctrl+shift+alt+{key}")),
                Some(resize)
            );
        }
    }

    #[test]
    fn recent_tab_binding_is_independent_of_pane_history_and_can_be_overridden() {
        let mut bindings = KeyBindings::default_bindings();
        assert_eq!(
            bindings.pretty_bindings_for("session:recent"),
            ["Ctrl+Alt+P"]
        );
        let overrides = KeyBindings {
            bindings: HashMap::from([
                ("Alt+Control+P".into(), "session:new".into()),
                ("Ctrl+F8".into(), "session:recent".into()),
            ]),
        };
        assert!(bindings.merge_user_bindings(overrides).is_empty());
        assert_eq!(
            bindings.get_command("ctrl+alt+p"),
            Some(Command::SessionNew)
        );
        assert_eq!(
            bindings.get_command("ctrl+f8"),
            Some(Command::SessionRecent)
        );
        assert_eq!(
            bindings.get_command("ctrl+`"),
            Some(Command::SessionPrevActive)
        );
        assert!(bindings
            .merge_user_bindings(KeyBindings {
                bindings: HashMap::from([("ctrl+f8".into(), "none".into())]),
            })
            .is_empty());
        assert!(bindings.pretty_bindings_for("session:recent").is_empty());
    }

    #[test]
    fn tab_switcher_has_a_configurable_family_shortcut() {
        let mut bindings = KeyBindings::default_bindings();
        assert_eq!(
            bindings.get_command("ctrl+shift+l"),
            Some(Command::SessionSwitcher)
        );
        assert_eq!(Command::SessionSwitcher.to_string(), "session:switcher");
        assert_eq!(
            "session:switcher".parse::<Command>().unwrap(),
            Command::SessionSwitcher
        );
        let overrides = KeyBindings {
            bindings: HashMap::from([
                ("ctrl+shift+l".into(), "none".into()),
                ("alt+l".into(), "session:switcher".into()),
            ]),
        };
        assert!(bindings.merge_user_bindings(overrides).is_empty());
        assert_eq!(bindings.get_command("ctrl+shift+l"), None);
        assert_eq!(
            bindings.get_command("alt+l"),
            Some(Command::SessionSwitcher)
        );
    }

    #[test]
    fn user_bindings_are_canonicalized_validated_and_can_unbind_defaults() {
        let mut bindings = KeyBindings::default_bindings();
        let user = KeyBindings {
            bindings: HashMap::from([
                (
                    " Alt + Control + X ".to_string(),
                    " SESSION:NEW ".to_string(),
                ),
                ("ctrl+shift+t".to_string(), "none".to_string()),
                // 家族共享的解绑词表（is_unbind_token）：false/disabled/
                // unbind 与 none 等价。
                ("ctrl+shift+w".to_string(), "false".to_string()),
                ("ctrl+shift+y".to_string(), "not:a:command".to_string()),
            ]),
        };

        let warnings = bindings.merge_user_bindings(user);

        assert_eq!(
            bindings.get_command("ctrl+alt+x"),
            Some(Command::SessionNew)
        );
        assert_eq!(bindings.get_command("ctrl+shift+t"), None);
        assert_eq!(bindings.get_command("ctrl+shift+w"), None);
        assert_eq!(bindings.get_command("ctrl+shift+y"), None);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn binding_normalization_handles_aliases_and_literal_plus() {
        assert_eq!(
            KeyBindings::normalize_binding("Shift+Ctrl+Enter").as_deref(),
            Ok("ctrl+shift+return")
        );
        assert_eq!(
            KeyBindings::normalize_binding("ctrl++").as_deref(),
            Ok("ctrl++")
        );
        // 两种反斜杠拼写折叠到同一 canonical 存储形式。
        assert_eq!(
            KeyBindings::normalize_binding("Ctrl+\\").as_deref(),
            Ok("ctrl+backslash")
        );
        assert_eq!(
            KeyBindings::normalize_binding("ctrl+backslash").as_deref(),
            Ok("ctrl+backslash")
        );
        // 共享语法有意放宽的点：space 可绑定（旧 allowlist 拒绝它）。
        assert_eq!(
            KeyBindings::normalize_binding("ctrl+space").as_deref(),
            Ok("ctrl+space")
        );
        assert!(KeyBindings::normalize_binding("ctrl+ctrl+x").is_err());
        assert!(KeyBindings::normalize_binding("ctrl+bogus").is_err());
    }

    #[test]
    fn prettify_uses_the_family_display_form() {
        assert_eq!(
            KeyBindings::prettify_binding("ctrl+shift+t"),
            "Ctrl+Shift+T"
        );
        assert_eq!(
            KeyBindings::prettify_binding("ctrl+shift+return"),
            "Ctrl+Shift+Enter"
        );
        assert_eq!(KeyBindings::prettify_binding("ctrl+backslash"), "Ctrl+\\");
        assert_eq!(KeyBindings::prettify_binding("ctrl+pageup"), "Ctrl+PageUp");
        assert_eq!(
            KeyBindings::prettify_binding("ctrl+shift+/"),
            "Ctrl+Shift+/"
        );
        // 解析失败时原样返回，帮助面板不因坏键位崩掉。
        assert_eq!(KeyBindings::prettify_binding("ctrl+bogus"), "ctrl+bogus");
    }
}
