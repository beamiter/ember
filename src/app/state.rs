// Application state management

use super::commands::CommandSidebarState;
use super::events::PasteKeyState;
use crate::clipboard::ClipboardManager;
use crate::command_palette;
use crate::config;
use crate::config_panel;
use crate::debug_panel;
use crate::help;
use crate::keybindings;
use crate::layout;
use crate::link;
use crate::search;
use crate::search_replace_panel;
use crate::session_manager::SessionManager;
use crate::sidebar;
use crate::ui::TerminalRenderer;
use parking_lot::Mutex as ParkingMutex;
use std::sync::{atomic::AtomicBool, Arc};

/// Text from the clipboard waiting for the user to confirm before being
/// written to the active session. Created when a paste contains a newline,
/// exceeds [`PASTE_CONFIRM_THRESHOLD_BYTES`], carries an embedded frame marker,
/// or contains visual-spoof Unicode that requires an explicit one-shot review.
pub struct PendingPasteConfirm {
    /// Route the final receipt to the surface that initiated this paste.
    pub(crate) origin: crate::PasteOrigin,
    /// A dialog created during this OS input batch must not consume the same
    /// batch's trailing Enter/Escape/click as approval. Its first render only
    /// presents the preview and arms decisions for the following frame.
    pub decision_armed: bool,
    /// The payload as the child will receive it: line endings folded and any
    /// embedded paste marker already removed, so the preview cannot show
    /// something other than what gets written. Re-encoding it on accept is a
    /// no-op pass, which is what makes the backpressure retry exact.
    pub text: String,
    /// Stable identity of the session that initiated the paste. Indices can
    /// be reused after a tab exits, which could otherwise paste into a
    /// completely different PTY after confirmation.
    pub session_id: String,
    /// What `jterm_core::pty_input::classify_paste` found in the *clipboard*,
    /// captured once when this became pending. Kept for
    /// `had_embedded_paste_marker`: that flag is a bracketed-paste injection
    /// attempt, and the dialog names it even though the encoder already removed
    /// the marker.
    pub risk: jterm_core::pty_input::PasteRisk,
    /// Current core pins cannot classify Unicode display spoofing. A true value
    /// forces this dialog even when routine paste confirmation is disabled,
    /// and makes the preview render every hidden scalar as an ASCII escape.
    pub had_visual_spoofing: bool,
    /// Trusted UI commands (currently the Files sidebar's quoted `cd`) keep
    /// the final Enter outside bracketed-paste mode so Readline executes them
    /// after confirmation instead of merely inserting them.
    pub submit_after_paste: bool,
}

/// Which tab list started the in-flight tab drag. The horizontal top bar and
/// the vertical sidebar list can be on screen at the same time and share the
/// drag fields, so each one ignores a drag the other owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabDragOrigin {
    TopBar,
    Sidebar,
}

/// A pane header press that may become a rearrange drag.
///
/// The source is tracked by stable session ID rather than index: a background
/// session can exit mid-drag, which shifts every later index and would
/// otherwise make the release swap two unrelated panes.
pub struct PaneDrag {
    pub session_id: String,
    /// Where the press landed, for the movement threshold.
    pub origin: egui::Pos2,
    /// True once the pointer moved far enough to mean "rearrange" rather than
    /// "focus this pane".
    pub active: bool,
}

pub struct PendingLinkActivation {
    pub local_cwd: Option<std::path::PathBuf>,
    pub session_id: String,
    pub hold_block_workspace_geometry: bool,
    pub link: link::Link,
    pub origin: egui::Pos2,
    pub cancelled: bool,
    /// Egui monotonic time of button-up. Opening is delayed through the
    /// double-click window so the first edge of a double/triple click remains
    /// native text selection rather than opening a link prematurely.
    pub released_at: Option<f64>,
}

/// Show the confirmation dialog when the paste contains a newline (the most
/// common foot-gun: pasting a multi-line block that runs commands without
/// review) or when the paste is large enough that the user probably wants
/// to verify what's about to enter the shell.
pub const PASTE_CONFIRM_THRESHOLD_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingMouseControlKind {
    Press,
    Release,
}

#[derive(Clone, Debug)]
pub struct PendingMouseControl {
    pub kind: PendingMouseControlKind,
    pub bytes: Vec<u8>,
}

