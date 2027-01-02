// Tab management module

use super::commands::CommandTarget;
use super::state::{TabDragOrigin, TerminalApp};
use crate::session_manager::SessionFocusHistory;
use crate::tab_manager::TabFlags;
use crate::theme::ThemeExt as _;
use eframe::egui;

const TAB_DRAG_HOVER_ACTIVATE_DELAY: std::time::Duration = std::time::Duration::from_millis(450);

/// Keep the final touch coordinate for the release frame: egui emits
/// `PointerGone` after touch End, clearing hover/latest position while retaining
/// `interact_pos` until the pass finishes.
pub(crate) fn workspace_drag_pointer_pos(
    interact_pos: Option<egui::Pos2>,
    hover_pos: Option<egui::Pos2>,
) -> Option<egui::Pos2> {
    interact_pos.or(hover_pos)
}

/// A sidebar drag owns its Escape press through release, even after the drag
/// is cleared. Pointer and key edges can share one native input batch.
pub(crate) fn consume_sidebar_drag_escape(
    events: &mut Vec<egui::Event>,
    mut drag_in_progress: bool,
    escape_held: &mut bool,
) -> bool {
    if !drag_in_progress && !*escape_held {
        return false;
    }
    let mut cancelled = false;
    events.retain(|event| match event {
        egui::Event::WindowFocused(false) => {
            drag_in_progress = false;
            *escape_held = false;
            true
        }
        egui::Event::PointerButton {
            button: egui::PointerButton::Primary,
            pressed: false,
            ..
        }
        | egui::Event::PointerGone => {
            drag_in_progress = false;
            true
        }
        egui::Event::Key {
            key: egui::Key::Escape,
            pressed,
            ..
        } if *escape_held => {
            *escape_held = *pressed;
            false
        }
        egui::Event::Key {
            key: egui::Key::Escape,
            pressed: true,
            ..
        } if drag_in_progress => {
            cancelled = true;
            drag_in_progress = false;
            *escape_held = true;
            false
        }
        _ => true,
    });
    cancelled
}

/// Whether either UI representation of the logical block selection belongs
/// to `session_id`. Normal selection paths update both fields together, but
/// close must also clean up a pre-existing or otherwise divergent half.
fn block_or_sidebar_selection_targets_session(
    block_selection: Option<&crate::block_mode::BlockSelection>,
    sidebar_selection: Option<&CommandTarget>,
    session_id: &str,
) -> bool {
    block_selection.is_some_and(|selection| selection.session_id == session_id)
        || sidebar_selection.is_some_and(|target| target.session_id == session_id)
}

/// 侧边栏标签列表一行所需的全部信息,渲染前一次性算好。行渲染闭包内不能
/// 再读 self(它已经被可变借用),所以标题/未读/标记都先落到这里。
struct SidebarTabInfo {
    index: usize,
    title: String,
    unseen: bool,
    flags: TabFlags,
}

/// 侧边栏标签右键菜单选中的操作。菜单闭包只记录意图,真正的状态变更在
/// 列表渲染结束后执行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarTabAction {
    NewTab,
    Duplicate(usize),
    #[cfg(target_os = "linux")]
    ManageSession(usize),
    #[cfg(target_os = "linux")]
    MirrorSession,
    Rename(usize),
    ToggleMarked(usize),
    TogglePinned(usize),
    TogglePrivateTitle(usize),
    Close(usize),
    CloseOthers(usize),
    CloseToRight(usize),
    CloseMarked,
    /// 配置里 `[[remote_hosts]]` 的序号。
    ConnectRemote(usize),
}

type TabMenuSnapshot = Vec<(Option<Vec<String>>, bool)>;

pub(crate) struct TabCloseRequest {
    members: Vec<Vec<String>>,
    description: &'static str,
}

impl TabCloseRequest {
    pub(super) fn tab_count(&self) -> usize {
        self.members.len()
    }

    fn resolve(&self, snapshot: &TabMenuSnapshot) -> Option<Vec<usize>> {
        if self.members.len() >= snapshot.len() {
            return None;
        }
        self.members
            .iter()
            .map(|members| resolve_tab_members(members, snapshot))
            .collect()
    }
}

struct RemoteMenuEntry {
    index: usize,
    label: String,
    widget_id: egui::Id,
    profile: jterm_core::jsh_remote::RemoteHostConfig,
}

fn remote_menu_widget_id(
    index: usize,
    host: &jterm_core::jsh_remote::RemoteHostConfig,
) -> egui::Id {
    // UI gesture identity only. Admission below compares the exact profile.
    egui::Id::new((
        "remote_profile_entry",
        index,
        &host.name,
        &host.host,
        &host.user,
        host.docker,
        &host.remote_shell,
        &host.session,
        &host.ssh_args,
        &host.deploy,
        &host.deploy_artifact,
    ))
}

fn remote_menu_entries(hosts: &[jterm_core::jsh_remote::RemoteHostConfig]) -> Vec<RemoteMenuEntry> {
    hosts
        .iter()
        .take(crate::config::MAX_REMOTE_HOSTS)
        .enumerate()
        .map(|(index, host)| {
            let mut label = crate::config::remote_host_display_name(host, index);
            if crate::config::validate_remote_host_at(hosts, index).is_err() {
                label.push_str(" (unavailable)");
            }
            RemoteMenuEntry {
                index,
                label,
                widget_id: remote_menu_widget_id(index, host),
                profile: host.clone(),
            }
        })
        .collect()
}

fn revalidate_remote_menu_action(
    action: SidebarTabAction,
    entries: &[RemoteMenuEntry],
    current: &[jterm_core::jsh_remote::RemoteHostConfig],
) -> Option<SidebarTabAction> {
    if let SidebarTabAction::ConnectRemote(index) = action {
        let captured = entries.iter().find(|entry| entry.index == index)?;
        if current.get(index) != Some(&captured.profile) {
            return None;
        }
    }
    Some(action)
}

#[derive(Clone)]
pub(crate) struct TabRenameDraft {
    opening: std::sync::Arc<()>,
    members: Vec<String>,
    text: String,
}

impl TabRenameDraft {
    fn same_opening(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.opening, &other.opening)
    }

    fn resolve(&self, snapshot: &TabMenuSnapshot) -> Option<usize> {
        let before = vec![(Some(self.members.clone()), false)];
        match revalidate_tab_menu_action(SidebarTabAction::Rename(0), &before, snapshot)? {
            SidebarTabAction::Rename(index) => Some(index),
            _ => None,
        }
    }
}

fn tab_menu_popup_id(surface: &str, identity: &Option<Vec<String>>) -> Option<egui::Id> {
    let members = identity.as_ref()?;
    (!members.is_empty() && members.iter().all(|id| !id.is_empty()))
        .then(|| egui::Id::new((surface, members)))
}

fn resolve_tab_members(members: &[String], snapshot: &TabMenuSnapshot) -> Option<usize> {
    if members.is_empty() || members.iter().any(String::is_empty) {
        return None;
    }
    let mut matches = snapshot
        .iter()
        .enumerate()
        .filter(|(_, item)| item.0.as_deref() == Some(members));
    let index = matches.next()?.0;
    matches.next().is_none().then_some(index)
}

fn revalidate_tab_menu_action(
    action: SidebarTabAction,
    before: &TabMenuSnapshot,
    after: &TabMenuSnapshot,
) -> Option<SidebarTabAction> {
    if let SidebarTabAction::CloseOthers(index) | SidebarTabAction::CloseToRight(index) = action {
        before.get(index)?;
    }
    match action {
        #[cfg(target_os = "linux")]
        SidebarTabAction::ManageSession(index) => {
            let members = before.get(index)?.0.as_deref()?;
            Some(SidebarTabAction::ManageSession(resolve_tab_members(
                members, after,
            )?))
        }
        SidebarTabAction::Close(index)
        | SidebarTabAction::Duplicate(index)
        | SidebarTabAction::Rename(index)
        | SidebarTabAction::ToggleMarked(index)
        | SidebarTabAction::TogglePinned(index)
        | SidebarTabAction::TogglePrivateTitle(index) => {
            let members = before.get(index)?.0.as_deref()?;
            let current = resolve_tab_members(members, after)?;
            Some(match action {
                SidebarTabAction::Close(_) => SidebarTabAction::Close(current),
                SidebarTabAction::Duplicate(_) => SidebarTabAction::Duplicate(current),
                SidebarTabAction::Rename(_) => SidebarTabAction::Rename(current),
                SidebarTabAction::ToggleMarked(_) => SidebarTabAction::ToggleMarked(current),
                SidebarTabAction::TogglePinned(_) => SidebarTabAction::TogglePinned(current),
                SidebarTabAction::TogglePrivateTitle(_) => {
                    SidebarTabAction::TogglePrivateTitle(current)
                }
                _ => unreachable!(),
            })
        }
        SidebarTabAction::CloseOthers(_)
        | SidebarTabAction::CloseToRight(_)
        | SidebarTabAction::CloseMarked => {
            // Bulk actions must not acquire new victims after the click.
            // Conservatively reject structural/order/marked-set changes.
            (before == after
                && before
                    .iter()
                    .all(|item| tab_menu_popup_id("validation", &item.0).is_some()))
            .then_some(action)
        }
        _ => Some(action),
    }
}

fn luminance(color: egui::Color32) -> f32 {
    let [r, g, b, _] = egui::Rgba::from(color.to_opaque()).to_array();
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

// A border accent may have too little contrast for small text, especially
// when the terminal theme and workspace chrome use different backgrounds.
pub(crate) fn editor_color(
    editor: Option<crate::jvide_heading::Heading<'_>>,
    visuals: &egui::Visuals,
    accent: egui::Color32,
    surface: egui::Color32,
) -> Option<egui::Color32> {
    use crate::jvide_heading::Emphasis;
    let ink = match editor?.emphasis()? {
        Emphasis::Unsaved => accent,
        Emphasis::Shell => visuals.strong_text_color(),
        Emphasis::Error => visuals.error_fg_color,
        Emphasis::Warning => visuals.warn_fg_color,
    };
    let bg = luminance(surface) + 0.05;
    let target = if bg / 0.05 >= 4.5 {
        egui::Color32::BLACK
    } else {
        egui::Color32::WHITE
    };
    for amount in [0.0, 0.2, 0.4, 0.6, 0.8] {
        let color = ink.lerp_to_gamma(target, amount);
        let fg = luminance(color) + 0.05;
        if fg.max(bg) / fg.min(bg) >= 4.5 {
            return Some(color);
        }
    }
    Some(target)
}

impl TerminalApp {
    fn validate_tab_rename(&mut self) -> Option<usize> {
        let index = self
            .renaming_tab
            .as_ref()
            .and_then(|draft| draft.resolve(&self.tab_menu_snapshot()));
        if index.is_none() {
            self.renaming_tab = None;
        }
        index
    }

    fn start_tab_rename(&mut self, members: Vec<String>) {
        let mut draft = TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members,
            text: String::new(),
        };
        let Some(index) = draft.resolve(&self.tab_menu_snapshot()) else {
            return;
        };
        draft.text = self
            .tab_display_session(index)
            .and_then(|index| self.session_manager.sessions().get(index))
            .map(|session| {
                session
                    .metadata
                    .custom_name
                    .clone()
                    .unwrap_or_else(|| Self::session_cwd_title(session))
            })
            .unwrap_or_default();
        self.renaming_tab = Some(draft);
    }

    fn commit_tab_rename(&mut self, draft: TabRenameDraft, text: String) {
        if !self
            .renaming_tab
            .as_ref()
            .is_some_and(|current| current.same_opening(&draft))
        {
            return;
        }
        self.renaming_tab = None;
        if let Some(index) = draft.resolve(&self.tab_menu_snapshot()) {
            self.apply_rename(index, text);
        }
    }

    fn cancel_tab_rename(&mut self, draft: &TabRenameDraft) {
        if self
            .renaming_tab
            .as_ref()
            .is_some_and(|current| current.same_opening(draft))
        {
            self.renaming_tab = None;
        }
    }

    fn tab_menu_snapshot(&self) -> TabMenuSnapshot {
        (0..self.tabs.len())
            .map(|index| {
                let members = self
                    .tabs
                    .sessions_in(index)
                    .into_iter()
                    .map(|session| {
                        self.session_manager
                            .sessions()
                            .get(session)
                            .map(|session| session.metadata.session_id.clone())
                    })
                    .collect::<Option<Vec<_>>>();
                (members, self.tabs.flags(index).marked)
            })
            .collect()
    }

    /// Drop the in-flight tab drag, but only if `origin` started it. The
    /// horizontal top bar and the vertical sidebar list share the drag fields
    /// and both run every frame in Top mode; the top bar draws first, so an
    /// unconditional reset there would swallow a sidebar drag before the
    /// sidebar ever sees the release.
    fn clear_tab_drag(&mut self, origin: TabDragOrigin) {
        if self.tab_drag_origin == Some(origin) {
            let before = self.reset_tab_drag_state();
            self.restore_tab_drag_origin(before);
        }
    }

    /// Finish a tab-bar interaction that deliberately selected a new tab.
    /// Unlike cancellation, this discards the hover-preview origin.
    fn finish_tab_drag(&mut self, origin: TabDragOrigin) {
        if self.tab_drag_origin == Some(origin) {
            let before = self.reset_tab_drag_state();
            self.session_manager.finish_focus_preview(before);
        }
    }

    fn reset_tab_drag_state(&mut self) -> Option<SessionFocusHistory> {
        self.dragging_tab = None;
        self.dragging_tab_session_id = None;
        self.tab_drag_pointer_origin = None;
        self.tab_drag_hover_session_id = None;
        self.tab_drag_hover_started_at = None;
        self.drag_start_pos = None;
        self.tab_drag_origin = None;
        self.tab_drag_origin_history.take()
    }

    fn restore_tab_drag_origin(&mut self, before: Option<SessionFocusHistory>) {
        let restore_tab = before
            .as_ref()
            .and_then(|history| self.session_manager.index_of(&history.origin))
            .and_then(|session_idx| self.tabs.tab_of_session(session_idx))
            .filter(|&tab_idx| tab_idx != self.tabs.active_index());
        if let Some(tab_idx) = restore_tab {
            self.preview_tab(tab_idx);
        }
        self.session_manager.finish_focus_preview(before);
    }

    pub(crate) fn finish_workspace_drag(&mut self) {
        let before = self.reset_tab_drag_state();
        self.session_manager.finish_focus_preview(before);
        self.pane_drag = None;
        self.dragging_divider = None;
    }

    fn begin_tab_drag(&mut self, tab_idx: usize, origin: TabDragOrigin, pointer: egui::Pos2) {
        let Some(session_id) = self
            .tab_display_session(tab_idx)
            .and_then(|session_idx| self.session_manager.sessions().get(session_idx))
            .map(|session| session.metadata.session_id.clone())
        else {
            return;
        };
        self.dragging_tab = Some(tab_idx);
        self.dragging_tab_session_id = Some(session_id);
        self.tab_drag_pointer_origin = Some(pointer);
        self.tab_drag_hover_session_id = None;
        self.tab_drag_hover_started_at = None;
        self.tab_drag_origin_history = self.session_manager.capture_focus_history();
        self.drag_start_pos = Some(match origin {
            TabDragOrigin::TopBar => pointer.x,
            TabDragOrigin::Sidebar => pointer.y,
        });
        self.tab_drag_origin = Some(origin);
    }

    /// Resolve the authoritative stable drag payload back to the tab that owns
    /// it now. A shell may exit and shift both vectors mid-drag, so callers must
    /// never use the cached `dragging_tab` index for a structural operation.
    pub(crate) fn resolved_dragging_tab(&self) -> Option<(usize, usize)> {
        let session_idx = self
            .dragging_tab_session_id
            .as_deref()
            .and_then(|session_id| self.session_manager.index_of(session_id))?;
        let tab_idx = self.tabs.tab_of_session(session_idx)?;
        Some((tab_idx, session_idx))
    }

    pub(crate) fn tab_drag_is_active(&self, ctx: &egui::Context) -> bool {
        let Some(_origin) = self.tab_drag_origin else {
            return false;
        };
        let Some(start) = self.tab_drag_pointer_origin else {
            return false;
        };
        let Some(pos) = ctx.input(|input| {
            workspace_drag_pointer_pos(input.pointer.interact_pos(), input.pointer.hover_pos())
        }) else {
            return false;
        };
        self.resolved_dragging_tab().is_some() && (pos - start).length() > 5.0
    }

    /// A deliberate dwell over another tab exposes that page while retaining
    /// the source's stable payload. Quick horizontal/vertical passes keep the
    /// existing reorder gesture and never switch pages.
    fn update_tab_drag_hover_target(&mut self, target_tab_idx: Option<usize>, ctx: &egui::Context) {
        let Some((source_tab_idx, _)) = self.resolved_dragging_tab() else {
            self.tab_drag_hover_session_id = None;
            self.tab_drag_hover_started_at = None;
            return;
        };
        let eligible_target = target_tab_idx.filter(|target| {
            *target != source_tab_idx
                && *target != self.tabs.active_index()
                && self.tabs.sessions_in(source_tab_idx).len() == 1
        });
        let target = eligible_target.and_then(|target_tab_idx| {
            self.tab_display_session(target_tab_idx)
                .and_then(|session_idx| self.session_manager.sessions().get(session_idx))
                .map(|session| (target_tab_idx, session.metadata.session_id.clone()))
        });
        let Some((target_tab_idx, target_session_id)) = target else {
            self.tab_drag_hover_session_id = None;
            self.tab_drag_hover_started_at = None;
            return;
        };

        if self.tab_drag_hover_session_id.as_deref() != Some(&target_session_id) {
            self.tab_drag_hover_session_id = Some(target_session_id);
            self.tab_drag_hover_started_at = Some(std::time::Instant::now());
            ctx.request_repaint_after(TAB_DRAG_HOVER_ACTIVATE_DELAY);
            return;
        }
        let Some(started_at) = self.tab_drag_hover_started_at else {
            self.tab_drag_hover_started_at = Some(std::time::Instant::now());
            ctx.request_repaint_after(TAB_DRAG_HOVER_ACTIVATE_DELAY);
            return;
        };
        let elapsed = started_at.elapsed();
        if elapsed >= TAB_DRAG_HOVER_ACTIVATE_DELAY {
            self.preview_tab(target_tab_idx);
        } else {
            ctx.request_repaint_after(TAB_DRAG_HOVER_ACTIVATE_DELAY - elapsed);
        }
    }

    pub(crate) fn clear_workspace_drag(&mut self) {
        let before = self.reset_tab_drag_state();
        self.pane_drag = None;
        self.dragging_divider = None;
        self.restore_tab_drag_origin(before);
    }

    /// 当前 tab 的窗格布局。所有分屏操作都作用在它上面,因此不会波及其他 tab。
    pub fn layout(&self) -> &crate::layout::LayoutManager {
        self.tabs.active_layout()
    }

    pub fn layout_mut(&mut self) -> &mut crate::layout::LayoutManager {
        self.tabs.active_layout_mut()
    }

    /// tab 的显示状态取自它当前选中的窗格:标题、重命名目标、活跃指示都跟着
    /// 选中窗格走,而不是跟着某个固定的"第一个"会话。
    pub fn tab_display_session(&self, tab_idx: usize) -> Option<usize> {
        self.tabs.focused_session_of(tab_idx)
    }

    fn tab_menu_target(&self, tab_idx: usize) -> Option<&crate::session::Session> {
        self.session_manager
            .sessions()
            .get(self.tab_display_session(tab_idx)?)
    }

    pub(crate) fn tab_switch_choices(&self) -> Vec<crate::tab_picker::TabChoice> {
        self.tab_menu_snapshot()
            .into_iter()
            .enumerate()
            .filter_map(|(index, (members, _))| {
                let flags = self.tabs.flags(index);
                crate::tab_picker::TabChoice::new(
                    index,
                    members?,
                    &self.tab_title(index),
                    flags.private_title,
                    flags.pinned,
                    flags.marked,
                    index == self.tabs.active_index(),
                )
            })
            .collect()
    }

    pub fn tab_title(&self, tab_idx: usize) -> String {
        if self.tabs.flags(tab_idx).private_title {
            return "Private".to_string();
        }
        self.tab_real_title(tab_idx)
    }

    pub(crate) fn tab_editor_heading<'a>(
        &self,
        index: usize,
        title: &'a str,
    ) -> Option<crate::jvide_heading::Heading<'a>> {
        if !title.starts_with("JVide ") || self.tabs.flags(index).private_title {
            return None;
        }
        let session = self
            .session_manager
            .sessions()
            .get(self.tab_display_session(index)?)?;
        let automatic = session
            .metadata
            .custom_name
            .as_deref()
            .is_none_or(str::is_empty);
        crate::jvide_heading::Heading::new(title, automatic)
    }

    /// The title behind the privacy mask, used only for explicit rename UI.
    fn tab_real_title(&self, tab_idx: usize) -> String {
        self.tab_display_session(tab_idx)
            .and_then(|idx| self.session_manager.sessions().get(idx))
            .map(|session| {
                if let Some(name) = session
                    .metadata
                    .custom_name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                {
                    return name.to_owned();
                }
                let cwd = {
                    let terminal = session.terminal.lock();
                    let reported = crate::jvide_title::for_display(&terminal.titles.window_title);
                    let title = jterm_core::title_bar::tab_label(reported, "");
                    if !title.is_empty() {
                        return title;
                    }
                    terminal.current_working_dir.clone()
                };
                let cwd = cwd.or_else(|| session.tab_process_cwd());
                let fallback = Self::format_session_cwd_title(cwd, &session.metadata.name);
                jterm_core::title_bar::tab_label("", &fallback)
            })
            .unwrap_or_default()
    }

    /// Include hidden siblings when the active tab is zoomed.
    pub fn tab_has_unseen_output(&self, tab_idx: usize) -> bool {
        self.tabs.has_unseen_output(tab_idx, |idx| {
            self.session_manager
                .sessions()
                .get(idx)
                .map(|session| session.metadata.unseen_output)
                .unwrap_or(false)
        })
    }

    /// Offscreen panes retain unseen output, including siblings hidden by zoom.
    pub fn refresh_unseen_flags_for_visible_panes(&mut self) {
        let visible_sessions = self.layout().visible_session_indices();
        self.session_manager.refresh_unseen_flags(&visible_sessions);
    }

    /// Retire outgoing canvas motion at the visibility transition itself.
    /// A -> B -> A can happen before any render pass observes B. Waiting for
    /// render_terminal_content to find hidden sessions would replay A's target.
    pub(super) fn select_tab_and_suspend_canvas(&mut self, tab_idx: usize) {
        if tab_idx < self.tabs.len() && tab_idx != self.tabs.active_index() {
            self.suspend_active_tab_canvas();
        }
        self.tabs.set_active(tab_idx);
    }

    fn suspend_active_tab_canvas(&mut self) {
        for session_idx in self.tabs.sessions_in(self.tabs.active_index()) {
            if let Some(session) = self.session_manager.sessions_mut().get_mut(session_idx) {
                session.transcript_canvas.suspend();
            }
        }
    }

    /// TabManager activates the new tab as part of insertion. Suspend the
    /// previous tab before that mutation, not later in activate_session.
    pub(crate) fn insert_tab_and_suspend_canvas(&mut self, session_idx: usize) -> usize {
        self.suspend_active_tab_canvas();
        self.tabs.insert_tab_after_active(session_idx)
    }

    /// 切换到某个 tab,并把键盘/剪贴板路由交给它当前选中的窗格。
    pub fn activate_tab(&mut self, tab_idx: usize) -> bool {
        if tab_idx >= self.tabs.len() {
            return false;
        }
        self.select_tab_and_suspend_canvas(tab_idx);
        let target = self.tabs.focused_session_of(tab_idx);
        if let Some(session_idx) = target {
            self.activate_session(session_idx);
        }
        self.force_resize_session = true;
        true
    }

    /// Route the preview through normal pane, canvas and Find synchronization.
    /// Preselecting it makes both activation calls a no-op for visit history.
    fn preview_tab(&mut self, tab_idx: usize) {
        if tab_idx < self.tabs.len() && tab_idx != self.tabs.active_index() {
            self.suspend_active_tab_canvas();
            self.tabs.preview(tab_idx);
        }
        self.activate_tab(tab_idx);
    }

    fn activate_tab_from_click(&mut self, tab_idx: usize) -> bool {
        if !self.activate_tab(tab_idx) {
            return false;
        }
        // A tab click changes Find's terminal. Automatic session switches
        // refresh the results without taking keyboard focus from another UI.
        if self.search_state.is_open {
            self.search_state.search_focused = true;
        }
        true
    }

    /// 关闭整个 tab:它的所有窗格连同背后的 shell 一起关掉。这正是 tab 拥有
    /// 窗格的意义——不会有孤儿 PTY 以隐藏会话的形式留在后台。
    /// 返回 false 表示这是最后一个 tab(调用方应转为关闭窗口)。
    pub fn close_tab_synced(&mut self, tab_idx: usize) -> bool {
        let vim9_targets = self.tabs.sessions_in(tab_idx);
        if self.request_vim9_close(&vim9_targets) {
            let members: Vec<_> = vim9_targets
                .iter()
                .filter_map(|&index| {
                    self.session_manager
                        .sessions()
                        .get(index)
                        .map(|s| s.metadata.session_id.clone())
                })
                .collect();
            if !self.vim9_pending_tab_closes.contains(&members) {
                self.vim9_pending_tab_closes.push(members);
            }
            return true;
        }
        if tab_idx >= self.tabs.len() || self.tabs.len() <= 1 {
            return false;
        }
        // Structural index changes invalidate every frame-local drag target.
        // Cancellation also restores any hover-previewed active tab first.
        self.clear_workspace_drag();
        let mut owned = self.tabs.sessions_in(tab_idx);
        // 先摘掉 tab,后续每次删除会话就只剩纯粹的索引平移;从大到小删除,
        // 保证还没处理的索引不会因为前面的删除而漂移。
        self.tabs.remove_tab(tab_idx);
        owned.sort_unstable_by(|a, b| b.cmp(a));
        for session_idx in owned {
            self.close_session_synced(session_idx);
        }
        self.sync_active_session_to_focused_pane();
        true
    }

    /// 关闭一个会话;若它是所属 tab 的最后一个窗格,则连整个 tab 一起关掉。
    /// shell 自行退出这类"会话消失但没人点关闭按钮"的路径都应该走这里,
    /// 否则那个 tab 会留下一个指向已删除会话的窗格。
    pub fn close_session_or_owning_tab(&mut self, session_idx: usize) -> bool {
        match self.tabs.tab_of_session(session_idx) {
            Some(tab_idx) if self.tabs.sessions_in(tab_idx).len() <= 1 => {
                self.close_tab_synced(tab_idx)
            }
            _ => {
                let closed = self.close_session_synced(session_idx);
                if closed {
                    self.sync_active_session_to_focused_pane();
                }
                closed
            }
        }
    }

    /// 新建 tab:创建一个会话,并让它成为新 tab 的唯一窗格。
    pub fn new_tab(&mut self) -> Option<usize> {
        let old_len = self.session_manager.len();
        let session_idx = self.create_session_with_current_config(None, None);
        if self.session_manager.len() == old_len {
            self.set_status("Failed to create session");
            return None;
        }
        let tab_idx = self.insert_tab_and_suspend_canvas(session_idx);
        self.activate_session(session_idx);
        self.force_resize_session = true;
        self.schedule_session_save();
        Some(tab_idx)
    }

    /// Explicit palette/binding choice affects only a successfully created tab.
    pub(crate) fn new_tab_with_mode(&mut self, mode: crate::config::TerminalMode) {
        if self.new_tab().is_some() {
            self.tabs.set_active_presentation(mode);
            self.sync_tab_presentation();
        }
    }

    /// 关闭指定会话,并同步修正分屏窗格保存的 session_idx,避免删除后索引错位。
    /// 返回是否真的关闭了会话。
    ///
    /// 只处理单个会话。若它是所属 tab 的最后一个窗格,请改用
    /// [`Self::close_tab_synced`],否则那个 tab 会留下指向已删除会话的窗格。
    pub fn close_session_synced(&mut self, index: usize) -> bool {
        if self.request_vim9_close(&[index]) {
            return false;
        }
        if index >= self.session_manager.len() || self.session_manager.len() <= 1 {
            return false;
        }
        let active_session_before = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| session.metadata.session_id.clone());
        let removed_session_id = self
            .session_manager
            .sessions()
            .get(index)
            .map(|session| session.metadata.session_id.clone());
        self.clear_workspace_drag();
        if !self.session_manager.close_session(index) {
            return false;
        }
        let active_session_after = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(|session| session.metadata.session_id.clone());
        if active_session_before != active_session_after {
            self.bump_active_session_epoch();
        }
        if let Some(session_id) = removed_session_id.as_deref() {
            if self.pane_close_confirmation.as_deref() == Some(session_id) {
                self.pane_close_confirmation = None;
            }
            self.task_manager.handle_terminal_session_closed(session_id);
            self.block_bookmarks.remove_session(session_id);
            self.command_correction.remove_session(session_id);
            // A suggestion bound to a closed terminal can never be inserted;
            // dropping it cancels any in-flight worker (anvil's
            // close_command_suggestion_for_pane).
            if self
                .ai_command_suggestion
                .as_ref()
                .is_some_and(|suggestion| suggestion.session_id() == session_id)
            {
                self.ai_command_suggestion = None;
            }
        }
        if self
            .pending_paste_confirm
            .as_ref()
            .map(|pending| &pending.session_id)
            == removed_session_id.as_ref()
        {
            self.cancel_pending_paste();
        }
        if self
            .terminal_mouse_capture
            .as_ref()
            .map(|capture| &capture.session_id)
            == removed_session_id.as_ref()
        {
            self.terminal_mouse_capture = None;
            self.last_terminal_mouse_motion = None;
        }
        if removed_session_id.as_deref().is_some_and(|session_id| {
            block_or_sidebar_selection_targets_session(
                self.block_selection.as_ref(),
                self.command_sidebar.selected.as_ref(),
                session_id,
            )
        }) {
            self.clear_block_selection();
        }
        self.tabs.on_session_removed(index);
        self.validate_tab_rename();
        self.force_resize_session = true;
        if self.search_state.is_open {
            self.refresh_search_matches();
        }
        true
    }

    /// 重排 tab。tab 顺序是 UI 概念,底层会话向量不动——会话现在归 tab 所有,
    /// 拖动一个 tab 不应该重排别的 tab 里的窗格。
    pub fn reorder_tabs(&mut self, from_idx: usize, to_idx: usize) {
        if from_idx == to_idx || from_idx >= self.tabs.len() || to_idx >= self.tabs.len() {
            return;
        }
        self.tabs.reorder(from_idx, to_idx);
        self.validate_tab_rename();
    }

    /// 会话标题:用户双击重命名设置的 custom_name 优先;否则用 shell 当前工作
    /// 目录(对 HOME 做 ~ 缩写);最后回退到会话名。
    pub fn session_cwd_title(session: &crate::session::Session) -> String {
        if let Some(ref custom) = session.metadata.custom_name {
            if !custom.is_empty() {
                return custom.clone();
            }
        }
        let pid = session.get_shell_pid();
        let reported_cwd = session.terminal.lock().current_working_dir.clone();
        let cwd = reported_cwd.or_else(|| jterm_core::process::process_cwd(pid));
        Self::format_session_cwd_title(cwd, &session.metadata.name)
    }

    fn format_session_cwd_title(cwd: Option<String>, fallback: &str) -> String {
        cwd.map(|cwd| {
            if let Ok(home) = std::env::var("HOME") {
                if cwd == home {
                    "~".to_string()
                } else if let Some(rest) =
                    cwd.strip_prefix(&home).filter(|rest| rest.starts_with('/'))
                {
                    format!("~{}", rest)
                } else {
                    cwd
                }
            } else {
                cwd
            }
        })
        .unwrap_or_else(|| fallback.to_owned())
    }

    pub(super) fn sidebar_follow_active_session(&self, ui: &egui::Ui) -> bool {
        if self.dragging_tab_session_id.is_some()
            || self.pane_drag.is_some()
            || self.ai_chat_panel.is_open
            || self.agent_sessions.workspace_task.is_some()
        {
            return false;
        }
        let Some(session) = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
        else {
            return false;
        };
        let visible_selection = (
            egui::Id::new((&session.metadata.session_id, self.tabs.active_index())),
            ui.clip_rect().size(),
            self.config.effective_ui_font_size(),
        );
        ui.ctx().data_mut(|data| {
            let id = egui::Id::new("sidebar-follow-active-terminal");
            let previous = data.get_temp::<(egui::Id, egui::Vec2, f32)>(id);
            if previous == Some(visible_selection) {
                return false;
            }
            data.insert_temp(id, visible_selection);
            previous.is_some() || self.tabs.active_index() != 0
        })
    }

    /// 在侧边栏内以垂直列表渲染会话标签(Sidebar tab 模式)。
    /// 与顶部 tab bar 行为对齐:支持按住 5px 阈值后竖向拖拽重排,松开时插入到目标行位置。
    /// 右键任意一行打开标签页操作菜单(与 anvil/forge 的侧边栏标签右键菜单同款)。
    // Used when Agent Workspace navigation is disabled.
    pub fn render_sidebar_sessions(&mut self, ui: &mut egui::Ui) {
        self.refresh_unseen_flags_for_visible_panes();
        let menu_snapshot = self.tab_menu_snapshot();
        let renaming_index = self.validate_tab_rename();
        let active = self.tabs.active_index();
        let reveal_active = self.sidebar_follow_active_session(ui);
        let infos: Vec<SidebarTabInfo> = (0..self.tabs.len())
            .map(|i| SidebarTabInfo {
                index: i,
                title: self.tab_title(i),
                unseen: self.tab_has_unseen_output(i),
                flags: self.tabs.flags(i),
            })
            .collect();
        let multi = infos.len() > 1;
        // 右键菜单只读这些预先算好的值,菜单闭包内不再碰 self,避免与列表
        // 渲染闭包争借用。
        let marked_count = infos.iter().filter(|info| info.flags.marked).count();
        let remote_entries = remote_menu_entries(&self.config.remote_hosts);

        let mut switch_to: Option<usize> = None;
        let mut close_idx: Option<usize> = None;
        let mut new_session = false;
        let mut reorder: Option<(usize, usize)> = None;
        let mut begin_rename: Option<Vec<String>> = None;
        let mut menu_action: Option<SidebarTabAction> = None;
        // 提交/取消重命名需要在循环外处理,这里只收集事件,避免与 self 借用冲突。
        let mut commit_rename: Option<(TabRenameDraft, String)> = None;
        let mut cancel_rename: Option<TabRenameDraft> = None;

        // 拖拽阈值与顶部 tab bar 保持一致(5px),用 y 轴判断。Top 模式下顶部
        // tab 栏与本列表同帧存在且共享拖拽字段,所以只认本列表发起的拖拽。
        let ctx = ui.ctx().clone();
        let pointer_pos = ctx.input(|i| i.pointer.latest_pos());
        let drag_pointer_pos = ctx
            .input(|i| workspace_drag_pointer_pos(i.pointer.interact_pos(), i.pointer.hover_pos()));
        let primary_press = (self.dragging_tab_session_id.is_none() && self.pane_drag.is_none())
            .then(|| ctx.input(super::rendering::workspace_primary_press))
            .flatten();
        // The whole Sessions body is the vertical tab bar: a promoted pane may
        // land on an existing row or on its blank area below the rows.
        let sidebar_tab_bar_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let owns_drag = self.tab_drag_origin == Some(TabDragOrigin::Sidebar);
        let resolved_dragging_tab = owns_drag
            .then(|| self.resolved_dragging_tab().map(|(tab_idx, _)| tab_idx))
            .flatten();
        if owns_drag {
            self.dragging_tab = resolved_dragging_tab;
        }
        let is_actually_dragging = owns_drag && self.tab_drag_is_active(&ctx);

        // 收集本帧每行的矩形,渲染后用于命中检测/插入指示线
        let mut row_rects: Vec<(usize, egui::Rect)> = Vec::with_capacity(infos.len());

        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let row_h = ui.spacing().interact_size.y;
                for info in &infos {
                    let SidebarTabInfo {
                        index: i,
                        title,
                        unseen,
                        flags,
                    } = info;
                    let is_active = *i == active;
                    let is_dragging_this = self.dragging_tab == Some(*i);
                    let is_renaming_this = renaming_index == Some(*i);
                    let row_rect = egui::Rect::from_min_size(
                        ui.cursor().min,
                        egui::vec2(ui.available_width(), row_h),
                    );
                    let row_hovered = pointer_pos.map(|p| row_rect.contains(p)).unwrap_or(false);
                    let row_resp = ui.horizontal(|ui| {
                        ui.set_min_height(row_h);
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if multi {
                                if row_hovered {
                                    let close_resp = ui
                                        .add_sized([row_h, row_h], egui::Button::new("✕").small())
                                        .on_hover_text("Close tab (including its splits)");
                                    if close_resp.clicked() {
                                        close_idx = Some(*i);
                                    }
                                } else {
                                    ui.add_space(row_h);
                                }
                            }
                            if is_renaming_this {
                                // 重命名输入框:取出当前 buf,绘制 TextEdit,事件落入 commit/cancel
                                let mut buf = crate::session_persistence::bound_tab_title_draft(
                                    self.renaming_tab
                                        .as_ref()
                                        .map(|draft| draft.text.clone())
                                        .unwrap_or_default(),
                                );
                                let rename_id = egui::Id::new((
                                    "sidebar_tab_rename",
                                    self.renaming_tab.as_ref().map(|draft| &draft.members),
                                ));
                                let edit = egui::TextEdit::singleline(&mut buf)
                                    .id(rename_id)
                                    .desired_width(ui.available_width())
                                    .hint_text("(empty = clear custom name)");
                                let r = ui.add_sized([ui.available_width(), row_h], edit);
                                r.request_focus();
                                buf = crate::session_persistence::bound_tab_title_draft(buf);
                                // 同步回 self
                                if let Some(draft) = &mut self.renaming_tab {
                                    draft.text = buf.clone();
                                }
                                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                                let lost_focus = r.lost_focus() && !enter && !esc;
                                if enter {
                                    commit_rename =
                                        self.renaming_tab.clone().map(|draft| (draft, buf));
                                } else if esc || lost_focus {
                                    cancel_rename = self.renaming_tab.clone();
                                }
                            } else {
                                // 后台 tab 有未查看输出时用圆点提醒;固定/标记
                                // 各占一个前缀符号,与 anvil 的 tab-pinned /
                                // tab-marked 样式同义。
                                let marker = if *unseen { "•" } else { " " };
                                let pin = if flags.pinned { "◆" } else { "" };
                                let mark = if flags.marked { "★" } else { "" };
                                // 拖拽中的源 tab 略微淡化
                                let dim = is_dragging_this && is_actually_dragging;
                                let room =
                                    ui.available_width() - 2.0 * ui.spacing().button_padding.x;
                                let editor = self.tab_editor_heading(*i, title);
                                let compact = editor.map(|heading| {
                                    heading.compact(|label| {
                                        ui.painter()
                                            .layout_no_wrap(
                                                format!("{marker}{pin}{mark} {label}"),
                                                egui::TextStyle::Button.resolve(ui.style()),
                                                ui.visuals().text_color(),
                                            )
                                            .size()
                                            .x
                                            <= room
                                    })
                                });
                                let display = compact.as_deref().unwrap_or(title);
                                let btn = egui::Button::selectable(
                                    is_active,
                                    egui::RichText::new(format!("{marker}{pin}{mark} {display}"))
                                        .color(if dim {
                                            ui.visuals().weak_text_color()
                                        } else if let Some(color) = editor_color(
                                            editor,
                                            ui.visuals(),
                                            crate::theme::Theme::rgb_to_color32(
                                                self.renderer.theme.tabbar.active_border,
                                            ),
                                            if is_active {
                                                ui.visuals().selection.bg_fill
                                            } else {
                                                ui.visuals().panel_fill
                                            },
                                        ) {
                                            color
                                        } else if is_active || flags.marked {
                                            ui.visuals().strong_text_color()
                                        } else {
                                            ui.visuals().text_color()
                                        }),
                                )
                                .truncate()
                                .sense(egui::Sense::click_and_drag());
                                // 这个按钮是右键菜单的宿主,菜单挂在它的 id 上。
                                // 自动 id 是「本行第几个控件」推导出来的,而它前面
                                // 的关闭按钮只在悬停时存在:指针一移向刚弹出的菜单,
                                // 关闭按钮消失、id 改变,egui 就连同菜单一起丢掉,
                                // 表现为菜单还没走到就自己关了。固定的 id 作用域让
                                // 宿主 id 与悬停状态无关。
                                let resp = ui
                                    .push_id(("sidebar-tab", *i), |ui| {
                                        ui.add_sized([ui.available_width(), row_h], btn)
                                    })
                                    .inner
                                    .on_hover_text(format!(
                                        "{}\n{}",
                                        editor.map_or_else(|| title.clone(), |h| h.tooltip()),
                                        Self::sidebar_tab_tooltip(*flags)
                                    ));
                                if let Some(heading) = editor {
                                    // Keep the button's existing action and selected state.
                                    ui.ctx().accesskit_node_builder(resp.id, |node| {
                                        node.set_label(heading.tooltip());
                                    });
                                }

                                // Capture the row's primary press before the
                                // first move can carry the pointer off the row.
                                if let Some(pointer) = primary_press.filter(|pos| {
                                    resp.is_pointer_button_down_on()
                                        && resp.interact_rect.contains(*pos)
                                }) {
                                    self.begin_tab_drag(*i, TabDragOrigin::Sidebar, pointer);
                                }
                                if resp.double_clicked() {
                                    begin_rename = menu_snapshot[*i].0.clone();
                                } else if resp.clicked() && !is_actually_dragging {
                                    switch_to = Some(*i);
                                }
                                // 右键菜单挂在标签行上。菜单项只写 menu_action,
                                // 真正的状态变更留到渲染闭包之外执行。
                                if let Some(popup_id) = tab_menu_popup_id(
                                    "sidebar_tab_context_menu",
                                    &menu_snapshot[*i].0,
                                )
                                .filter(|_| !is_actually_dragging)
                                {
                                    // A split focus change must not retarget an open menu.
                                    let popup_id = popup_id.with(
                                        self.tab_menu_target(*i).map(|s| &s.metadata.session_id),
                                    );
                                    egui::Popup::context_menu(&resp)
                                        .id(popup_id)
                                        .style(crate::theme::configure_popup_style)
                                        .show(|ui| {
                                            Self::sidebar_tab_menu(
                                                ui,
                                                info,
                                                infos.len(),
                                                marked_count,
                                                &remote_entries,
                                                &mut menu_action,
                                                self.config.effective_ui_font_size(),
                                            );
                                        });
                                }
                            }
                        });
                    });
                    if is_active && reveal_active {
                        row_resp.response.scroll_to_me(None);
                    }
                    row_rects.push((*i, row_resp.response.rect));
                }
            });

        let tab_list_rect = row_rects
            .iter()
            .map(|(_, rect)| *rect)
            .reduce(|combined, rect| combined.union(rect))
            .map(|rect| rect.intersect(ui.clip_rect()))
            .filter(|rect| rect.is_positive());
        if sidebar_tab_bar_rect.is_positive() {
            self.tab_bar_drop_rects.push(sidebar_tab_bar_rect);
            let promotable_pane_drag = self
                .pane_drag
                .as_ref()
                .filter(|drag| drag.active)
                .and_then(|drag| self.session_manager.index_of(&drag.session_id))
                .and_then(|session_idx| self.tabs.tab_of_session(session_idx))
                .is_some_and(|tab_idx| self.tabs.sessions_in(tab_idx).len() > 1);
            if promotable_pane_drag
                && drag_pointer_pos.is_some_and(|pos| sidebar_tab_bar_rect.contains(pos))
            {
                let accent =
                    crate::theme::Theme::rgb_to_color32(self.renderer.theme.tabbar.active_border);
                ui.painter().rect_stroke(
                    sidebar_tab_bar_rect.shrink(1.0),
                    egui::CornerRadius::same(4),
                    egui::Stroke::new(2.0, accent),
                    egui::StrokeKind::Inside,
                );
            }
        }

        let hovered_tab_idx = drag_pointer_pos.and_then(|pos| {
            row_rects
                .iter()
                .find(|(_, rect)| rect.contains(pos))
                .map(|(tab_idx, _)| *tab_idx)
        });
        if is_actually_dragging {
            // Hover activation follows the physical row: it is also how a tab
            // exposes a cross-partition page as a tab-to-split target. Reorder
            // preview and commit use the separately clamped destination below.
            self.update_tab_drag_hover_target(hovered_tab_idx, &ctx);
        }
        let planned_reorder = is_actually_dragging
            .then(|| {
                self.resolved_dragging_tab().and_then(|(from_idx, _)| {
                    hovered_tab_idx.and_then(|requested_idx| {
                        self.tabs
                            .planned_reorder_destination(from_idx, requested_idx)
                            .map(|to_idx| (from_idx, to_idx))
                    })
                })
            })
            .flatten();

        let primary_released =
            ctx.input(|i| i.pointer.button_released(egui::PointerButton::Primary));
        if primary_released {
            let released_in_list = drag_pointer_pos
                .zip(tab_list_rect)
                .is_some_and(|(pos, rect)| rect.contains(pos));
            if is_actually_dragging && released_in_list {
                if let Some((from_idx, target_idx)) = planned_reorder {
                    if target_idx != from_idx {
                        reorder = Some((from_idx, target_idx));
                    }
                }
                self.clear_tab_drag(TabDragOrigin::Sidebar);
            } else if !is_actually_dragging {
                self.clear_tab_drag(TabDragOrigin::Sidebar);
            }
        }

        // 拖拽过程中绘制插入指示线
        if is_actually_dragging {
            if let Some((from_idx, target_idx)) = planned_reorder {
                let accent =
                    crate::theme::Theme::rgb_to_color32(self.renderer.theme.tabbar.active_border);
                let painter = ui.painter();
                if target_idx != from_idx {
                    if let Some((_, rect)) = row_rects.iter().find(|(idx, _)| *idx == target_idx) {
                        // TabManager inserts at the planned index after removing
                        // the source. Left/up moves therefore land before the
                        // target row; right/down moves land after it.
                        let line_y = if target_idx < from_idx {
                            rect.top()
                        } else {
                            rect.bottom()
                        };
                        painter.hline(
                            rect.left()..=rect.right(),
                            line_y,
                            egui::Stroke::new(2.0, accent),
                        );
                    }
                }
            }
            // 拖拽中持续重绘
            ctx.request_repaint();
        }

        ui.add_space(4.0);
        if ui.button("＋ New tab").clicked() {
            new_session = true;
        }

        if let Some((from_idx, to_idx)) = reorder {
            // Stable rename membership follows the reorder; queued menu actions revalidate below.
            self.reorder_tabs(from_idx, to_idx);
            self.schedule_session_save();
        }
        if let Some(i) = switch_to {
            self.ai_chat_panel.close();
            self.agent_sessions.workspace_task = None;
            self.sidebar.view = crate::sidebar::SidebarView::Sessions;
            if self.activate_tab_from_click(i) {
                self.reference_navigation_entered_canvas(ui.ctx());
            }
        }
        if let Some(i) = close_idx {
            if let Some(SidebarTabAction::Close(current)) = revalidate_tab_menu_action(
                SidebarTabAction::Close(i),
                &menu_snapshot,
                &self.tab_menu_snapshot(),
            ) {
                self.request_tab_close(current, &ctx);
            }
        }
        if new_session {
            self.ai_chat_panel.close();
            self.agent_sessions.workspace_task = None;
            self.sidebar.view = crate::sidebar::SidebarView::Sessions;
            if self.new_tab().is_some() {
                self.reference_navigation_entered_canvas(ui.ctx());
            }
        }
        // 右键菜单的操作在渲染闭包外统一执行。重命名走列表内的行内编辑器,
        // 因此只是把它转成本帧的 begin_rename。
        if let Some(action) = menu_action.and_then(|action| {
            revalidate_tab_menu_action(action, &menu_snapshot, &self.tab_menu_snapshot()).and_then(
                |action| {
                    revalidate_remote_menu_action(
                        action,
                        &remote_entries,
                        &self.config.remote_hosts,
                    )
                },
            )
        }) {
            match action {
                SidebarTabAction::Rename(i) => {
                    begin_rename = self
                        .tab_menu_snapshot()
                        .get(i)
                        .and_then(|item| item.0.clone())
                }
                other => self.apply_sidebar_tab_action(other, &ctx),
            }
        }
        if let Some(members) = begin_rename {
            self.start_tab_rename(members);
        }
        if let Some((draft, new_name)) = commit_rename {
            self.commit_tab_rename(draft, new_name);
        } else if let Some(draft) = cancel_rename {
            self.cancel_tab_rename(&draft);
        }
    }

    /// 侧边栏标签行的悬停提示。固定/标记状态在这里说明,列表里的符号才有解释。
    fn sidebar_tab_tooltip(flags: crate::tab_manager::TabFlags) -> String {
        let mut lines = vec!["Double-click to rename · right-click for the tab menu".to_string()];
        if flags.pinned {
            lines.push("◆ Pinned (always first)".to_string());
        }
        if flags.marked {
            lines.push("★ Marked important".to_string());
        }
        if flags.private_title {
            lines.push("Title details hidden".to_string());
        }
        lines.join("\n")
    }

    /// 侧边栏标签的右键菜单。与 anvil/forge 的标签右键菜单同一套条目:
    /// 新建/复制/重命名/标记/固定/关闭,外加配置里的远程主机直连入口。
    ///
    /// 纯函数式:只把用户选中的条目写进 `action`,不触碰应用状态,这样它可以
    /// 安全地嵌在列表渲染闭包里。
    fn sidebar_tab_menu(
        ui: &mut egui::Ui,
        info: &SidebarTabInfo,
        tab_count: usize,
        marked_count: usize,
        remote_entries: &[RemoteMenuEntry],
        action: &mut Option<SidebarTabAction>,
        font_size: f32,
    ) {
        crate::theme::configure_popup_text(ui, font_size);
        let index = info.index;
        ui.label(egui::RichText::new(&info.title).weak().small());
        ui.separator();

        let mut item = |ui: &mut egui::Ui, label: &str, chosen: SidebarTabAction| {
            if ui.button(label).clicked() {
                *action = Some(chosen);
                ui.close();
            }
        };

        item(ui, "New Tab", SidebarTabAction::NewTab);
        item(ui, "Duplicate", SidebarTabAction::Duplicate(index));
        item(ui, "Rename", SidebarTabAction::Rename(index));
        item(
            ui,
            if info.flags.private_title {
                "Show Title Details"
            } else {
                "Hide Title Details"
            },
            SidebarTabAction::TogglePrivateTitle(index),
        );
        item(
            ui,
            if info.flags.marked {
                "Unmark"
            } else {
                "Mark Important"
            },
            SidebarTabAction::ToggleMarked(index),
        );
        item(
            ui,
            if info.flags.pinned {
                "Unpin Tab"
            } else {
                "Pin Tab"
            },
            SidebarTabAction::TogglePinned(index),
        );

        #[cfg(target_os = "linux")]
        {
            ui.separator();
            item(
                ui,
                "Share / Manage Session…",
                SidebarTabAction::ManageSession(index),
            );
            item(ui, "Mirror Shared Session", SidebarTabAction::MirrorSession);
        }

        ui.separator();
        // 最后一个标签页关不掉(窗口至少留一个),所以这些条目在单标签时不出现。
        if tab_count > 1 {
            item(ui, "Close", SidebarTabAction::Close(index));
            item(ui, "Close Others", SidebarTabAction::CloseOthers(index));
        }
        if index + 1 < tab_count {
            item(
                ui,
                "Close to the Right",
                SidebarTabAction::CloseToRight(index),
            );
        }
        if marked_count > 0 && tab_count > 1 {
            item(
                ui,
                &format!("Close Marked Tabs ({marked_count})"),
                SidebarTabAction::CloseMarked,
            );
        }

        if !remote_entries.is_empty() {
            ui.separator();
            for entry in remote_entries {
                ui.push_id(entry.widget_id, |ui| {
                    item(
                        ui,
                        &format!("Remote: {}", entry.label),
                        SidebarTabAction::ConnectRemote(entry.index),
                    );
                });
            }
        }
    }

    /// 执行侧边栏右键菜单选中的操作。`Rename` 不在这里:它由列表内的行内
    /// 编辑器接管。
    fn apply_sidebar_tab_action(&mut self, action: SidebarTabAction, ctx: &egui::Context) {
        match action {
            SidebarTabAction::NewTab => {
                self.new_tab();
            }
            SidebarTabAction::Duplicate(index) => self.duplicate_tab(index),
            #[cfg(target_os = "linux")]
            SidebarTabAction::ManageSession(index) => {
                self.open_shared_session_tab(ctx, Some(index))
            }
            #[cfg(target_os = "linux")]
            SidebarTabAction::MirrorSession => self.open_shared_session_tab(ctx, None),
            // 由调用方转成行内重命名。
            SidebarTabAction::Rename(_) => {}
            SidebarTabAction::ToggleMarked(index) => self.toggle_tab_marked(index),
            SidebarTabAction::TogglePinned(index) => self.toggle_tab_pinned(index),
            SidebarTabAction::TogglePrivateTitle(index) => self.toggle_tab_private_title(index),
            SidebarTabAction::Close(index) => {
                self.request_tab_close(index, ctx);
            }
            SidebarTabAction::CloseOthers(keep) => {
                let targets = (0..self.tabs.len()).filter(|i| *i != keep).collect();
                self.request_tabs_close(targets, "other tabs", ctx);
            }
            SidebarTabAction::CloseToRight(anchor) => {
                let targets = ((anchor + 1)..self.tabs.len()).collect();
                self.request_tabs_close(targets, "tabs to the right", ctx);
            }
            SidebarTabAction::CloseMarked => {
                let targets = self.tabs.marked_tabs();
                self.request_tabs_close(targets, "marked tabs", ctx);
            }
            SidebarTabAction::ConnectRemote(index) => {
                if self.config.remote_hosts.get(index).is_none() {
                    self.set_status("Remote host is no longer configured");
                    return;
                }
                self.connect_remote_host(index);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn open_shared_session_tab(&mut self, ctx: &egui::Context, tab: Option<usize>) {
        use crate::cli_tab::SharedSession;

        let action = if let Some(tab) = tab {
            let Some(source) = self.tab_menu_target(tab).filter(|s| {
                s.purpose != crate::session::SessionPurpose::RetainedCommand
                    && s.shell.view_attached()
                    && !s.shell.output_finished()
                    && s.shell.capture_output_extent().is_some()
            }) else {
                self.set_status("Select a live terminal to share.");
                return;
            };
            if source.shared_session_helper {
                self.set_status("Manage sharing from the original terminal tab.");
                return;
            }
            let Some(id) = Self::phone_portal(source, ctx).id() else {
                self.set_status("Terminal remote access is disabled.");
                return;
            };
            SharedSession::Manage(id)
        } else {
            SharedSession::Mirror
        };
        let launch = match action.prepare(std::env::var_os("PATH").as_deref()) {
            Ok(launch) => launch,
            Err(message) => {
                self.set_status(message);
                return;
            }
        };
        if let Some(index) = self.spawn_cli_tab(ctx, launch) {
            let session = &mut self.session_manager.sessions_mut()[index];
            session.shared_session_helper = true;
            session.metadata.custom_name = Some(session.metadata.name.clone());
            self.tabs
                .set_active_presentation(crate::config::TerminalMode::Shell);
            self.sync_tab_presentation();
            self.force_resize_session = true;
        }
    }

    /// 复制标签页:在它右侧新开一个标签,继承它当前选中窗格的工作目录和
    /// 自定义标题(与 anvil/forge 的 Duplicate 一致)。
    ///
    /// 新会话的 cwd 取自「当前活跃会话」,所以先切到源标签页——复制本来也
    /// 会把焦点带到新标签,这一步不额外改变用户预期。
    pub fn duplicate_tab(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let custom_name = self
            .tab_display_session(tab_idx)
            .and_then(|idx| self.session_manager.sessions().get(idx))
            .and_then(|session| session.metadata.custom_name.clone());
        let private_title = self.tabs.flags(tab_idx).private_title;
        let original = self.tabs.active_index();
        let before = self.session_manager.capture_focus_history();
        self.preview_tab(tab_idx);
        let mode = self.config.effective_terminal_mode();
        let Some(new_tab) = self.new_tab() else {
            self.preview_tab(original);
            self.session_manager.finish_focus_preview(before);
            return;
        };
        self.session_manager.finish_focus_preview(before);
        self.tabs.set_active_presentation(mode);
        self.sync_tab_presentation();
        if let Some(name) = custom_name {
            self.apply_rename(new_tab, name);
        }
        if private_title {
            self.tabs.toggle_private_title(new_tab);
            self.schedule_session_save();
        }
    }

    /// 翻转「重要」标记。标记是本家族的多选模型:「Close Marked Tabs」正是
    /// 作用在这一组上。
    pub fn toggle_tab_marked(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let marked = self.tabs.toggle_marked(tab_idx);
        self.schedule_session_save();
        self.set_status(if marked {
            "Tab marked important"
        } else {
            "Tab unmarked"
        });
    }

    /// Pinning reorders tabs; an unchanged rename target follows its membership.
    pub fn toggle_tab_pinned(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let pinned = self.tabs.toggle_pinned(tab_idx);
        self.validate_tab_rename();
        self.clear_tab_drag(TabDragOrigin::Sidebar);
        self.schedule_session_save();
        self.set_status(if pinned { "Tab pinned" } else { "Tab unpinned" });
    }

    pub fn toggle_tab_private_title(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let private = self.tabs.toggle_private_title(tab_idx);
        self.schedule_session_save();
        self.set_status(if private {
            "Tab title details hidden"
        } else {
            "Tab title details visible"
        });
    }

    pub(super) fn request_tab_close(&mut self, tab: usize, ctx: &egui::Context) -> bool {
        if tab >= self.tabs.len() || self.tabs.len() <= 1 {
            return false;
        }
        self.request_tabs_close(vec![tab], "tab", ctx);
        true
    }

    fn request_tabs_close(
        &mut self,
        mut targets: Vec<usize>,
        description: &'static str,
        ctx: &egui::Context,
    ) {
        if self.terminal_close_confirmation_pending() {
            return;
        }
        targets.retain(|&index| index < self.tabs.len());
        targets.sort_unstable_by(|a, b| b.cmp(a));
        targets.dedup();
        targets.truncate(self.tabs.len().saturating_sub(1));
        let has_foreground_work = targets.iter().any(|&tab| {
            self.tabs.sessions_in(tab).iter().any(|&index| {
                self.session_manager
                    .sessions()
                    .get(index)
                    .is_some_and(super::window::split_pane_has_foreground_work)
            })
        });
        if has_foreground_work {
            let snapshot = self.tab_menu_snapshot();
            let members = targets
                .iter()
                .map(|&index| snapshot.get(index)?.0.clone())
                .collect::<Option<Vec<_>>>();
            if let Some(members) = members {
                self.tab_close_confirmation = Some(TabCloseRequest {
                    members,
                    description,
                });
                ctx.request_repaint();
            }
            return;
        }
        self.close_tabs(targets, description);
    }

    pub(super) fn resolve_tab_close(&self, request: &TabCloseRequest) -> Option<Vec<usize>> {
        request.resolve(&self.tab_menu_snapshot())
    }

    pub(super) fn apply_tab_close(&mut self, request: TabCloseRequest, targets: Vec<usize>) {
        self.close_tabs(targets, request.description);
    }

    fn close_tabs(&mut self, mut targets: Vec<usize>, description: &str) {
        // A deferred request may resolve to a new order after a tab reorder.
        targets.sort_unstable_by(|a, b| b.cmp(a));
        let mut closed = 0usize;
        for tab_idx in targets {
            if self.close_tab_synced(tab_idx) {
                closed += 1;
            }
        }
        if closed > 0 {
            self.schedule_session_save();
            self.set_status(format!("Closed {closed} {description}"));
        } else {
            self.set_status(format!("No {description} to close"));
        }
    }

    /// 应用 tab 重命名:trim 后写入 custom_name(空串等同清除自定义名,回退到 CWD 标题)。
    /// 触发持久化,确保下次启动保留用户标签。
    ///
    /// `tab_idx` 是 tab 序号;名字写在该 tab 当前选中窗格的会话上,与 tab 标题
    /// 的取值口径保持一致。
    pub fn apply_rename(&mut self, tab_idx: usize, raw: String) {
        let raw_trimmed_len = raw.trim().len();
        let trimmed = crate::session_persistence::bounded_session_name(&raw);
        let was_truncated = trimmed.len() < raw_trimmed_len;
        let target = self.tab_display_session(tab_idx);
        if let Some(s) = target.and_then(|idx| self.session_manager.get_session_mut(idx)) {
            s.metadata.custom_name = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.clone())
            };
            // name 字段同时同步,既影响 fallback 也用于持久化里的 name 字段。
            if !trimmed.is_empty() {
                s.metadata.name = trimmed;
            }
        }
        self.renaming_tab = None;
        self.schedule_session_save();
        if was_truncated {
            self.set_status("Tab name was shortened to the 256-byte persistence limit");
        }
    }

    /// 渲染会话标签栏。返回 true 表示请求关闭窗口，render_ui 应据此提前返回。
    /// Sidebar tab 模式下的精简顶部栏：仅含侧边栏 toggle(☰)，用于预留顶部空间，
    /// 避免用浮动按钮直接覆盖终端内容造成 UI 干扰。
    /// Always-available, zero-extra-height Blocks toggle in either tab-bar mode.
    /// Clicking never changes terminal input or adds a row to the editor area.
    fn render_blocks_nav_toggle(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        font_size: f32,
        accent: egui::Color32,
        inactive: egui::Color32,
    ) {
        if !self.config.command_cards_enabled() {
            return;
        }
        let help = if self.block_bar_user_hidden {
            "Show Blocks navigator at the shell (interactive apps stay full-screen)"
        } else {
            "Hide Blocks navigator (auto-hidden inside interactive apps)"
        };
        let response = ui
            .interact(
                rect,
                egui::Id::new("blocks-nav-toolbar-toggle"),
                egui::Sense::click(),
            )
            .on_hover_text(help);
        ui.painter().rect_filled(
            rect,
            5.0,
            accent.gamma_multiply(if response.hovered() { 0.22 } else { 0.08 }),
        );
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "▤",
            egui::FontId::proportional(font_size.min(18.0)),
            if self.block_bar_user_hidden {
                inactive
            } else {
                accent
            },
        );
        if response.clicked() {
            self.block_bar_user_hidden = !self.block_bar_user_hidden;
            self.return_focus_to_terminal(ui.ctx());
            ui.ctx().request_repaint();
        }
    }

    // Retained for legacy layout restoration and its interaction regression suite.
    #[allow(dead_code)]
    pub fn render_sidebar_mode_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let font_size = self.config.effective_ui_font_size();
        let tab_height = crate::theme::workspace_control_height(font_size) + 10.0;
        let tab_rect = egui::Rect::from_min_size(
            ui.cursor().left_top(),
            egui::vec2(ui.available_width(), tab_height),
        );

        let tb = self.renderer.theme.tabbar.clone();
        let tb_bg = crate::theme::Theme::rgb_to_color32(tb.bg);
        let tb_inactive_text = crate::theme::Theme::rgb_to_color32(tb.inactive_text);
        let tb_active_text = crate::theme::Theme::rgb_to_color32(tb.active_text);
        let tb_accent = crate::theme::Theme::rgb_to_color32(tb.active_border);
        let tab_hover_fill = tb_accent.gamma_multiply(0.18);

        let painter = ui.painter();
        let tab_alpha = (self.renderer.opacity * 255.0) as u8;
        painter.rect_filled(
            tab_rect,
            0.0,
            egui::Color32::from_rgba_unmultiplied(tb_bg.r(), tb_bg.g(), tb_bg.b(), tab_alpha),
        );

        let hover_pos = ctx.input(|i| i.pointer.hover_pos());
        // A release that originated from either workspace drag is consumed by
        // central rendering; it must not also toggle chrome or close a window.
        let workspace_drag_in_flight =
            self.pane_drag.is_some() || self.dragging_tab_session_id.is_some();
        let mouse_released = ctx.input(|i| i.pointer.any_released()) && !workspace_drag_in_flight;

        let toggle_btn_rect = egui::Rect::from_min_size(
            egui::pos2(tab_rect.left() + 5.0, tab_rect.top() + 5.0),
            egui::vec2(26.0, tab_height - 10.0),
        );
        let btn_hovered = hover_pos
            .map(|p| toggle_btn_rect.contains(p))
            .unwrap_or(false);
        let btn_t = ctx.animate_bool_with_time(
            egui::Id::new("sidebar_mode_toggle_btn_hover"),
            btn_hovered,
            0.12,
        );
        painter.rect_filled(toggle_btn_rect, 6.0, tab_hover_fill.gamma_multiply(btn_t));
        painter.text(
            toggle_btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            "☰",
            egui::FontId::proportional(font_size.min(18.0)),
            if btn_hovered {
                tb_active_text
            } else {
                tb_inactive_text
            },
        );
        if btn_hovered {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            if mouse_released {
                self.sidebar.note_files_user_intent();
                self.sidebar.visible = !self.sidebar.visible;
                if self.sidebar.visible && self.sidebar.view == crate::sidebar::SidebarView::Files {
                    if let Some(error) = self.sidebar.refresh() {
                        self.set_status(format!("Files refresh failed: {error}"));
                    }
                }
            }
        }
        ui.interact(
            toggle_btn_rect,
            egui::Id::new("sidebar_mode_toggle_btn"),
            egui::Sense::hover(),
        )
        .on_hover_text("Toggle sidebar");

        // ⬒ 标签栏位置切换（当前为侧边栏模式 → 点击移回顶部）
        let pos_btn_rect = egui::Rect::from_min_size(
            egui::pos2(tab_rect.left() + 5.0 + 28.0, tab_rect.top() + 5.0),
            egui::vec2(26.0, tab_height - 10.0),
        );
        let pos_hovered = hover_pos.map(|p| pos_btn_rect.contains(p)).unwrap_or(false);
        let pos_t = ctx.animate_bool_with_time(
            egui::Id::new("sidebar_mode_tabpos_btn_hover"),
            pos_hovered,
            0.12,
        );
        painter.rect_filled(pos_btn_rect, 6.0, tab_hover_fill.gamma_multiply(pos_t));
        painter.text(
            pos_btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            "⬒",
            egui::FontId::proportional(font_size.min(18.0)),
            if pos_hovered {
                tb_active_text
            } else {
                tb_inactive_text
            },
        );
        if pos_hovered {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            if mouse_released {
                self.toggle_tab_bar_position();
            }
        }
        ui.interact(
            pos_btn_rect,
            egui::Id::new("sidebar_mode_tabpos_btn"),
            egui::Sense::hover(),
        )
        .on_hover_text("Move tab bar to the top");

        // Tasks waiting for the user stay discoverable while the sidebar
        // that holds the dashboard is hidden.
        if let Some((label, hover)) = self.chrome_task_attention() {
            let width = super::tasks::task_attention_chip_width(ui, &label, font_size);
            let rect = egui::Rect::from_min_size(
                egui::pos2(pos_btn_rect.right() + 4.0, tab_rect.top() + 5.0),
                egui::vec2(width, tab_height - 10.0),
            );
            if super::tasks::task_attention_chip(ui, rect, &label, &hover, font_size)
                && !workspace_drag_in_flight
            {
                self.open_tasks_view();
            }
        }

        let vim9_launch_clicked = crate::vim9_ide::launch_button(
            ui,
            egui::Rect::from_min_size(
                egui::pos2(tab_rect.right() - 120.0, tab_rect.top() + 5.0),
                egui::vec2(52.0, tab_height - 10.0),
            ),
            font_size,
        );

        // 关闭窗口按钮（最右侧，与顶部 tab 模式保持一致）
        let close_win_size = 25.0;
        let close_win_rect = egui::Rect::from_min_size(
            egui::pos2(
                tab_rect.right() - close_win_size - 5.0,
                tab_rect.top() + 5.0,
            ),
            egui::vec2(close_win_size, tab_height - 10.0),
        );
        let close_win_hovered = hover_pos
            .map(|p| close_win_rect.contains(p))
            .unwrap_or(false);
        let close_win_bg = if close_win_hovered {
            egui::Color32::from_rgb(200, 60, 55)
        } else {
            egui::Color32::TRANSPARENT
        };
        painter.rect_filled(close_win_rect, 6.0, close_win_bg);

        let cw_cross = 5.0;
        let cw_center = close_win_rect.center();
        let cw_x_color = if close_win_hovered {
            egui::Color32::WHITE
        } else {
            tb_inactive_text
        };
        painter.line_segment(
            [
                egui::pos2(cw_center.x - cw_cross, cw_center.y - cw_cross),
                egui::pos2(cw_center.x + cw_cross, cw_center.y + cw_cross),
            ],
            egui::Stroke::new(1.5, cw_x_color),
        );
        painter.line_segment(
            [
                egui::pos2(cw_center.x + cw_cross, cw_center.y - cw_cross),
                egui::pos2(cw_center.x - cw_cross, cw_center.y + cw_cross),
            ],
            egui::Stroke::new(1.5, cw_x_color),
        );
        if close_win_hovered {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            if mouse_released {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        ui.interact(
            close_win_rect,
            egui::Id::new("sidebar_mode_close_window"),
            egui::Sense::hover(),
        )
        .on_hover_text("Close window");

        if !workspace_drag_in_flight {
            self.render_blocks_nav_toggle(
                ui,
                egui::Rect::from_min_size(
                    egui::pos2(tab_rect.right() - 62.0, tab_rect.top() + 5.0),
                    egui::vec2(26.0, tab_height - 10.0),
                ),
                font_size,
                tb_accent,
                tb_inactive_text,
            );
        }
        ui.allocate_exact_size(
            egui::vec2(ui.available_width(), tab_height),
            egui::Sense::hover(),
        );
        if vim9_launch_clicked && !workspace_drag_in_flight {
            let target = self.vim9_project_target();
            self.open_vim9_ide(jterm_core::vim9::Vim9EntryRequest::user_action(target));
        }
    }

    // Retained for legacy layout restoration and its interaction regression suite.
    #[allow(dead_code)]
    pub fn render_tab_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> bool {
        self.refresh_unseen_flags_for_visible_panes();
        let menu_snapshot = self.tab_menu_snapshot();
        let font_size = self.config.effective_ui_font_size();
        let tab_height = crate::theme::workspace_control_height(font_size) + 10.0;
        let close_btn_size = font_size.max(14.0);
        let tab_rect = egui::Rect::from_min_size(
            ui.cursor().left_top(),
            egui::vec2(ui.available_width(), tab_height),
        );

        let painter = ui.painter();

        // 主题色（一次性取出，避免后续借用冲突）
        let tb = self.renderer.theme.tabbar.clone();
        let tb_bg = crate::theme::Theme::rgb_to_color32(tb.bg);
        let tb_accent = crate::theme::Theme::rgb_to_color32(tb.active_border);
        let tb_inactive_text = crate::theme::Theme::rgb_to_color32(tb.inactive_text);
        let tb_active_text = crate::theme::Theme::rgb_to_color32(tb.active_text);
        let tb_close_bg = crate::theme::Theme::rgb_to_color32(tb.close_btn_bg);
        let tb_close_hover = crate::theme::Theme::rgb_to_color32(tb.close_btn_hover);
        // 在栏背景上叠加的「悬停/活跃」填充：以中性白做低透明 tint，跨深浅主题都协调
        let tab_hover_fill = tb_accent.gamma_multiply(0.18);
        let tab_active_fill = tb_bg.lerp_to_gamma(tb_accent, 0.16);

        // 背景
        let tab_alpha = (self.renderer.opacity * 255.0) as u8;
        painter.rect_filled(
            tab_rect,
            0.0,
            egui::Color32::from_rgba_unmultiplied(tb_bg.r(), tb_bg.g(), tb_bg.b(), tab_alpha),
        );

        // === Tab 布局常量 ===
        let tab_padding = 20.0 + close_btn_size + 4.0; // 文本左右 padding + 关闭按钮
        let min_tab_width: f32 = 60.0;
        let max_tab_width: f32 = 200.0;
        let active_tab_extra: f32 = 60.0;
        let active_min_width: f32 = min_tab_width * 2.0; // 当前 session 最小宽度，更突出
        let tab_spacing: f32 = 1.0;
        let base_left_margin: f32 = 5.0;
        // 左侧保留侧边栏和标签栏位置开关，右侧预留 Vim9、Blocks 及窗口控件。
        let ctrl_btn_w: f32 = font_size + 16.0;
        // A compact "tasks need you" indicator follows the sidebar controls
        // while the sidebar holding the Tasks dashboard is hidden.
        let task_attention = self.chrome_task_attention();
        let task_attention_w = task_attention.as_ref().map_or(0.0, |(label, _)| {
            super::tasks::task_attention_chip_width(ui, label, font_size) + 4.0
        });
        let left_margin: f32 = base_left_margin + ctrl_btn_w * 2.0 + task_attention_w;
        let reserved_right: f32 = 170.0; // "+"、Vim9、Blocks、关闭窗口按钮及间距
        let tab_clip_rect = egui::Rect::from_min_max(
            egui::pos2(tab_rect.left() + left_margin, tab_rect.top()),
            egui::pos2(tab_rect.right() - reserved_right, tab_rect.bottom()),
        );
        if tab_clip_rect.is_positive() {
            // Includes the blank strip after the last label, so pane promotion
            // does not require pixel-perfect aim at an existing tab.
            self.tab_bar_drop_rects.push(tab_clip_rect);
        }

        let active_idx_for_layout = self.tabs.active_index();

        // 文本测量闭包
        let measure = |text: &str| -> f32 {
            painter
                .layout_no_wrap(
                    text.to_string(),
                    egui::FontId::monospace(font_size),
                    egui::Color32::WHITE,
                )
                .rect
                .width()
        };

        // 路径缩略闭包：将 CWD 路径缩略到 max_text_w 像素以内
        let abbreviate_path = |title: &str, max_text_w: f32| -> String {
            if measure(title) <= max_text_w {
                return title.to_string();
            }
            let (prefix, path_part) = if let Some(rest) = title.strip_prefix("~/") {
                ("~/", rest)
            } else if let Some(rest) = title.strip_prefix('/') {
                ("/", rest)
            } else {
                ("", title)
            };
            let parts: Vec<&str> = path_part.split('/').collect();
            if prefix.is_empty() || parts.len() <= 1 {
                let ellipsis = "...";
                let mut truncated = String::new();
                for ch in title.chars() {
                    let test = format!("{}{}{}", truncated, ch, ellipsis);
                    if measure(&test) > max_text_w {
                        break;
                    }
                    truncated.push(ch);
                }
                return format!("{}{}", truncated, ellipsis);
            }
            let last = parts[parts.len() - 1];
            let abbreviated_middle: Vec<String> = parts[..parts.len() - 1]
                .iter()
                .map(|p| p.chars().next().map(|c| c.to_string()).unwrap_or_default())
                .collect();
            let short_path = format!("{}{}/{}", prefix, abbreviated_middle.join("/"), last);
            if measure(&short_path) <= max_text_w {
                return short_path;
            }
            let short_prefix = format!("{}{}/", prefix, abbreviated_middle.join("/"));
            let ellipsis = "...";
            let mut truncated = short_prefix.clone();
            for ch in last.chars() {
                let test = format!("{}{}{}", truncated, ch, ellipsis);
                if measure(&test) > max_text_w {
                    break;
                }
                truncated.push(ch);
            }
            format!("{}{}", truncated, ellipsis)
        };

        // === 第一阶段：收集原始路径 + 为每个 tab 生成 display_text ===
        // 活跃 tab 允许更大的文本宽度
        let active_max_text = max_tab_width + active_tab_extra - tab_padding;
        let inactive_max_text = max_tab_width - tab_padding;

        let tab_unseen: Vec<bool> = (0..self.tabs.len())
            .map(|idx| self.tab_has_unseen_output(idx))
            .collect();

        let tab_infos: Vec<(usize, String, f32)> = (0..self.tabs.len())
            .map(|idx| {
                // tab 的标题就是它当前选中窗格的标题。
                let tab_title = self.tab_title(idx);

                let max_text_w = if idx == active_idx_for_layout {
                    active_max_text
                } else {
                    inactive_max_text
                };
                // Keep editor filenames intact until the strip has distributed
                // available width between active and inactive tabs.
                let display_text = if self.tab_editor_heading(idx, &tab_title).is_some() {
                    tab_title
                } else {
                    abbreviate_path(&tab_title, max_text_w)
                };
                let text_width = measure(&display_text).min(max_text_w);
                let ideal_width = if idx == active_idx_for_layout {
                    (text_width + tab_padding).max(active_min_width)
                } else {
                    (text_width + tab_padding).clamp(min_tab_width, max_tab_width)
                };
                (idx, display_text, ideal_width)
            })
            .collect();

        // === 第二阶段：布局分配 —— 计算每个 tab 的最终宽度 ===
        let available_width = tab_rect.width() - left_margin - reserved_right;
        let n = tab_infos.len();
        let total_spacing = if n > 1 {
            (n - 1) as f32 * tab_spacing
        } else {
            0.0
        };

        let tab_widths: Vec<f32> = {
            let total_ideal: f32 = tab_infos.iter().map(|(_, _, w)| w).sum::<f32>() + total_spacing;

            if total_ideal <= available_width {
                // 空间足够，各自用理想宽度
                tab_infos.iter().map(|(_, _, w)| *w).collect()
            } else {
                // 空间不足：先保障活跃 tab，压缩非活跃 tab
                let active_w = tab_infos
                    .iter()
                    .find(|(idx, _, _)| *idx == active_idx_for_layout)
                    .map(|(_, _, w)| *w)
                    .unwrap_or(min_tab_width);
                let remaining = (available_width - active_w - total_spacing).max(0.0);
                let inactive_count = n.saturating_sub(1);

                if inactive_count == 0 {
                    // 只有一个 tab
                    vec![available_width.max(min_tab_width)]
                } else {
                    let per_inactive = (remaining / inactive_count as f32).max(min_tab_width);
                    tab_infos
                        .iter()
                        .map(|(idx, _, w)| {
                            if *idx == active_idx_for_layout {
                                // 活跃 tab 也不能超过可用空间
                                active_w.min(available_width - total_spacing)
                            } else {
                                (*w).min(per_inactive).max(min_tab_width)
                            }
                        })
                        .collect()
                }
            }
        };

        // === 第三阶段：滚动偏移 —— 保证活跃 tab 可见 ===
        {
            let total_width: f32 = tab_widths.iter().sum::<f32>() + total_spacing;
            let max_scroll = (total_width - available_width).max(0.0);

            if total_width <= available_width {
                self.tab_scroll_offset = 0.0;
            } else {
                // 计算活跃 tab 的位置
                let mut active_left: f32 = 0.0;
                for (i, tw) in tab_widths.iter().enumerate() {
                    if i == active_idx_for_layout {
                        break;
                    }
                    active_left += tw + tab_spacing;
                }
                let active_right = active_left
                    + tab_widths
                        .get(active_idx_for_layout)
                        .copied()
                        .unwrap_or(0.0);

                // 如果活跃 tab 左边超出可视区
                if active_left < self.tab_scroll_offset {
                    self.tab_scroll_offset = active_left;
                }
                // 如果活跃 tab 右边超出可视区
                if active_right > self.tab_scroll_offset + available_width {
                    self.tab_scroll_offset = active_right - available_width;
                }
                self.tab_scroll_offset = self.tab_scroll_offset.clamp(0.0, max_scroll);
            }
        }

        // 检测悬停位置（在绘制之前）
        let hover_pos = ctx.input(|i| i.pointer.hover_pos());
        let drag_pointer_pos = ctx
            .input(|i| workspace_drag_pointer_pos(i.pointer.interact_pos(), i.pointer.hover_pos()));
        self.hovered_tab_index = None;

        // 更新当前鼠标x位置（用于拖拽动画）
        if let Some(pos) = drag_pointer_pos {
            self.current_mouse_x = pos.x;
        }

        // 检测鼠标释放（点击完成或拖拽结束）
        let mouse_released = ctx.input(|i| i.pointer.button_released(egui::PointerButton::Primary));
        let mouse_pressed = ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
        let owns_drag = self.tab_drag_origin == Some(TabDragOrigin::TopBar);
        if owns_drag {
            self.dragging_tab = self.resolved_dragging_tab().map(|(tab_idx, _)| tab_idx);
        }
        let any_tab_drag_in_flight = self.dragging_tab_session_id.is_some();
        let had_top_tab_drag = owns_drag && self.dragging_tab_session_id.is_some();
        let is_actually_dragging = owns_drag && self.tab_drag_is_active(ctx);
        let pane_drag_in_flight = self.pane_drag.is_some();
        // 双击 tab 进入重命名:此处只检测,具体哪一个 tab 在循环里命中后处理。
        let mouse_double_clicked = ctx.input(|i| {
            i.pointer
                .button_double_clicked(egui::PointerButton::Primary)
        });
        let mut begin_rename_idx: Option<Vec<String>> = None;
        let mut renaming_rect: Option<(std::sync::Arc<()>, egui::Rect)> = None;

        let vim9_launch_clicked = crate::vim9_ide::launch_button(
            ui,
            egui::Rect::from_min_size(
                egui::pos2(tab_rect.right() - 120.0, tab_rect.top() + 5.0),
                egui::vec2(52.0, tab_height - 10.0),
            ),
            font_size,
        );
        if !any_tab_drag_in_flight && !pane_drag_in_flight {
            self.render_blocks_nav_toggle(
                ui,
                egui::Rect::from_min_size(
                    egui::pos2(tab_rect.right() - 62.0, tab_rect.top() + 5.0),
                    egui::vec2(26.0, tab_height - 10.0),
                ),
                font_size,
                tb_accent,
                tb_inactive_text,
            );
        }
        // === 顶栏左侧控件：☰ 侧边栏开关 + ⬓ 标签栏位置切换（始终显示）===
        {
            // ☰ 侧边栏开关
            let sb_btn_rect = egui::Rect::from_min_size(
                egui::pos2(tab_rect.left() + base_left_margin, tab_rect.top() + 5.0),
                egui::vec2(ctrl_btn_w - 4.0, tab_height - 10.0),
            );
            let sb_hovered = hover_pos.map(|p| sb_btn_rect.contains(p)).unwrap_or(false);
            let sb_t = ctx.animate_bool_with_time(
                egui::Id::new("sidebar_toggle_btn_hover"),
                sb_hovered,
                0.12,
            );
            painter.rect_filled(sb_btn_rect, 6.0, tab_hover_fill.gamma_multiply(sb_t));
            painter.text(
                sb_btn_rect.center(),
                egui::Align2::CENTER_CENTER,
                "☰",
                egui::FontId::proportional(font_size.min(18.0)),
                if self.sidebar.visible || sb_hovered {
                    tb_active_text
                } else {
                    tb_inactive_text
                },
            );

            // ⬓ 标签栏位置切换（当前为顶部模式 → 点击移入侧边栏）
            let pos_btn_rect = egui::Rect::from_min_size(
                egui::pos2(
                    tab_rect.left() + base_left_margin + ctrl_btn_w,
                    tab_rect.top() + 5.0,
                ),
                egui::vec2(ctrl_btn_w - 4.0, tab_height - 10.0),
            );
            let pos_hovered = hover_pos.map(|p| pos_btn_rect.contains(p)).unwrap_or(false);
            let pos_t = ctx.animate_bool_with_time(
                egui::Id::new("tabpos_toggle_btn_hover"),
                pos_hovered,
                0.12,
            );
            painter.rect_filled(pos_btn_rect, 6.0, tab_hover_fill.gamma_multiply(pos_t));
            painter.text(
                pos_btn_rect.center(),
                egui::Align2::CENTER_CENTER,
                "⬓",
                egui::FontId::proportional(font_size.min(18.0)),
                if pos_hovered {
                    tb_active_text
                } else {
                    tb_inactive_text
                },
            );

            if sb_hovered {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                if mouse_released && !any_tab_drag_in_flight && !pane_drag_in_flight {
                    self.sidebar.note_files_user_intent();
                    self.sidebar.visible = !self.sidebar.visible;
                    if self.sidebar.visible
                        && self.sidebar.view == crate::sidebar::SidebarView::Files
                    {
                        if let Some(error) = self.sidebar.refresh() {
                            self.set_status(format!("Files refresh failed: {error}"));
                        }
                    }
                }
            }
            if pos_hovered {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                if mouse_released && !any_tab_drag_in_flight && !pane_drag_in_flight {
                    self.toggle_tab_bar_position();
                }
            }
            ui.interact(
                sb_btn_rect,
                egui::Id::new("top_sidebar_toggle_btn"),
                egui::Sense::hover(),
            )
            .on_hover_text("Toggle sidebar");
            ui.interact(
                pos_btn_rect,
                egui::Id::new("top_tabpos_toggle_btn"),
                egui::Sense::hover(),
            )
            .on_hover_text("Move tab bar into the sidebar");
        }
        if let Some((label, hover)) = &task_attention {
            let rect = egui::Rect::from_min_size(
                egui::pos2(
                    tab_rect.left() + base_left_margin + ctrl_btn_w * 2.0,
                    tab_rect.top() + 5.0,
                ),
                egui::vec2(task_attention_w - 4.0, tab_height - 10.0),
            );
            if super::tasks::task_attention_chip(ui, rect, label, hover, font_size)
                && !any_tab_drag_in_flight
                && !pane_drag_in_flight
            {
                self.open_tasks_view();
            }
        }

        // === 交互辅助：用 tab_widths 计算 tab 位置的宏 ===
        // scroll_base: 绝对坐标 x 基准（减去滚动偏移）
        let scroll_base = tab_rect.left() + left_margin - self.tab_scroll_offset;

        // 处理拖拽结束或点击
        if mouse_released && !pane_drag_in_flight && (owns_drag || !any_tab_drag_in_flight) {
            if is_actually_dragging {
                // 实际拖拽结束 - 计算drop目标并执行重排
                let released_in_tab_bar =
                    drag_pointer_pos.is_some_and(|pos| tab_clip_rect.contains(pos));
                if released_in_tab_bar {
                    if let Some((from_idx, _)) = self.resolved_dragging_tab() {
                        if let Some(hover_pos) = drag_pointer_pos {
                            let mut x_off = scroll_base;
                            let mut target_idx = from_idx;

                            for (i, &tw) in tab_widths.iter().enumerate() {
                                if hover_pos.x >= x_off && hover_pos.x < x_off + tw {
                                    target_idx = i;
                                    break;
                                }
                                x_off += tw + tab_spacing;
                            }

                            // Preview and commit share the pinned-partition
                            // planner, so release cannot jump to a different
                            // destination than the insertion indicator.
                            let target_idx = self
                                .tabs
                                .planned_reorder_destination(from_idx, target_idx)
                                .unwrap_or(from_idx);
                            if target_idx != from_idx {
                                self.reorder_tabs(from_idx, target_idx);
                                self.schedule_session_save();
                            }
                        }
                    }
                    self.clear_tab_drag(TabDragOrigin::TopBar);
                }
            } else {
                // 简单点击（没有发生实际拖拽）
                let payload_is_valid = !had_top_tab_drag || self.resolved_dragging_tab().is_some();
                if payload_is_valid {
                    if let Some(click_pos) =
                        hover_pos.or_else(|| ctx.input(|i| i.pointer.latest_pos()))
                    {
                        if tab_clip_rect.contains(click_pos) {
                            let mut x_off = scroll_base;
                            for (i, &tw) in tab_widths.iter().enumerate() {
                                let tab_rect_item = egui::Rect::from_min_size(
                                    egui::pos2(x_off, tab_rect.top() + 5.0),
                                    egui::vec2(tw, tab_height - 10.0),
                                );

                                let close_btn_rect = egui::Rect::from_min_size(
                                    egui::pos2(
                                        tab_rect_item.right() - close_btn_size - 3.0,
                                        tab_rect_item.center().y - close_btn_size / 2.0,
                                    ),
                                    egui::vec2(close_btn_size, close_btn_size),
                                );

                                if close_btn_rect.contains(click_pos) {
                                    // 关闭 tab = 关闭它所有的分屏窗格。最后一个 tab
                                    // 没有可回退的目标,等同于关闭窗口。
                                    if !self.request_tab_close(i, ctx) {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                        return true;
                                    }
                                    self.finish_tab_drag(TabDragOrigin::TopBar);
                                    break;
                                } else if tab_rect_item.contains(click_pos) {
                                    self.activate_tab_from_click(i);
                                    self.finish_tab_drag(TabDragOrigin::TopBar);
                                    break;
                                }

                                x_off += tw + tab_spacing;
                            }
                        }
                    }
                }
                // 清除拖拽状态（即使没有找到点击的tab）
                self.clear_tab_drag(TabDragOrigin::TopBar);
            }
        }

        // 检测拖拽开始（鼠标按下且移动）
        if mouse_pressed {
            if let Some(press_pos) = ctx.input(|i| i.pointer.press_origin()) {
                if self.dragging_tab_session_id.is_none() && self.pane_drag.is_none() {
                    let mut x_off = scroll_base;
                    for (i, &tw) in tab_widths.iter().enumerate() {
                        let tab_rect_item = egui::Rect::from_min_size(
                            egui::pos2(x_off, tab_rect.top() + 5.0),
                            egui::vec2(tw, tab_height - 10.0),
                        );

                        let close_btn_rect = egui::Rect::from_min_size(
                            egui::pos2(
                                tab_rect_item.right() - close_btn_size - 3.0,
                                tab_rect_item.center().y - close_btn_size / 2.0,
                            ),
                            egui::vec2(close_btn_size, close_btn_size),
                        );

                        if tab_rect_item.contains(press_pos) && !close_btn_rect.contains(press_pos)
                        {
                            self.begin_tab_drag(i, TabDragOrigin::TopBar, press_pos);
                            break;
                        }

                        x_off += tw + tab_spacing;
                    }
                }
            }
        }

        // 计算拖拽过程中的动画效果
        let mut hovered_tab_idx: Option<usize> = None;
        if is_actually_dragging {
            if let Some(hover_pos) = drag_pointer_pos {
                if tab_clip_rect.contains(hover_pos) && self.dragging_tab.is_some() {
                    let mut x_off = scroll_base;
                    for (i, &tw) in tab_widths.iter().enumerate() {
                        if hover_pos.x >= x_off && hover_pos.x < x_off + tw {
                            hovered_tab_idx = Some(i);
                            break;
                        }
                        x_off += tw + tab_spacing;
                    }
                }
            }
            // Hover activation follows the physical tab so a cross-partition
            // page can still become a split target. Only reorder feedback is
            // clamped to the source's pinned partition.
            self.update_tab_drag_hover_target(hovered_tab_idx, ctx);
            // 请求持续重绘以显示动画
            ctx.request_repaint();
        }
        let drag_target_idx = self.dragging_tab.and_then(|from_idx| {
            hovered_tab_idx.and_then(|requested_idx| {
                self.tabs
                    .planned_reorder_destination(from_idx, requested_idx)
            })
        });

        // === 渲染 Tab 栏（使用 clip rect 裁剪溢出内容）===
        let clipped_painter = painter.with_clip_rect(tab_clip_rect);

        let mut x_offset = scroll_base;
        let active_idx = self.tabs.active_index();
        // 活跃指示条目标位置（非拖拽时用于滑动动画）
        let mut active_indicator_target: Option<(f32, f32, f32)> = None;
        let tab_count_for_menu = self.tabs.len();
        let marked_count_for_menu = self.tabs.marked_tabs().len();
        let remote_entries_for_menu = remote_menu_entries(&self.config.remote_hosts);
        let mut top_menu_action: Option<SidebarTabAction> = None;
        // Direct close/reorder above may have invalidated the painted rows.
        // Never combine an old row identity with a newly indexed menu target.
        let menu_rows_current = menu_snapshot == self.tab_menu_snapshot();
        let renaming_index = self.validate_tab_rename();

        // 绘制每个标签
        for (i, (_, display_text, _)) in tab_infos.iter().enumerate() {
            let tab_width = tab_widths[i];
            let mut tab_rect_item = egui::Rect::from_min_size(
                egui::pos2(x_offset, tab_rect.top() + 5.0),
                egui::vec2(tab_width, tab_height - 10.0),
            );

            let is_active = i == active_idx;
            let is_dragging = self.dragging_tab == Some(i);
            let is_drag_target = drag_target_idx == Some(i) && self.dragging_tab != Some(i);

            // 计算拖拽过程中的位移：被拖拽 tab 跟随鼠标；其余 tab 缓动让位
            let push_id = egui::Id::new(("tab_push", i));
            if is_actually_dragging && is_dragging {
                // 被拖拽的Tab跟随鼠标移动（即时，无缓动）
                if let Some(start_x) = self.drag_start_pos {
                    let offset = self.current_mouse_x - start_x;
                    tab_rect_item = tab_rect_item.translate(egui::vec2(offset, 0.0));
                }
                ctx.animate_value_with_time(push_id, 0.0, 0.0); // 重置让位动画
            } else {
                // 计算让位目标偏移，再缓动到该位置
                let mut push_target = 0.0;
                if is_actually_dragging {
                    if let (Some(from_idx), Some(target_idx)) = (self.dragging_tab, drag_target_idx)
                    {
                        let source_width = tab_widths.get(from_idx).copied().unwrap_or(0.0);
                        if target_idx < from_idx && i >= target_idx && i < from_idx {
                            push_target = source_width + tab_spacing;
                        } else if target_idx > from_idx && i > from_idx && i <= target_idx {
                            push_target = -(source_width + tab_spacing);
                        }
                    }
                }
                let push = ctx.animate_value_with_time(push_id, push_target, 0.12);
                if push.abs() > 0.1 {
                    tab_rect_item = tab_rect_item.translate(egui::vec2(push, 0.0));
                }
            }

            // 检测悬停
            let is_hovered = if let Some(hover_pos) = hover_pos {
                tab_rect_item.contains(hover_pos) && tab_clip_rect.contains(hover_pos)
            } else {
                false
            };

            if is_hovered && !is_actually_dragging {
                self.hovered_tab_index = Some(i);
            }

            // The top strip is custom-painted, so register an invisible egui
            // response over each painted pill to provide the same right-click
            // menu as sidebar tabs.
            let hit_rect = tab_rect_item.intersect(tab_clip_rect);
            if hit_rect.is_positive() && menu_rows_current {
                let title = self.tab_title(i);
                let editor = self.tab_editor_heading(i, &title);
                let response = ui
                    .interact(
                        hit_rect,
                        egui::Id::new(("top_tab_context_menu", i)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(editor.map_or_else(|| title.clone(), |h| h.tooltip()));
                if let Some(heading) = editor {
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Button,
                            response.enabled(),
                            is_active,
                            heading.tooltip(),
                        )
                    });
                }
                let info = SidebarTabInfo {
                    index: i,
                    title,
                    unseen: tab_unseen.get(i).copied().unwrap_or(false),
                    flags: self.tabs.flags(i),
                };
                if let Some(popup_id) =
                    tab_menu_popup_id("top_tab_context_menu", &menu_snapshot[i].0)
                {
                    let popup_id =
                        popup_id.with(self.tab_menu_target(i).map(|s| &s.metadata.session_id));
                    egui::Popup::context_menu(&response)
                        .id(popup_id)
                        .style(crate::theme::configure_popup_style)
                        .show(|ui| {
                            Self::sidebar_tab_menu(
                                ui,
                                &info,
                                tab_count_for_menu,
                                marked_count_for_menu,
                                &remote_entries_for_menu,
                                &mut top_menu_action,
                                self.config.effective_ui_font_size(),
                            );
                        });
                }
            }

            // 背景色：圆角 pill 风格，hover 强度做淡入淡出
            let tab_rounding = 6.0;
            let hover_t = ctx.animate_bool_with_time(
                egui::Id::new(("tab_hover", i)),
                (is_hovered || is_dragging) && !is_actually_dragging,
                0.12,
            );
            let bg_color = if is_active {
                // 活跃 tab：基础填充，hover 时再微亮
                tab_active_fill.lerp_to_gamma(tab_active_fill.blend(tab_hover_fill), hover_t)
            } else {
                tab_hover_fill.gamma_multiply(hover_t)
            };

            // 绘制Tab背景
            if is_dragging && is_actually_dragging {
                let drag_bg = if is_active {
                    tab_active_fill.gamma_multiply(0.55)
                } else {
                    tab_hover_fill.gamma_multiply(0.55)
                };
                clipped_painter.rect_filled(tab_rect_item, tab_rounding, drag_bg);
            } else {
                clipped_painter.rect_filled(tab_rect_item, tab_rounding, bg_color);

                // Active Tab 底部圆角 accent 指示条
                if is_active {
                    if is_actually_dragging {
                        // 拖拽中：指示条立即跟随，不做滑动
                        let indicator = egui::Rect::from_min_max(
                            egui::pos2(tab_rect_item.left() + 6.0, tab_rect_item.bottom() - 3.0),
                            egui::pos2(tab_rect_item.right() - 6.0, tab_rect_item.bottom() - 1.0),
                        );
                        clipped_painter.rect_filled(indicator, 1.5, tb_accent);
                    } else {
                        // 记录目标，循环结束后用动画绘制滑动指示条
                        active_indicator_target = Some((
                            tab_rect_item.left(),
                            tab_rect_item.right(),
                            tab_rect_item.bottom(),
                        ));
                    }
                }

                // 拖拽过程中，在目标Tab位置显示插入指示线
                if is_drag_target && is_actually_dragging {
                    let insert_line_x = if drag_target_idx
                        .zip(self.dragging_tab)
                        .is_some_and(|(target_idx, from_idx)| target_idx < from_idx)
                    {
                        tab_rect_item.left()
                    } else {
                        tab_rect_item.right()
                    };
                    clipped_painter.vline(
                        insert_line_x,
                        tab_rect_item.top()..=tab_rect_item.bottom(),
                        egui::Stroke::new(2.0, tb_accent),
                    );
                }
            }

            // 双击检测:落在本 tab 矩形且可见 -> 进入重命名
            let is_renaming_this = menu_rows_current && renaming_index == Some(i);
            if is_renaming_this {
                renaming_rect = self
                    .renaming_tab
                    .as_ref()
                    .map(|draft| (draft.opening.clone(), tab_rect_item));
            }
            if mouse_double_clicked && !is_actually_dragging {
                if let Some(p) = hover_pos {
                    if tab_rect_item.contains(p) && tab_clip_rect.contains(p) {
                        begin_rename_idx = menu_snapshot[i].0.clone();
                    }
                }
            }

            // A zoomed tab can have unread output from hidden siblings.
            let has_unseen = tab_unseen.get(i).copied().unwrap_or(false);
            let text_left_x = if has_unseen {
                let dot_center = egui::pos2(tab_rect_item.left() + 8.0, tab_rect_item.center().y);
                clipped_painter.circle_filled(dot_center, 2.5, tb_accent);
                tab_rect_item.left() + 16.0
            } else {
                tab_rect_item.left() + 10.0
            };

            // 重命名中:跳过文本绘制,留给后续 TextEdit 覆盖,避免文字重叠
            if !is_renaming_this {
                // 绘制文本（使用 tab 内部 clip 防止文本溢出 tab 边界）
                let text_clip = egui::Rect::from_min_max(
                    tab_rect_item.left_top(),
                    egui::pos2(
                        tab_rect_item.right() - close_btn_size - 6.0,
                        tab_rect_item.bottom(),
                    ),
                );
                let text_painter = painter.with_clip_rect(text_clip.intersect(tab_clip_rect));
                let room = text_clip.right() - text_left_x;
                let editor = self.tab_editor_heading(i, display_text);
                let compact = editor.map(|h| h.compact(|s| measure(s) <= room));
                text_painter.text(
                    egui::pos2(text_left_x, tab_rect_item.center().y),
                    egui::Align2::LEFT_CENTER,
                    compact.as_deref().unwrap_or(display_text),
                    egui::FontId::monospace(font_size),
                    editor_color(editor, ui.visuals(), tb_accent, tb_bg.blend(bg_color)).unwrap_or(
                        if is_active {
                            tb_active_text
                        } else {
                            tb_inactive_text
                        },
                    ),
                );
            }

            // 绘制关闭按钮（仅在悬停Tab时显示）
            let close_btn_rect = egui::Rect::from_min_size(
                egui::pos2(
                    tab_rect_item.right() - close_btn_size - 3.0,
                    tab_rect_item.center().y - close_btn_size / 2.0,
                ),
                egui::vec2(close_btn_size, close_btn_size),
            );

            if is_hovered && !is_dragging {
                let close_btn_hovered = if let Some(hover_pos) = hover_pos {
                    close_btn_rect.contains(hover_pos)
                } else {
                    false
                };

                if close_btn_hovered {
                    clipped_painter.circle_filled(
                        close_btn_rect.center(),
                        close_btn_size / 2.0 + 2.0,
                        tb_close_bg,
                    );
                }

                let close_x_color = if close_btn_hovered {
                    tb_close_hover
                } else {
                    tb_inactive_text
                };

                let cross_offset = close_btn_size / 3.0;
                clipped_painter.line_segment(
                    [
                        egui::pos2(
                            close_btn_rect.center().x - cross_offset,
                            close_btn_rect.center().y - cross_offset,
                        ),
                        egui::pos2(
                            close_btn_rect.center().x + cross_offset,
                            close_btn_rect.center().y + cross_offset,
                        ),
                    ],
                    egui::Stroke::new(1.5, close_x_color),
                );
                clipped_painter.line_segment(
                    [
                        egui::pos2(
                            close_btn_rect.center().x + cross_offset,
                            close_btn_rect.center().y - cross_offset,
                        ),
                        egui::pos2(
                            close_btn_rect.center().x - cross_offset,
                            close_btn_rect.center().y + cross_offset,
                        ),
                    ],
                    egui::Stroke::new(1.5, close_x_color),
                );
            }

            x_offset += tab_width + tab_spacing;
        }

        if let Some(action) = top_menu_action.and_then(|action| {
            revalidate_tab_menu_action(action, &menu_snapshot, &self.tab_menu_snapshot()).and_then(
                |action| {
                    revalidate_remote_menu_action(
                        action,
                        &remote_entries_for_menu,
                        &self.config.remote_hosts,
                    )
                },
            )
        }) {
            match action {
                SidebarTabAction::Rename(index) => {
                    begin_rename_idx = self
                        .tab_menu_snapshot()
                        .get(index)
                        .and_then(|item| item.0.clone())
                }
                action => self.apply_sidebar_tab_action(action, ctx),
            }
        }

        // 活跃指示条滑动动画（非拖拽时）
        if let Some((target_left, target_right, bottom)) = active_indicator_target {
            let anim_left =
                ctx.animate_value_with_time(egui::Id::new("tab_indicator_left"), target_left, 0.15);
            let anim_right = ctx.animate_value_with_time(
                egui::Id::new("tab_indicator_right"),
                target_right,
                0.15,
            );
            let indicator = egui::Rect::from_min_max(
                egui::pos2(anim_left + 6.0, bottom - 3.0),
                egui::pos2(anim_right - 6.0, bottom - 1.0),
            );
            clipped_painter.rect_filled(indicator, 1.5, tb_accent);
        }

        let promotable_pane_drag = self
            .pane_drag
            .as_ref()
            .filter(|drag| drag.active)
            .and_then(|drag| self.session_manager.index_of(&drag.session_id))
            .and_then(|session_idx| self.tabs.tab_of_session(session_idx))
            .is_some_and(|tab_idx| self.tabs.sessions_in(tab_idx).len() > 1);
        if promotable_pane_drag && drag_pointer_pos.is_some_and(|pos| tab_clip_rect.contains(pos)) {
            painter.rect_filled(tab_clip_rect, 0.0, tb_accent.gamma_multiply(0.08));
            painter.rect_stroke(
                tab_clip_rect.shrink(1.0),
                egui::CornerRadius::same(4),
                egui::Stroke::new(2.0, tb_accent),
                egui::StrokeKind::Inside,
            );
        }

        // "+" 按钮 - 新建会话（紧跟最后一个 Tab，但不超过 clip 区域）
        let plus_btn_x = x_offset
            .max(tab_rect.left() + left_margin)
            .min(tab_clip_rect.right());
        let plus_btn_rect = egui::Rect::from_min_size(
            egui::pos2(plus_btn_x + 4.0, tab_rect.top() + 5.0),
            egui::vec2(25.0, tab_height - 10.0),
        );

        // 检测"+"按钮悬停
        let plus_btn_hovered = if let Some(hover_pos) = hover_pos {
            plus_btn_rect.contains(hover_pos)
        } else {
            false
        };

        let plus_btn_color = if plus_btn_hovered {
            tab_hover_fill
        } else {
            egui::Color32::TRANSPARENT
        };

        painter.rect_filled(plus_btn_rect, 6.0, plus_btn_color);

        let plus_text_color = if plus_btn_hovered {
            tb_active_text
        } else {
            tb_inactive_text
        };

        painter.text(
            plus_btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            "+",
            egui::FontId::monospace(font_size.min(18.0)),
            plus_text_color,
        );

        // 检测 "+" 按钮点击（在鼠标释放时）
        if mouse_released
            && !is_actually_dragging
            && !any_tab_drag_in_flight
            && !pane_drag_in_flight
        {
            if let Some(click_pos) = ctx.input(|i| i.pointer.latest_pos()) {
                if plus_btn_rect.contains(click_pos) {
                    self.new_tab();
                }
            }
        }

        // 关闭窗口按钮（最右侧）
        let close_win_size = 25.0;
        let close_win_rect = egui::Rect::from_min_size(
            egui::pos2(
                tab_rect.right() - close_win_size - 5.0,
                tab_rect.top() + 5.0,
            ),
            egui::vec2(close_win_size, tab_height - 10.0),
        );

        let close_win_hovered = if let Some(hover_pos) = hover_pos {
            close_win_rect.contains(hover_pos)
        } else {
            false
        };

        let close_win_bg = if close_win_hovered {
            egui::Color32::from_rgb(200, 60, 55)
        } else {
            egui::Color32::TRANSPARENT
        };

        painter.rect_filled(close_win_rect, 6.0, close_win_bg);

        // 绘制 X 符号
        let cw_cross = 5.0;
        let cw_center = close_win_rect.center();
        let cw_x_color = if close_win_hovered {
            egui::Color32::WHITE
        } else {
            tb_inactive_text
        };
        painter.line_segment(
            [
                egui::pos2(cw_center.x - cw_cross, cw_center.y - cw_cross),
                egui::pos2(cw_center.x + cw_cross, cw_center.y + cw_cross),
            ],
            egui::Stroke::new(1.5, cw_x_color),
        );
        painter.line_segment(
            [
                egui::pos2(cw_center.x + cw_cross, cw_center.y - cw_cross),
                egui::pos2(cw_center.x - cw_cross, cw_center.y + cw_cross),
            ],
            egui::Stroke::new(1.5, cw_x_color),
        );

        // 检测关闭窗口按钮点击
        if mouse_released
            && !is_actually_dragging
            && !any_tab_drag_in_flight
            && !pane_drag_in_flight
        {
            if let Some(click_pos) = ctx.input(|i| i.pointer.latest_pos()) {
                if close_win_rect.contains(click_pos) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        ui.interact(
            plus_btn_rect,
            egui::Id::new("top_new_tab_btn"),
            egui::Sense::hover(),
        )
        .on_hover_text("New tab");
        ui.interact(
            close_win_rect,
            egui::Id::new("top_close_window_btn"),
            egui::Sense::hover(),
        )
        .on_hover_text("Close window");

        // 向下移动光标
        ui.allocate_exact_size(
            egui::vec2(ui.available_width(), tab_height),
            egui::Sense::hover(),
        );

        // 进入重命名:用 begin_rename_idx 标记的 tab 当前标题做初值。
        if let Some(members) = begin_rename_idx {
            self.start_tab_rename(members);
        }
        self.validate_tab_rename();

        // 渲染重命名输入框:Area 覆盖在 tab 矩形上方,foreground 层级保证可见。
        // commit(Enter)写入 custom_name + 持久化;cancel(Esc/失焦)放弃。
        let rename_overlay =
            self.renaming_tab
                .clone()
                .zip(renaming_rect)
                .filter(|(draft, (opening, _))| {
                    menu_snapshot == self.tab_menu_snapshot()
                        && std::sync::Arc::ptr_eq(&draft.opening, opening)
                });
        if let Some((draft, (_, rect))) = rename_overlay {
            let mut buf = crate::session_persistence::bound_tab_title_draft(
                self.renaming_tab
                    .as_ref()
                    .map(|draft| draft.text.clone())
                    .unwrap_or_default(),
            );
            let mut do_commit = false;
            let mut do_cancel = false;
            egui::Area::new(egui::Id::new(("tab_rename_overlay", &draft.members)))
                .order(egui::Order::Foreground)
                .fixed_pos(rect.left_top())
                .show(ctx, |ui| {
                    ui.allocate_ui_with_layout(
                        rect.size(),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let r = ui.add_sized(
                                rect.size(),
                                egui::TextEdit::singleline(&mut buf)
                                    .desired_width(rect.width() - 8.0)
                                    .font(egui::FontId::monospace(font_size))
                                    .hint_text("empty = clear custom name"),
                            );
                            r.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                            if enter {
                                do_commit = true;
                            } else if esc || (r.lost_focus() && !enter) {
                                do_cancel = true;
                            }
                        },
                    );
                });
            if do_commit {
                self.commit_tab_rename(draft, buf);
            } else if do_cancel {
                self.cancel_tab_rename(&draft);
            } else if let Some(draft) = &mut self.renaming_tab {
                draft.text = crate::session_persistence::bound_tab_title_draft(buf);
            }
        }

        if vim9_launch_clicked && !any_tab_drag_in_flight && !pane_drag_in_flight {
            let target = self.vim9_project_target();
            self.open_vim9_ide(jterm_core::vim9::Vim9EntryRequest::user_action(target));
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{
        block_or_sidebar_selection_targets_session, consume_sidebar_drag_escape,
        remote_menu_entries, remote_menu_widget_id, revalidate_remote_menu_action,
        revalidate_tab_menu_action, tab_menu_popup_id, workspace_drag_pointer_pos,
        SidebarTabAction, TabCloseRequest, TabMenuSnapshot, TabRenameDraft,
    };
    use crate::app::commands::CommandTarget;
    use eframe::egui;

    #[test]
    fn editor_labels_keep_contrast_even_when_the_accent_matches_the_surface() {
        use crate::jvide_heading::Heading;
        use egui::Color32;
        for visuals in [egui::Visuals::dark(), egui::Visuals::light()] {
            let accent = if visuals.dark_mode {
                Color32::LIGHT_BLUE
            } else {
                Color32::DARK_BLUE
            };
            let color = |name| {
                super::editor_color(
                    Heading::new(name, true),
                    &visuals,
                    accent,
                    visuals.panel_fill,
                )
            };
            assert_eq!(color("JVide [SH*]"), Some(accent));
            assert_ne!(color("JVide [SH]"), Some(accent));
            assert_eq!(color("JVide · [+]"), None);
            for gray in [0, 40, 116, 117, 200, 255] {
                let panel = Color32::from_gray(gray);
                for name in [
                    "JVide [+] · a",
                    "JVide [*] · a",
                    "JVide [SH*]",
                    "JVide [SH]",
                ] {
                    let editor = Heading::new(name, true);
                    let ink = super::editor_color(editor, &visuals, panel, panel).unwrap();
                    let fg = super::luminance(ink) + 0.05;
                    let bg = super::luminance(panel) + 0.05;
                    assert!(fg.max(bg) / fg.min(bg) >= 4.5);
                }
            }
        }
    }

    #[test]
    fn sidebar_drag_consumes_only_its_escape_gesture() {
        let escape = |pressed, repeat| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let release_pointer = egui::Event::PointerButton {
            pos: egui::pos2(20.0, 20.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut held = false;
        let mut events = vec![release_pointer.clone(), escape(true, false)];
        assert!(!consume_sidebar_drag_escape(&mut events, true, &mut held));
        assert_eq!(events, [release_pointer.clone(), escape(true, false)]);
        assert!(!held);

        let text = egui::Event::Text("later".into());
        let mut events = vec![escape(true, false), release_pointer.clone(), text.clone()];
        assert!(consume_sidebar_drag_escape(&mut events, true, &mut held));
        assert_eq!(events, [release_pointer, text]);
        assert!(held);

        let mut events = vec![
            escape(true, true),
            escape(false, false),
            escape(true, false),
        ];
        assert!(!consume_sidebar_drag_escape(&mut events, false, &mut held));
        assert_eq!(events, [escape(true, false)]);
        assert!(!held);
    }

    /// Auxiliary controller wiring guard; the headless close fixture also
    /// exercises successful/refused closes with the actual method body.
    #[test]
    fn canvas_visibility_transition_is_applied_by_both_activation_routes() {
        let tabs = include_str!("tabs.rs");
        let input = include_str!("input.rs");
        let activation = tabs
            .split_once("    pub fn activate_tab(")
            .unwrap()
            .1
            .split_once("    pub fn close_tab_synced(")
            .unwrap()
            .0;
        assert!(activation.contains("self.select_tab_and_suspend_canvas(tab_idx)"));
        let direct = input
            .split_once("    pub fn activate_session(")
            .unwrap()
            .1
            .split_once("self.force_resize_session = true;")
            .unwrap()
            .0;
        assert!(direct.contains("self.select_tab_and_suspend_canvas(tab_idx)"));
        assert!(!direct.contains("self.tabs.set_active(tab_idx)"));
    }

    #[test]
    fn session_close_revalidates_stable_rename_only_after_success() {
        let source = include_str!("tabs.rs");
        let close = source
            .split("    pub fn close_session_synced(")
            .nth(1)
            .unwrap()
            .split("    pub fn reorder_tabs(")
            .next()
            .unwrap();
        let mutation = close
            .find("if !self.session_manager.close_session(index)")
            .unwrap();
        let clear = close.find("self.validate_tab_rename();").unwrap();
        assert!(mutation < clear);
        assert!(close[..clear].contains("return false;"));
    }

    #[test]
    fn workspace_drag_keeps_the_touch_end_position_after_pointer_gone() {
        let release_pos = egui::pos2(12.0, 34.0);
        let hover_pos = egui::pos2(56.0, 78.0);

        assert_eq!(
            workspace_drag_pointer_pos(Some(release_pos), None),
            Some(release_pos)
        );
        assert_eq!(
            workspace_drag_pointer_pos(None, Some(hover_pos)),
            Some(hover_pos)
        );
        assert_eq!(
            workspace_drag_pointer_pos(Some(release_pos), Some(hover_pos)),
            Some(release_pos)
        );
    }

    #[test]
    fn closing_a_session_detects_either_half_of_a_divergent_block_selection() {
        let sidebar = CommandTarget {
            session_id: "closed-session".to_owned(),
            execution_id: "sidebar".to_owned(),
        };
        let block = crate::block_mode::BlockSelection::single(
            "closed-session".to_owned(),
            "block".to_owned(),
        );

        assert!(block_or_sidebar_selection_targets_session(
            None,
            Some(&sidebar),
            "closed-session",
        ));
        assert!(!block_or_sidebar_selection_targets_session(
            None,
            Some(&sidebar),
            "open-session",
        ));
        assert!(block_or_sidebar_selection_targets_session(
            Some(&block),
            None,
            "closed-session",
        ));
    }
    fn menu_snapshot(ids: &[&[&str]]) -> TabMenuSnapshot {
        ids.iter()
            .map(|members| {
                (
                    Some(members.iter().map(|id| (*id).to_owned()).collect()),
                    false,
                )
            })
            .collect()
    }

    #[test]
    fn tab_menu_popup_follows_membership_not_reused_index_or_title() {
        let before = menu_snapshot(&[&["a"], &["b", "c"]]);
        let after = menu_snapshot(&[&["b", "c"], &["new"]]);
        for surface in ["top_tab_context_menu", "sidebar_tab_context_menu"] {
            assert_eq!(
                tab_menu_popup_id(surface, &before[1].0),
                tab_menu_popup_id(surface, &after[0].0)
            );
            assert_ne!(
                tab_menu_popup_id(surface, &before[0].0),
                tab_menu_popup_id(surface, &after[0].0)
            );
            assert_ne!(
                tab_menu_popup_id(surface, &before[1].0),
                tab_menu_popup_id(surface, &Some(vec!["b".into()]))
            );
            assert!(tab_menu_popup_id(surface, &None).is_none());
            assert!(tab_menu_popup_id(surface, &Some(vec![])).is_none());
            assert!(tab_menu_popup_id(surface, &Some(vec![String::new()])).is_none());
        }
    }

    #[test]
    fn queued_close_resolves_surviving_identity_after_reorder() {
        let before = menu_snapshot(&[&["a"], &["b"]]);
        let after = menu_snapshot(&[&["b"], &["a"]]);
        assert_eq!(
            revalidate_tab_menu_action(SidebarTabAction::Close(0), &before, &after),
            Some(SidebarTabAction::Close(1))
        );
        assert!(revalidate_tab_menu_action(
            SidebarTabAction::Close(0),
            &before,
            &menu_snapshot(&[&["b"]])
        )
        .is_none());
        assert!(revalidate_tab_menu_action(
            SidebarTabAction::Close(0),
            &before,
            &menu_snapshot(&[&["a", "new"], &["b"]])
        )
        .is_none());
        assert!(revalidate_tab_menu_action(
            SidebarTabAction::Close(0),
            &before,
            &menu_snapshot(&[&["a"], &["a"]])
        )
        .is_none());
    }

    #[test]
    fn tab_close_confirmation_resolves_exact_targets_and_requires_a_survivor() {
        let request = TabCloseRequest {
            members: vec![vec!["a".into(), "b".into()], vec!["c".into()]],
            description: "other tabs",
        };
        assert_eq!(
            request.resolve(&menu_snapshot(&[&["c"], &["keep"], &["a", "b"]])),
            Some(vec![2, 0])
        );
        assert!(request
            .resolve(&menu_snapshot(&[&["c"], &["keep"], &["b"]]))
            .is_none());
        assert!(request
            .resolve(&menu_snapshot(&[&["replacement"], &["keep"], &["a", "b"]]))
            .is_none());
        assert!(request
            .resolve(&menu_snapshot(&[&["c"], &["a", "b"]]))
            .is_none());
    }

    #[test]
    fn queued_bulk_close_rejects_changed_membership_order_or_marks() {
        let before = menu_snapshot(&[&["a"], &["b"]]);
        for action in [
            SidebarTabAction::CloseOthers(0),
            SidebarTabAction::CloseToRight(0),
            SidebarTabAction::CloseMarked,
        ] {
            assert_eq!(
                revalidate_tab_menu_action(action, &before, &before),
                Some(action)
            );
            for after in [
                menu_snapshot(&[&["b"], &["a"]]),
                menu_snapshot(&[&["a"], &["b"], &["new"]]),
                menu_snapshot(&[&["a"]]),
            ] {
                assert!(revalidate_tab_menu_action(action, &before, &after).is_none());
            }
            let mut marked = before.clone();
            marked[1].1 = true;
            assert!(revalidate_tab_menu_action(action, &before, &marked).is_none());
        }
        assert!(
            revalidate_tab_menu_action(SidebarTabAction::CloseOthers(9), &before, &before)
                .is_none()
        );
    }

    #[test]
    fn both_tab_menu_paths_bind_popup_identity_and_revalidate_close() {
        let source = include_str!("tabs.rs");
        for (start, end) in [
            (
                "    pub fn render_sidebar_sessions(",
                "    fn sidebar_tab_menu(",
            ),
            ("    pub fn render_tab_bar(", "#[cfg(test)]"),
        ] {
            let body = source
                .split_once(start)
                .unwrap()
                .1
                .split_once(end)
                .unwrap()
                .0;
            assert!(body.contains(".id(popup_id)"));
            assert!(body.contains("tab_menu_popup_id("));
            assert!(body.contains(
                "revalidate_tab_menu_action(action, &menu_snapshot, &self.tab_menu_snapshot())"
            ));
        }
        let top = source.split_once("    pub fn render_tab_bar(").unwrap().1;
        assert!(top.contains("let menu_rows_current = menu_snapshot == self.tab_menu_snapshot();"));
        assert!(top.contains("if hit_rect.is_positive() && menu_rows_current"));
        let capture = top
            .find("let menu_snapshot = self.tab_menu_snapshot();")
            .unwrap();
        let gate = top
            .find("let menu_rows_current = menu_snapshot == self.tab_menu_snapshot();")
            .unwrap();
        let build = top
            .find("if hit_rect.is_positive() && menu_rows_current")
            .unwrap();
        for mutation in [
            "self.reorder_tabs(from_idx, target_idx)",
            "self.request_tab_close(i, ctx)",
        ] {
            let mutation = top.find(mutation).unwrap();
            assert!(capture < mutation && mutation < gate && gate < build);
        }
    }
    #[test]
    fn queued_non_close_tab_actions_remap_or_reject_the_same_identity() {
        let before = menu_snapshot(&[&["a"], &["b"]]);
        let after = menu_snapshot(&[&["b"], &["a"]]);
        for (action, expected) in [
            (
                SidebarTabAction::Duplicate(0),
                SidebarTabAction::Duplicate(1),
            ),
            #[cfg(target_os = "linux")]
            (
                SidebarTabAction::ManageSession(0),
                SidebarTabAction::ManageSession(1),
            ),
            (SidebarTabAction::Rename(0), SidebarTabAction::Rename(1)),
            (
                SidebarTabAction::ToggleMarked(0),
                SidebarTabAction::ToggleMarked(1),
            ),
            (
                SidebarTabAction::TogglePinned(0),
                SidebarTabAction::TogglePinned(1),
            ),
            (
                SidebarTabAction::TogglePrivateTitle(0),
                SidebarTabAction::TogglePrivateTitle(1),
            ),
        ] {
            assert_eq!(
                revalidate_tab_menu_action(action, &before, &after),
                Some(expected)
            );
            assert!(
                revalidate_tab_menu_action(action, &before, &menu_snapshot(&[&["b"]])).is_none()
            );
            assert!(
                revalidate_tab_menu_action(action, &before, &menu_snapshot(&[&["a"], &["a"]]))
                    .is_none()
            );
        }
        for action in [
            SidebarTabAction::NewTab,
            SidebarTabAction::ConnectRemote(9),
            #[cfg(target_os = "linux")]
            SidebarTabAction::MirrorSession,
        ] {
            assert_eq!(
                revalidate_tab_menu_action(action, &before, &after),
                Some(action)
            );
        }
    }
    #[test]
    fn rename_draft_follows_insertion_and_preserves_typed_text() {
        let mut draft = TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members: vec!["a".into()],
            text: "original".into(),
        };
        let before = menu_snapshot(&[&["a"], &["b"]]);
        assert_eq!(draft.resolve(&before), Some(0));
        let after = menu_snapshot(&[&["new"], &["b"], &["a"]]);
        draft.text = "edited title".into();
        assert_eq!(draft.resolve(&after), Some(2));
        assert_eq!(draft.text, "edited title");
        assert_eq!(draft.resolve(&menu_snapshot(&[&["a"]])), Some(0));
    }

    #[test]
    fn rename_draft_rejects_changed_missing_or_ambiguous_group() {
        let draft = TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members: vec!["a".into(), "b".into()],
            text: "draft".into(),
        };
        for snapshot in [
            menu_snapshot(&[&["a"]]),
            menu_snapshot(&[&["a", "b", "new"]]),
            menu_snapshot(&[&["a", "b"], &["a", "b"]]),
            menu_snapshot(&[&["other"]]),
        ] {
            assert!(draft.resolve(&snapshot).is_none());
        }
        assert!(TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members: vec![],
            text: "draft".into()
        }
        .resolve(&menu_snapshot(&[&[]]))
        .is_none());
    }

    #[test]
    fn rename_editor_resolves_membership_again_at_commit() {
        let source = include_str!("tabs.rs");
        let commit = source
            .split_once("    fn commit_tab_rename(")
            .unwrap()
            .1
            .split_once("    fn tab_menu_snapshot(")
            .unwrap()
            .0;
        assert!(
            commit
                .find("draft.resolve(&self.tab_menu_snapshot())")
                .unwrap()
                < commit.find("self.apply_rename(index, text)").unwrap()
        );
        assert!(source.contains("self.commit_tab_rename(draft, new_name)"));
        assert!(source.contains("self.commit_tab_rename(draft, buf)"));
        assert!(source.contains("(\"tab_rename_overlay\", &draft.members)"));
        assert!(commit.contains("current.same_opening(&draft)"));
        assert!(source.contains("self.cancel_tab_rename(&draft)"));
        assert!(source.contains("std::sync::Arc::ptr_eq(&draft.opening, opening)"));
    }

    #[test]
    fn rename_opening_token_rejects_stale_events_even_for_same_membership() {
        let original = TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members: vec!["a".into()],
            text: "first".into(),
        };
        let mut captured = original.clone();
        captured.text = "edited".into();
        assert!(original.same_opening(&captured));
        let reopened = TabRenameDraft {
            opening: std::sync::Arc::new(()),
            members: original.members.clone(),
            text: "second".into(),
        };
        assert!(!reopened.same_opening(&captured));
    }
    fn synthetic_remote(host: &str) -> jterm_core::jsh_remote::RemoteHostConfig {
        jterm_core::jsh_remote::RemoteHostConfig {
            name: "test".into(),
            host: host.into(),
            user: None,
            docker: false,
            remote_shell: "jsh".into(),
            session: None,
            ssh_args: vec![],
            deploy: "off".into(),
            deploy_artifact: None,
        }
    }

    #[test]
    fn remote_menu_gesture_identity_changes_with_every_profile_field() {
        let original = synthetic_remote("first.example.invalid");
        let id = remote_menu_widget_id(0, &original);
        let mut variants = vec![];
        let mut h = original.clone();
        h.name = "renamed".into();
        variants.push(h);
        let mut h = original.clone();
        h.host = "second.example.invalid".into();
        variants.push(h);
        let mut h = original.clone();
        h.user = Some("user".into());
        variants.push(h);
        let mut h = original.clone();
        h.docker = true;
        variants.push(h);
        let mut h = original.clone();
        h.remote_shell = "sh".into();
        variants.push(h);
        let mut h = original.clone();
        h.session = Some("session-1".into());
        variants.push(h);
        let mut h = original.clone();
        h.ssh_args = vec!["-p".into(), "2222".into()];
        variants.push(h);
        let mut h = original.clone();
        h.deploy = "incognito".into();
        variants.push(h);
        let mut h = original.clone();
        h.deploy_artifact = Some("/synthetic/jsh".into());
        variants.push(h);
        for variant in variants {
            assert_ne!(id, remote_menu_widget_id(0, &variant));
        }
        assert_ne!(id, remote_menu_widget_id(1, &original));
        assert_eq!(id, remote_menu_widget_id(0, &original.clone()));
    }

    #[test]
    fn remote_menu_dispatch_rejects_replacement_reorder_and_removal() {
        let hosts = vec![
            synthetic_remote("a.example.invalid"),
            synthetic_remote("b.example.invalid"),
        ];
        let entries = remote_menu_entries(&hosts);
        let action = SidebarTabAction::ConnectRemote(0);
        assert_eq!(
            revalidate_remote_menu_action(action, &entries, &hosts),
            Some(action)
        );
        assert!(revalidate_remote_menu_action(
            action,
            &entries,
            &[hosts[1].clone(), hosts[0].clone()]
        )
        .is_none());
        assert!(revalidate_remote_menu_action(action, &entries, &[]).is_none());
        let mut changed = hosts.clone();
        changed[0].ssh_args.push("-4".into());
        assert!(revalidate_remote_menu_action(action, &entries, &changed).is_none());
        assert!(revalidate_remote_menu_action(
            SidebarTabAction::ConnectRemote(9),
            &entries,
            &hosts
        )
        .is_none());
        // Identical duplicates retain explicit indexed semantics, never a first-match relocation.
        let duplicates = vec![hosts[0].clone(), hosts[0].clone()];
        let entries = remote_menu_entries(&duplicates);
        assert_ne!(entries[0].widget_id, entries[1].widget_id);
        let second = SidebarTabAction::ConnectRemote(1);
        assert_eq!(
            revalidate_remote_menu_action(second, &entries, &duplicates),
            Some(second)
        );
        assert!(revalidate_remote_menu_action(second, &entries, &duplicates[..1]).is_none());
    }

    #[test]
    fn both_remote_menu_paths_use_snapshot_gesture_and_dispatch_guards() {
        let source = include_str!("tabs.rs");
        let implementation = source.split_once("#[cfg(test)]").unwrap().0;
        assert_eq!(
            implementation
                .matches("= remote_menu_entries(&self.config.remote_hosts);")
                .count(),
            2
        );
        assert_eq!(
            implementation
                .matches("revalidate_remote_menu_action(")
                .count(),
            3
        );
        assert!(implementation.contains("ui.push_id(entry.widget_id"));
        assert!(implementation.contains("current.get(index) != Some(&captured.profile)"));
    }
}