pub struct TerminalMouseCapture {
    pub session_id: String,
    /// False for a local selection (normal mode or Shift bypass). Locking this
    /// decision at press time prevents an orphan motion/release if modifiers
    /// change mid-drag.
    pub reported_to_app: bool,
    pub button: u8,
    /// Latest real modifier snapshot, retained when focus/pointer cancellation
    /// has no button-up event of its own.
    pub last_modifiers: egui::Modifiers,
    /// Keep the original terminal and writer route alive across focus/tab
    /// changes so release can never land in a different PTY.
    pub terminal: Arc<ParkingMutex<crate::terminal::TerminalState>>,
    pub write_tx: crate::shell::ShellWriteSender,
    /// Stable protocol FIFO paired with `write_tx`. Tab indices can change
    /// during a drag, but a paste response for this PTY must remain ahead of
    /// its mouse reports.
    pub protocol_responses: crate::session_manager::ProtocolResponseSender,
    /// Press-time pane geometry plus the most recent position. Some window
    /// systems deliver an outside-window release without a pointer position.
    pub content_rect: egui::Rect,
    pub char_width: f32,
    pub line_height: f32,
    /// Cleared when the gesture's coordinate space is retired. The capture
    /// still owns button-up, even if it can no longer report it to the PTY.
    pub(crate) report_space: Option<super::mouse::MouseReportSpace>,
    pub last_position: Option<jterm_engine::mouse::MousePosition>,
    /// Press/release are state transitions and cannot be dropped like motion
    /// or wheel reports. Keep them ordered across bounded-writer backpressure.
    pub pending_controls: std::collections::VecDeque<PendingMouseControl>,
    pub press_accepted: bool,
    pub release_observed: bool,
    /// A local text selection was cancelled because its pane/tab route was
    /// replaced before button-up. Retain the capture only to absorb that
    /// release without copying a different session's selection to PRIMARY.
    pub local_selection_cancelled: bool,
}

impl TerminalMouseCapture {
    pub(crate) fn retire_reporting(&mut self) {
        self.report_space = None;
        self.last_position = None;
        self.pending_controls.clear();
    }
}

/// Selection survives moving the same inspector between a dock and drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ReferenceInspectorTab {
    #[default]
    Agent,
    Context,
    Files,
    Changes,
    Run,
}

#[derive(Clone, Debug)]
pub(crate) enum ReferenceInspectorRequest {
    Tab(ReferenceInspectorTab),
    Navigation(sidebar::SidebarView),
    RevealPaneDirectory(String),
    /// Resolve this stable session again before changing panel ownership.
    RevealSessionDirectory {
        session_id: String,
        directory: std::path::PathBuf,
    },
}

/// Application chrome state; terminal/session switches do not recreate it.
pub(crate) struct ReferenceInspectorState {
    pub sidebar_resize: crate::glass_shell::SidebarResizeState,
    pub open: bool,
    /// An explicit open at a compact width uses an overlay instead of taking
    /// the terminal's minimum center width. Automatic compact collapse stays
    /// reversible when the window becomes wide again.
    pub narrow_drawer: bool,
    /// Temporary left overlay; responsive presentation never rewrites preferences.
    pub navigation_drawer: bool,
    /// Sampled before layout so nested input/geometry queries never relock a terminal.
    pub alternate_owner: Option<u64>,
    pub selected_tab: ReferenceInspectorTab,
    /// Apply panel ownership changes before any panel is allocated next frame.
    pub pending: Option<ReferenceInspectorRequest>,
}

impl Default for ReferenceInspectorState {
    fn default() -> Self {
        Self {
            sidebar_resize: Default::default(),
            open: false,
            narrow_drawer: false,
            navigation_drawer: false,
            alternate_owner: None,
            selected_tab: ReferenceInspectorTab::Agent,
            pending: None,
        }
    }
}

/// Main application state.
pub struct TerminalApp {
    pub(crate) observers: Vec<crate::observer_window::View>,
    pub(crate) observer_serial: u64,
    pub session_manager: SessionManager,
    #[cfg(target_os = "linux")]
    pub(crate) last_wayland_frame: Option<std::time::Instant>,
    #[cfg(target_os = "linux")]
    pub(crate) covered_phone: Option<crate::CoveredPhoneJob>,
    pub(crate) vim9_editors: std::collections::HashMap<String, crate::vim9_ide::Workbench>,
    pub(crate) vim9_window_close_pending: bool,
    pub(crate) window_close_confirmation: Option<&'static str>,
    pub(crate) pane_close_confirmation: Option<String>,
    pub(crate) tab_close_confirmation: Option<super::tabs::TabCloseRequest>,
    pub(crate) vim9_pending_tab_closes: Vec<Vec<String>>,
    pub(crate) vim9_shell_tabs:
        std::collections::HashMap<String, (String, Option<jterm_core::vim9::Vim9ShellCompletion>)>,
    pub(crate) codex_file: super::codex_file::State,
    pub(crate) vim9_shell_entry_session: Option<String>,
    pub renderer: TerminalRenderer,
    pub(crate) stream_audio: crate::ui::WindowStreamAudio,
    pub(crate) terminal_font_pixels_per_point: f32,
    pub clipboard: Option<ClipboardManager>,
    /// Serializes OSC 5522 clipboard reads. Clipboard owners are external
    /// processes, so allowing the PTY to spawn overlapping reads would turn a
    /// harmless MIME-list query into an unbounded thread/process DoS.
    pub clipboard_request_in_flight: Arc<AtomicBool>,
    /// Runtime permission shared with asynchronous OSC 52 readers.
    pub osc52_read_allowed: Arc<AtomicBool>,
    /// Holds user input for the originating session until an asynchronous OSC
    /// 5522 paste notification has entered that session's protocol-response
    /// FIFO. Stable IDs keep tab switches and background pumping correctly
    /// routed; mouse-edge barriers remain independent.
    #[cfg(target_os = "linux")]
    pub(crate) ssh_image: Option<crate::ssh_image::Pending>,
    pub(crate) osc_paste_input_barriers: crate::session_manager::SessionInputBarriers,
    /// Bounded background writer for OSC 52. PTY output is untrusted and must
    /// never synchronously wait for external clipboard-owner processes on the
    /// UI thread.
    pub osc52_clipboard_write_tx: Option<crossbeam_channel::Sender<String>>,
    pub osc52_write_window_started: std::time::Instant,
    pub osc52_writes_in_window: usize,
    /// OSC 52 clipboard reads are opt-in but still originate from untrusted
    /// PTY output. These counters bound accepted queries independently of
    /// frame rate; `clipboard_request_in_flight` serializes the actual helper.
    pub(crate) osc52_read_rate_limit: crate::Osc52ReadRateLimit,
    pub cols: usize,
    pub rows: usize,
    pub next_cursor_blink_time: std::time::Instant,
    pub cursor_visible: bool,
    pub last_activity_time: std::time::Instant,
    pub status_message: String,
    /// 状态消息过期时间。None 表示没有待显示的提示;Some 表示在该时刻之前
    /// 应作为 toast 显示。过期后由渲染端读取并清空 `status_message`,避免
    /// 早先"每帧清空"的写法把瞬时反馈吞掉。
    pub status_expires_at: Option<std::time::Instant>,
    pub last_window_title: String,

    // Tab UI state
    pub hovered_tab_index: Option<usize>,
    /// Presentation cache for the currently dragged tab. Structural drop
    /// operations never trust this shifting index; `dragging_tab_session_id`
    /// is the authoritative payload and is resolved again at drop time.
    pub dragging_tab: Option<usize>,
    /// Stable identity carried by a tab drag. For a split tab this is its
    /// focused session; an ordinary tab has exactly this one session.
    pub dragging_tab_session_id: Option<String>,
    /// Full pointer origin used for the cross-axis drag threshold. The legacy
    /// scalar origin below is retained for the top-bar slide animation.
    pub tab_drag_pointer_origin: Option<egui::Pos2>,
    /// Stable identity and dwell start for delayed drag-hover tab activation.
    /// This lets an active source tab expose another page before it is dropped
    /// into that page, without turning a quick reorder gesture into a switch.
    pub tab_drag_hover_session_id: Option<String>,
    pub tab_drag_hover_started_at: Option<std::time::Instant>,
    /// Stable identity of the tab that was active when a tab drag began.
    /// Hover activation is only a preview: cancellation, an invalid drop, or
    /// loss of window focus restores this tab even if indices moved meanwhile.
    pub(crate) tab_drag_origin_history: Option<crate::session_manager::SessionFocusHistory>,
    /// 拖拽起点在拖拽方向上的坐标:顶部栏取 x,侧边栏取 y。两处列表现在可以
    /// 同帧显示,所以必须配合 [`Self::tab_drag_origin`] 才有意义。
    pub drag_start_pos: Option<f32>,
    /// 哪个列表拥有当前的 tab 拖拽。Top 模式下顶部 tab 栏与侧边栏 Sessions
    /// 列表并存,若不区分来源,一次横向拖拽会被纵向列表按 y 轴误判成重排。
    pub tab_drag_origin: Option<TabDragOrigin>,
    pub(crate) sidebar_drag_escape_held: bool,
    pub current_mouse_x: f32,
    pub tab_scroll_offset: f32,
    /// Rename text is bound to stable tab membership, resolved again at commit.
    /// Benign index shifts preserve it; changed or vanished groups cancel it.
    pub renaming_tab: Option<super::tabs::TabRenameDraft>,

    // Search state
    pub search_state: search::SearchState,
    pub(crate) find_query_focus_id: Option<eframe::egui::Id>,
    /// Apply navigation following a same-frame edit once TextEdit has run.
    pub(crate) deferred_find: Vec<super::input::DeferredFind>,

    // File-tree sidebar
    pub sidebar: sidebar::Sidebar,
    pub local_preview_panel: crate::local_preview_panel::LocalPreviewPanel,
    #[cfg(unix)]
    pub(crate) codex_ide_panel: crate::codex_ide_panel::Panel,
    #[cfg(unix)]
    pub(crate) notebook_panel: crate::notebook::Panel,
    pub(crate) reference_inspector: ReferenceInspectorState,
    /// 文件树名称输入对话框（New File / New Folder / Rename）。
    pub sidebar_name_dialog: Option<crate::FsNameDialog>,
    /// 文件树删除确认对话框。
    pub sidebar_delete_dialog: Option<crate::FsDeleteDialog>,
    /// 上一帧 Files 视图的面板矩形（raw_input_hook 据此把落在侧边栏的
    /// OS 拖放留给 egui，而不是按图片拖进终端）。非 Files 视图/隐藏时为 None。
    pub sidebar_drop_rect: Option<egui::Rect>,
    pub(crate) files_tree_keyboard_scope: Option<crate::FilesTreeKeyboardScope>,
    pub(crate) files_tree_keys: smallvec::SmallVec<[crate::FilesTreeKey; 4]>,
    /// 最近一次指针位置（拖放帧不一定带 PointerMoved，按帧缓存）。
    pub last_pointer_pos: Option<egui::Pos2>,
    /// Single-flight observer/probe state for hand-launched interactive SSH.
    /// The tree itself remains untouched until this state yields a fully gated
    /// successful result.
    pub(crate) ssh_files_follow: crate::ssh_files_follow::State,
    /// Monotonic authority for the actually active terminal session. Unlike
    /// sampled `/proc` observations, this advances synchronously on every real
    /// activation so an A -> B -> A focus ABA between frames cannot validate a
    /// probe that was staged under the first A.
    pub(crate) active_session_epoch: u64,

    // Semantic command timeline sidebar
    pub command_sidebar: CommandSidebarState,

    // Experimental provider-neutral task dashboard
    pub task_sidebar: crate::app::tasks::TaskSidebarState,
    pub(crate) agent_sessions: super::agent_sessions::AgentSessionsState,

    /// Block mode 当前选中的命令块范围。范围持有 session、固定 anchor、
    /// active edge 与 terminal-order ids；record 被淘汰或 session 关闭时一律
    /// 按“无选中”处理（绝不 panic）。真实键盘输入送往 PTY 时清空。
    pub(crate) block_review: Option<super::block_review::BlockReview>,
    pub(crate) reading_history: super::block_review::ReadingHistory,
    pub block_selection: Option<crate::block_mode::BlockSelection>,
    /// Manual user preference. Immersive programs still auto-hide until they exit.
    pub(crate) block_bar_user_hidden: bool,

    /// `block:search` 跨块搜索选择器（palette 式浮层）。打开期间拥有键盘
    /// 输入,终端事件被拦截,因此不会顺带清掉 block_selection。
    pub block_search: crate::block_search::BlockSearchState,

    /// Runtime bookmarks keyed by stable session and terminal-owned monotonic
    /// record sequence, not mutable tab/pane indices or PTY-controlled ids.
    pub block_bookmarks: crate::block_search::BlockBookmarkState,

    /// In-flight whole-session block export worker (frost 的
    /// `block_export_in_flight` 对应物;同一时刻只允许一个导出任务).
    pub pending_session_export: Option<crate::block_export::PendingSessionExport>,

    // Find & Replace (operates on selection)
    pub search_replace_panel: search_replace_panel::SearchReplacePanel,

    // Link detection
    pub link_detector: link::LinkDetector,
    pub hovered_link: Option<link::Link>,
    /// Ctrl-only link activation is captured at primary-button press. The
    /// stable target survives modifier release; pointer drag cancels it rather
    /// than retargeting to whatever happens to be hovered at button-up.
    pub pending_link_activation: Option<PendingLinkActivation>,
    pub cached_links: Vec<link::Link>,
    pub cached_links_projection_key: Option<crate::terminal::ProjectionCacheKey>,
    /// Cache identity must follow the terminal object, not a reusable session
    /// vector index. A closed tab can be replaced at the same index with the
    /// same grid version and scroll offset.
    pub cached_links_terminal_ptr: usize,

    // Keybindings
    pub keybindings: keybindings::KeyBindings,
    /// Keep a dispatched recent-tab chord owned when its modifiers lift first.
    pub(crate) held_recent_tab_key: Option<egui::Key>,
    /// Own the switcher's physical key through modifier release and repeat.
    pub(crate) held_tab_switcher_key: Option<egui::Key>,

    // Command palette
    pub command_palette: command_palette::CommandPalette,
    pub(crate) palette_shortcuts: super::rendering::PaletteShortcuts,

    /// 历史命令选择器（Ctrl+Shift+H）。后台加载家族共享 JSONL 索引的有界
    /// 尾部；Enter 只回填打开时的原始终端，绝不执行。
    pub history_picker: Option<crate::history_picker::HistoryPickerState>,
    pub history_library:
        jterm_core::workflows::BackgroundRefresh<crate::history_picker::HistoryLibrary>,
    /// Own a confirming physical Enter until release, even after recall closes.
    pub prompt_fill_enter_latch: super::input::PromptFillEnterLatch,
    /// Passive state survives modal dispatch so pointer fills can claim Enter.
    pub prompt_fill_enter_down: bool,
    pub native_enter_ownership: crate::native_enter::NativeEnterOwnership,
    pub terminal_ime: crate::terminal_ime::Ownership,
    pub frame_ime_owner: Option<crate::terminal_ime::Owner>,
    pub ime_origin_terminal:
        Option<std::sync::Arc<parking_lot::Mutex<crate::terminal::TerminalState>>>,

    /// 工作流选择器（Ctrl+Shift+M，anvil/forge 的 workflows）。打开后异步加载
    /// 有界目录扫描；Enter 对无参数工作流直接回填提示符，有参数则打开填写
    /// 对话框（`workflow_args`）。两者都为 `None` 表示浮层未打开。
    pub workflow_picker: Option<crate::workflow_picker::WorkflowPickerState>,
    /// 工作流参数填写对话框。只与 `workflow_picker` 同时存在；提交成功后两者
    /// 一起关闭。
    pub workflow_args: Option<crate::workflow_picker::WorkflowArgsState>,
    /// Keep one refresh owner across closing/reopening the picker: slow disks
    /// must not accumulate one detached worker for every open gesture.
    pub workflow_library: jterm_core::workflows::BackgroundRefresh<crate::workflows::LibraryScan>,
    /// Paths refused by the last workflow scan. The picker refreshes on every
    /// open, but an unchanged broken file should not raise the same toast each
    /// time; a newly broken or fixed path changes this snapshot.
    pub workflow_refusals: Vec<std::path::PathBuf>,

    // Force resize flag for new sessions
    pub force_resize_session: bool,

    // Theme system
    pub current_theme: crate::theme::Theme,

    /// Split panes, owned per tab. Panes live and die with their tab; the tab
    /// bar renders one entry per tab, never one per pane.
    pub tabs: crate::tab_manager::TabManager,

    // Pane renderers (one per pane)
    pub pane_renderers: Vec<TerminalRenderer>,

    // Divider drag state
    pub dragging_divider: Option<layout::DividerId>,

    /// Cached per-pane header status (title / cwd / running command).
    pub pane_status_cache: crate::pane_header::PaneStatusCache,

    /// Cached per-session git branch/dirty strip. Refreshed on anvil's
    /// triggers (new session, cwd change, command finished), never per frame.
    pub git_strip_cache: crate::pane_header::GitStripCache,

    /// In-flight header drag used to rearrange panes.
    pub pane_drag: Option<PaneDrag>,

    /// Tab-bar regions registered earlier in the current frame. Central pane
    /// rendering runs after top/sidebar bars and consumes these regions when a
    /// split-pane header is released over a bar.
    pub tab_bar_drop_rects: Vec<egui::Rect>,

    // Help panel
    pub help_panel: help::HelpPanel,
    pub remote_picker: crate::remote_picker::RemotePicker,
    pub(crate) remote_desktop: Option<crate::remote_desktop::Panel>,

    // Config panel
    pub config_panel: config_panel::ConfigPanel,
    pub(crate) organism: crate::organism_ui::OrganismHost,

    // Debug overlay panel
    pub debug_panel: debug_panel::DebugPanel,

    // AI agent panel (per-command approval agent over jterm_core)
    pub agent_panel: crate::agent_panel::AgentPanel,
    /// Review-first correction offers for narrowly classified failed commands
    /// (anvil/forge `command_correction` parity). Inert while AI is disabled.
    pub command_correction: crate::command_correction::CorrectionMonitor,
    /// Persistent AI chats library (anvil `ai_panel`/`ai_chat_store` parity):
    /// named conversations persisted at ~/.config/ember/ai_chats.json.
    /// Read-only chat surface — replies are displayed, never executed.
    pub ai_chat_panel: crate::ai_chat_panel::AiChatPanel,
    /// In-flight palette `?` natural-language command suggestion (anvil's
    /// `ai_palette_ops`). The generated command is insert-for-review only.
    pub ai_command_suggestion: Option<crate::ai_command_suggestion::AiCommandSuggestion>,
    /// Native, read-only Git review surface requested by a structured Agent
    /// task. Git probes run on its bounded background worker.
    pub agent_diff: crate::agent::AgentDiffPanel,
    /// Provider-neutral task registry. Agent PTYs are associated by stable
    /// session ID rather than by their mutable tab/pane indices.
    pub task_manager: crate::agent::TaskManager,
    /// Owns live provider-native app-server workers and their bounded views.
    /// This state is process-local and is never included in session
    /// persistence; every child is cancelled and reaped during shutdown.
    pub agent_runtime: crate::agent::AgentRuntimeManager,
    #[cfg(target_os = "linux")]
    pub(crate) workspace_wake: Option<crate::workspace_wake::WorkspaceWake>,
    /// Background "is a newer jsh published?" check and the offer it produced.
    pub jsh_notice: crate::jsh_ui::JshNotice,

    // Config system
    pub config: config::Config,
    pub config_save_pending: bool,
    pub config_save_retry: super::window::ConfigSaveRetry,
    pub config_save_deadline: std::time::Instant,

    // Session persistence
    pub session_save_pending: bool,
    pub session_save_deadline: std::time::Instant,
    /// A corrupt snapshot that could not be moved aside must never be
    /// overwritten by the fresh fallback session on debounce or Drop.
    pub session_persistence_blocked: bool,
    pub session_recovery: Option<crate::session_recovery::SessionRecovery>,
    pub pane_history: crate::completed_history::PaneHistory,

    /// A failed UI-history load/save pauses retries and keeps its recovery
    /// notice visible after ordinary transient status messages expire.
    pub ui_history_persistence: crate::history_persistence::UiHistoryPersistence,

    // Lock file to detect running instances
    pub _lock_file: Option<std::sync::Arc<crate::session_persistence::InstanceLock>>,

    // 鼠标报告模式下的滚轮累积器
    pub mouse_line_wheel: jterm_core::wheel::WheelAccumulator,
    /// Point-unit app-mouse wheel remainder, in cell-row units
    /// (`delta.y / line_height`). Kept separate from `mouse_line_wheel`.
    pub mouse_point_wheel: jterm_core::wheel::WheelAccumulator,
    /// Last `is_alt_buffer()` seen while app-mouse was live. Changing
    /// screens drops leftover line/point wheel remainder so vim cannot
    /// inherit a fraction from the shell (and vice versa).
    pub mouse_wheel_alt_screen: Option<bool>,
    pub mouse_wheel_alt_modifier: Option<bool>,
    pub mouse_wheel_session_id: Option<String>,
    /// Line/point remainder for DECSET 1007 alternate-scroll cursor keys.
    /// Kept off the app-mouse accumulators so a vim session cannot inherit
    /// a leftover fraction from htop's mouse reports.
    pub alternate_scroll_wheel: crate::alternate_scroll::AlternateScrollWheel,
    /// Stable session identity and routing decision for the current drag.
    pub terminal_mouse_capture: Option<TerminalMouseCapture>,
    pub(crate) last_terminal_mouse_motion: Option<(String, super::mouse::MouseMotion)>,

    /// Raw Ctrl+wheel samples routed using the current painted regions.
    pub font_zoom: crate::font_zoom::FontZoom,

    // 每帧事件缓存，避免多次克隆
    pub frame_events: Vec<egui::Event>,
    pub(crate) frame_keyboard: crate::native_keypad::FrameKeyboard,
    /// Root pass whose terminal output reached the widget during opt-in tracing.
    pub(crate) terminal_trace_prepared_pass: Option<u64>,
    pub(crate) kitty_keyboard: crate::native_keypad::KittyKeyboardState,

    /// Matches V presses (including semantic text-paste events) with releases
    /// that may arrive in a later raw-input batch.
    pub paste_key_state: PasteKeyState,

    // 键盘输入缓冲区，复用以减少内存分配
    pub keyboard_input_buffer: Vec<u8>,

    // 自适应帧预算：根据帧时间动态调整每帧处理的字节数
    pub adaptive_frame_budget: usize,
    /// One poll's scheduling hint, retired on every foreground change.
    pub(crate) backlogged_frame: Option<super::rendering::BackloggedFrame>,
    pub(crate) output_redraw: Option<super::output_redraw::OutputRedraw>,

    // Config hot-reload
    pub config_last_check: std::time::Instant,

    // Smooth scrolling
    pub smooth_scroll_velocity: f32,
    pub smooth_scroll_pixel_offset: f32,

    /// Holds a paste payload waiting for user confirmation. Populated by the
    /// paste handlers when `jterm_core::pty_input::should_confirm` returns true
    /// for the clipboard's classification; cleared by the modal renderer on
    /// confirm/cancel.
    pub pending_paste_confirm: Option<PendingPasteConfirm>,

    /// 粘贴确认对话框里"不再询问"复选框的临时状态(跨帧保留,直到对话框关闭)。
    pub paste_dont_ask_again: bool,

    /// Global rate limit for OSC 9/777. The queue inside each terminal is
    /// bounded, but draining it every frame without a time budget still lets
    /// untrusted PTY output fork hundreds of `notify-send` processes.
    pub notification_tx: Option<crossbeam_channel::Sender<crate::DesktopNotification>>,
    pub notification_window_started: std::time::Instant,
    pub notifications_in_window: usize,
}

impl TerminalApp {
    pub(crate) fn bump_active_session_epoch(&mut self) {
        self.codex_file = Default::default();
        self.cancel_terminal_ime();
        self.backlogged_frame = None;
        if let Some(redraw) = &mut self.output_redraw {
            *redraw = Default::default();
        }
        self.active_session_epoch = self.active_session_epoch.wrapping_add(1);
        if self.active_session_epoch == 0 {
            self.active_session_epoch = 1;
        }
    }

    /// 设置短暂的状态提示(默认 2.5 秒后自动隐藏)。多次调用会重置计时器。
    /// 主线程的所有反馈消息(分屏、跳转命令、复制等)都应走这里,避免再
    /// 出现"写了 status_message 却没人显示"的悄悄丢弃。
    pub fn set_status<S: Into<String>>(&mut self, msg: S) {
        self.set_status_for(msg, std::time::Duration::from_millis(2500));
    }

    pub fn set_status_for<S: Into<String>>(&mut self, msg: S, dur: std::time::Duration) {
        self.status_message = crate::review_text::bound_toast_text(msg.into());
        self.status_expires_at = Some(std::time::Instant::now() + dur);
    }

    /// 取当前应当显示的提示(若仍在有效期);到期则清空。
    pub fn current_status_for_display(&mut self) -> Option<&str> {
        if let Some(deadline) = self.status_expires_at {
            if std::time::Instant::now() >= deadline {
                self.status_message.clear();
                self.status_expires_at = None;
            }
        }
        if self.status_message.is_empty() {
            self.ui_history_persistence.notice()
        } else {
            Some(self.status_message.as_str())
        }
    }
}
